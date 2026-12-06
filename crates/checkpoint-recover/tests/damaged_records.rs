//! Tests for issue #67: stray files and corrupt/unverified records in
//! `records/` must not stop recovery of healthy checkpoints, while damaged
//! chosen records must be refused after full verification (schema major,
//! id/integrity hashes, filename binding). Valid records whose filename
//! matches their verified id but sit in the wrong 2-hex shard stay
//! recoverable with a warning; prefix `--ref` refuses when any matching
//! shard directory cannot be read.

mod common;

use std::path::Path;
use std::process::Command;

use checkpoint_format::records::{compute_id, compute_integrity};
use checkpoint_format::{canonicalize, parse_json_bytes, JsonObject, JsonValue};
use common::{
    build_valid_record, files_lanes, mint_record, mint_record_with_prefix, put_blob, put_manifest,
    put_record, TempDir,
};

fn run_bin(args: &[&str], cwd: &Path) -> (i32, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_checkpoint-recover"))
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES")
        .output()
        .unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn store_with_good_checkpoint(label: &str) -> (TempDir, std::path::PathBuf, String, String) {
    let dir = TempDir::new(label);
    let store = dir.path().join(".checkpoints");
    let content = put_blob(&store, b"important user data\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"notes.txt\",\"kind\":\"file\",\"size\":20,\"hash\":\"{content}\"}}]"
        ),
    );
    let id = mint_record(&store, &manifest);
    (dir, store, id, manifest)
}

#[test]
fn only_ds_store_at_records_root_reproduces_and_is_tolerated() {
    let (dir, store, id, _manifest) = store_with_good_checkpoint("only-ds-store");
    // Exact Issue #67 reproduction 1: only a stray .DS_Store at the top of records/.
    std::fs::write(store.join("records/.DS_Store"), b"").unwrap();
    let store_s = store.display().to_string();

    let out = dir.path().join("out");
    let out_s = out.display().to_string();
    let (code, stdout, stderr) = run_bin(
        &["--store", &store_s, "--ref", &id, "--out", &out_s],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stderr, "");
    assert_eq!(
        std::fs::read(out.join("notes.txt")).unwrap(),
        b"important user data\n"
    );

    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&id[..12]), "{stdout}");
    assert!(stderr.contains("records/.DS_Store"), "{stderr}");
}

#[test]
fn stray_ds_store_at_records_root_does_not_block_ref_or_list() {
    let (dir, store, id, _manifest) = store_with_good_checkpoint("stray-ds-store");
    // Issue #67 reproduction 1: stray file at the top of records/, plus a stray
    // directory and a dotfile inside the record's shard.
    std::fs::write(store.join("records/.DS_Store"), b"macOS Finder junk").unwrap();
    std::fs::write(store.join("records/README.txt"), b"notes").unwrap();
    std::fs::create_dir(store.join("records/notes")).unwrap();
    std::fs::write(store.join("records/notes/ignored.json"), b"not json{").unwrap();
    std::fs::write(
        store.join("records").join(&id[..2]).join(".DS_Store"),
        b"junk",
    )
    .unwrap();
    std::fs::write(
        store
            .join("records")
            .join(&id[..2])
            .join(format!("._ {id}.json").replace(' ', "")),
        b"\x00\x05\x16\x07AppleDouble",
    )
    .unwrap();

    let store_s = store.display().to_string();

    // Full 64-hex --ref reads directly by sharded path and succeeds cleanly.
    let out1 = dir.path().join("out-full");
    let out1_s = out1.display().to_string();
    let (code, stdout, stderr) = run_bin(
        &["--store", &store_s, "--ref", &id, "--out", &out1_s],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stderr, "", "direct lookup must not scan or warn on strays");
    assert_eq!(
        std::fs::read(out1.join("notes.txt")).unwrap(),
        b"important user data\n"
    );

    // 8-hex prefix --ref resolves within its shard and succeeds.
    let out2 = dir.path().join("out-prefix8");
    let out2_s = out2.display().to_string();
    let (code, stdout, stderr) = run_bin(
        &["--store", &store_s, "--ref", &id[..8], "--out", &out2_s],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        std::fs::read(out2.join("notes.txt")).unwrap(),
        b"important user data\n"
    );
    assert!(
        stderr.contains(".DS_Store"),
        "skipped dotfile reported: {stderr}"
    );

    // 1-hex prefix --ref skips top-level stray entries, warns, and succeeds.
    let out3 = dir.path().join("out-prefix1");
    let out3_s = out3.display().to_string();
    let (code, stdout, stderr) = run_bin(
        &["--store", &store_s, "--ref", &id[..1], "--out", &out3_s],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("records/.DS_Store"), "{stderr}");
    assert_eq!(
        std::fs::read(out3.join("notes.txt")).unwrap(),
        b"important user data\n"
    );

    // --list skips all stray entries without failing (exit 0) and lists the good record.
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&id[..12]), "good record listed: {stdout}");
    assert!(stderr.contains("records/.DS_Store"), "{stderr}");
    assert!(stderr.contains("records/README.txt"), "{stderr}");
    assert!(stderr.contains("records/notes"), "{stderr}");
}

