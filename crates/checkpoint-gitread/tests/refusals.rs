//! Refusals that need hand-made bytes: decompression bombs, deep delta
//! chains and cycles in packs git would never write; links planted inside
//! `.git` and in the work tree; linked-worktree registry tampering; the time
//! and memory budgets.
#![cfg(target_os = "linux")]

mod common;
#[path = "support/source_scan.rs"]
mod source_scan;

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use checkpoint_gitread::{GitRepo, Limits, Oid, ReachOpts, Reason, RefSet, StatusOptions};
use common::packgen::*;
use common::*;

fn init(scratch: &Scratch, name: &str) -> PathBuf {
    let p = scratch.path().join(name);
    std::fs::create_dir_all(&p).unwrap();
    assert!(git(&p, &["init", "-q", "-b", "main"]).is_some());
    p
}

fn commit(dir: &Path) {
    std::fs::write(dir.join("a.txt"), b"one\n").unwrap();
    assert!(git(dir, &["add", "a.txt"]).is_some());
    assert!(git(dir, &["commit", "-qm", "c"]).is_some());
}

fn install_pack(repo: &Path, pack: &[u8], idx: &[u8]) {
    let d = repo.join(".git/objects/pack");
    std::fs::create_dir_all(&d).unwrap();
    let name = Oid(checkpoint_gitread::sha1(pack).unwrap()).to_hex();
    std::fs::write(d.join(format!("pack-{name}.pack")), pack).unwrap();
    std::fs::write(d.join(format!("pack-{name}.idx")), idx).unwrap();
}

fn point_main_at(repo: &Path, oid: &Oid) {
    std::fs::write(repo.join(".git/refs/heads/main"), format!("{oid}\n")).unwrap();
}

#[test]
fn pack_index_large_offsets_are_confined_to_their_table() {
    let s = Scratch::new("large-pack-offsets");
    let repo = init(&s, "r");
    let commit = commit_text("large offset");
    let id = commit_oid(&commit);
    let (pack, offsets) = build_pack(&[Entry::whole(1, &commit)]);
    let original = build_idx(&pack, &[(id, offsets[0])]);
    let trailer = original.len() - 40;

    for (slot, large_offsets) in [
        (0, &[][..]),
        (1, &offsets[..]),
        (u32::MAX >> 1, &offsets[..]),
    ] {
        let mut idx = original[..trailer - 4].to_vec();
        idx.extend((0x8000_0000 | slot).to_be_bytes());
        for offset in large_offsets {
            idx.extend(offset.to_be_bytes());
        }
        idx.extend(&original[trailer..trailer + 20]);
        idx.extend(checkpoint_gitread::sha1(&idx).unwrap());
        install_pack(&repo, &pack, &idx);
        let err = open_repo(&repo).unwrap().commit_exists(&id).unwrap_err();
        assert_eq!(err.reason, Reason::CorruptPack);
        assert!(err.detail.ends_with(": large offset out of range"), "{err}");
    }

    let mut idx = original[..trailer - 4].to_vec();
    idx.extend(0x8000_0000u32.to_be_bytes());
    idx.extend(offsets[0].to_be_bytes());
    idx.extend(&original[trailer..trailer + 20]);
    idx.extend(checkpoint_gitread::sha1(&idx).unwrap());
    install_pack(&repo, &pack, &idx);
    assert!(open_repo(&repo).unwrap().commit_exists(&id).unwrap());
}

