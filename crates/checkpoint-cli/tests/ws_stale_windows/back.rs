//! `--move-back`: the tree returns whole, or nothing is changed. And every
//! command the stale reclaim prints runs as it is printed, in PowerShell.

use std::process::Command;

use super::holder::{Break, Hold, Holder, Lease, GENERIC_READ};
use super::*;

/// PowerShell in `dir`, as the person who pastes an advised command has it.
fn pasted(dir: &Path, command: &str) -> Out {
    let ckpt = format!("& '{}'", ws_sandbox::BIN.replace('\'', "''"));
    let command = match command.strip_prefix("ckpt ") {
        Some(rest) => format!("{ckpt} {rest}"),
        None => command.to_string(),
    };
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("{command}; exit $LASTEXITCODE"))
        .current_dir(dir)
        .output()
        .unwrap();
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The commands between backticks in `text` that name `flag`.
fn advised<'a>(text: &'a str, flag: &str) -> Vec<&'a str> {
    text.split('`')
        .filter(|part| part.starts_with("ckpt ") && part.contains(flag))
        .collect()
}

/// The access list and owner of every entry, as Windows spells them, and the
/// identity of the tree.
fn who_may(tree: &Path) -> (String, (u64, u128)) {
    let script = "Get-ChildItem -LiteralPath $env:TREE -Recurse -Force | Sort-Object FullName | \
                  ForEach-Object { (Get-Acl -LiteralPath $_.FullName).Sddl }; \
                  (Get-Acl -LiteralPath $env:TREE).Sddl";
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("TREE", tree)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let sddl = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(sddl.lines().count() > 5, "{sddl}");
    let facts = checkpoint_fs::WinRootedDir::open(tree)
        .unwrap()
        .ntfs_facts("")
        .unwrap()
        .unwrap();
    (sddl, (facts.volume, facts.file_id))
}

#[test]
fn the_tree_comes_back_with_its_identity_permissions_and_registration() {
    let w = World::new("back-whole");
    // Rights of its own on a file, a folder and the top.
    for (entry, rights) in [
        ("notes/todo.md", "*S-1-5-32-545:(R)"),
        ("notes/deep", "*S-1-5-32-546:(OI)(CI)(RX)"),
        ("", "*S-1-5-32-545:(RX)"),
    ] {
        let entry = w.at(entry);
        let entry = entry.to_str().unwrap().trim_end_matches('\\');
        run("icacls", &[&entry, &"/grant", &rights]);
    }
    // What is freed does not come back, so it goes before the comparison.
    std::fs::remove_dir_all(w.at("build")).unwrap();
    let before = everything(&w.tree);
    let who = who_may(&w.tree);
    let record = w.sb.record(&w.id);
    let project = w.sb.project();
    let listed = git(&project, &["worktree", "list", "--porcelain"]);
    let status = git(&w.tree, &["status", "--porcelain"]);

    let held = w.quarantined();
    assert!(git(&project, &["worktree", "list", "--porcelain"]).contains("locked ckpt-quarantine"));
    git(&project, &["worktree", "prune"]);
    let done = w.moved_back();
    assert_eq!(text(&done, &["action"]), "moved-back");
    assert!(done.as_object().unwrap().get("note").is_none(), "{done:?}");
    assert!(!held.exists());
    same(&everything(&w.tree), &before);
    assert_eq!(who_may(&w.tree), who);
    assert_eq!(git(&project, &["worktree", "list", "--porcelain"]), listed);
    assert_eq!(git(&w.tree, &["status", "--porcelain"]), status);
    // The record is what it was, but for the time it was last looked at and
    // where its rescue is.
    let now = w.sb.record(&w.id);
    for (key, value) in record.as_object().unwrap().iter() {
        if !["last_seen_at", "rescue_head", "policy_hash"].contains(&key) {
            assert_eq!(Some(value), now.as_object().unwrap().get(key), "{key}");
        }
    }
    assert!(now.as_object().unwrap().get("reclaim").is_none());
    w.finishes(&before);
}

