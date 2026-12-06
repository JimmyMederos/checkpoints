//! History commands on both staged APFS volumes. The store is a sibling of
//! the project, so comparing the whole project includes every live file.
#![cfg(any(target_os = "macos", target_os = "linux"))]

#[allow(dead_code)]
mod macos_support;

#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::PathBuf;

use checkpoint_format::{canonical_bytes, JsonObject, JsonValue};
use checkpoint_history::{CurrentHead, StoreReader};
use macos_support::{ckpt, listing, ok, Outcome, Scratch};

struct Project {
    tree: PathBuf,
    store: PathBuf,
    scratch: Scratch,
}

impl Project {
    fn new(tag: &str) -> (Self, String, String) {
        let scratch = Scratch::new(tag);
        let project = Self {
            tree: scratch.0.join("tree"),
            store: scratch.0.join("store"),
            scratch,
        };
        fs::create_dir_all(project.tree.join("src")).unwrap();
        fs::write(project.tree.join("src/file"), b"first save").unwrap();
        project.ok(&["init", "--project", "mac-history"]);
        let root = project.tree.to_str().unwrap();
        project.ok(&["save", "-m", "first", "--root", root]);
        let first = project.tip("main");
        fs::write(project.tree.join("src/file"), b"second save").unwrap();
        project.ok(&["save", "-m", "second", "--root", root]);
        let second = project.tip("main");
        assert_ne!(first, second);

        fs::write(project.tree.join("src/file"), b"unsaved edit").unwrap();
        fs::write(project.tree.join("untracked"), b"only on disk").unwrap();
        (project, first, second)
    }

    fn run(&self, args: &[&str], success: bool) -> Outcome {
        let mut words = args.to_vec();
        words.extend(["--store", self.store.to_str().unwrap()]);
        if success {
            ok(&self.tree, &words)
        } else {
            ckpt(&self.tree, &words)
        }
    }

    fn ok(&self, args: &[&str]) -> Outcome {
        self.run(args, true)
    }

    fn refuses(&self, args: &[&str], code: &str) {
        let outcome = self.run(args, false);
        assert_eq!(outcome.code, 1, "{args:?}: {}", outcome.stderr);
        assert!(
            outcome.stderr.contains(&format!("REFUSED [{code}]")),
            "{args:?}: {}",
            outcome.stderr
        );
    }

    fn read(&self) -> StoreReader {
        StoreReader::new(&self.store)
    }

    fn tip(&self, head: &str) -> String {
        let head = self.read().heads.read(head).unwrap();
        field(&head, "checkpoint_id").as_str().unwrap().to_owned()
    }

    fn assert_current(&self, expected: &str) {
        assert!(matches!(
            self.read().heads.current().unwrap(),
            CurrentHead::Name(name) if name.as_str() == Some(expected)
        ));
    }

    fn snapshot(&self) -> Vec<(String, Vec<u8>)> {
        let mut files = listing(&self.store.join("heads"));
        for name in ["current-head.json", "journal.jsonl"] {
            files.push((name.into(), fs::read(self.store.join(name)).unwrap()));
        }
        files
    }
}

fn field<'a>(doc: &'a JsonValue, key: &str) -> &'a JsonValue {
    doc.as_object().unwrap().get(key).unwrap()
}

fn snapshot_tip<'a>(row: &'a JsonValue, direction: &str, head: &str) -> Option<&'a str> {
    let head = field(field(field(row, direction), "heads"), head);
    match head {
        JsonValue::Null => None,
        _ => field(head, "checkpoint_id").as_str(),
    }
}

