//! Tests for wrong-shard recovery (B1), full-shard prefix scanning and
//! ambiguity refusal (S1), unreadable-shard refusal (B2), damaged-direct-copy
//! fallback and duplicate-id handling (D3), `skipped:` note wording, and
//! bounded skip reporting.

use super::common::{
    files_lanes, mint_record_with_prefix, put_blob, put_manifest, put_record, TempDir,
};
use super::{run_bin, store_with_good_checkpoint};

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
    // non-colliding 6-hex prefix --ref still recover `moved_id`, while direct
    // --ref to the canonical `b9` record hits the zero-scan fast path.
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
fn prefix_refuses_ambiguity_across_canonical_and_wrong_shard() {
    let dir = TempDir::new("prefix-ambiguous-wrong-shard");
    let store = dir.path().join(".checkpoints");
    let content = put_blob(&store, b"shared prefix test\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"data.txt\",\"kind\":\"file\",\"size\":19,\"hash\":\"{content}\"}}]"
        ),
    );

    // 1-hex case (history-window repro shape): `4a...` properly filed in `4a/`,
    // `4c...` moved from `4c/` into `93/`. `--ref 4` must refuse ambiguity.
    let (id_4a, _) = mint_record_with_prefix(
        &store,
        "4a",
        "2026-08-21T09:00:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    let (id_4c, _) = mint_record_with_prefix(
        &store,
        "4c",
        "2026-08-21T09:01:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    let shard_93 = store.join("records/93");
    std::fs::create_dir_all(&shard_93).unwrap();
    std::fs::rename(
        store.join("records/4c").join(format!("{id_4c}.json")),
        shard_93.join(format!("{id_4c}.json")),
    )
    .unwrap();
    std::fs::remove_dir(store.join("records/4c")).unwrap();

    // 2+ hex case: two distinct records sharing 3-hex prefix `abc`, one in
    // canonical `ab/` and the second moved into `cd/`. `--ref abc` must refuse.
    let (id_abc1, _) = mint_record_with_prefix(
        &store,
        "abc",
        "2026-08-21T09:02:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    let (id_abc2, _) = mint_record_with_prefix(
        &store,
        "abc",
        "2026-08-21T09:03:00.000Z",
        files_lanes(&manifest),
        None,
        10_000,
    );
    assert_ne!(id_abc1, id_abc2);
    assert_ne!(&id_abc1[..8], &id_abc2[..8]);
    let shard_cd = store.join("records/cd");
    std::fs::create_dir_all(&shard_cd).unwrap();
    std::fs::rename(
        store.join("records/ab").join(format!("{id_abc2}.json")),
        shard_cd.join(format!("{id_abc2}.json")),
    )
    .unwrap();

    let store_s = store.display().to_string();

    // 1-hex ambiguous prefix refuses and lists both candidates.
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

    // 3-hex ambiguous prefix refuses and lists both candidates.
    let out_abc = dir.path().join("out-abc");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            "abc",
            "--out",
            &out_abc.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("abc matches 2 checkpoints"), "{stderr}");
    assert!(stderr.contains(&id_abc1[..12]), "{stderr}");
    assert!(stderr.contains(&id_abc2[..12]), "{stderr}");
    assert!(!out_abc.exists());

    // Unique longer prefixes still resolve each checkpoint cleanly.
    for (label, reference, expect_warn) in [
        ("abc1", &id_abc1[..8], false),
        ("abc2", &id_abc2[..8], true),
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
        assert_eq!(
            std::fs::read(out.join("data.txt")).unwrap(),
            b"shared prefix test\n"
        );
        if expect_warn {
            assert!(
                stderr.contains("\"cd\"") && stderr.contains("\"ab\""),
                "{label}: {stderr}"
            );
        }
    }
}

#[test]
fn damaged_direct_copy_falls_back_to_valid_copy_in_other_shard() {
    let dir = TempDir::new("damaged-direct-valid-fallback");
    let store = dir.path().join(".checkpoints");
    let content = put_blob(&store, b"fallback valid copy\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"saved.txt\",\"kind\":\"file\",\"size\":20,\"hash\":\"{content}\"}}]"
        ),
    );
    let (id, valid_json) = mint_record_with_prefix(
        &store,
        "b9",
        "2026-08-21T10:00:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    // Place the valid copy in shard `00/`, then corrupt the canonical `b9/` copy.
    let alt_dir = store.join("records/00");
    std::fs::create_dir_all(&alt_dir).unwrap();
    std::fs::write(alt_dir.join(format!("{id}.json")), &valid_json).unwrap();
    put_record(&store, &id, r#"{"schema_version":"1.0""#);

    let store_s = store.display().to_string();
    let canonical_rel = format!("records/b9/{id}.json");
    let alt_rel = format!("records/00/{id}.json");

    // Both full 64-hex --ref and prefix --ref recover from `00/` and warn
    // naming BOTH the damaged canonical location and the recovered location.
    for (label, reference) in [("full", id.as_str()), ("prefix6", &id[..6])] {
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
            std::fs::read(out.join("saved.txt")).unwrap(),
            b"fallback valid copy\n"
        );
        assert!(
            stderr.contains(&canonical_rel)
                && stderr.contains(&alt_rel)
                && stderr.contains("json/malformed")
                && stderr.contains("\"00\"")
                && stderr.contains("\"b9\""),
            "{label}: warning must name both locations and damage reason: {stderr}"
        );
    }

    // --list shows the healthy checkpoint on stdout (from `00/`), reports
    // `b9/` as damaged and `00/` as wrong-shard warning on stderr, and exits 1.
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(&id[..12]), "{stdout}");
    assert!(stderr.contains(&canonical_rel), "{stderr}");
    assert!(stderr.contains(&alt_rel), "{stderr}");
    assert!(stderr.contains("damaged:"), "{stderr}");
    assert!(stderr.contains("warning:"), "{stderr}");
}

