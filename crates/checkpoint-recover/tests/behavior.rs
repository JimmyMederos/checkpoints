//! Pure-Rust behavioral tests over hand-built stores — no node, no engine.
//! These run on every `cargo test` and cover blob verification, ref
//! resolution, containment refusals,
//! symlink failure counting, mode preservation, verify-only discipline, and
//! the exit-code/usage contract through the real binary.

mod common;

use std::path::Path;
use std::process::Command;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::cli;
use checkpoint_recover::recover::recover;
use checkpoint_recover::store::StoreRoot;
use common::{
    build_valid_record, mint_record, mint_record_with_prefix, put_blob, put_manifest, put_record,
    TempDir,
};
#[cfg(unix)]
use common::{mode_of, read_link};

/// The default (calibrated) budget policy for direct API calls.
fn default_policy() -> BudgetPolicy {
    BudgetPolicy::new()
}

/// A store with one checkpoint whose manifest lists `readme.md` and
/// `src/nested/deep.txt` (sizes and hashes real). Returns `(dir, id, manifest)`.
fn build_store() -> (TempDir, String, String) {
    let dir = TempDir::new("store");
    let store = dir.path().join(".checkpoints");
    let readme = put_blob(&store, b"top level\n");
    let deep = put_blob(&store, b"deep content\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"readme.md\",\"kind\":\"file\",\"size\":10,\"hash\":\"{readme}\",\"mode\":420}},{{\"path\":\"src/nested/deep.txt\",\"kind\":\"file\",\"size\":13,\"hash\":\"{deep}\",\"mode\":493}}]"
        ),
    );
    let id = mint_record(&store, &manifest);
    (dir, id, manifest)
}

fn run_bin(args: &[&str], cwd: &Path) -> (i32, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_checkpoint-recover"))
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn recovery_writes_files_modes_and_receipt() {
    let (dir, id, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    let out = dir.path().join("rebuilt");
    let out_s = out.display().to_string();
    let argv = vec![
        "--store".to_string(),
        store.display().to_string(),
        "--ref".to_string(),
        id.clone(),
        "--out".to_string(),
        out_s.clone(),
    ];
    let exit = cli::run_from(&argv, dir.path());
    assert_eq!(exit, 0);
    assert_eq!(
        std::fs::read(out.join("readme.md")).unwrap(),
        b"top level\n"
    );
    assert_eq!(
        std::fs::read(out.join("src/nested/deep.txt")).unwrap(),
        b"deep content\n"
    );
    // Mode preservation is a POSIX semantic; Windows has no chmod.
    #[cfg(unix)]
    {
        assert_eq!(mode_of(&out.join("readme.md")), 0o644);
        assert_eq!(mode_of(&out.join("src/nested/deep.txt")), 0o755);
    }

    let out = dir.path().join("rebuilt-library");
    let out_s = out.display().to_string();
    let outcome = recover(&store, &id, Some(&out), false, &default_policy(), false).unwrap();
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.receipt.files, 2);
    assert_eq!(outcome.receipt.bytes, 23);
    assert_eq!(outcome.receipt.entries, 2);
    assert_eq!(outcome.receipt.checkpoint, "0042"); // short_serial wins over id12
    assert_eq!(outcome.receipt.out.as_deref(), Some(out_s.as_str()));
}

/// An old checkpoint that also carries sealed environment values and a state
/// lane, neither of which is read any more: its files all come back.
#[test]
fn the_files_of_a_checkpoint_with_retired_lanes_come_back() {
    const ID: &str = "982971861fd429ef7b0ccccf101f0fb8094a54734ab130870c9c208a2480e938";
    let store = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../checkpoint-conformance/fixtures/full-lanes");
    let record = std::fs::read_to_string(store.join(format!("records/98/{ID}.json"))).unwrap();
    for lane in ["env", "files", "state"] {
        assert!(record.contains(&format!("\"{lane}\":{{")), "{lane}");
    }
    let dir = TempDir::new("retired-lanes");
    let out = dir.path().join("out");
    let outcome = recover(&store, ID, Some(&out), false, &default_policy(), false).unwrap();
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.receipt.files, 2);
    assert_eq!(std::fs::read(out.join("config.toml")).unwrap().len(), 29);
    assert_eq!(std::fs::read(out.join("notes.md")).unwrap().len(), 13);
}