#[test]
fn ofs_delta_base_into_pack_header_is_refused() {
    let s = Scratch::new("ofs-delta-header");
    let commit = commit_text("ofs-delta base");
    let id = commit_oid(&commit);
    // Entry 0 starts at offset 12 (right after the 12-byte PACK header).
    // Distances 1..=12 land at offsets 11..=0 inside the pack header.
    for target in [0u64, 4, 11] {
        let repo = init(&s, &format!("r-{target}"));
        let distance = 12 - target;
        let entry = Entry {
            body: Body::OfsRaw {
                distance,
                delta: vec![0, 0],
            },
            declared: None,
            stream: None,
        };
        let (pack, offsets) = build_pack(&[entry]);
        assert_eq!(offsets[0], 12);
        let idx = build_idx(&pack, &[(id, offsets[0])]);
        install_pack(&repo, &pack, &idx);
        let err = open_repo(&repo).unwrap().commit_exists(&id).unwrap_err();
        assert_eq!(err.reason, Reason::CorruptPack, "target {target}: {err}");
        assert!(
            err.detail.ends_with(": an ofs-delta base outside the pack"),
            "target {target}: {err}"
        );
    }
}

/// A chain of `n` commit objects, each an ofs-delta of the previous.
fn delta_chain(repo: &Path, n: usize) -> Oid {
    let mut entries = vec![Entry::whole(1, &commit_text("m0"))];
    let mut content = commit_text("m0");
    let mut oids = vec![commit_oid(&content)];
    for i in 1..n {
        // Same length-growing suffix each time: one more byte appended to the
        // message line is not valid commit text, so append to the message
        // body instead (after the blank line) one char.
        let suffix = b"x";
        entries.push(Entry::ofs(i - 1, append_delta(content.len(), suffix)));
        content.extend_from_slice(suffix);
        oids.push(commit_oid(&content));
    }
    let (pack, offs) = build_pack(&entries);
    let objs: Vec<(Oid, u64)> = oids.iter().copied().zip(offs).collect();
    install_pack(repo, &pack, &build_idx(&pack, &objs));
    *oids.last().unwrap()
}

#[test]
fn a_delta_chain_within_the_limit_resolves_and_verifies() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("chain-ok");
    let repo = init(&s, "r");
    let tip = delta_chain(&repo, 60);
    point_main_at(&repo, &tip);
    let r = open_repo(&repo).unwrap();
    assert!(r.commit_exists(&tip).unwrap());
    assert_eq!(
        r.reach_oids(&[tip], &[], ReachOpts::default())
            .unwrap()
            .count,
        1
    );
}

#[test]
fn a_delta_chain_past_the_limit_is_refused() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("chain-deep");
    let repo = init(&s, "r");
    let tip = delta_chain(&repo, 60);
    point_main_at(&repo, &tip);
    let r = open_repo_with(
        &repo,
        Limits {
            max_delta_depth: 30,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(
        r.commit_exists(&tip).unwrap_err().reason,
        Reason::DeltaTooDeep
    );
}

#[test]
fn a_ref_delta_cycle_is_refused() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("cycle");
    let repo = init(&s, "r");
    let (a, b) = (Oid([0x11; 20]), Oid([0x22; 20]));
    let (pack, offs) = build_pack(&[
        Entry::reference(b, append_delta(10, b"x")),
        Entry::reference(a, append_delta(10, b"y")),
    ]);
    install_pack(
        &repo,
        &pack,
        &build_idx(&pack, &[(a, offs[0]), (b, offs[1])]),
    );
    point_main_at(&repo, &a);
    let r = open_repo(&repo).unwrap();
    assert_eq!(r.commit_exists(&a).unwrap_err().reason, Reason::Cycle);
}

#[test]
fn ofs_delta_with_a_base_outside_the_pack_is_refused() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("ofs-bad");
    let repo = init(&s, "r");
    let a = Oid([0x33; 20]);
    for distance in [0u64, 1 << 40] {
        let (pack, offs) = build_pack(&[Entry {
            body: Body::OfsRaw {
                distance,
                delta: append_delta(3, b"x"),
            },
            declared: None,
            stream: None,
        }]);
        install_pack(&repo, &pack, &build_idx(&pack, &[(a, offs[0])]));
        point_main_at(&repo, &a);
        let r = open_repo(&repo).unwrap();
        assert_eq!(
            r.commit_exists(&a).unwrap_err().reason,
            Reason::CorruptPack,
            "distance {distance}"
        );
        std::fs::remove_dir_all(repo.join(".git/objects/pack")).unwrap();
    }
}