#[test]
fn same_record_id_in_two_shards_recovers_deterministically() {
    let dir = TempDir::new("same-id-two-shards");
    let store = dir.path().join(".checkpoints");
    let content = put_blob(&store, b"duplicate id bytes\n");
    let manifest = put_manifest(
        &store,
        &format!("[{{\"path\":\"dup.txt\",\"kind\":\"file\",\"size\":19,\"hash\":\"{content}\"}}]"),
    );
    let (id, valid_json) = mint_record_with_prefix(
        &store,
        "b9",
        "2026-08-21T10:30:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    let shard_00 = store.join("records/00");
    std::fs::create_dir_all(&shard_00).unwrap();
    std::fs::write(shard_00.join(format!("{id}.json")), &valid_json).unwrap();

    let store_s = store.display().to_string();

    // Case 1: valid copy in canonical `b9/` AND valid duplicate in `00/`.
    // Full --ref uses canonical fast path (zero scan, empty stderr).
    let out_full = dir.path().join("out-full");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &id,
            "--out",
            &out_full.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stderr, "");
    assert_eq!(
        std::fs::read(out_full.join("dup.txt")).unwrap(),
        b"duplicate id bytes\n"
    );

    // Prefix --ref deduplicates the same id (does NOT refuse as ambiguous),
    // recovers canonical copy, and notes the unread extra file in `00/`.
    let out_prefix = dir.path().join("out-prefix");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &id[..6],
            "--out",
            &out_prefix.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("warning:")
            && stderr.contains("another file named for this id in shard \"00\" (not read)")
            && stderr.contains("\"b9\""),
        "must warn honestly that extra file was not read: {stderr}"
    );
    assert_eq!(
        std::fs::read(out_prefix.join("dup.txt")).unwrap(),
        b"duplicate id bytes\n"
    );

    // --list lists the id once on stdout, warns about `00/`, and exits 0.
    let (code, stdout, stderr) = run_bin(&["--store", &store_s, "--list"], dir.path());
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout.lines().count(),
        1,
        "same valid id must not print twice: {stdout}"
    );
    assert!(stdout.contains(&id[..12]), "{stdout}");
    assert!(
        stderr.contains("\"00\"") && stderr.contains("\"b9\""),
        "{stderr}"
    );

    // Case 2: canonical `b9/` absent, valid copies in BOTH `00/` and `01/`.
    // Both full --ref and prefix --ref deterministically pick `00/`.
    std::fs::remove_file(store.join("records/b9").join(format!("{id}.json"))).unwrap();
    std::fs::remove_dir(store.join("records/b9")).unwrap();
    let shard_01 = store.join("records/01");
    std::fs::create_dir_all(&shard_01).unwrap();
    std::fs::write(shard_01.join(format!("{id}.json")), &valid_json).unwrap();

    for (label, reference) in [
        ("two-wrong-full", id.as_str()),
        ("two-wrong-prefix", &id[..6]),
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
            stderr.contains(&format!("records/00/{id}.json")) && stderr.contains("\"b9\""),
            "{label}: must deterministically recover from shard 00: {stderr}"
        );
        assert_eq!(
            std::fs::read(out.join("dup.txt")).unwrap(),
            b"duplicate id bytes\n"
        );
    }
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
fn prefix_refuses_when_any_shard_is_unreadable() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = TempDir::new("unreadable-shard");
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

    // B2 + S1: both `--ref a` and `--ref a6` scan every 2-hex shard (since `a0/`
    // could hold a wrong-shard record matching either prefix) and refuse EACCES.
    for (label, reference) in [("a", "a"), ("a6", "a6")] {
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
        assert!(stderr.contains("EACCES"), "{label}: {stderr}");
        assert!(!out.exists());
    }

    // Full 64-hex `--ref` reads `records/a6/<id>.json` directly without scanning
    // `a0/` and succeeds cleanly.
    let out_full = dir.path().join("out-full");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &a6_id,
            "--out",
            &out_full.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stderr, "");
    assert_eq!(
        std::fs::read(out_full.join("ok.txt")).unwrap(),
        b"a6 payload\n"
    );

    // A symlinked shard (`records/a1`) must also refuse containment-typed on
    // prefix `--ref`, never skipped as a harmless non-directory.
    drop(_guard);
    std::fs::remove_dir(&locked_shard).unwrap();
    let outside = TempDir::new("outside-shard");
    let link_shard = store.join("records/a1");
    symlink(outside.path(), &link_shard).unwrap();
    for (label, reference) in [("link-a", "a"), ("link-a6", "a6")] {
        let out_link = dir.path().join(format!("out-{label}"));
        let (code, stdout, stderr) = run_bin(
            &[
                "--store",
                &store_s,
                "--ref",
                reference,
                "--out",
                &out_link.display().to_string(),
            ],
            dir.path(),
        );
        assert_eq!(code, 1, "{label}: stdout: {stdout}\nstderr: {stderr}");
        assert_eq!(stdout, "");
        assert!(stderr.contains("fs/type-mismatch"), "{label}: {stderr}");
        assert!(!out_link.exists());
    }
}