#[test]
fn without_out_the_run_says_it_wrote_nothing() {
    let (dir, id, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    let store_s = store.display().to_string();
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--ref", &id], dir.path());
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stderr,
        "dry run: nothing written, pass --out <dir> to recover the files into it\n"
    );
    assert!(
        stdout.starts_with('{'),
        "the receipt stays on stdout: {stdout}"
    );

    // With --out the line is absent: files were written.
    let out = dir.path().join("rebuilt");
    let out_s = out.display().to_string();
    let (code, _stdout, stderr) = run_bin(
        &["--store", &store_s, "--ref", &id, "--out", &out_s],
        dir.path(),
    );
    assert_eq!(code, 0);
    assert_eq!(stderr, "");
}

#[test]
fn usage_error_is_exit_2_with_the_exact_message() {
    let dir = TempDir::new("usage");
    let (code, stdout, stderr) = run_bin(&[], dir.path());
    assert_eq!(code, 2);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "need --ref <short-serial|id>   (or --list to see what is in the store)\n"
    );
}

#[test]
fn help_is_exit_0_on_stdout_and_touches_no_store() {
    let dir = TempDir::new("help");
    for args in [&["--help"][..], &["-h"][..], &["--ref", "ab", "--help"][..]] {
        let (code, stdout, stderr) = run_bin(args, dir.path());
        assert_eq!(code, 0, "{args:?}: {stderr}");
        assert_eq!(stderr, "", "{args:?}");
        for needle in ["--list", "--ref", "--out", "--store", "dry", ".checkpoints"] {
            assert!(stdout.contains(needle), "{args:?}: help omits {needle}");
        }
    }
    assert!(!dir.path().join(".checkpoints").exists());
}

#[test]
fn unreadable_records_dir_is_a_named_error_never_an_empty_store() {
    let dir = TempDir::new("norecords");
    let store = dir.path().join(".checkpoints"); // does not exist at all
    let err = match StoreRoot::open(&store) {
        Ok(_) => panic!("a store that does not exist opened"),
        Err(err) => err,
    };
    // The tool speaks Node's messages, which spell the paths it joins with `/`
    // (the store root itself is as the caller wrote it).
    let records = format!("{}/records", store.display());
    assert_eq!(
        err.message,
        format!("cannot read {records}: ENOENT: no such file or directory, scandir '{records}'")
    );
    // Through the binary: exit 1 via the thrown path (also under --list).
    let (code, _, stderr) = run_bin(
        &["--store", &store.display().to_string(), "--list"],
        dir.path(),
    );
    assert_eq!(code, 1);
    assert!(stderr.contains("cannot read"), "stderr: {stderr}");
}

#[test]
fn blob_verification_names_both_hashes() {
    let dir = TempDir::new("corrupt");
    let store = dir.path().join(".checkpoints");
    let hash = put_blob(&store, b"alpha\nbeta\n");
    // Flip one byte: the bytes no longer hash to their name.
    let path = store.join("objects").join(&hash[..2]).join(&hash);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();
    let err = StoreRoot::open(&store)
        .unwrap()
        .read_blob(&default_policy(), &hash)
        .unwrap_err();
    assert!(
        err.message
            .starts_with(&format!("BLOB CORRUPT: {hash} hashes to ")),
        "message: {}",
        err.message
    );
    let actual = err.message.rsplit(' ').next().unwrap();
    assert_eq!(actual.len(), 64);
    assert_ne!(actual, hash);
}

#[test]
fn a_missing_blob_speaks_node_enoent() {
    let dir = TempDir::new("missing");
    let store = dir.path().join(".checkpoints");
    std::fs::create_dir_all(store.join("objects")).unwrap();
    let hash = "ab".repeat(32);
    let err = StoreRoot::open(&store)
        .unwrap()
        .read_blob(&default_policy(), &hash)
        .unwrap_err();
    // Joined with `/`, as the tool's Node-style messages spell it.
    let expected_path = format!("{}/objects/ab/{hash}", store.display());
    assert_eq!(
        err.message,
        format!("ENOENT: no such file or directory, open '{expected_path}'")
    );
}

#[test]
fn no_files_lane_names_what_the_checkpoint_carries() {
    let dir = TempDir::new("nolanes");
    let store = dir.path().join(".checkpoints");
    // A record carrying an env lane only.
    let env_lanes = JsonObject::from([(
        "env",
        JsonValue::Object(JsonObject::from([
            ("codec_version", JsonValue::Int(1)),
            ("manifest_hash", JsonValue::from("aa")),
        ])),
    )]);
    let (env_id, env_json) = build_valid_record("2026-08-21T02:00:01.000Z", env_lanes, None, &[]);
    put_record(&store, &env_id, &env_json);
    let err = recover(&store, &env_id, None, false, &default_policy(), false).unwrap_err();
    assert_eq!(
        err.message,
        format!(
            "checkpoint {} has no files lane (it carries: env)",
            &env_id[..12]
        )
    );
    // And one carrying nothing.
    let (empty_id, empty_json) =
        build_valid_record("2026-08-21T02:00:02.000Z", JsonObject::new(), None, &[]);
    put_record(&store, &empty_id, &empty_json);
    let err = recover(&store, &empty_id, None, false, &default_policy(), false).unwrap_err();
    assert_eq!(
        err.message,
        format!(
            "checkpoint {} has no files lane (it carries: nothing)",
            &empty_id[..12]
        )
    );
}