#[test]
fn truncated_record_in_shard_does_not_block_other_ref_and_is_listed_as_damaged() {
    let (dir, store, good_id, manifest) = store_with_good_checkpoint("truncated-record");
    // Also place a healthy record in the SAME shard `aa` as the truncated record.
    let (same_shard_id, _) = mint_record_with_prefix(
        &store,
        "aa",
        "2026-08-21T02:00:02.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    // Issue #67 reproduction 2: truncated record in records/aa/<64 a>.json.
    let truncated_id = "a".repeat(64);
    assert_ne!(same_shard_id, truncated_id);
    put_record(&store, &truncated_id, r#"{"schema_version":"1.0""#);

    let store_s = store.display().to_string();

    // Full 64-hex --ref to a good record in another shard succeeds cleanly.
    let out1 = dir.path().join("out-other-shard");
    let out1_s = out1.display().to_string();
    let (code, stdout, stderr) = run_bin(
        &["--store", &store_s, "--ref", &good_id, "--out", &out1_s],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stderr, "");
    assert_eq!(
        std::fs::read(out1.join("notes.txt")).unwrap(),
        b"important user data\n"
    );

    // Full 64-hex --ref to a good record in the SAME shard `aa` succeeds cleanly.
    let out2 = dir.path().join("out-same-shard");
    let out2_s = out2.display().to_string();
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &same_shard_id,
            "--out",
            &out2_s,
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stderr, "");
    assert_eq!(
        std::fs::read(out2.join("notes.txt")).unwrap(),
        b"important user data\n"
    );

    // Unique prefix --ref to the healthy record in the SAME shard succeeds too.
    let out3 = dir.path().join("out-same-shard-prefix");
    let out3_s = out3.display().to_string();
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &same_shard_id[..12],
            "--out",
            &out3_s,
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        std::fs::read(out3.join("notes.txt")).unwrap(),
        b"important user data\n"
    );

    // --list lists both healthy records on stdout, reports the truncated one as
    // damaged with reason on stderr, and exits 1 (partial damage).
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(
        code, 1,
        "partial damage exits 1\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains(&good_id[..12]), "stdout: {stdout}");
    assert!(stdout.contains(&same_shard_id[..12]), "stdout: {stdout}");
    assert!(!stdout.contains(&truncated_id[..12]), "stdout: {stdout}");
    assert!(stderr.contains(&truncated_id[..12]), "stderr: {stderr}");
    assert!(stderr.contains("json/malformed"), "stderr: {stderr}");
}

#[test]
fn ref_to_truncated_record_refuses_clearly_without_creating_out() {
    let (dir, store, _good_id, _manifest) = store_with_good_checkpoint("ref-truncated");
    let truncated_id = "a".repeat(64);
    put_record(&store, &truncated_id, r#"{"schema_version":"1.0""#);

    let store_s = store.display().to_string();
    for reference in [truncated_id.as_str(), "aaaaaaaa"] {
        let out = dir.path().join(format!("out-{}", reference.len()));
        let out_s = out.display().to_string();
        let (code, stdout, stderr) = run_bin(
            &["--store", &store_s, "--ref", reference, "--out", &out_s],
            dir.path(),
        );
        assert_eq!(
            code, 1,
            "ref {reference}: stdout: {stdout}\nstderr: {stderr}"
        );
        assert_eq!(stdout, "", "refused run emits no receipt");
        assert!(
            stderr.contains("aaaaaaaaaaaa"),
            "ref {reference}: must name record: {stderr}"
        );
        assert!(
            stderr.contains("json/malformed"),
            "ref {reference}: {stderr}"
        );
        assert!(!out.exists(), "refused run must not create --out");
    }
}

#[test]
fn ref_and_list_verify_record_id_and_integrity_hashes() {
    let (dir, store, good_id, manifest) = store_with_good_checkpoint("verify-record");
    // 1) Tampered content field (id-mismatch): valid JSON and schema_version 1.0,
    //    but ts altered after minting.
    let (tampered_id, tampered_json) = build_valid_record(
        "2026-08-21T03:00:00.000Z",
        files_lanes(&manifest),
        None,
        &[("tag", JsonValue::from("id-tamper"))],
    );
    let mut obj = parse_json_bytes(tampered_json.as_bytes())
        .unwrap()
        .into_object()
        .unwrap();
    obj.set("ts", JsonValue::from("2099-01-01T00:00:00.000Z"));
    put_record(
        &store,
        &tampered_id,
        &canonicalize(&JsonValue::Object(obj)).unwrap(),
    );

    // 2) Tampered derived key (integrity-mismatch): short_serial altered after
    //    minting, leaving id hash intact.
    let (serial_id, serial_json) = build_valid_record(
        "2026-08-21T04:00:00.000Z",
        files_lanes(&manifest),
        None,
        &[("tag", JsonValue::from("integrity-tamper"))],
    );
    let mut obj = parse_json_bytes(serial_json.as_bytes())
        .unwrap()
        .into_object()
        .unwrap();
    obj.set("short_serial", JsonValue::from("deadbeef"));
    put_record(
        &store,
        &serial_id,
        &canonicalize(&JsonValue::Object(obj)).unwrap(),
    );

    let store_s = store.display().to_string();

    // --ref to id-tampered record refuses with record/id-mismatch.
    let out1 = dir.path().join("out-id-mismatch");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &tampered_id,
            "--out",
            &out1.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("record/id-mismatch"), "{stderr}");
    assert!(!out1.exists());

    // --ref to integrity-tampered record refuses with record/integrity-mismatch.
    let out2 = dir.path().join("out-integrity-mismatch");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &serial_id,
            "--out",
            &out2.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("record/integrity-mismatch"), "{stderr}");
    assert!(!out2.exists());

    // --ref to the healthy record still succeeds cleanly.
    let out3 = dir.path().join("out-good");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &good_id,
            "--out",
            &out3.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stderr, "");
    assert_eq!(
        std::fs::read(out3.join("notes.txt")).unwrap(),
        b"important user data\n"
    );

    // --list shows only the healthy record on stdout and both damaged ones on stderr.
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&good_id[..12]), "{stdout}");
    assert!(!stdout.contains(&tampered_id[..12]), "{stdout}");
    assert!(!stdout.contains(&serial_id[..12]), "{stdout}");
    assert!(stderr.contains("record/id-mismatch"), "{stderr}");
    assert!(stderr.contains("record/integrity-mismatch"), "{stderr}");
}

