//! Tests for records placed in non-2-hex directories directly under `records/`
//! (such as Finder-duplicated `records/4c copy/` or `records/backup/`), nested
//! directory depth matching base, and printing resolution warnings before
//! post-resolution recovery errors (N2).

use super::common::{
    files_lanes, mint_record_with_prefix, put_blob, put_manifest, put_record, TempDir,
};
use super::run_bin;

fn check_non_2_hex_dir_recovery(label: &str, dir_name: &str) {
    let dir = TempDir::new(label);
    let store = dir.path().join(".checkpoints");
    let content_a = put_blob(&store, b"record 4a payload\n");
    let manifest_a = put_manifest(
        &store,
        &format!("[{{\"path\":\"a.txt\",\"kind\":\"file\",\"size\":18,\"hash\":\"{content_a}\"}}]"),
    );
    let content_c = put_blob(&store, b"record 4c payload\n");
    let manifest_c = put_manifest(
        &store,
        &format!("[{{\"path\":\"c.txt\",\"kind\":\"file\",\"size\":18,\"hash\":\"{content_c}\"}}]"),
    );
    let (id_4a, _) = mint_record_with_prefix(
        &store,
        "4a",
        "2026-08-21T11:00:00.000Z",
        files_lanes(&manifest_a),
        None,
        0,
    );
    let (id_4c, _) = mint_record_with_prefix(
        &store,
        "4c",
        "2026-08-21T11:01:00.000Z",
        files_lanes(&manifest_c),
        None,
        0,
    );

    // Rename/move `records/4c/` into `records/<dir_name>/` (removing `4c/`).
    let moved_dir = store.join("records").join(dir_name);
    std::fs::rename(store.join("records/4c"), &moved_dir).unwrap();

    // Also place a nested subdirectory inside `records/<dir_name>/` holding a
    // record two levels deep: base only walks one level under `records/`, so
    // nested subdirectories are skipped without failing.
    let nested = moved_dir.join("4f");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(
        nested.join(format!("{}.json", "f".repeat(64))),
        b"{not read",
    )
    .unwrap();

    let store_s = store.display().to_string();
    let expected_rel = format!("records/{dir_name}/{id_4c}.json");

    // 1. `--ref 4` must refuse as ambiguous naming both `4a...` and `4c...`.
    let out_4 = dir.path().join("out-4");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            "4",
            "--out",
            &out_4.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(
        code, 1,
        "{label} --ref 4: stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(stdout, "");
    assert!(stderr.contains("4 matches 2 checkpoints"), "{stderr}");
    assert!(stderr.contains(&id_4a[..12]), "{stderr}");
    assert!(stderr.contains(&id_4c[..12]), "{stderr}");
    assert!(!out_4.exists());

    // 2. `--ref 4c` must recover `4c...` with a warning naming both directories.
    let out_4c = dir.path().join("out-4c");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            "4c",
            "--out",
            &out_4c.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(
        code, 0,
        "{label} --ref 4c: stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        std::fs::read(out_4c.join("c.txt")).unwrap(),
        b"record 4c payload\n"
    );
    assert!(
        stderr.contains("warning:")
            && stderr.contains(&expected_rel)
            && stderr.contains(&format!("{dir_name:?}"))
            && stderr.contains("\"4c\""),
        "{label} --ref 4c: must warn naming actual and expected shard: {stderr}"
    );

    // 3. `--ref <full id>` must recover `4c...` via fallback with the same warning.
    let out_full = dir.path().join("out-full");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &id_4c,
            "--out",
            &out_full.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(
        code, 0,
        "{label} --ref full: stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        std::fs::read(out_full.join("c.txt")).unwrap(),
        b"record 4c payload\n"
    );
    assert!(
        stderr.contains("warning:")
            && stderr.contains(&expected_rel)
            && stderr.contains(&format!("{dir_name:?}"))
            && stderr.contains("\"4c\""),
        "{label} --ref full: must warn naming actual and expected shard: {stderr}"
    );

    // 4. `--list` must list BOTH checkpoints on stdout, warn on stderr, and exit 0.
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(
        code, 0,
        "{label} --list: stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains(&id_4a[..12]), "{stdout}");
    assert!(stdout.contains(&id_4c[..12]), "{stdout}");
    assert!(
        stderr.contains("warning:")
            && stderr.contains(&expected_rel)
            && stderr.contains(&format!("{dir_name:?}"))
            && stderr.contains("\"4c\""),
        "{label} --list: must warn naming actual and expected shard: {stderr}"
    );
}

#[test]
fn records_in_finder_renamed_4c_copy_dir_are_recoverable_and_visible() {
    check_non_2_hex_dir_recovery("finder-4c-copy", "4c copy");
}

#[test]
fn records_in_backup_dir_are_recoverable_and_visible() {
    check_non_2_hex_dir_recovery("backup-dir", "backup");
}

#[test]
fn resolution_warnings_print_before_post_resolution_failure() {
    // N2: D3 falls back from a damaged canonical record to a valid copy in
    // another shard, then recovery fails on a missing manifest blob. The
    // resolution warnings must appear on stderr BEFORE the manifest error so
    // the operator knows which record copy was used.
    let dir = TempDir::new("warnings-before-error");
    let store = dir.path().join(".checkpoints");
    let content = put_blob(&store, b"payload\n");
    let manifest = put_manifest(
        &store,
        &format!("[{{\"path\":\"f.txt\",\"kind\":\"file\",\"size\":8,\"hash\":\"{content}\"}}]"),
    );
    let (id, valid_json) = mint_record_with_prefix(
        &store,
        "b9",
        "2026-08-21T12:00:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    let alt_dir = store.join("records/00");
    std::fs::create_dir_all(&alt_dir).unwrap();
    std::fs::write(alt_dir.join(format!("{id}.json")), &valid_json).unwrap();
    // Corrupt canonical copy so D3 fallback runs and records warnings.
    put_record(&store, &id, r#"{"schema_version":"1.0""#);
    // Remove the manifest blob so recovery fails AFTER resolution.
    std::fs::remove_file(store.join("objects").join(&manifest[..2]).join(&manifest)).unwrap();

    let store_s = store.display().to_string();
    let out = dir.path().join("out");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &id,
            "--out",
            &out.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "");
    let warn_pos = stderr
        .find(&format!("records/00/{id}.json"))
        .unwrap_or_else(|| panic!("missing wrong-shard warning in stderr:\n{stderr}"));
    let err_pos = stderr
        .find("ENOENT")
        .unwrap_or_else(|| panic!("missing manifest ENOENT in stderr:\n{stderr}"));
    assert!(
        warn_pos < err_pos,
        "resolution warnings must be printed before the failure:\n{stderr}"
    );
    assert!(
        stderr.contains(&format!("records/b9/{id}.json")),
        "damaged canonical location must also be warned:\n{stderr}"
    );
}

#[test]
fn top_level_record_file_is_recoverable_listed_and_caught_for_ambiguity() {
    let dir = TempDir::new("top-level-record-file");
    let store = dir.path().join(".checkpoints");
    let content_a = put_blob(&store, b"record 4a bytes\n");
    let manifest_a = put_manifest(
        &store,
        &format!("[{{\"path\":\"a.txt\",\"kind\":\"file\",\"size\":16,\"hash\":\"{content_a}\"}}]"),
    );
    let content_c = put_blob(&store, b"record 4c bytes\n");
    let manifest_c = put_manifest(
        &store,
        &format!("[{{\"path\":\"c.txt\",\"kind\":\"file\",\"size\":16,\"hash\":\"{content_c}\"}}]"),
    );
    let (id_4a, _) = mint_record_with_prefix(
        &store,
        "4a",
        "2026-08-21T13:00:00.000Z",
        files_lanes(&manifest_a),
        None,
        0,
    );
    let (id_4c, json_4c) = mint_record_with_prefix(
        &store,
        "4c",
        "2026-08-21T13:01:00.000Z",
        files_lanes(&manifest_c),
        None,
        0,
    );

    // Move `records/4c/<id_4c>.json` directly to `records/<id_4c>.json` and remove `4c/`.
    let top_path = store.join("records").join(format!("{id_4c}.json"));
    std::fs::rename(
        store.join("records/4c").join(format!("{id_4c}.json")),
        &top_path,
    )
    .unwrap();
    std::fs::remove_dir(store.join("records/4c")).unwrap();

    let store_s = store.display().to_string();
    let top_rel = format!("records/{id_4c}.json");

    // B1(a): `--ref 4` must refuse as ambiguous naming both `4a...` and `4c...`.
    let out_4 = dir.path().join("out-4");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            "4",
            "--out",
            &out_4.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("4 matches 2 checkpoints"), "{stderr}");
    assert!(stderr.contains(&id_4a[..12]), "{stderr}");
    assert!(stderr.contains(&id_4c[..12]), "{stderr}");
    assert!(!out_4.exists());

    // B1(a) & Nit 1: both `--ref 4c` and full `--ref <id_4c>` recover the
    // top-level file and emit the "filed at the top of records/" warning.
    for (label, reference) in [("prefix4c", "4c"), ("full", id_4c.as_str())] {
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
        assert_eq!(
            std::fs::read(out.join("c.txt")).unwrap(),
            b"record 4c bytes\n"
        );
        assert!(
            stderr.contains("warning:")
                && stderr.contains(&top_rel)
                && stderr.contains("filed at the top of records/")
                && stderr.contains("\"4c\""),
            "{label}: must warn naming top of records/ and expected shard: {stderr}"
        );
    }

    // Nit 2: `--list` lists BOTH records on stdout, warns for the top-level
    // record, and exits 0.
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&id_4a[..12]), "{stdout}");
    assert!(stdout.contains(&id_4c[..12]), "{stdout}");
    assert!(
        stderr.contains("warning:")
            && stderr.contains(&top_rel)
            && stderr.contains("filed at the top of records/")
            && stderr.contains("\"4c\""),
        "{stderr}"
    );

    // Wrong-filename record at the top of `records/` is still verified and
    // refused as `record/misfiled` on `--ref` and reported damaged on `--list`.
    let fake_id = "e".repeat(64);
    std::fs::write(
        store.join("records").join(format!("{fake_id}.json")),
        &json_4c,
    )
    .unwrap();
    for reference in [fake_id.as_str(), "eeeeeeee"] {
        let (code, stdout, stderr) =
            run_bin(&["--store", &store_s, "--ref", reference], dir.path());
        assert_eq!(
            code, 1,
            "ref {reference}: stdout: {stdout}\nstderr: {stderr}"
        );
        assert_eq!(stdout, "");
        assert!(stderr.contains("record/misfiled"), "{stderr}");
    }
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&id_4a[..12]), "{stdout}");
    assert!(stdout.contains(&id_4c[..12]), "{stdout}");
    assert!(stderr.contains(&fake_id[..12]), "{stderr}");
    assert!(stderr.contains("record/misfiled"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_top_level_dir_refuses_prefix_and_is_damaged_on_list() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = TempDir::new("non-utf8-shard-dir");
    let store = dir.path().join(".checkpoints");
    let content_a = put_blob(&store, b"honest 4a bytes\n");
    let manifest_a = put_manifest(
        &store,
        &format!("[{{\"path\":\"a.txt\",\"kind\":\"file\",\"size\":16,\"hash\":\"{content_a}\"}}]"),
    );
    let (id_4a, _) = mint_record_with_prefix(
        &store,
        "4a",
        "2026-08-21T14:00:00.000Z",
        files_lanes(&manifest_a),
        None,
        0,
    );
    let (id_4c, _) = mint_record_with_prefix(
        &store,
        "4c",
        "2026-08-21T14:01:00.000Z",
        files_lanes(&manifest_a),
        None,
        0,
    );

    // Move `records/4c/` to a non-UTF-8 directory name `records/bad\xff/`.
    let bad_dir = store.join("records").join(OsStr::from_bytes(b"bad\xff"));
    std::fs::rename(store.join("records/4c"), &bad_dir).unwrap();
    assert!(bad_dir.join(format!("{id_4c}.json")).exists());

    let store_s = store.display().to_string();

    // B1(b): prefix `--ref` (both `4` and `4a`) must refuse rather than
    // silently resolving `4a` while skipping an unscannable directory.
    for (label, reference) in [("ref4", "4"), ("ref4a", "4a")] {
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
        assert_eq!(code, 1, "{label}: stdout: {stdout}\nstderr: {stderr}");
        assert_eq!(stdout, "");
        assert!(
            stderr.contains("fs/path-invalid") && stderr.contains("non-UTF-8"),
            "{label}: must refuse non-UTF-8 dir: {stderr}"
        );
        assert!(!out.exists());
    }

    // Full 64-hex `--ref` to `4a` still hits its canonical zero-scan fast path.
    let out_full = dir.path().join("out-full");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &id_4a,
            "--out",
            &out_full.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stderr, "");
    assert_eq!(
        std::fs::read(out_full.join("a.txt")).unwrap(),
        b"honest 4a bytes\n"
    );

    // Nit 2: `--list` reports the non-UTF-8 directory as `damaged:` (exit 1),
    // never hiding it in a capped `skipped:` note, while still listing `4a`.
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&id_4a[..12]), "{stdout}");
    assert!(
        stderr.contains("damaged:") && stderr.contains("non-UTF-8"),
        "non-UTF-8 dir must be reported damaged on --list: {stderr}"
    );
    assert!(
        !stderr.contains("skipped:"),
        "non-UTF-8 dir must not be downgraded to skipped: {stderr}"
    );
}
