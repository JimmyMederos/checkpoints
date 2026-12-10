//! H125: one key rule for `--key-file` and `CHECKPOINT_ENV_KEY`, and the
//! retired per-route readings as a fallback for stores sealed under them.
//!
//! Each world seals one ENV value under a master key computed here the way a
//! given route used to derive it, then opens the store through the compiled
//! binary.

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonValue;
use checkpoint_integrity::b64;
use checkpoint_integrity::envelope::{key_from_passphrase, StaticKeyProvider};
use checkpoint_store::lane_env::{EnvProviderSpec, RawEnvEntry};
use checkpoint_store::save::{save_journey, EnvJourneySpec, SaveJourney};
use checkpoint_store::{init_store, Publisher};

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");
/// Canonical base64 of 32 bytes of 0x07 (`openssl rand -base64 32` shape).
const KEY_B64: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
/// A passphrase with exactly 43 base64-alphabet characters: the retired
/// environment rule decoded it leniently to 32 bytes and used them raw.
const LENIENT_PASSPHRASE: &str = "correct horse battery staple, correct horse batter!";
const LEGACY_WARNING: &str = "ckpt: warning: sealed values opened only under the retired";

struct World {
    dir: PathBuf,
    store: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// How the sealing key is computed from the store's KDF block.
enum Master {
    Raw(Vec<u8>),
    Scrypt(&'static str),
}

fn world(tag: &str, master: Master) -> World {
    world_of(tag, vec![master])
}

/// One save per master key, each the child of the one before, `main` at the
/// last: a store whose sealed values are under several keys.
fn world_of(tag: &str, masters: Vec<Master>) -> World {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "checkpoint-cli-key-routes-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = dir.join(".checkpoints");
    init_store(&store, "p", "p", || 1_767_225_600_000).unwrap();
    let publisher = Publisher::open(&store).unwrap();
    let mut parent: Option<String> = None;
    for (index, master) in masters.into_iter().enumerate() {
        let key = match master {
            Master::Raw(key) => key,
            Master::Scrypt(passphrase) => {
                let (salt, n, r, p) = kdf(&store);
                key_from_passphrase(passphrase, &salt, n, r, p).unwrap()
            }
        };
        let id = save_one(&publisher, &key, index, parent.as_deref());
        parent = Some(id);
    }
    let heads = checkpoint_store::heads::HeadStore::new(&publisher);
    heads
        .create("main", parent.as_deref().unwrap(), &Default::default())
        .unwrap();
    heads.set_current("main").unwrap();
    World { dir, store }
}

fn save_one(publisher: &Publisher, key: &[u8], index: usize, parent: Option<&str>) -> String {
    let provider = StaticKeyProvider::new().insert("checkpoint-env", "1", key);
    let one = format!("first-secret-{index}");
    let two = format!("second-secret-{index}");
    let clock = || "2026-11-02T12:00:00.000Z".to_string();
    let mut journey = SaveJourney {
        publisher,
        project_id: "p",
        root_id: "p",
        producer_app: "test",
        producer_version: "1",
        now: &clock,
        files: None,
        env: Some(EnvJourneySpec {
            key_provider: Some(&provider),
            key_id: JsonValue::from("checkpoint-env"),
            key_version: JsonValue::Int(1),
            capture_id: format!("capture-{index}"),
            exclude_names: Vec::new(),
            exclude_values: Vec::new(),
            providers: vec![EnvProviderSpec {
                id: "process".to_string(),
                scope: "process".to_string(),
                writable: true,
                available: true,
                note: None,
                entries: vec![
                    RawEnvEntry::new("H125_ONE", &one),
                    RawEnvEntry::new("H125_TWO", &two),
                ],
            }],
        }),
        state: None,
        parent,
    };
    let receipt = save_journey(&mut journey).unwrap();
    receipt.save.record.id().as_str().to_string()
}

/// The store's `settings.env_key_kdf`: salt and cost parameters.
fn kdf(store: &Path) -> (Vec<u8>, u64, u32, u32) {
    let text = std::fs::read_to_string(store.join("store.json")).unwrap();
    let config = checkpoint_format::parse_json(&text).unwrap();
    let kdf = config
        .as_object()
        .and_then(|c| c.get("settings"))
        .and_then(JsonValue::as_object)
        .and_then(|s| s.get("env_key_kdf"))
        .and_then(JsonValue::as_object)
        .unwrap()
        .clone();
    let int = |key: &str| kdf.get(key).and_then(JsonValue::as_int).unwrap();
    let salt = b64::decode_lenient(kdf.get("salt").and_then(JsonValue::as_str).unwrap());
    (salt, int("N") as u64, int("r") as u32, int("p") as u32)
}

enum Key<'a> {
    Env(&'a str),
    File(&'a [u8]),
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Outcome {
    fn state(&self) -> String {
        let verdict = checkpoint_format::parse_json(&self.stdout)
            .unwrap_or_else(|_| panic!("not JSON:\n{}\n{}", self.stdout, self.stderr));
        verdict
            .as_object()
            .and_then(|v| v.get("state"))
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string()
    }
}

fn run(world: &World, args: &[&str], key: Key<'_>) -> Outcome {
    run_with(world, args, key, None)
}

/// `run` with `CHECKPOINT_NO_LEGACY_KEYS` set to `no_legacy` (else unset).
fn run_with(world: &World, args: &[&str], key: Key<'_>, no_legacy: Option<&str>) -> Outcome {
    let mut command = Command::new(BIN);
    command
        .arg("--store")
        .arg(&world.store)
        .args(args)
        .current_dir(&world.dir)
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_NO_LEGACY_KEYS");
    if let Some(value) = no_legacy {
        command.env("CHECKPOINT_NO_LEGACY_KEYS", value);
    }
    match key {
        Key::Env(value) => {
            command.env("CHECKPOINT_ENV_KEY", value);
        }
        Key::File(bytes) => {
            let path = world.dir.join("key-file");
            std::fs::write(&path, bytes).unwrap();
            command.arg("--key-file").arg(path);
        }
    }
    let output = command.output().unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn assert_intact(outcome: &Outcome, what: &str) {
    assert_eq!(
        outcome.code, 0,
        "{what}: {}\n{}",
        outcome.stdout, outcome.stderr
    );
    assert_eq!(outcome.state(), "intact", "{what}");
}

fn warnings(outcome: &Outcome) -> usize {
    outcome.stderr.matches(LEGACY_WARNING).count()
}

/// A store sealed through the environment route with a base64 key (the
/// decoded 32 bytes) opens through `--key-file` holding the same text. On
/// the old code the file route stretched the text with scrypt and verify
/// said DAMAGED (exit 1).
#[test]
fn a_base64_key_sealed_through_the_environment_opens_through_a_key_file() {
    let world = world("env-b64", Master::Raw(vec![0x07; 32]));
    let by_env = run(&world, &["verify", "--json"], Key::Env(KEY_B64));
    assert_intact(&by_env, "CHECKPOINT_ENV_KEY");
    assert_eq!(warnings(&by_env), 0, "{}", by_env.stderr);
    for text in [KEY_B64.to_string(), format!("{KEY_B64}\n")] {
        let by_file = run(&world, &["verify", "--json"], Key::File(text.as_bytes()));
        assert_intact(&by_file, &format!("--key-file {text:?}"));
        assert_eq!(warnings(&by_file), 0, "{}", by_file.stderr);
    }
    // restore opens the values too (and never prints them).
    let restore = run(
        &world,
        &["restore", "--json"],
        Key::File(format!("{KEY_B64}\n").as_bytes()),
    );
    assert_eq!(restore.code, 0, "{}\n{}", restore.stdout, restore.stderr);
    assert!(
        restore.stdout.contains("\"values_redacted\": true"),
        "{}",
        restore.stdout
    );
    assert!(!restore.stdout.contains("first-secret"));
}

/// The other way: a store sealed through the old `--key-file` rule with
/// base64 TEXT in the file (stretched as a passphrase). The documented
/// rule now decodes that text, so the store opens through the fallback,
/// from either route, with one warning naming the retired file rule. On
/// the old code the environment route decoded the text and said DAMAGED.
#[test]
fn a_store_sealed_with_base64_text_in_a_key_file_opens_from_either_route_with_a_warning() {
    let world = world("file-b64", Master::Scrypt(KEY_B64));
    let file_text = format!("{KEY_B64}\n");
    for (what, key) in [
        ("--key-file", Key::File(file_text.as_bytes())),
        ("CHECKPOINT_ENV_KEY", Key::Env(KEY_B64)),
    ] {
        let outcome = run(&world, &["verify", "--json"], key);
        assert_intact(&outcome, what);
        assert_eq!(warnings(&outcome), 1, "{what}: {}", outcome.stderr);
        assert!(
            outcome.stderr.contains("the retired --key-file rule"),
            "{what}: {}",
            outcome.stderr
        );
        assert!(
            !outcome.stderr.contains(KEY_B64),
            "the key is never printed"
        );
    }
    // restore opens both values (one warning for the command), never
    // printing them.
    let restore = run(&world, &["restore", "--json"], Key::Env(KEY_B64));
    assert_eq!(restore.code, 0, "{}\n{}", restore.stdout, restore.stderr);
    assert!(
        restore.stdout.contains("\"values_redacted\": true"),
        "{}",
        restore.stdout
    );
    assert!(!restore.stdout.contains("second-secret"));
    assert_eq!(warnings(&restore), 1, "{}", restore.stderr);
}

#[test]
fn a_closed_stderr_does_not_panic_when_verify_reports_a_legacy_key() {
    let world = world("file-b64-closed-stderr", Master::Scrypt(KEY_B64));
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = Command::new(BIN)
        .arg("--store")
        .arg(&world.store)
        .args(["verify", "--json"])
        .env("CHECKPOINT_ENV_KEY", KEY_B64)
        .env_remove("CHECKPOINT_NO_LEGACY_KEYS")
        .stderr(std::process::Stdio::from(writer))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let verdict = checkpoint_format::parse_json_bytes(&out.stdout).unwrap();
    assert_eq!(
        verdict.as_object().unwrap().get("state").unwrap().as_str(),
        Some("intact")
    );
}

/// A passphrase in `CHECKPOINT_ENV_KEY` that the old lenient decoder turned
/// into 32 raw bytes: the documented rule now stretches it, and the store
/// opens through the fallback with a warning naming the retired rule.
#[test]
fn a_store_sealed_under_the_lenient_environment_rule_still_opens_with_a_warning() {
    let world = world(
        "env-lenient",
        Master::Raw(b64::decode_lenient(LENIENT_PASSPHRASE)),
    );
    let outcome = run(&world, &["verify", "--json"], Key::Env(LENIENT_PASSPHRASE));
    assert_intact(&outcome, "lenient passphrase");
    assert_eq!(warnings(&outcome), 1, "{}", outcome.stderr);
    assert!(
        outcome
            .stderr
            .contains("the retired CHECKPOINT_ENV_KEY rule (lenient base64"),
        "{}",
        outcome.stderr
    );
    assert!(!outcome.stderr.contains(LENIENT_PASSPHRASE));
}

/// A 32-character passphrase in `CHECKPOINT_ENV_KEY` (`openssl rand -hex 16`):
/// the old environment rule stretched it, the documented rule uses 32 bytes
/// raw on both routes. The fallback opens the store.
#[test]
fn a_store_sealed_with_a_stretched_32_character_environment_key_still_opens() {
    let hex = "0123456789abcdef0123456789abcdef";
    let world = world("env-hex", Master::Scrypt(hex));
    let outcome = run(&world, &["verify", "--json"], Key::Env(hex));
    assert_intact(&outcome, "32-character passphrase");
    assert_eq!(warnings(&outcome), 1, "{}", outcome.stderr);
}

/// A wrong key is still damage (STORE-FORMAT §7.1), with no warning: the
/// fallback found nothing, so the answer is exactly the old one.
#[test]
fn a_wrong_key_is_still_damage_and_warns_nothing() {
    let world = world("wrong", Master::Raw(vec![0x07; 32]));
    let other_b64 = "CAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg=";
    for (what, key) in [
        ("other base64", Key::Env(other_b64)),
        ("other base64 file", Key::File(other_b64.as_bytes())),
        ("passphrase", Key::Env("not the key")),
        ("lenient passphrase", Key::Env(LENIENT_PASSPHRASE)),
        ("32 raw bytes", Key::File(&[0x08; 32])),
    ] {
        let outcome = run(&world, &["verify", "--json"], key);
        assert_eq!(
            outcome.code, 1,
            "{what}: {}\n{}",
            outcome.stdout, outcome.stderr
        );
        assert_eq!(outcome.state(), "damaged", "{what}");
        assert_eq!(warnings(&outcome), 0, "{what}: {}", outcome.stderr);
    }
    let restore = run(&world, &["restore", "--json"], Key::Env(other_b64));
    assert_eq!(restore.code, 1);
    assert!(restore
        .stderr
        .starts_with("REFUSED [env/unopenable-entries]"));
}

/// A store whose older checkpoint was sealed under a retired reading and
/// whose newer one under the documented key: candidates are tried per
/// value, so both open (one warning), and tampering with a sealed value
/// still reads DAMAGED.
#[test]
fn a_mixed_store_opens_whole_and_a_tampered_value_is_still_damage() {
    let world = world_of(
        "mixed",
        vec![Master::Scrypt(KEY_B64), Master::Raw(vec![0x07; 32])],
    );
    let outcome = run(&world, &["verify", "--json"], Key::Env(KEY_B64));
    assert_intact(&outcome, "mixed store");
    assert_eq!(warnings(&outcome), 1, "{}", outcome.stderr);

    // Flip one ciphertext character in a sealed value on disk.
    let mut tampered = false;
    for dir in std::fs::read_dir(world.store.join("objects")).unwrap() {
        for file in std::fs::read_dir(dir.unwrap().path()).unwrap() {
            let path = file.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            if let Some(at) = text.find("\"ciphertext\":\"") {
                let at = at + "\"ciphertext\":\"".len();
                let mut bytes = text.into_bytes();
                bytes[at] = if bytes[at] == b'A' { b'B' } else { b'A' };
                std::fs::write(&path, bytes).unwrap();
                tampered = true;
                break;
            }
        }
        if tampered {
            break;
        }
    }
    assert!(tampered, "no sealed value found to tamper with");
    let outcome = run(&world, &["verify", "--json"], Key::Env(KEY_B64));
    assert_eq!(outcome.code, 1, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(outcome.state(), "damaged");
}

/// `CHECKPOINT_NO_LEGACY_KEYS=1` retires the fallback: a store only a
/// retired reading opens is then the wrong-key answer, with no warning; a
/// store under the documented key is unaffected; a value other than 0 or 1
/// refuses.
#[test]
fn the_legacy_fallback_can_be_turned_off() {
    let legacy = world("no-legacy", Master::Scrypt(KEY_B64));
    let outcome = run_with(&legacy, &["verify", "--json"], Key::Env(KEY_B64), Some("1"));
    assert_eq!(outcome.code, 1, "{}\n{}", outcome.stdout, outcome.stderr);
    assert_eq!(outcome.state(), "damaged");
    assert_eq!(warnings(&outcome), 0, "{}", outcome.stderr);
    let outcome = run_with(&legacy, &["verify", "--json"], Key::Env(KEY_B64), Some("0"));
    assert_intact(&outcome, "CHECKPOINT_NO_LEGACY_KEYS=0");
    assert_eq!(warnings(&outcome), 1, "{}", outcome.stderr);

    let current = world("no-legacy-current", Master::Raw(vec![0x07; 32]));
    let outcome = run_with(
        &current,
        &["verify", "--json"],
        Key::Env(KEY_B64),
        Some("1"),
    );
    assert_intact(&outcome, "documented key with the fallback off");

    let outcome = run_with(&current, &["verify"], Key::Env(KEY_B64), Some("yes"));
    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(
        outcome.stderr.starts_with("REFUSED [cli/usage]"),
        "{}",
        outcome.stderr
    );
}

/// A key file that is not UTF-8: 32 such bytes are the key; other such
/// bytes are a passphrase (read lossily, as before), with no fallback.
#[test]
fn a_key_file_that_is_not_utf8_opens_by_the_documented_rule() {
    let mut raw = [0xA5u8; 32];
    raw[0] = 0xFF;
    let binary = world("binary-raw", Master::Raw(raw.to_vec()));
    let outcome = run(&binary, &["verify", "--json"], Key::File(&raw));
    assert_intact(&outcome, "32 binary bytes");
    assert_eq!(warnings(&outcome), 0);

    let passphrase: &[u8] = b"\xFFnot utf-8 \xFE passphrase\n";
    let lossy: &'static str = "\u{FFFD}not utf-8 \u{FFFD} passphrase";
    let stretched = world("binary-pass", Master::Scrypt(lossy));
    let outcome = run(&stretched, &["verify", "--json"], Key::File(passphrase));
    assert_intact(&outcome, "non-UTF-8 passphrase file");
    assert_eq!(warnings(&outcome), 0);
}