#[test]
fn ref_and_list_check_supported_schema_major() {
    let (dir, store, good_id, manifest) = store_with_good_checkpoint("schema-major");
    // Construct a schema 2.0 record with VALID id and integrity hashes.
    let mut v2 = JsonObject::from([
        ("schema_version", JsonValue::from("2.0")),
        ("ts", JsonValue::from("2026-08-21T05:00:00.000Z")),
        ("lanes", JsonValue::Object(files_lanes(&manifest))),
    ]);
    let v2_id = compute_id(&v2).unwrap().as_str().to_string();
    v2.set("id", JsonValue::from(v2_id.as_str()));
    v2.set("short_serial", JsonValue::from(&v2_id[..8]));
    let v2_integrity = compute_integrity(&v2).unwrap().as_str().to_string();
    v2.set("integrity", JsonValue::from(v2_integrity.as_str()));
    put_record(
        &store,
        &v2_id,
        &canonicalize(&JsonValue::Object(v2)).unwrap(),
    );

    let store_s = store.display().to_string();

    let out = dir.path().join("out-v2");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &v2_id,
            "--out",
            &out.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("record/unknown-schema-major"), "{stderr}");
    assert!(!out.exists());

    // --list still lists the v1 record and flags the v2 record as damaged.
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&good_id[..12]), "{stdout}");
    assert!(!stdout.contains(&v2_id[..12]), "{stdout}");
    assert!(stderr.contains("record/unknown-schema-major"), "{stderr}");
}