/// Something at its path, whatever it is, is left as it is, and so is the tree
/// in the trash.
#[test]
fn a_path_that_is_taken_is_left_as_it_is() {
    let w = World::new("back-taken");
    let held = w.quarantined();
    let before = everything(&held);
    let record = w.sb.record(&w.id);
    type Make = fn(&Path);
    let takers: [(Make, Make); 3] = [
        (
            |path| std::fs::create_dir(path).unwrap(),
            |path| std::fs::remove_dir(path).unwrap(),
        ),
        (
            |path| std::fs::write(path, "mine").unwrap(),
            |path| std::fs::remove_file(path).unwrap(),
        ),
        (
            |path| ws_sandbox::link_dir(&path.join("../nowhere"), path),
            |path| ws_sandbox::unlink_dir(path),
        ),
    ];
    for (take, free) in takers {
        take(&w.tree);
        let out = w.reclaim(&["--move-back", "--json"]);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        let refusal = json(&out);
        assert_eq!(text(&refusal, &["code"]), "ws/move-back-failed");
        assert!(text(&refusal, &["message"]).contains("at that path now; move it away first"));
        assert!(std::fs::symlink_metadata(&w.tree).is_ok());
        same(&everything(&held), &before);
        assert_eq!(w.sb.record(&w.id), record);
        free(&w.tree);
    }
    w.moved_back();
    same(&everything(&w.tree), &before);
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), &to).unwrap();
        }
    }
}

/// Another folder under the recorded name in the trash is not the workspace.
#[test]
fn a_tree_that_is_not_the_one_recorded_is_not_moved() {
    let w = World::new("back-other");
    let held = w.quarantined();
    let aside = w.sb.0.join("aside");
    std::fs::rename(&held, &aside).unwrap();
    copy(&aside, &held);
    let before = everything(&held);
    let record = w.sb.record(&w.id);
    let out = w.reclaim(&["--move-back", "--json"]);
    assert_eq!(text(&json(&out), &["code"]), "ws/trash-mismatch");
    assert_eq!(w.sb.record(&w.id), record);
    // And no purge takes it either: it is held.
    let (_, doc) = stale(&w.sb, &["--yes", "--purge-only"]);
    assert_eq!(result(&doc), "held");
    same(&everything(&held), &before);
    assert!(!w.tree.exists());
    std::fs::remove_dir_all(&held).unwrap();
    std::fs::rename(&aside, &held).unwrap();
    w.moved_back();
}

/// A program that works in the tree in the trash is named, and the tree stays
/// there, whole, until it is closed.
#[test]
fn a_program_that_uses_the_quarantined_tree_is_named() {
    let w = World::new("back-held");
    let held = w.quarantined();
    let before = everything(&held);
    let record = w.sb.record(&w.id);
    for hold in [Hold::Cwd, Hold::Open(GENERIC_READ, SHARE_ALL)] {
        let program = Holder::new(hold, &held.join("notes"));
        let out = w.reclaim(&["--move-back", "--json"]);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        let refusal = json(&out);
        assert_eq!(text(&refusal, &["code"]), "ws/in-use");
        holder_row(get(&refusal, &["details"]), program.pid);
        assert!(text(&refusal, &["message"]).contains("stays in the trash area"));
        same(&everything(&held), &before);
        assert_eq!(w.sb.record(&w.id), record);
        program.release();
    }
    w.moved_back();
}

/// The lock on the Git registration is held by a program: the tree is back, and
/// the output says that the lock is left and how to take it away.
#[test]
fn a_lock_that_stays_is_said_with_the_command_that_removes_it() {
    let w = World::new("back O'lock");
    w.quarantined();
    let registrations = w.sb.project().join(".git/worktrees");
    let admin = ws_sandbox::only_entry(&registrations);
    assert!(admin.join("locked").exists());
    let reads_alone = Hold::Open(GENERIC_READ, 1);
    let program = Holder::new(reads_alone, &admin.join("locked"));
    let done = w.moved_back();
    let note = text(&done, &["note"]).to_string();
    assert!(note.contains("still locked"), "{note}");
    program.release();
    let command = note.split('`').nth(1).unwrap();
    let out = pasted(&w.sb.0, command);
    assert_eq!(out.code, 0, "{command}: {}{}", out.stdout, out.stderr);
    assert!(!admin.join("locked").exists());
}

