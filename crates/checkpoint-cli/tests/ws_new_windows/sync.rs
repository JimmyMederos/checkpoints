//! `--sync` says "synced" only when every part was flushed.

use super::*;
use support::Entry;

/// The current user may not add files to `folder`, so Windows flushes it for
/// nobody but others.
fn cannot_be_flushed(folder: &Path) {
    let me = format!("{}:(WD)", std::env::var("USERNAME").unwrap());
    icacls(folder, &["/deny", &me]);
}

fn can_be_flushed(folder: &Path) {
    icacls(folder, &["/remove:d", &std::env::var("USERNAME").unwrap()]);
}

#[test]
fn a_synced_workspace_is_the_same_one() {
    let w = World::new("sync-plain");
    write(&w.proj(), "read only.txt", "kept from writing\n");
    for n in 0..60 {
        write(&w.proj(), &format!("many/{n}/file.txt"), "one of many\n");
    }
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "many"]);
    let doc = w.new_ws(&["deep", "--sync", "--branch", "a/b/deep"]);
    assert_eq!(get(&doc, &["synced"]), &JsonValue::Bool(true));
    let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    let ws = w.ws("deep");
    assert_eq!(snapshot(&ws), w.git_checkout_snapshot(&commit));
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
    let out = w.ckpt(&["ws", "new", "said", "--sync", "--detach"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert!(
        out.stdout.contains("(the slow path), synced"),
        "{}",
        out.stdout
    );
    let plain = w.ckpt(&["ws", "new", "plain"]);
    assert!(!plain.stdout.contains(", synced"), "{}", plain.stdout);
}

/// A folder that cannot be flushed is named before anything is written.
#[test]
fn what_cannot_be_kept_is_refused_first() {
    for which in ["parent", "heads", "repository", "store"] {
        let w = World::new("sync-refused");
        let parent = w.base.join("mine");
        std::fs::create_dir(&parent).unwrap();
        let folder = match which {
            "parent" => parent.clone(),
            "heads" => w.proj().join(".git").join("refs").join("heads"),
            "repository" => w.proj().join(".git"),
            _ => w.store(),
        };
        let target = parent.join("wt");
        let args = [
            "ws",
            "new",
            "agent",
            "--sync",
            "--path",
            target.to_str().unwrap(),
        ];
        cannot_be_flushed(&folder);
        let out = w.ckpt(&args);
        can_be_flushed(&folder);
        let all = said(&out);
        assert_eq!(out.code, 1, "{which}: {all}");
        assert_eq!(out.code_word(), "ws/new-sync-unavailable", "{which}: {all}");
        assert!(all.contains(folder.to_str().unwrap()), "{which}: {all}");
        assert!(w.records().is_empty() && names(&parent).is_empty(), "{all}");
        let branches = w.git(&w.proj(), &["branch", "--list", "agent"]);
        assert_eq!(branches, "", "{which}");
        let out = w.ckpt(&args);
        assert_eq!(out.code, 0, "{which}: {}", said(&out));
    }
}

/// One that stops being flushable after the tree is in its place: no success is
/// reported, and the run ends once it can be flushed, or is let go of.
#[test]
fn a_flush_that_is_refused_later_is_no_success() {
    for way_out in ["--continue", "--abandon"] {
        let s = Stopped::at("sync-later", "placed-recorded", &["--sync"]);
        let parent = s.target.parent().unwrap().to_path_buf();
        cannot_be_flushed(&parent);
        let all = s.refuses("ws/new-placed-not-durable");
        assert!(all.contains(parent.to_str().unwrap()), "{all}");
        if way_out == "--continue" {
            can_be_flushed(&parent);
            let all = s.goes_on();
            assert!(all.contains(", synced"), "{all}");
            s.is_exact();
        } else {
            s.lets_go();
            can_be_flushed(&parent);
            assert!(s.target.join("README.md").exists());
        }
    }
}

/// Without --sync the same is told, and stops nothing.
#[test]
fn a_plain_run_says_what_was_not_flushed() {
    let w = World::new("sync-told");
    let parent = w.base.join("mine");
    std::fs::create_dir(&parent).unwrap();
    cannot_be_flushed(&parent);
    let target = parent.join("wt");
    let out = w.ckpt(&["ws", "new", "agent", "--path", target.to_str().unwrap()]);
    can_be_flushed(&parent);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert!(out.stdout.contains("did not flush"), "{}", out.stdout);
    assert!(
        out.stdout.contains(parent.to_str().unwrap()),
        "{}",
        out.stdout
    );
}

/// A run goes on as it began: with --sync it keeps to it, and one without is
/// not said to be synced.
#[test]
fn a_run_goes_on_as_it_began() {
    for seam in [
        "intent-recorded",
        "staged-private",
        "published",
        "renamed-unrecorded",
    ] {
        let s = Stopped::at("sync-resumed", seam, &["--sync"]);
        let out = s.w.ckpt(&["ws", "new", "agent", "--continue", "--json"]);
        assert_eq!(out.code, 0, "{seam}: {}", said(&out));
        assert_eq!(get(&out.json(), &["synced"]), &JsonValue::Bool(true));
        s.is_exact();
    }
    let s = Stopped::at("sync-not-begun", "staged-private", &[]);
    let out = s.w.ckpt(&["ws", "new", "agent", "--continue", "--sync"]);
    assert_eq!(out.code_word(), "ws/new-sync-not-begun", "{}", said(&out));
    s.goes_on();
}

/// A symbolic link in the tree: Windows does not say whether one is on the
/// disk. (Made only with the privilege, or in developer mode.)
#[test]
fn a_tree_with_links_is_not_called_synced() {
    let w = World::new("sync-links");
    let probe = w.base.join("probe");
    if std::os::windows::fs::symlink_file("nowhere", &probe).is_err() {
        eprintln!("SKIP: this account may not make symbolic links");
        return;
    }
    w.git(&w.proj(), &["config", "core.symlinks", "true"]);
    let out = w.ckpt(&["ws", "new", "agent", "--sync"]);
    assert_eq!(out.code_word(), "ws/new-not-durable", "{}", said(&out));
    assert!(said(&out).contains("is a link"), "{}", said(&out));
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    let out = w.ckpt(&["ws", "new", "agent"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert!(matches!(
        snapshot(&w.ws("agent"))
            .iter()
            .find(|(p, _)| p == "main-link"),
        Some((_, Entry::Link(_)))
    ));
}