#[test]
fn ref_and_list_refuse_wrong_filename_misfiled_record() {
    let (dir, store, good_id, manifest) = store_with_good_checkpoint("misfiled-filename");
    let (other_id, other_json) = build_valid_record(
        "2026-08-21T06:00:00.000Z",
        files_lanes(&manifest),
        None,
        &[("tag", JsonValue::from("misfiled-source"))],
    );
    // Valid record `other_id` filed under a different 64-hex filename.
    let fake_id = "f".repeat(64);
    assert_ne!(other_id, fake_id);
    put_record(&store, &fake_id, &other_json);

    let store_s = store.display().to_string();

    // Full and prefix --ref to the wrong-filename copy refuse with record/misfiled.
    for reference in [fake_id.as_str(), "ffffffff"] {
        let out = dir.path().join(format!("out-misfiled-{}", reference.len()));
        let (code, stdout, stderr) = run_bin(
            &[
                "--store",
                &store_s,
                "--ref",
                reference,
                "--out",
                &out.display().to_string(),
            ],
            dir.path(),
        );
        assert_eq!(
            code, 1,
            "ref {reference}: stdout: {stdout}\nstderr: {stderr}"
        );
        assert_eq!(stdout, "");
        assert!(stderr.contains("record/misfiled"), "{stderr}");
        assert!(!out.exists());
    }

    // --ref to the healthy record still succeeds cleanly.
    let out_good = dir.path().join("out-good");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &good_id,
            "--out",
            &out_good.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stderr, "");

    // --list lists only the healthy record and reports the wrong-filename copy as damaged.
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&good_id[..12]), "{stdout}");
    assert!(!stdout.contains(&fake_id[..12]), "{stdout}");
    assert!(stderr.contains(&fake_id[..12]), "{stderr}");
    assert!(stderr.contains("record/misfiled"), "{stderr}");
}

#[test]
fn valid_record_in_wrong_shard_is_recoverable_with_warning() {
    let dir = TempDir::new("wrong-shard-recoverable");
    let store = dir.path().join(".checkpoints");
    let content = put_blob(&store, b"wrong shard but valid bytes\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"recovered.txt\",\"kind\":\"file\",\"size\":28,\"hash\":\"{content}\"}}]"
        ),
    );
    // Mint a record in shard `b9` and move it into `00/` (removing `b9/`),
    // mirroring the `branched-graph` review scenario.
    let (moved_id, _) = mint_record_with_prefix(
        &store,
        "b9",
        "2026-08-21T06:00:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    let orig_shard = store.join("records/b9");
    let orig_path = orig_shard.join(format!("{moved_id}.json"));
    let wrong_shard = store.join("records/00");
    std::fs::create_dir_all(&wrong_shard).unwrap();
    let moved_path = wrong_shard.join(format!("{moved_id}.json"));
    std::fs::rename(&orig_path, &moved_path).unwrap();
    std::fs::remove_dir(&orig_shard).unwrap();

    let store_s = store.display().to_string();

    // Full 64-hex --ref, 4-hex prefix --ref, and 1-hex prefix --ref all recover
    // the valid record and warn on stderr naming both actual ("00") and expected ("b9") shards.
    for (label, reference) in [
        ("full", moved_id.as_str()),
        ("prefix4", &moved_id[..4]),
        ("prefix1", &moved_id[..1]),
    ] {
        let out = dir.path().join(format!("out-{label}"));
        let (code, stdout, stderr) = run_bin(
            &[
                "--store",
                &store_s,
                "--ref",
                reference,
                "--out",
                &out.display().to_string(),
            ],
            dir.path(),
        );
        assert_eq!(code, 0, "{label}: stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stderr.contains("warning:")
                && stderr.contains(&moved_id[..12])
                && stderr.contains("\"00\"")
                && stderr.contains("\"b9\""),
            "{label}: must warn naming both shards: {stderr}"
        );
        assert_eq!(
            std::fs::read(out.join("recovered.txt")).unwrap(),
            b"wrong shard but valid bytes\n"
        );
    }

    // --list lists the moved record as healthy, warns naming both shards, and exits 0.
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&moved_id[..12]), "{stdout}");
    assert!(
        stderr.contains("warning:")
            && stderr.contains(&moved_id[..12])
            && stderr.contains("\"00\"")
            && stderr.contains("\"b9\""),
        "must warn naming both shards: {stderr}"
    );

    // Even when `records/b9/` exists with a DIFFERENT record, full --ref and
    // non-colliding 4-hex prefix --ref still fall back and recover `moved_id`,
    // while direct --ref to the canonical `b9` record hits the zero-scan fast path.
    let (other_b9_id, _) = mint_record_with_prefix(
        &store,
        "b9",
        "2026-08-21T06:01:00.000Z",
        files_lanes(&manifest),
        None,
        1,
    );
    assert_ne!(&other_b9_id[..6], &moved_id[..6]);
    for (label, reference) in [
        ("full-with-b9", moved_id.as_str()),
        ("prefix6-with-b9", &moved_id[..6]),
    ] {
        let out = dir.path().join(format!("out-{label}"));
        let (code, stdout, stderr) = run_bin(
            &[
                "--store",
                &store_s,
                "--ref",
                reference,
                "--out",
                &out.display().to_string(),
            ],
            dir.path(),
        );
        assert_eq!(code, 0, "{label}: stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stderr.contains("\"00\"") && stderr.contains("\"b9\""),
            "{label}: {stderr}"
        );
    }
    let out_direct = dir.path().join("out-direct-canonical");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &other_b9_id,
            "--out",
            &out_direct.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stderr, "",
        "canonical full-id direct read must stay zero-scan with no warnings"
    );

    // A damaged (truncated) record placed in the wrong shard is still refused
    // as damaged on --ref (not silently reported as missing) and exits 1 on --list.
    let bad_wrong_shard_id = "d".repeat(64);
    std::fs::write(
        wrong_shard.join(format!("{bad_wrong_shard_id}.json")),
        r#"{"schema_version":"1.0""#,
    )
    .unwrap();
    for reference in [bad_wrong_shard_id.as_str(), "dddddddd"] {
        let (code, stdout, stderr) =
            run_bin(&["--store", &store_s, "--ref", reference], dir.path());
        assert_eq!(
            code, 1,
            "ref {reference}: stdout: {stdout}\nstderr: {stderr}"
        );
        assert_eq!(stdout, "");
        assert!(stderr.contains("json/malformed"), "{stderr}");
    }
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&moved_id[..12]), "{stdout}");
    assert!(stderr.contains(&bad_wrong_shard_id[..12]), "{stderr}");
    assert!(stderr.contains("json/malformed"), "{stderr}");
}