#[test]
fn a_pack_entry_that_expands_past_its_declared_size_is_a_bomb() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("bomb-pack");
    let repo = init(&s, "r");
    let a = Oid([0x44; 20]);
    // Declares 200 bytes; the stream holds 32 MiB of zeros (a few KiB).
    let bomb = zlib(&vec![0u8; 32 << 20]);
    assert!(bomb.len() < 100_000);
    let (pack, offs) = build_pack(&[Entry {
        body: Body::Whole(1, vec![0; 200]),
        declared: Some(200),
        stream: Some(bomb),
    }]);
    install_pack(&repo, &pack, &build_idx(&pack, &[(a, offs[0])]));
    point_main_at(&repo, &a);
    let r = open_repo(&repo).unwrap();
    assert_eq!(r.commit_exists(&a).unwrap_err().reason, Reason::InflateBomb);
}

#[test]
fn an_entry_declaring_more_than_the_object_cap_is_refused_unread() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("big-decl");
    let repo = init(&s, "r");
    let a = Oid([0x55; 20]);
    let (pack, offs) = build_pack(&[Entry {
        body: Body::Whole(1, b"x".to_vec()),
        declared: Some(1 << 40),
        stream: None,
    }]);
    install_pack(&repo, &pack, &build_idx(&pack, &[(a, offs[0])]));
    point_main_at(&repo, &a);
    let r = open_repo(&repo).unwrap();
    assert_eq!(r.commit_exists(&a).unwrap_err().reason, Reason::BudgetSize);
}

#[test]
fn an_object_that_does_not_hash_to_its_id_is_corrupt() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("wrong-id");
    let repo = init(&s, "r");
    let claimed = Oid([0x66; 20]);
    let (pack, offs) = build_pack(&[Entry::whole(1, &commit_text("real"))]);
    install_pack(&repo, &pack, &build_idx(&pack, &[(claimed, offs[0])]));
    point_main_at(&repo, &claimed);
    let r = open_repo(&repo).unwrap();
    assert_eq!(
        r.commit_exists(&claimed).unwrap_err().reason,
        Reason::CorruptObject
    );
}

#[test]
fn a_loose_object_that_expands_past_the_cap_is_a_bomb() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("bomb-loose");
    let repo = init(&s, "r");
    let a = Oid([0x77; 20]);
    let mut body = b"commit 100\0".to_vec();
    body.extend(vec![b'a'; 8 << 20]);
    let z = zlib(&body);
    let hex = a.to_hex();
    let d = repo.join(format!(".git/objects/{}", &hex[..2]));
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join(&hex[2..]), z).unwrap();
    point_main_at(&repo, &a);
    let r = open_repo_with(
        &repo,
        Limits {
            max_object: 1 << 20,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(r.commit_exists(&a).unwrap_err().reason, Reason::InflateBomb);
}

#[test]
fn a_symbolic_ref_loop_is_refused() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("symloop");
    let repo = init(&s, "r");
    commit(&repo);
    std::fs::write(repo.join(".git/refs/heads/a"), "ref: refs/heads/b\n").unwrap();
    std::fs::write(repo.join(".git/refs/heads/b"), "ref: refs/heads/a\n").unwrap();
    let r = open_repo(&repo).unwrap();
    assert_eq!(r.refs().unwrap_err().reason, Reason::Cycle);
    assert_eq!(r.ref_oid("refs/heads/a").unwrap_err().reason, Reason::Cycle);
}