#[test]
fn corrupt_blob_costs_one_entry_and_sets_exit_1() {
    let (dir, id, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    // Corrupt readme.md's blob.
    let readme_hash = checkpoint_format::sha256_hex(b"top level\n");
    let path = store
        .join("objects")
        .join(&readme_hash[..2])
        .join(&readme_hash);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();

    let out = dir.path().join("rebuilt");
    let outcome = recover(&store, &id, Some(&out), false, &default_policy(), false).unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.receipt.corrupt(), 1);
    assert_eq!(outcome.receipt.bad[0].path, "readme.md");
    assert!(outcome.receipt.bad[0].error.starts_with("BLOB CORRUPT: "));
    // The corrupt file was NOT written; the healthy one was.
    assert!(!out.join("readme.md").exists());
    assert_eq!(
        std::fs::read(out.join("src/nested/deep.txt")).unwrap(),
        b"deep content\n"
    );
}

#[test]
fn size_mismatch_is_recorded_but_the_file_still_comes_back() {
    let dir = TempDir::new("sizemismatch");
    let store = dir.path().join(".checkpoints");
    let hash = put_blob(&store, b"top level\n");
    // Manifest claims size 999 — the bytes are what the address says.
    let manifest = put_manifest(
        &store,
        &format!("[{{\"path\":\"readme.md\",\"kind\":\"file\",\"size\":999,\"hash\":\"{hash}\"}}]"),
    );
    let id = mint_record(&store, &manifest);
    let out = dir.path().join("rebuilt");
    let outcome = recover(&store, &id, Some(&out), false, &default_policy(), false).unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.receipt.files, 1);
    assert_eq!(outcome.receipt.bytes, 10);
    assert_eq!(outcome.receipt.bad[0].error, "size 10 != manifest 999");
    assert_eq!(
        std::fs::read(out.join("readme.md")).unwrap(),
        b"top level\n"
    );
}

#[cfg(unix)]
#[test]
fn malformed_entry_objects_and_hashes_do_not_interrupt_recovery() {
    let dir = TempDir::new("malformed-entries");
    let store = dir.path().join(".checkpoints");
    let hash = put_blob(&store, b"data");
    let manifest = put_manifest(
        &store,
        &format!(
            r#"[
        {{"path":"a_first.txt","size":4,"hash":"{hash}"}},
        {{"path":"link","kind":"link","target":"a_first.txt"}},
        null,
        {{"path":"missing-hash.txt","kind":"file"}},
        {{"path":"numeric-hash.txt","kind":"file","hash":7}},
        {{"path":"z_second.txt","size":4,"hash":"{hash}"}}
    ]"#
        ),
    );
    let id = mint_record(&store, &manifest);
    let out = dir.path().join("rebuilt");
    for verify_only in [true, false] {
        let outcome = recover(
            &store,
            &id,
            Some(&out),
            verify_only,
            &default_policy(),
            false,
        )
        .unwrap();
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.receipt.files, 2);
        assert_eq!(outcome.receipt.links, 1);
        assert_eq!(outcome.receipt.bad.len(), 3);
        assert!(outcome.receipt.bad[0].error.contains("not an object"));
        assert_eq!(outcome.receipt.bad[1].path, "missing-hash.txt");
        assert!(outcome.receipt.bad[1].error.contains("no hash"));
        assert_eq!(outcome.receipt.bad[2].path, "numeric-hash.txt");
        assert!(outcome.receipt.bad[2].error.contains("not a string"));
        if verify_only {
            assert!(!out.exists());
        }
    }
    for file in ["a_first.txt", "z_second.txt", "link"] {
        assert_eq!(std::fs::read(out.join(file)).unwrap(), b"data");
    }
    assert_eq!(read_link(&out.join("link")), "a_first.txt");
}

#[test]
fn verify_only_counts_and_writes_nothing() {
    let (dir, id, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    let out = dir.path().join("rebuilt");
    let outcome = recover(&store, &id, Some(&out), true, &default_policy(), false).unwrap();
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.receipt.files, 2);
    assert_eq!(outcome.receipt.bytes, 23);
    assert_eq!(outcome.receipt.out, None);
    assert!(!out.exists(), "verify-only must not even create --out");
}