#[test]
fn prefix_matching_healthy_and_damaged_record_refuses_ambiguity() {
    let (dir, store, _good_id, manifest) = store_with_good_checkpoint("ambiguous-damaged");
    let (aa_good, _) = mint_record_with_prefix(
        &store,
        "aa",
        "2026-08-21T07:00:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    let aa_bad = "a".repeat(64);
    put_record(&store, &aa_bad, "{truncated");

    let store_s = store.display().to_string();
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--ref", "aa"], dir.path());
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("aa matches 2 checkpoints"), "{stderr}");
    assert!(stderr.contains(&aa_good[..12]), "{stderr}");
    assert!(stderr.contains(&aa_bad[..12]), "{stderr}");
    assert!(stderr.contains("damaged"), "{stderr}");
}

#[test]
fn non_regular_record_entry_does_not_block_other_ref_and_is_reported_damaged() {
    let (dir, store, good_id, _manifest) = store_with_good_checkpoint("dir-as-record");
    // A directory occupying a 64-hex record path (fails fs/type-mismatch on all platforms).
    let dir_id = "b".repeat(64);
    let bad_path = store.join("records/bb").join(format!("{dir_id}.json"));
    std::fs::create_dir_all(&bad_path).unwrap();

    let store_s = store.display().to_string();

    let out = dir.path().join("out-good");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &good_id,
            "--out",
            &out.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stderr, "");

    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&good_id[..12]), "{stdout}");
    assert!(stderr.contains(&dir_id[..12]), "{stderr}");
    assert!(stderr.contains("fs/type-mismatch"), "{stderr}");
}

#[test]
fn all_records_damaged_list_exits_one_and_reports_each_reason() {
    let dir = TempDir::new("all-damaged");
    let store = dir.path().join(".checkpoints");
    let trunc_id = "a".repeat(64);
    let schema_id = "c".repeat(64);
    put_record(&store, &trunc_id, r#"{"schema_version":"1.0""#);
    put_record(&store, &schema_id, r#"{"schema_version":"9.0"}"#);

    let store_s = store.display().to_string();
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "", "no healthy records to list");
    assert!(stderr.contains(&trunc_id[..12]), "{stderr}");
    assert!(stderr.contains("json/malformed"), "{stderr}");
    assert!(stderr.contains(&schema_id[..12]), "{stderr}");
    assert!(stderr.contains("record/unknown-schema-major"), "{stderr}");
}

#[cfg(unix)]
struct ModeGuard {
    path: std::path::PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl Drop for ModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
    }
}

