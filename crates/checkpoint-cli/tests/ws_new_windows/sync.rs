//! `--sync` says "synced" only when every part was flushed.

use super::*;
use support::Entry;

/// The current user may not add files to `folder`, so Windows flushes it for
/// nobody but others.
fn cannot_be_flushed(folder: &Path) {
    icacls(folder, &["/deny", &format!("{}:(WD)", me())]);
}

fn can_be_flushed(folder: &Path) {
    icacls(folder, &["/remove:d", me()]);
}

#[test]
fn a_synced_workspace_is_the_same_one() {
    let w = World::new("sync-plain");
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

/// Git leaves some files read-only, and somebody may make others so: they are
/// flushed all the same.
#[test]
fn a_read_only_file_is_flushed_too() {
    let w = World::new("sync-read-only");
    w.new_ws(&["first", "--sync"]);
    let exclude = w.proj().join(".git/info/exclude");
    let read_only = |on: bool| {
        let mut may = std::fs::metadata(&exclude).unwrap().permissions();
        may.set_readonly(on);
        std::fs::set_permissions(&exclude, may).unwrap();
    };
    read_only(true);
    assert!(std::fs::OpenOptions::new()
        .write(true)
        .open(&exclude)
        .is_err());
    let out = w.ckpt(&["ws", "new", "second", "--sync", "--json"]);
    read_only(false);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert_eq!(get(&out.json(), &["synced"]), &JsonValue::Bool(true));
}

/// What leads to the workspace is flushed, or the run does not say that it was:
/// each folder that names it, and the log of its branch.
#[test]
fn everything_that_leads_to_it_is_asked_for() {
    type Leads = (&'static str, fn(&Stopped) -> PathBuf);
    let folders: &[Leads] = &[
        ("the branch's log", |s| {
            s.w.proj().join(".git/logs/refs/heads")
        }),
        ("the store", |s| s.w.store()),
        ("the references", |s| s.w.proj().join(".git/refs")),
        ("the registration", |s| {
            s.w.proj().join(".git/worktrees/slot-01")
        }),
    ];
    for (what, folder) in folders {
        let s = Stopped::at("sync-leads", "staging-cleared", &["--sync"]);
        let folder = PathBuf::from(folder(&s).to_str().unwrap().replace('/', "\\"));
        assert!(folder.is_dir(), "{what}");
        cannot_be_flushed(&folder);
        let out = s.run("--continue");
        can_be_flushed(&folder);
        let all = said(&out);
        assert_ne!(out.code, 0, "{what}: {all}");
        assert_eq!(
            out.code_word(),
            "ws/new-placed-not-durable",
            "{what}: {all}"
        );
        assert!(all.contains(folder.to_str().unwrap()), "{what}: {all}");
        let all = s.goes_on();
        assert!(all.contains(", synced"), "{what}: {all}");
    }
}

/// The project's own parent gets an entry only when this run makes the folder
/// of the workspaces: it is asked for then, and not flushed otherwise.
#[test]
fn the_folder_above_the_project_is_asked_for_only_when_it_changes() {
    for there in [false, true] {
        let w = World::new("sync-above");
        if there {
            std::fs::create_dir(w.base.join("proj.ws")).unwrap();
        }
        cannot_be_flushed(&w.base);
        let out = w.ckpt(&["ws", "new", "agent", "--sync"]);
        can_be_flushed(&w.base);
        let all = said(&out);
        if there {
            assert_eq!(out.code, 0, "{all}");
            assert!(all.contains(", synced"), "{all}");
        } else {
            assert_eq!(out.code_word(), "ws/new-sync-unavailable", "{all}");
            assert!(w.records().is_empty(), "{all}");
        }
    }
}

/// The folder of the workspaces was made by the run, so the one above it is to
/// be on the disk too before the workspace is called that.
#[test]
fn the_folder_above_the_project_is_flushed_when_the_run_changed_it() {
    let s = Stopped::at("sync-above-late", "placed-recorded", &["--sync"]);
    cannot_be_flushed(&s.w.base);
    let out = s.run("--continue");
    can_be_flushed(&s.w.base);
    let all = said(&out);
    assert_eq!(out.code_word(), "ws/new-placed-not-durable", "{all}");
    assert_eq!(s.state().as_deref(), Some("creating"), "{all}");
    let all = s.goes_on();
    assert!(all.contains(", synced"), "{all}");
}

/// The record of an older ckpt does not say whether its tree was flushed: then
/// neither does this one.
#[test]
fn a_run_that_does_not_say_is_not_called_synced() {
    for seam in ["published", "placed-recorded"] {
        let s = Stopped::at("sync-unsaid", seam, &[]);
        s.edit_record(|create| {
            assert!(create.remove("tree_synced").is_some());
        });
        let out =
            s.w.ckpt(&["ws", "new", "agent", "--continue", "--sync", "--json"]);
        assert_eq!(out.code, 0, "{seam}: {}", said(&out));
        // Flushed by this run while it was private, or not at all.
        let synced = get(&out.json(), &["synced"]).clone();
        assert_eq!(synced, JsonValue::Bool(seam == "published"), "{seam}");
        let told = out.stdout.contains("cannot say that it is on the disk");
        assert_eq!(told, seam != "published", "{seam}: {}", said(&out));
        s.is_exact();
    }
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