#[test]
fn an_invalid_file_mode_is_reported_in_dry_runs_and_recovery() {
    let dir = TempDir::new("invalid-file-mode");
    let store = dir.path().join(".checkpoints");
    let hash = put_blob(&store, b"data");
    let entries = format!(
        r#"[{{"path":"invalid","kind":"file","size":4,"hash":"{hash}","mode":-1}},{{"path":"good","kind":"file","size":4,"hash":"{hash}"}}]"#
    );
    let manifest = put_manifest(&store, &entries);
    let id = mint_record(&store, &manifest);
    let out = dir.path().join("rebuilt");
    for verify_only in [true, false] {
        let outcome = recover(
            &store,
            &id,
            Some(&out),
            verify_only,
            &default_policy(),
            false,
        )
        .unwrap();
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.receipt.bad.len(), 1);
        assert_eq!(outcome.receipt.bad[0].path, "invalid");
        assert!(outcome.receipt.bad[0].error.contains("entry mode"));
        assert!(!out.join("invalid").exists());
    }
    assert_eq!(std::fs::read(out.join("good")).unwrap(), b"data");
}

#[test]
fn escaping_entry_paths_are_refused_typed_and_counted() {
    // THE SAFETY CORRECTION (contract-compatible, C5): a plain
    // `path.join(out, "../escapee.txt")` writes OUTSIDE the output root; this
    // port refuses the path typed, counts it in `bad`, and recovers the rest.
    let dir = TempDir::new("escape");
    let store = dir.path().join(".checkpoints");
    let good = put_blob(&store, b"top level\n");
    let evil = put_blob(&store, b"pwned\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"../escapee.txt\",\"kind\":\"file\",\"size\":6,\"hash\":\"{evil}\"}},{{\"path\":\"readme.md\",\"kind\":\"file\",\"size\":10,\"hash\":\"{good}\"}}]"
        ),
    );
    let id = mint_record(&store, &manifest);
    let out = dir.path().join("rebuilt");
    let outcome = recover(&store, &id, Some(&out), false, &default_policy(), false).unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.receipt.corrupt(), 1);
    assert_eq!(outcome.receipt.bad[0].path, "../escapee.txt");
    assert!(
        outcome.receipt.bad[0].error.starts_with("fs/path-invalid"),
        "error: {}",
        outcome.receipt.bad[0].error
    );
    assert!(
        !dir.path().join("escapee.txt").exists(),
        "the escaping write must not happen"
    );
    // The rest of the checkpoint still came back (per-entry isolation).
    assert_eq!(
        std::fs::read(out.join("readme.md")).unwrap(),
        b"top level\n"
    );
}

/// LINK ORDERING (audit): a manifest listing a link at `a` BEFORE a file at
/// `a/b` used to create the link first, so the later no-follow write failed
/// with a non-forbidden-identity error that aborted the whole recovery with
/// no receipt. Links are now placed AFTER every file write: the file wins its
/// directory, the colliding link is a counted per-entry failure, and the
/// rest of the checkpoint (and the receipt) still comes back.
#[cfg(unix)]
#[test]
fn a_link_listed_before_a_file_beneath_its_path_cannot_abort_the_recovery() {
    let dir = TempDir::new("link-order");
    let store = dir.path().join(".checkpoints");
    let inner = put_blob(&store, b"inner\n");
    let other = put_blob(&store, b"other\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"a\",\"kind\":\"link\",\"target\":\"elsewhere\"}},{{\"path\":\"a/b\",\"kind\":\"file\",\"size\":6,\"hash\":\"{inner}\"}},{{\"path\":\"z.txt\",\"kind\":\"file\",\"size\":6,\"hash\":\"{other}\"}}]"
        ),
    );
    let id = mint_record(&store, &manifest);
    let out = dir.path().join("rebuilt");

    let outcome = recover(&store, &id, Some(&out), false, &default_policy(), false)
        .expect("a link/file path collision is a counted failure, not an abort");
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.receipt.links, 1);
    assert_eq!(outcome.receipt.files, 2);
    assert_eq!(std::fs::read(out.join("a/b")).unwrap(), b"inner\n");
    assert_eq!(std::fs::read(out.join("z.txt")).unwrap(), b"other\n");
    assert!(
        out.join("a").is_dir(),
        "the file's directory stands; the colliding link did not replace it"
    );
    assert_eq!(outcome.receipt.corrupt(), 1);
    assert_eq!(outcome.receipt.bad[0].path, "a");
}