#[test]
fn history_walks_stop_at_their_limits() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("limits");
    let repo = init(&s, "r");
    // 40 commits written with fast-import-free plumbing.
    std::fs::write(repo.join("f"), b"x").unwrap();
    assert!(git(&repo, &["add", "f"]).is_some());
    for i in 0..40 {
        assert!(git(&repo, &["commit", "-qm", &format!("c{i}"), "--allow-empty"]).is_some());
    }
    let tight = Limits {
        max_commits: 10,
        ..Limits::default()
    };
    let r = open_repo_with(&repo, tight).unwrap();
    assert_eq!(
        r.reach(&[RefSet::Head], &[], ReachOpts::default())
            .unwrap_err()
            .reason,
        Reason::BudgetCount
    );
    // The same walk under a generous limit is exact, and ids are capped but the count is not.
    let r = open_repo(&repo).unwrap();
    let all = r
        .reach(&[RefSet::Head], &[], ReachOpts { max_ids: 5 })
        .unwrap();
    assert_eq!((all.count, all.ids.len(), all.ids_truncated), (40, 5, true));
    // Bounded file reads enforce the existing per-call time budget during
    // opening too, before a zero-budget caller can reach the object store.
    let e = match open_repo_with(
        &repo,
        Limits {
            time: Duration::ZERO,
            ..Limits::default()
        },
    ) {
        Err(e) => e,
        Ok(_) => panic!("opening must enforce its zero time budget"),
    };
    assert_eq!(e.reason, Reason::BudgetTime);
    // A memory budget too small for the index.
    let e = match open_repo_with(
        &repo,
        Limits {
            memory: 64,
            ..Limits::default()
        },
    ) {
        Err(e) => e,
        Ok(r) => r.index().unwrap_err(),
    };
    assert_eq!(e.reason, Reason::BudgetMemory);
    // A file cap: an index over the cap.
    let r = open_repo_with(
        &repo,
        Limits {
            max_index: 10,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(r.index().unwrap_err().reason, Reason::BudgetSize);
}

// ---- links inside .git ----------------------------------------------------

#[test]
fn links_inside_the_git_directory_are_never_followed() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("links");
    let outside = s.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();

    // Each case: build a healthy repository, replace one part of .git with a
    // link to a perfectly valid copy outside, and expect a refusal (never a
    // silent read through the link).
    type Mutator = fn(&Path, &Path);
    let cases: &[(&str, Mutator, &[Reason])] = &[
        (
            "config",
            |g, o| {
                std::fs::copy(g.join("config"), o.join("config")).unwrap();
                std::fs::remove_file(g.join("config")).unwrap();
                symlink(o.join("config"), g.join("config")).unwrap();
            },
            &[Reason::Layout],
        ),
        (
            "HEAD",
            |g, o| {
                std::fs::copy(g.join("HEAD"), o.join("HEAD")).unwrap();
                std::fs::remove_file(g.join("HEAD")).unwrap();
                symlink(o.join("HEAD"), g.join("HEAD")).unwrap();
            },
            &[Reason::Layout],
        ),
        (
            "objects",
            |g, o| {
                std::process::Command::new("cp")
                    .arg("-a")
                    .arg(g.join("objects"))
                    .arg(o.join("objects"))
                    .status()
                    .unwrap();
                std::fs::remove_dir_all(g.join("objects")).unwrap();
                symlink(o.join("objects"), g.join("objects")).unwrap();
            },
            &[Reason::Layout],
        ),
        (
            "refs",
            |g, o| {
                std::process::Command::new("cp")
                    .arg("-a")
                    .arg(g.join("refs"))
                    .arg(o.join("refs"))
                    .status()
                    .unwrap();
                std::fs::remove_dir_all(g.join("refs")).unwrap();
                symlink(o.join("refs"), g.join("refs")).unwrap();
            },
            &[Reason::Layout],
        ),
        (
            "refs/heads/main",
            |g, o| {
                std::fs::copy(g.join("refs/heads/main"), o.join("main")).unwrap();
                std::fs::remove_file(g.join("refs/heads/main")).unwrap();
                symlink(o.join("main"), g.join("refs/heads/main")).unwrap();
            },
            &[Reason::BadRef, Reason::Layout],
        ),
        (
            "index",
            |g, o| {
                std::fs::copy(g.join("index"), o.join("index")).unwrap();
                std::fs::remove_file(g.join("index")).unwrap();
                symlink(o.join("index"), g.join("index")).unwrap();
            },
            &[Reason::Layout],
        ),
        (
            "logs",
            |g, o| {
                std::process::Command::new("cp")
                    .arg("-a")
                    .arg(g.join("logs"))
                    .arg(o.join("logs"))
                    .status()
                    .unwrap();
                std::fs::remove_dir_all(g.join("logs")).unwrap();
                symlink(o.join("logs"), g.join("logs")).unwrap();
            },
            &[Reason::Layout],
        ),
    ];
    for (i, (name, mutate, accepted)) in cases.iter().enumerate() {
        let repo = init(&s, &format!("r{i}"));
        commit(&repo);
        assert!(git(&repo, &["stash", "list"]).is_some());
        std::fs::write(repo.join("a.txt"), b"two\n").unwrap();
        assert!(git(&repo, &["stash", "-q"]).is_some());
        let o = outside.join(format!("o{i}"));
        std::fs::create_dir_all(&o).unwrap();
        mutate(&repo.join(".git"), &o);
        let outcome = match open_repo(&repo) {
            Err(e) => Some(e),
            Ok(r) => {
                // Anything that reads the damaged part must refuse; collect
                // the first refusal over the whole API.
                ours(&r)
                    .into_iter()
                    .find_map(|(_, x)| x.err())
                    .or_else(|| r.status(StatusOptions::default()).err())
            }
        };
        let e = outcome.unwrap_or_else(|| {
            panic!("{name}: a link inside .git was followed (every call answered)")
        });
        assert!(
            accepted.contains(&e.reason),
            "{name}: refused with {} ({})",
            e.reason.code(),
            e.detail
        );
    }
}