#[cfg(unix)]
#[test]
fn prefix_refuses_when_any_matching_shard_is_unreadable() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = TempDir::new("unreadable-matching-shard");
    let store = dir.path().join(".checkpoints");
    let content = put_blob(&store, b"a6 payload\n");
    let manifest = put_manifest(
        &store,
        &format!("[{{\"path\":\"ok.txt\",\"kind\":\"file\",\"size\":11,\"hash\":\"{content}\"}}]"),
    );
    let (a6_id, _) = mint_record_with_prefix(
        &store,
        "a6",
        "2026-08-21T08:00:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    let locked_shard = store.join("records/a0");
    std::fs::create_dir_all(&locked_shard).unwrap();
    std::fs::set_permissions(&locked_shard, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _guard = ModeGuard {
        path: locked_shard.clone(),
        mode: 0o700,
    };
    assert!(
        std::fs::read_dir(&locked_shard).is_err(),
        "chmod 000 requires a non-root run"
    );

    let store_s = store.display().to_string();

    // B2: `--ref a` matches both `a0` (unreadable) and `a6` (healthy); must
    // refuse rather than picking `a6`, because `a0` could hold another match.
    let out_a = dir.path().join("out-a");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            "a",
            "--out",
            &out_a.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("EACCES"), "{stderr}");
    assert!(!out_a.exists());

    // Narrower `--ref a6` and full 64-hex `--ref` do not touch `a0/` and succeed.
    for (label, reference) in [("a6", "a6"), ("full", a6_id.as_str())] {
        let out = dir.path().join(format!("out-{label}"));
        let (code, stdout, stderr) = run_bin(
            &[
                "--store",
                &store_s,
                "--ref",
                reference,
                "--out",
                &out.display().to_string(),
            ],
            dir.path(),
        );
        assert_eq!(code, 0, "{label}: stdout: {stdout}\nstderr: {stderr}");
        assert_eq!(std::fs::read(out.join("ok.txt")).unwrap(), b"a6 payload\n");
    }

    // A symlinked matching shard (`records/a1`) must also refuse containment-typed
    // on `--ref a`, never skipped as a harmless non-directory.
    drop(_guard);
    std::fs::remove_dir(&locked_shard).unwrap();
    let outside = TempDir::new("outside-shard");
    let link_shard = store.join("records/a1");
    symlink(outside.path(), &link_shard).unwrap();
    let out_link = dir.path().join("out-link");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            "a",
            "--out",
            &out_link.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("fs/type-mismatch"), "{stderr}");
    assert!(!out_link.exists());
}

#[test]
fn prefix_skips_non_directory_2_hex_shard_with_note() {
    let dir = TempDir::new("nondir-2hex-shard");
    let store = dir.path().join(".checkpoints");
    let content = put_blob(&store, b"a6 payload\n");
    let manifest = put_manifest(
        &store,
        &format!("[{{\"path\":\"ok.txt\",\"kind\":\"file\",\"size\":11,\"hash\":\"{content}\"}}]"),
    );
    let (a6_id, _) = mint_record_with_prefix(
        &store,
        "a6",
        "2026-08-21T08:00:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    // Regular file occupying a 2-hex name (`records/a0`): cannot hold records.
    std::fs::write(store.join("records/a0"), b"not a directory").unwrap();

    let store_s = store.display().to_string();
    let out = dir.path().join("out-a");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            "a",
            "--out",
            &out.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("records/a0"), "{stderr}");
    assert!(stderr.contains("fs/type-mismatch"), "{stderr}");
    assert_eq!(std::fs::read(out.join("ok.txt")).unwrap(), b"a6 payload\n");
    assert!(stdout.contains(&a6_id), "{stdout}");
}

#[test]
fn many_stray_entries_output_is_bounded_with_total_count() {
    let (dir, store, good_id, _manifest) = store_with_good_checkpoint("many-strays");
    for i in 0..25 {
        std::fs::write(store.join(format!("records/stray-{i:02}.tmp")), b"x").unwrap();
    }
    let store_s = store.display().to_string();
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&good_id[..12]), "{stdout}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        checkpoint_recover::store::MAX_SKIPPED_SHOWN + 1,
        "stderr must cap individual skip lines: {stderr}"
    );
    assert!(
        stderr.contains("and 15 more stray entries (25 skipped in total)"),
        "{stderr}"
    );
}