#[cfg(unix)]
#[test]
fn symlinks_are_recreated_and_failures_counted_with_the_windows_hint() {
    let dir = TempDir::new("links");
    let store = dir.path().join(".checkpoints");
    let readme = put_blob(&store, b"top level\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"latest.txt\",\"kind\":\"link\",\"target\":\"readme.md\"}},{{\"path\":\"readme.md\",\"kind\":\"file\",\"size\":10,\"hash\":\"{readme}\"}},{{\"path\":\"src/blocked\",\"kind\":\"link\",\"target\":\"../readme.md\"}},{{\"path\":\"src/blocked/file\",\"kind\":\"file\",\"size\":10,\"hash\":\"{readme}\"}}]"
        ),
    );
    let id = mint_record(&store, &manifest);
    let out = dir.path().join("rebuilt");
    // The manifest's file beneath src/blocked creates a directory before
    // deferred links run. The colliding symlink must fail EEXIST.

    let outcome = recover(&store, &id, Some(&out), false, &default_policy(), false).unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.receipt.links, 2);
    assert_eq!(outcome.receipt.files, 2);
    assert_eq!(read_link(&out.join("latest.txt")), "readme.md");
    assert!(
        out.join("src/blocked").is_dir(),
        "the obstruction stays put"
    );
    assert_eq!(outcome.receipt.corrupt(), 1);
    assert_eq!(outcome.receipt.bad[0].path, "src/blocked");
    assert_eq!(
        outcome.receipt.bad[0].error,
        "could not create the symlink (EEXIST) — on Windows this needs Developer Mode or an elevated shell"
    );
}

#[cfg(unix)]
#[test]
fn verify_only_counts_links_without_creating_them() {
    let dir = TempDir::new("linkverify");
    let store = dir.path().join(".checkpoints");
    let manifest = put_manifest(
        &store,
        "[{\"path\":\"latest.txt\",\"kind\":\"link\",\"target\":\"readme.md\"}]",
    );
    let id = mint_record(&store, &manifest);
    let out = dir.path().join("rebuilt");
    let outcome = recover(&store, &id, Some(&out), true, &default_policy(), false).unwrap();
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.receipt.links, 1);
    assert_eq!(outcome.receipt.files, 0);
    assert!(!out.exists());
}

#[test]
fn ambiguous_and_unknown_refs_refuse_through_the_binary() {
    let dir = TempDir::new("refs");
    let store = dir.path().join(".checkpoints");
    let (id1, _) = mint_record_with_prefix(
        &store,
        "ab",
        "2026-08-21T02:00:01.000Z",
        JsonObject::new(),
        None,
        0,
    );
    let (id2, _) = mint_record_with_prefix(
        &store,
        "ab",
        "2026-08-21T02:00:02.000Z",
        JsonObject::new(),
        None,
        0,
    );
    let mut expected_ids = [id1[..12].to_string(), id2[..12].to_string()];
    expected_ids.sort();

    let store_s = store.display().to_string();
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--ref", "ab"], dir.path());
    assert_eq!(code, 1);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr.trim(),
        format!(
            "ab matches 2 checkpoints: {}, {}",
            expected_ids[0], expected_ids[1]
        )
    );

    let (code, _, stderr) = run_bin(&["--store", &store_s, "--ref", "zz"], dir.path());
    assert_eq!(code, 1);
    assert_eq!(stderr.trim(), "no record matching zz");
}

#[test]
fn verify_only_reports_a_malformed_link() {
    let dir = TempDir::new("malformed-link-verify");
    let store = dir.path().join(".checkpoints");
    let manifest = put_manifest(&store, r#"[{"path":"bad-link","kind":"link","target":42}]"#);
    let id = mint_record(&store, &manifest);
    let outcome = recover(&store, &id, None, true, &default_policy(), false).unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.receipt.bad[0].path, "bad-link");
    assert!(outcome.receipt.bad[0].error.contains("target"));
}

#[test]
fn an_unknown_entry_kind_cannot_succeed_as_a_file() {
    let dir = TempDir::new("unknown-entry-kind");
    let store = dir.path().join(".checkpoints");
    let hash = put_blob(&store, b"content");
    let manifest = put_manifest(
        &store,
        &format!(r#"[{{"path":"future","kind":"future","hash":"{hash}","size":7}}]"#),
    );
    let id = mint_record(&store, &manifest);
    let out = dir.path().join("recovered");
    let outcome = recover(&store, &id, Some(&out), false, &default_policy(), false).unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.receipt.files, 0);
    assert_eq!(outcome.receipt.bad[0].path, "future");
    assert!(!out.join("future").exists());
}