#[test]
fn a_fifo_where_a_git_file_belongs_does_not_hang_and_is_refused() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("fifo");
    let repo = init(&s, "r");
    commit(&repo);
    let head = repo.join(".git/HEAD");
    std::fs::remove_file(&head).unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(&head)
        .status()
        .unwrap()
        .success());
    let e = open_repo(&repo).err().expect("refused");
    assert_eq!(e.reason, Reason::Layout);
}

// ---- links inside the work tree ---------------------------------------------

#[test]
fn a_directory_swapped_for_a_link_is_deleted_not_followed() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("wt-link");
    let repo = init(&s, "r");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/b.txt"), b"same bytes\n").unwrap();
    assert!(git(&repo, &["add", "."]).is_some());
    assert!(git(&repo, &["commit", "-qm", "c"]).is_some());
    // An outside directory holding the very same bytes.
    let outside = s.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("b.txt"), b"same bytes\n").unwrap();
    std::fs::remove_dir_all(repo.join("src")).unwrap();
    symlink(&outside, repo.join("src")).unwrap();
    let r = open_repo(&repo).unwrap();
    let st = r.status(StatusOptions::default()).unwrap();
    assert!(
        st.worktree.iter().any(|c| c.path == b"src/b.txt"),
        "the file behind a swapped link must not count as present: {:?}",
        st.worktree
    );
    // And a file swapped for a link to identical bytes is a type change.
    std::fs::remove_file(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    symlink(outside.join("b.txt"), repo.join("src/b.txt")).unwrap();
    let st = r.status(StatusOptions::default()).unwrap();
    assert!(st.worktree.iter().any(|c| c.path == b"src/b.txt"));
}

// ---- linked-worktree registry tampering -----------------------------------------