/// A name that PowerShell would read as something else, and a delete that was
/// stopped: the command in `ws list` finishes it, from any folder.
#[test]
fn a_stopped_delete_is_finished_as_the_list_says() {
    let w = World::new("back-list O'x");
    for name in ["@spread", "-dash"] {
        let out = w.sb.ckpt(&["ws", "new", name, "--detach", "--json"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let made = json(&out);
        let id = text(&made, &["workspace", "workspace_id"]).to_string();
        let path = text(&made, &["workspace", "path"]).to_string();
        write(Path::new(&path), "notes/todo.md", "work\n");
        let args = ["ws", "reclaim", name, "--yes"];
        let out = w.sb.ckpt_crash("ws-reclaim:mid-delete", &args);
        assert!(out.stdout.contains("mid-delete"), "{}", out.stdout);
        let listed = w.sb.ckpt(&["ws", "list"]).stdout;
        let finish = advised(&listed, "--yes");
        assert_eq!(finish.len(), 1, "{listed}");
        let out = pasted(&w.sb.0, finish[0]);
        assert_eq!(out.code, 0, "{}: {}{}", finish[0], out.stdout, out.stderr);
        assert_eq!(text(&w.sb.record(&id), &["state"]), "reclaimed", "{name}");
    }
}

/// Every command the stale reclaim prints, pasted into PowerShell in another
/// folder than the project's.
#[test]
fn what_it_says_to_run_runs_as_printed() {
    let w = World::new("back O'Brien x");
    let (_, doc) = stale(&w.sb, &["--dry-run", "--idle", "0s", "--released-only"]);
    let why = reasons(row(&doc, "alpha"))["stale/not-released"].clone();
    let release = advised(&why, "release");
    assert_eq!(release.len(), 1, "{why}");
    assert_eq!(pasted(&w.sb.0, release[0]).code, 0, "{why}");

    w.quarantined();
    let plain = w.reclaim(&["--yes"]);
    assert_eq!(plain.code, 1);
    let listed = w.sb.ckpt(&["ws", "list"]).stdout;
    for said in [&plain.stderr, &listed] {
        assert!(!said.contains("only ckpt on Linux"), "{said}");
        for refused in ["ws restore", "ws adopt", "ws save", "sudo", "mv ", "rm -"] {
            assert!(!said.contains(refused), "{refused}: {said}");
        }
    }
    let sweep = advised(&plain.stderr, "--stale");
    let back = advised(&plain.stderr, "--move-back");
    assert_eq!((sweep.len(), back.len()), (1, 1), "{}", plain.stderr);
    assert!(back[0].contains("O''Brien"), "{}", back[0]);
    let out = pasted(&w.sb.0, back[0]);
    assert_eq!(out.code, 0, "{}: {}{}", back[0], out.stdout, out.stderr);
    assert_eq!(w.state(), "ready");
    // The same from `ws list`, for a tree that is held.
    let held = w.quarantined();
    write(&held, "notes/todo.md", "changed\n");
    let (_, doc) = stale(&w.sb, &["--yes", "--purge-only"]);
    let message = text(action(&doc, "alpha").unwrap(), &["message"]).to_string();
    let listed = w.sb.ckpt(&["ws", "list"]).stdout;
    for said in [&message, &listed] {
        assert_eq!(advised(said, "--move-back").len(), 1, "{said}");
    }
    let out = pasted(&w.sb.0, advised(&listed, "--move-back")[0]);
    assert_eq!(out.code, 0, "{listed}: {}{}", out.stdout, out.stderr);
    assert_eq!(w.state(), "ready");
    // With another policy than it was saved under, a purge says how to go on.
    let held = w.quarantined();
    write(&held, ".ckptignore", "build/\nmore/\n");
    let purge = ["ws", "reclaim", "--stale", "--yes", "--purge-only"];
    let said = w.sb.ckpt(&purge).stdout;
    assert!(said.contains("ws/policy-changed"), "{said}");
    let (back, look) = (advised(&said, "--move-back"), advised(&said, "--dry-run"));
    assert_eq!((back.len(), look.len()), (1, 1), "{said}");
    let (_, doc) = stale(&w.sb, &["--yes", "--purge-only"]);
    let recover = text(action(&doc, "alpha").unwrap(), &["recover"]).to_string();
    assert!(said.contains(&recover), "{recover}");
    for command in [back[0], look[0]] {
        let out = pasted(&w.sb.0, command);
        assert_eq!(out.code, 0, "{command}: {}{}", out.stdout, out.stderr);
    }
    assert_eq!(w.state(), "ready");
    // A stream that keeps it from being taken: the named command looks.
    let stream = w.at("notes/todo.md:late");
    std::fs::write(&stream, "in no checkpoint\n").unwrap();
    let (_, doc) = stale(&w.sb, &["--dry-run", "--idle", "0s"]);
    let why = reasons(row(&doc, "alpha"))["ws/named-streams"].clone();
    let out = pasted(&w.sb.0, advised(&why, "--dry-run")[0]);
    assert_eq!(out.code, 0, "{why}: {}{}", out.stdout, out.stderr);
    std::fs::remove_file(&stream).unwrap();
    // And the sweep: the tree was used just now, so it stays.
    let out = pasted(&w.sb.0, sweep[0]);
    assert!(out.stdout.contains("stale/recent-change"), "{}", out.stdout);
    assert_eq!(w.state(), "ready");
}

/// A program that has the lock on the Git registration open and never answers
/// takes the time there was for the lock, not what is kept back for the record:
/// the tree is at its path, and the registry says so.
#[test]
fn a_lock_that_is_never_let_go_does_not_cost_the_record() {
    use checkpoint_fs::wait_limit::{within, Limits};
    use checkpoint_workspace::{reclaim, registry::Registry};
    let w = World::new("back-lock-leased");
    w.quarantined();
    let entry = ws_sandbox::only_entry(&w.sb.project().join(".git/worktrees"));
    let lock = entry.join("locked");
    let stuck = Holder::new(Hold::Lease(Lease::Batch, Break::Ignored), &lock);
    let registry = Registry::open(w.sb.store());
    let record = registry.resolve("alpha").unwrap();
    // As late in a command as it can be: one wait uses up all there is left.
    let limits = Limits {
        one: Duration::from_secs(8),
        all: Duration::from_secs(1),
    };
    let done = within(limits, || reclaim::move_back(&registry, record)).unwrap();
    assert!(w.tree.join("src/main.rs").exists());
    assert_eq!(w.state(), "ready");
    let note = done.note.expect("the lock is still there");
    stuck.release();
    let unlock = note.split('`').find(|part| part.starts_with("git -C"));
    let unlocked = pasted(&w.sb.0, unlock.expect("a command"));
    assert_eq!(unlocked.code, 0, "{}", unlocked.stderr);
    assert!(!lock.exists());
}

/// A folder above the workspace that was renamed in letter case only is the
/// same folder: a reclaim, a purge and a `--move-back` go on.
#[test]
fn a_parent_renamed_in_case_only_changes_nothing() {
    let w = World::new("back-case");
    let parent = w.tree.parent().unwrap().to_path_buf();
    let name = parent.file_name().unwrap().to_str().unwrap();
    let swap = |to: &str| {
        let now = std::fs::canonicalize(&parent).unwrap();
        std::fs::rename(now, parent.with_file_name(to)).unwrap();
        let real = std::fs::canonicalize(&parent).unwrap();
        assert_eq!(real.file_name().unwrap().to_str(), Some(to));
    };
    let upper = name.to_uppercase();
    assert_ne!(upper, name);
    let work = everything(&w.tree);
    // A `--move-back` that stopped before the record, then the rename.
    w.quarantined();
    let args = ["ws", "reclaim", "alpha", "--move-back"];
    let seam = "ws-reclaim:moved-back-record-unwritten";
    let killed = w.sb.ckpt_crash(seam, &args);
    assert!(killed.stdout.contains(seam), "{}", killed.stdout);
    swap(&upper);
    w.moved_back();
    // The rename, then quarantine, and the other way round, purge.
    w.quarantined();
    swap(name);
    w.moved_back();
    swap(&upper);
    w.finishes(&rescued_part(&work));
}
