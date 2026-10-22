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
// PR #3 review 2, item 3: real Linux captures (`ckpt save` on ext4) holding
// names that differ only by case across the file/directory line.
const FILEDIR: &[u8] = include_bytes!("fixtures/linux-corpus/corpus2-filedir.tar");
const DIRFILE: &[u8] = include_bytes!("fixtures/linux-corpus/corpus2-dirfile.tar");
const DIRDIR: &[u8] = include_bytes!("fixtures/linux-corpus/corpus2-dirdir.tar");
const EMPTYDIRS: &[u8] = include_bytes!("fixtures/linux-corpus/corpus2-emptydirs.tar");

fn body_at(tar: &[u8], header_at: usize, size: usize) -> &[u8] {
    &tar[header_at + 512..header_at + 512 + size]
}

/// Unpack a (ustar, short-name) tar into `dest`, dropping `strip` leading
/// components. Entries that are not plain files or directories are refused.
fn untar(tar: &[u8], dest: &Path, strip: usize) {
    untar_filtered(tar, dest, strip, false);
}

/// The same, keeping only `.checkpoints/` when `store_only`: the working-tree
/// half of a fixture can hold names NTFS cannot (that is the point of it).
fn untar_filtered(tar: &[u8], dest: &Path, strip: usize, store_only: bool) {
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
        if parts.is_empty() || (store_only && parts[0] != ".checkpoints") {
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

/// W8, PR #3 review 2 item 3. Each store holds names that are one name on
/// NTFS but two kinds of thing: a file `Foo` beside a directory `foo/`
/// (`foo/bar`), a file `aa` beside a directory `Aa/` (`Aa/x`), and two
/// directories `Dir/` and `dir/` holding different files. The planner used to
/// compare whole paths only and call all three fine; the restore then failed
/// part way (or merged the directories). Every restore verb now refuses before
/// anything changes, naming both paths, and `take` of the rest still works.
#[test]
fn a_linux_checkpoint_naming_a_file_and_a_directory_by_case_is_refused_whole() {
    for (tag, tar, both, rest) in [
        ("filedir", FILEDIR, ["Foo", "foo/bar"], "keep.txt"),
        ("dirfile", DIRFILE, ["aa", "Aa/x"], ""),
        ("dirdir", DIRDIR, ["Dir/x", "dir/y"], "keep.txt"),
    ] {
        let scratch = Scratch::new(&format!("corpus2-{tag}"));
        let proj = scratch.path("proj");
        let dest = scratch.path("dest");
        std::fs::create_dir_all(&dest).unwrap();
        untar_filtered(tar, &proj, 1, true);
        let root = dest.display().to_string();
        for args in [
            vec!["restore-files", "main", "--dry-run"],
            vec!["restore-files", "main", "--yes"],
            vec!["load", "main", "--yes"],
        ] {
            let mut all = args.clone();
            all.extend(["--root", &root, "--accept-different-root"]);
            let out = ckpt(&proj, &all);
            assert_eq!(
                out.code,
                1,
                "{tag} {args:?}
{}",
                out.text()
            );
            assert!(
                out.stderr.contains("files/case-collision"),
                "{tag} {args:?}
{}",
                out.text()
            );
            for path in both {
                assert!(
                    out.stderr.contains(path),
                    "{tag}: {path}
{}",
                    out.text()
                );
            }
            assert!(
                names(&dest).is_empty(),
                "{tag} {args:?}: nothing may be written, found {:?}",
                names(&dest)
            );
            assert!(
                !dest.join(".checkpoints").exists(),
                "{tag}: no rescue, no restore record"
            );
        }
        if !rest.is_empty() {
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
                    rest,
                ],
            ));
            assert!(dest.join(rest).exists(), "{tag}");
        }
    }
}

/// The empty directories `e/` and `E/` are not in the checkpoint (a manifest
/// holds files), so nothing collides and the restore works: the refusal above
/// does not reach into what is not there.
#[test]
fn a_linux_checkpoint_with_empty_directories_differing_by_case_restores() {
    let scratch = Scratch::new("corpus2-emptydirs");
    let proj = scratch.path("proj");
    let dest = scratch.path("dest");
    std::fs::create_dir_all(&dest).unwrap();
    untar_filtered(EMPTYDIRS, &proj, 1, true);
    let root = dest.display().to_string();
    must_succeed(ckpt(
        &proj,
        &[
            "restore-files",
            "main",
            "--root",
            &root,
            "--accept-different-root",
            "--yes",
        ],
    ));
    assert!(!read(dest.join("keep.txt")).is_empty());
}

const SCOPE3: &[u8] = include_bytes!("fixtures/linux-corpus/corpus3-scope.tar");

/// W8, PR #3 review 3, item 3 (a regression of review 2). `diff` writes
/// nothing, so a name collision on a case-insensitive filesystem is no reason
/// for it to refuse: it compares, by the names as the checkpoint spells them.
/// Review 2 made the planner refuse such a checkpoint on Windows and `diff`
/// inherited the refusal. The writing verbs and `prove` keep refusing it.
#[test]
fn diff_compares_a_linux_checkpoint_with_colliding_names_and_prove_still_refuses_it() {
    for (tag, tar, names_in_diff) in [
        ("scope3", SCOPE3, ["Foo/x", "foo/y"]),
        ("dirdir", DIRDIR, ["Dir/x", "dir/y"]),
    ] {
        let scratch = Scratch::new(&format!("corpus3-diff-{tag}"));
        let proj = scratch.path("proj");
        std::fs::create_dir_all(&proj).unwrap();
        untar_filtered(tar, &proj, 1, true);

        for args in [vec!["diff", "main"], vec!["diff", "main", "--json"]] {
            let out = ckpt(&proj, &args);
            assert!(
                !out.stderr.contains("files/case-collision"),
                "{tag} {args:?}: diff must not refuse for a name\n{}",
                out.text()
            );
            assert!(out.code == 0 || out.code == 1, "{tag}\n{}", out.text());
            for path in names_in_diff {
                assert!(
                    out.stdout.contains(path),
                    "{tag} {args:?}: {path} must be compared\n{}",
                    out.text()
                );
            }
        }

        let prove = ckpt(&proj, &["prove", "main", "--no-tree"]);
        assert!(
            prove.stderr.contains("files/case-collision")
                || prove.stdout.contains("case-collision"),
            "{tag}: prove keeps refusing\n{}",
            prove.text()
        );
        assert_ne!(prove.code, 0, "{tag}\n{}", prove.text());
    }
}