#[test]
fn history_round_trip_changes_heads_and_journal_without_touching_the_project() {
    let (project, first, second) = Project::new("history-round-trip");
    let tree = listing(&project.tree);
    let records = listing(&project.store.join("records"));
    let objects = listing(&project.store.join("objects"));
    let previous = project.read().journal.entries().unwrap();
    let save_seq = field(previous.last().unwrap(), "seq").as_int().unwrap();

    let before = project.snapshot();
    let mut lock = checkpoint_store::StoreLock::new(&project.store).unwrap();
    lock.acquire("test-holder").unwrap();
    let busy = project.run(&["undo", "--lock-timeout", "0"], false);
    assert_eq!(busy.code, 4, "{}", busy.stderr);
    assert!(busy.stderr.contains("lock/timeout"), "{}", busy.stderr);
    assert_eq!(project.snapshot(), before);
    assert!(lock.release().unwrap());

    project.ok(&["undo"]);
    assert_eq!(project.tip("main"), first);
    project.assert_current("main");
    assert_eq!(listing(&project.tree), tree);

    project.ok(&["redo"]);
    assert_eq!(project.tip("main"), second);
    project.assert_current("main");
    assert_eq!(listing(&project.tree), tree);

    project.ok(&["fork", &first, "side", "--load", "--yes"]);
    assert_eq!(project.tip("side"), first);
    assert_eq!(project.tip("main"), second);
    project.assert_current("side");
    assert_eq!(listing(&project.tree), tree);

    let output = project.ok(&["overwrite", "side", "main", "--yes", "--json"]);
    let output = checkpoint_format::parse_json(&output.stdout).unwrap();
    let rescue = field(field(&output, "rescue_head"), "name")
        .as_str()
        .unwrap();
    assert_eq!(project.tip(rescue), first);
    assert_eq!(project.tip("side"), second);
    project.assert_current("side");
    assert_eq!(listing(&project.tree), tree);

    let deleted = project.ok(&["delete", "main"]);
    if cfg!(target_os = "macos") {
        assert!(!deleted.stdout.contains("ckpt gc"), "{}", deleted.stdout);
    } else {
        assert!(
            deleted.stdout.contains("ckpt gc --store="),
            "{}",
            deleted.stdout
        );
        assert!(
            deleted.stdout.contains(project.store.to_str().unwrap()),
            "{}",
            deleted.stdout
        );
    }
    assert!(!project.read().heads.exists("main").unwrap());
    assert_eq!(project.tip("side"), second);
    project.assert_current("side");
    assert_eq!(listing(&project.tree), tree);
    assert_eq!(listing(&project.store.join("records")), records);
    assert_eq!(listing(&project.store.join("objects")), objects);
    assert!(listing(&project.store.join("tmp")).is_empty());

    let rows = project.read().journal.entries().unwrap();
    assert_eq!(rows.len(), previous.len() + 5);
    assert_eq!(&rows[..previous.len()], &previous);
    let rows = &rows[previous.len()..];
    for (offset, row) in rows.iter().enumerate() {
        assert_eq!(
            field(row, "seq").as_int(),
            Some(save_seq + offset as i64 + 1)
        );
    }
    for (row, kind) in [(&rows[0], "undo"), (&rows[1], "redo")] {
        assert_eq!(field(row, "kind").as_str(), Some(kind));
        assert_eq!(field(row, "target_seq").as_int(), Some(save_seq));
        assert_eq!(field(row, "command").as_str(), Some("checkpoint"));
    }
    for (row, command) in [
        (&rows[2], "fork"),
        (&rows[3], "overwrite"),
        (&rows[4], "delete"),
    ] {
        assert_eq!(field(row, "kind").as_str(), Some("command"));
        assert_eq!(field(row, "command").as_str(), Some(command));
    }
    assert_eq!(snapshot_tip(&rows[2], "inverse", "side"), None);
    assert_eq!(
        snapshot_tip(&rows[2], "forward", "side"),
        Some(first.as_str())
    );
    assert_eq!(
        field(field(&rows[2], "forward"), "current").as_str(),
        Some("side")
    );
    assert_eq!(
        snapshot_tip(&rows[3], "inverse", "side"),
        Some(first.as_str())
    );
    assert_eq!(
        snapshot_tip(&rows[3], "forward", "side"),
        Some(second.as_str())
    );
    assert_eq!(snapshot_tip(&rows[3], "inverse", rescue), None);
    assert_eq!(
        snapshot_tip(&rows[3], "forward", rescue),
        Some(first.as_str())
    );
    assert_eq!(
        snapshot_tip(&rows[4], "inverse", "main"),
        Some(second.as_str())
    );
    assert_eq!(snapshot_tip(&rows[4], "forward", "main"), None);

    // A deletion can be replayed in both directions without restoring files.
    project.ok(&["undo"]);
    assert_eq!(project.tip("main"), second);
    project.ok(&["redo"]);
    assert!(!project.read().heads.exists("main").unwrap());
    assert_eq!(listing(&project.tree), tree);
}