fn linked(s: &Scratch) -> (PathBuf, PathBuf) {
    let main = init(s, "main");
    commit(&main);
    let wt = s.path().join("wt");
    assert!(git(
        &main,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "wtb"]
    )
    .is_some());
    (main, wt)
}

#[test]
fn a_linked_worktree_whose_registry_does_not_point_back_is_refused() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("registry");
    let (main, wt) = linked(&s);
    let r = open_repo(&wt).unwrap();
    assert!(r.location().linked);
    assert_eq!(r.location().worktree_id.as_deref(), Some("wt"));
    drop(r);
    // 1. the back-link names another directory
    let gd = main.join(".git/worktrees/wt/gitdir");
    let good = std::fs::read(&gd).unwrap();
    std::fs::write(&gd, format!("{}/.git\n", main.display())).unwrap();
    assert_eq!(open_repo(&wt).err().unwrap().reason, Reason::Worktree);
    std::fs::write(&gd, &good).unwrap();
    // 2. the back-link is missing
    std::fs::remove_file(&gd).unwrap();
    assert_eq!(open_repo(&wt).err().unwrap().reason, Reason::Worktree);
    std::fs::write(&gd, &good).unwrap();
    // 3. commondir names a different repository
    let other = init(&s, "other");
    commit(&other);
    let cd = main.join(".git/worktrees/wt/commondir");
    std::fs::write(&cd, format!("{}/.git\n", other.display())).unwrap();
    assert!(open_repo(&wt).is_err());
    std::fs::write(&cd, "../..\n").unwrap();
    // 4. a .git DIRECTORY that carries a commondir file
    assert!(open_repo(&wt).is_ok());
    std::fs::write(main.join(".git/commondir"), "../x\n").unwrap();
    assert_eq!(open_repo(&main).err().unwrap().reason, Reason::Worktree);
    std::fs::remove_file(main.join(".git/commondir")).unwrap();
    // 5. a .git file that names the main git dir, not a registry entry: git
    //    reads that as a separate git directory for this tree, and so do we.
    std::fs::write(
        wt.join(".git"),
        format!("gitdir: {}/.git\n", main.display()),
    )
    .unwrap();
    let r = open_repo(&wt).unwrap();
    assert_eq!(
        r.location().kind,
        checkpoint_gitread::RepoKind::SeparateGitDir
    );
    assert!(!r.location().linked);
}

#[test]
fn a_gitfile_that_is_not_a_gitfile_is_refused() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("gitfile");
    let repo = init(&s, "r");
    commit(&repo);
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    for text in [
        "",
        "garbage\n",
        "gitdir:\n",
        "gitdir: /nonexistent/x\n",
        "gitdir: ../nope\n",
    ] {
        std::fs::write(repo.join(".git"), text).unwrap();
        let e = open_repo(&repo)
            .err()
            .unwrap_or_else(|| panic!("{text:?} opened"));
        assert!(
            matches!(e.reason, Reason::BadGitFile | Reason::Io),
            "{text:?}: {}",
            e.reason.code()
        );
    }
}

#[test]
fn a_tree_without_git_is_not_a_repository() {
    let s = Scratch::new("nogit");
    let e = open_repo(s.path()).err().unwrap();
    assert_eq!(e.reason, Reason::NotARepository);
}

#[test]
fn opening_never_needs_the_environment() {
    // Hostile GIT_* variables are never read.
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let s = Scratch::new("env");
    let repo = init(&s, "r");
    commit(&repo);
    // Not set in this process (that would race other tests); the crate's
    // sources never call `std::env`, which `no_process_apis_in_the_crate`-style
    // scanning below pins.
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let hits = source_scan::forbidden_tokens(&src, &["std::env", "env::var"], false)
        .expect("read every Rust source recursively");
    assert!(
        hits.is_empty(),
        "production sources read the environment:\n{}",
        hits.join("\n")
    );
    let r: GitRepo = open_repo(&repo).unwrap();
    assert!(r.head().unwrap().oid.is_some());
}
