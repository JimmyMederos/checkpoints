//! Windows restores of checkpoints that were captured on Linux (PR #3 review
//! F2 and F3). The stores under `tests/fixtures/linux-corpus/` are real Linux
//! captures: the working tree files that cannot exist on NTFS were never
//! extracted, only the store was. Each test runs the real `ckpt` binary.

#![cfg(windows)]

mod windows_common;

use std::path::Path;

use windows_common::{ckpt, must_succeed, names, read, Scratch};

const BADNAMES: &[u8] = include_bytes!("fixtures/linux-corpus/badnames.tar");
const SIGMA2: &[u8] = include_bytes!("fixtures/linux-corpus/sigma2.tar");

fn body_at(tar: &[u8], header_at: usize, size: usize) -> &[u8] {
    &tar[header_at + 512..header_at + 512 + size]
}

/// Unpack a (ustar, short-name) tar into `dest`, dropping `strip` leading
/// components. Entries that are not plain files or directories are refused.
fn untar(tar: &[u8], dest: &Path, strip: usize) {
    let mut at = 0;
    let mut long_name: Option<String> = None;
    while at + 512 <= tar.len() {
        let header = &tar[at..at + 512];
        if header.iter().all(|b| *b == 0) {
            break;
        }
        let field = |from: usize, to: usize| -> &[u8] {
            let raw = &header[from..to];
            &raw[..raw.iter().position(|b| *b == 0).unwrap_or(raw.len())]
        };
        let name = std::str::from_utf8(field(0, 100)).expect("utf-8 name");
        let prefix = std::str::from_utf8(field(345, 500)).expect("utf-8 prefix");
        let size = usize::from_str_radix(std::str::from_utf8(field(124, 135)).unwrap().trim(), 8)
            .expect("octal size");
        let kind = header[156];
        if kind == b'L' {
            // GNU long name: the body is the name of the next entry.
            let body = body_at(tar, at, size);
            let end = body.iter().position(|b| *b == 0).unwrap_or(size);
            long_name = Some(String::from_utf8(body[..end].to_vec()).unwrap());
            at += 512 + size.div_ceil(512) * 512;
            continue;
        }
        let full = if let Some(long) = long_name.take() {
            long
        } else if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let body = body_at(tar, at, size);
        at += 512 + size.div_ceil(512) * 512;
        let parts: Vec<&str> = full
            .split('/')
            .filter(|p| !p.is_empty())
            .skip(strip)
            .collect();
        if parts.is_empty() {
            continue;
        }
        assert!(
            !parts.iter().any(|p| *p == ".." || p.contains(':')),
            "{full}"
        );
        let target = parts
            .iter()
            .fold(dest.to_path_buf(), |p, part| p.join(part));
        match kind {
            b'5' => std::fs::create_dir_all(&target).unwrap(),
            b'0' | 0 => {
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::fs::write(&target, body).unwrap();
            }
            other => panic!("tar entry {full:?} has type {other}"),
        }
    }
}