#[test]
fn history_commands_respect_the_volume_case_rule() {
    let (project, _, second) = Project::new("history-case");
    let probe = project.scratch.0.join("Probe");
    fs::write(&probe, b"").unwrap();
    let folds = probe.with_file_name("PROBE").exists();
    if let Ok(rule) = std::env::var("CKPT_TEST_APFS_CASE") {
        assert_eq!(rule, if folds { "insensitive" } else { "sensitive" });
    }

    if !folds {
        project.ok(&["fork", "main", "MAIN", "--yes"]);
        assert_eq!(project.tip("MAIN"), second);
        project.ok(&["undo"]);
        assert!(!project.read().heads.exists("MAIN").unwrap());
        project.ok(&["redo"]);
        assert_eq!(project.tip("MAIN"), second);
        assert_eq!(project.tip("main"), second);
        return;
    }

    let before = project.snapshot();
    for args in [
        &["fork", "MAIN", "side", "--yes"][..],
        &["fork", "main", "MAIN", "--yes"],
        &["delete", "MAIN", "--force"],
        &["overwrite", "MAIN", "main", "--yes"],
        &["overwrite", "main", "MAIN", "--yes"],
    ] {
        project.refuses(args, "head/name-alias");
        assert_eq!(project.snapshot(), before);
    }

    // Undo takes no head operand. Supply imported inverse snapshots that
    // check an existing alias, resolve one as current after creating another
    // head, or would introduce aliases that do not yet exist on disk.
    let reader = project.read();
    let original = reader.journal.entries().unwrap();
    let inverse = field(original.last().unwrap(), "inverse")
        .as_object()
        .unwrap();
    let head = field(inverse.get("heads").unwrap(), "main").clone();
    for (names, current) in [
        (&["MAIN"][..], "main"),
        (&["side"][..], "MAIN"),
        (&["side"][..], "SIDE"),
        (&["side", "SIDE"][..], "main"),
    ] {
        let mut rows = original.clone();
        let last = rows.last_mut().unwrap();
        let mut inverse = inverse.clone();
        let mut snapshot_heads = JsonObject::new();
        for name in names {
            snapshot_heads.set(*name, head.clone());
        }
        inverse.set("heads", JsonValue::Object(snapshot_heads));
        inverse.set("current", JsonValue::from(current));
        let mut command = last.as_object().unwrap().clone();
        command.set("inverse", JsonValue::Object(inverse));
        *last = JsonValue::Object(command);
        let journal: Vec<u8> = rows
            .iter()
            .flat_map(|row| {
                let mut bytes = canonical_bytes(row).unwrap();
                bytes.push(b'\n');
                bytes
            })
            .collect();
        fs::write(reader.journal.file(), journal).unwrap();
        let before = project.snapshot();
        project.refuses(&["undo"], "head/name-alias");
        assert_eq!(project.snapshot(), before, "{names:?}, current {current}");
    }
    assert_eq!(project.tip("main"), second);

    let (project, _, second) = Project::new("history-fork-case");
    let tree = listing(&project.tree);
    project.ok(&["fork", "main", "side", "--load", "--yes"]);
    project.ok(&["delete", "side", "--force"]);
    project.assert_current("side");
    project.ok(&["fork", "main", "SIDE", "--load", "--yes"]);
    let command = project.read().journal.last().unwrap().unwrap();
    let inverse = field(&command, "inverse");
    assert_eq!(field(inverse, "current").as_str(), Some("side"));
    assert_eq!(field(field(inverse, "heads"), "SIDE"), &JsonValue::Null);
    project.assert_current("SIDE");
    project.ok(&["undo"]);
    assert!(!project.read().heads.exists("SIDE").unwrap());
    assert!(!project.read().heads.exists("side").unwrap());
    assert_eq!(project.tip("main"), second);
    project.ok(&["redo"]);
    assert_eq!(project.tip("SIDE"), second);
    project.assert_current("SIDE");
    assert_eq!(listing(&project.tree), tree);
}