#[test]
fn prefix_and_full_id_skip_non_directory_2_hex_shard_with_matching_skipped_note() {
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
    assert!(
        stderr.contains("skipped: records/a0:") && stderr.contains("fs/type-mismatch"),
        "plain non-directory 2-hex shard must be labelled skipped: {stderr}"
    );
    assert!(
        !stderr.contains("damaged:"),
        "exit-0 recovery must not label skipped non-directory as damaged: {stderr}"
    );
    assert_eq!(std::fs::read(out.join("ok.txt")).unwrap(), b"a6 payload\n");
    assert!(stdout.contains(&a6_id), "{stdout}");

    // Full-id path: move a valid `b9...` record into `00/` and put a plain
    // regular file at `records/b9`. The skip note must refer to `records/b9`
    // (never quoting `<id>.json` inside the `skipped: records/b9:` line).
    let (b9_id, _) = mint_record_with_prefix(
        &store,
        "b9",
        "2026-08-21T08:05:00.000Z",
        files_lanes(&manifest),
        None,
        0,
    );
    let shard_00 = store.join("records/00");
    std::fs::create_dir_all(&shard_00).unwrap();
    std::fs::rename(
        store.join("records/b9").join(format!("{b9_id}.json")),
        shard_00.join(format!("{b9_id}.json")),
    )
    .unwrap();
    std::fs::remove_dir(store.join("records/b9")).unwrap();
    std::fs::write(store.join("records/b9"), b"stray file named b9").unwrap();

    let out_b9 = dir.path().join("out-b9");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store_s,
            "--ref",
            &b9_id,
            "--out",
            &out_b9.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        std::fs::read(out_b9.join("ok.txt")).unwrap(),
        b"a6 payload\n"
    );
    let b9_skip_line = stderr
        .lines()
        .find(|line| line.starts_with("skipped: records/b9:"))
        .unwrap_or_else(|| panic!("expected skipped: records/b9: line in:\n{stderr}"));
    assert!(
        b9_skip_line.contains("fs/type-mismatch") && !b9_skip_line.contains(".json"),
        "skip note path and error must agree on records/b9: {b9_skip_line}"
    );
    assert!(
        !stderr.contains("damaged:"),
        "exit-0 fallback must not emit damaged: lines: {stderr}"
    );
}

#[test]
fn many_stray_and_malformed_entries_output_is_bounded_with_total_count() {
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

    // Nit 3: malformed `.json` filenames inside a shard on the prefix `--ref`
    // path are also routed through the capped `skipped:` collector.
    let (dir2, store2, good_id2, _manifest2) = store_with_good_checkpoint("many-malformed-json");
    let bad_shard = store2.join("records/fe");
    std::fs::create_dir_all(&bad_shard).unwrap();
    for i in 0..25 {
        std::fs::write(bad_shard.join(format!("not-hex-{i:02}.json")), b"{}").unwrap();
    }
    let store2_s = store2.display().to_string();
    let out2 = dir2.path().join("out-prefix");
    let (code, stdout, stderr) = run_bin(
        &[
            "--store",
            &store2_s,
            "--ref",
            &good_id2[..8],
            "--out",
            &out2.display().to_string(),
        ],
        dir2.path(),
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stderr.lines().count(),
        checkpoint_recover::store::MAX_SKIPPED_SHOWN + 1,
        "malformed .json skip lines must be capped on prefix --ref: {stderr}"
    );
    assert!(
        stderr.contains("and 15 more stray entries (25 skipped in total)"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("damaged:"),
        "skipped malformed .json names on exit-0 prefix recovery should use skipped: {stderr}"
    );
}