/// F2. The store holds a.txt, sub/, zz_last.txt and five names NTFS cannot
/// create (`z_pipe|x`, `q?mark`, `s*tar`, `lt<x`, a control character). The old
/// code planned all of it, wrote part of the tree, failed on the first such
/// name (`UNKNOWN: rename failed`) and left an interrupted restore behind.
/// Now every restore verb refuses up front, naming every offender, and
/// changes nothing: no file, no rescue head, no restore intent.
#[test]
fn a_linux_checkpoint_with_names_windows_cannot_create_is_refused_whole_and_changes_nothing() {
    let scratch = Scratch::new("corpus-badnames");
    let proj = scratch.path("proj");
    let dest = scratch.path("dest");
    std::fs::create_dir_all(&dest).unwrap();
    untar(BADNAMES, &proj, 0);

    let root = dest.display().to_string();
    for args in [
        vec![
            "restore-files",
            "main",
            "--root",
            &root,
            "--accept-different-root",
            "--dry-run",
        ],
        vec![
            "restore-files",
            "main",
            "--root",
            &root,
            "--accept-different-root",
            "--yes",
        ],
        vec![
            "load",
            "main",
            "--root",
            &root,
            "--accept-different-root",
            "--yes",
        ],
    ] {
        let out = ckpt(&proj, &args);
        assert_eq!(out.code, 1, "{args:?}\n{}", out.text());
        assert!(
            out.stderr.contains("files/names-unwritable-on-windows"),
            "{args:?}\n{}",
            out.text()
        );
        for offender in ["z_pipe|x", "q?mark", "s*tar", "lt<x", "ctl\\u{1}x"] {
            assert!(
                out.stderr.contains(offender),
                "{offender} missing:\n{}",
                out.text()
            );
        }
        assert!(
            out.stderr.contains("ckpt take"),
            "the way out is named:\n{}",
            out.text()
        );
        assert!(
            names(&dest).is_empty(),
            "{args:?} wrote into the destination"
        );
    }
    // Nothing was recorded either: no restore intent, no pre-restore head.
    assert!(!proj
        .join(".checkpoints/restore/restore-intent.json")
        .exists());
    let heads = must_succeed(ckpt(&proj, &["heads", "--all"]));
    assert!(!heads.stdout.contains("pre-restore"), "{}", heads.text());

    // `diff` writes nothing, so it still compares.
    let diff = ckpt(&proj, &["diff", "main", "--root", &root]);
    assert_eq!(diff.code, 0, "{}", diff.text());

    // The way out the refusal names works: take only what Windows can hold.
    must_succeed(ckpt(
        &proj,
        &[
            "take",
            "main",
            "--root",
            &root,
            "--accept-different-root",
            "--yes",
            "--",
            "a.txt",
            "sub",
        ],
    ));
    assert_eq!(names(&dest), vec!["a.txt", "sub"]);
    // Naming one of the offenders is refused like the whole.
    let bad = ckpt(
        &proj,
        &[
            "take",
            "main",
            "--root",
            &root,
            "--accept-different-root",
            "--yes",
            "--",
            "q?mark",
        ],
    );
    assert_eq!(bad.code, 1, "{}", bad.text());
}

/// F3. The store holds two files, `ΑΣ` and `ασ`, which are one name on NTFS.
/// The old fold (`str::to_lowercase`) kept them apart, so the restore wrote
/// "3 files" and `ΑΣ` ended with `ασ`'s bytes. Now it refuses before any write.
#[test]
fn a_linux_checkpoint_holding_alpha_sigma_in_two_cases_is_refused_not_merged() {
    let scratch = Scratch::new("corpus-sigma2");
    let proj = scratch.path("proj");
    let dest = scratch.path("dest");
    std::fs::create_dir_all(&dest).unwrap();
    untar(SIGMA2, &proj, 1);
    let root = dest.display().to_string();

    for flag in ["--dry-run", "--yes"] {
        let out = ckpt(
            &proj,
            &[
                "restore-files",
                "main",
                "--root",
                &root,
                "--accept-different-root",
                flag,
            ],
        );
        assert_eq!(out.code, 1, "{flag}\n{}", out.text());
        assert!(
            out.stderr.contains("files/case-collision"),
            "{flag}\n{}",
            out.text()
        );
        assert!(names(&dest).is_empty(), "{flag}: nothing may be written");
    }
    let json = ckpt(
        &proj,
        &[
            "restore-files",
            "main",
            "--root",
            &root,
            "--accept-different-root",
            "--yes",
            "--json",
        ],
    );
    assert!(
        json.stdout.contains("\u{391}\u{3a3}") || json.stderr.contains("\u{391}\u{3a3}"),
        "{}",
        json.text()
    );
    // keep.txt is not part of the collision: it can still be taken alone.
    must_succeed(ckpt(
        &proj,
        &[
            "take",
            "main",
            "--root",
            &root,
            "--accept-different-root",
            "--yes",
            "--",
            "keep.txt",
        ],
    ));
    assert_eq!(read(dest.join("keep.txt")), "plain");
}