#[cfg(target_os = "linux")]
#[test]
fn history_commands_respect_ext4_casefold() {
    use ws_sandbox::{in_private_mounts, mounts_available, sh_quote, user_name};

    let name = "history_commands_respect_ext4_casefold";
    if !mounts_available(name) {
        return;
    }
    let scratch = Scratch::new("history-ext4");
    let image = scratch.0.join("ext4.img");
    let mount = scratch.0.join("mount");
    fs::create_dir(&mount).unwrap();
    let exe = std::env::current_exe().unwrap();
    let script = format!(
        "set -eu\n\
         PATH=$PATH:/usr/sbin:/sbin\n\
         truncate -s 64M {image}\n\
         mkfs.ext4 -q -O casefold {image}\n\
         mount -o loop {image} {mount}\n\
         mkdir {mount}/fold\n\
         chattr +F {mount}/fold\n\
         chown {user} {mount}/fold\n\
         sudo -n -u {user} env TMPDIR={mount}/fold CKPT_TEST_APFS_CASE=insensitive \
         {exe} --exact history_commands_respect_the_volume_case_rule --test-threads 4",
        image = sh_quote(image.to_str().unwrap()),
        mount = sh_quote(mount.to_str().unwrap()),
        exe = sh_quote(exe.to_str().unwrap()),
        user = sh_quote(&user_name()),
    );
    let output = in_private_mounts(&script);
    assert_eq!(output.code, 0, "{}{}", output.stdout, output.stderr);
    assert!(
        output
            .stdout
            .contains("history_commands_respect_the_volume_case_rule ... ok"),
        "{}",
        output.stdout
    );
}

#[test]
fn unicode_head_names_are_rejected_in_both_normalization_forms() {
    let (project, _, _) = Project::new("history-unicode");
    let before = project.snapshot();
    for name in ["caf\u{e9}", "cafe\u{301}"] {
        project.refuses(&["fork", "main", name, "--yes"], "head/bad-name");
    }
    assert_eq!(project.snapshot(), before);

    // The schema excludes Unicode names, but a store imported from outside
    // ckpt can still contain one. Kelvin sign normalizes to ASCII K.
    let variant = project.store.join("heads/K.json");
    fs::copy(project.store.join("heads/main.json"), &variant).unwrap();
    let before = project.snapshot();
    let alias = variant.with_file_name("K.json");
    let code = if cfg!(target_os = "macos") {
        use std::os::unix::fs::MetadataExt;
        let exact = fs::metadata(&variant).unwrap();
        let normalized = fs::metadata(&alias).expect("K.json must resolve to K.json on APFS");
        assert_eq!(
            (exact.dev(), exact.ino()),
            (normalized.dev(), normalized.ino())
        );
        "head/name-alias"
    } else {
        assert!(!alias.exists());
        "head/missing"
    };
    project.refuses(&["delete", "K", "--force"], code);
    assert_eq!(project.snapshot(), before);
}

#[test]
fn history_cannot_append_through_a_journal_hard_link_into_the_project() {
    let (project, _, _) = Project::new("history-journal-link");
    fs::hard_link(
        project.read().journal.file(),
        project.tree.join("journal-copy"),
    )
    .unwrap();
    let before = listing(&project.tree);
    let store = project.snapshot();
    project.refuses(&["undo"], "fs/type-mismatch");
    assert_eq!(listing(&project.tree), before);
    assert_eq!(project.snapshot(), store);
}
