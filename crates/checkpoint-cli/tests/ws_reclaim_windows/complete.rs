//! What a reclaim removes, what it leaves, and the way back.

use super::*;

const SID_OF_SYSTEM: &str = "S-1-5-18";

/// PowerShell, as the person who pastes an advised command has it.
fn powershell(dir: &Path, script: &str) -> Out {
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .current_dir(dir)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .unwrap();
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The whole way round: reclaim, then get the files back with the very
/// command the output gives, in a new folder, and compare every byte. (What `ws
/// restore` brings back is tested in `ws_restore_windows.rs`.) The store
/// and the folder have an apostrophe and a space in their paths, as under
/// `C:\Users\O'Brien`.
#[test]
fn the_files_come_back_with_the_command_the_output_gives() {
    let w = World::new("O'Brien x");
    // Bytes that are no text, a read-only file, a name with a space, an
    // empty file, and a path longer than 260 characters.
    let bytes: Vec<u8> = (0..70_000_u32).map(|n| (n * 7 % 251) as u8).collect();
    std::fs::write(w.at("notes/some data.bin"), &bytes).unwrap();
    std::fs::write(w.at("notes/empty"), b"").unwrap();
    write(&w.tree, "notes/fixed.txt", "read-only\n");
    let mut mode = std::fs::metadata(w.at("notes/fixed.txt"))
        .unwrap()
        .permissions();
    mode.set_readonly(true);
    std::fs::set_permissions(w.at("notes/fixed.txt"), mode).unwrap();
    let long = verbatim(&w.at("notes"))
        .join("long-".repeat(30))
        .join("er-".repeat(40));
    std::fs::create_dir_all(&long).unwrap();
    std::fs::write(long.join("deep.txt"), "far down\n").unwrap();
    let before = everything(&w.tree);

    let out = w.reclaim(&["--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!w.tree.exists() && !w.trash().exists());
    assert_eq!(w.state(), "reclaimed");
    for wrong in ["--stale", "--move-back"] {
        assert!(!out.stdout.contains(wrong), "{wrong}: {}", out.stdout);
    }
    // The first way back that it names is the whole workspace.
    let whole = out
        .stdout
        .split("ckpt ws restore ")
        .nth(1)
        .and_then(|rest| rest.split(" --dry-run").next())
        .unwrap_or_else(|| panic!("no `ws restore` in:\n{}", out.stdout));
    let whole = format!("ckpt ws restore {whole} --dry-run");
    let ckpt = format!("& '{}'", ws_sandbox::BIN.replace('\'', "''"));
    let script = whole.replacen("ckpt", &ckpt, 1);
    let plan = powershell(&w.sb.0, &format!("{script}; exit $LASTEXITCODE"));
    assert_eq!(plan.code, 0, "{whole}: {}{}", plan.stdout, plan.stderr);

    let command = out
        .stdout
        .split('`')
        .find(|part| part.starts_with("ckpt restore-files "))
        .unwrap_or_else(|| panic!("no way back in:\n{}", out.stdout));
    assert!(command.contains("O''Brien x"), "{command}");
    let target = w.sb.0.join("came back");
    std::fs::create_dir(&target).unwrap();
    // As the person fills it in, between the quotes that are there.
    let filled = target.to_str().unwrap().replace('\'', "''");
    assert!(command.contains("'<empty dir>'"), "{command}");
    // It is for PowerShell alone, and says so right beside it.
    assert!(
        out.stdout
            .contains(&format!("`{command}` in PowerShell (never in cmd.exe)")),
        "{}",
        out.stdout
    );
    let pasted_as = |command: &str, filled: &str| {
        let ckpt = format!("& '{}'", ws_sandbox::BIN.replace('\'', "''"));
        let command = command
            .replacen("ckpt", &ckpt, 1)
            .replace("<empty dir>", filled);
        // From another folder than the project's: the command names the store.
        powershell(&w.sb.0, &format!("{command}; exit $LASTEXITCODE"))
    };
    let pasted = |command: &str| pasted_as(command, &filled);
    // Completion ends a folder with a `\`, and PowerShell 5.1 then passes the
    // rest of the line as part of the path: refused, whatever comes after it.
    for rest in ["--dry-run", "--yes"] {
        let command = command.replace("--dry-run", rest);
        let out = pasted_as(&command, &format!("{filled}\\"));
        assert_eq!(out.code, 2, "{command}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("without the last \\"),
            "{command}: {}",
            out.stderr
        );
        assert!(everything(&target).is_empty(), "{command} wrote something");
    }
    let preview = pasted(command);
    assert_eq!(
        preview.code, 0,
        "{command}: {}{}",
        preview.stdout, preview.stderr
    );
    assert!(everything(&target).is_empty(), "a dry run wrote something");
    let back = pasted(&command.replace("--dry-run", "--yes"));
    assert_eq!(back.code, 0, "{command}: {}{}", back.stdout, back.stderr);

    let files = |tree: &BTreeMap<String, Entry>| -> Vec<(String, Vec<u8>)> {
        tree.iter()
            .filter(|(path, entry)| entry.0 == "file" && !path.starts_with("build/"))
            .filter(|(path, _)| !path.starts_with(".git") && *path != ".checkpoint-workspace")
            .map(|(path, entry)| (path.clone(), entry.3.clone()))
            .collect()
    };
    let (came, went) = (files(&everything(&target)), files(&before));
    assert!(went.iter().any(|(path, _)| path.ends_with("deep.txt")));
    assert_eq!(came, went);

    // `ws list --all` and a second reclaim still lead to it.
    let again = w.reclaim(&["--yes"]);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert!(again.stdout.contains("ws restore"), "{}", again.stdout);
}

/// The ignored part of a tree as build tools leave it on Windows. Every link
/// in it goes as a link; what it leads to, and the other name of a hard link,
/// stay as they are.
#[test]
fn links_go_as_links_and_what_is_outside_stays() {
    let w = World::new("complete-links");
    let outside = w.sb.0.join("outside");
    write(&outside, "keep.txt", "not the workspace's\n");
    write(&outside, "below/keep.txt", "nor this\n");
    write(&outside, "twin.txt", "one file, two names\n");
    let build = w.at("build");
    ws_sandbox::link_dir(&outside, &build.join("junction"));
    ws_sandbox::link_dir(&w.sb.0.join("nowhere"), &build.join("dangling"));
    // A symbolic link needs elevation or Developer Mode; the suites have it.
    let elevated = std::os::windows::fs::symlink_dir(&outside, build.join("dir-link")).is_ok();
    if elevated {
        let file = outside.join("keep.txt");
        std::os::windows::fs::symlink_file(file, build.join("file-link")).unwrap();
    } else {
        eprintln!("SKIP-LOUD: no right to make symbolic links; that leg did not run");
    }
    std::fs::hard_link(outside.join("twin.txt"), build.join("twin.txt")).unwrap();
    // Names only the kernel takes, deep paths, read-only and hidden files.
    std::fs::write(verbatim(&build.join("CON")), "c").unwrap();
    std::fs::write(verbatim(&build.join("trail.")), "t").unwrap();
    let odd = verbatim(&build.join("d.")).join("long-".repeat(40));
    std::fs::create_dir_all(&odd).unwrap();
    std::fs::write(odd.join("x ".repeat(20) + "end"), "x").unwrap();
    run("attrib", &[&"+R", &"+H", &"+S", &build.join("out.bin")]);
    let before_outside = everything(&outside);
    let before = everything(&w.tree);

    let plan = w.reclaim(&["--dry-run"]);
    assert_eq!(plan.code, 0, "{}{}", plan.stdout, plan.stderr);
    w.finishes(&before);
    same(&everything(&outside), &before_outside);
    assert!(!w.sb.0.join("nowhere").exists());
}

/// Streams are in no checkpoint: the plan says how many files have one, and
/// which, before `--yes`, and the record keeps it. The mark of a download
/// (`Zone.Identifier`) is not somebody's data and is not counted.
#[test]
fn named_streams_are_counted_before_they_go() {
    let w = World::new("complete-streams");
    let plan = w.reclaim(&["--dry-run"]);
    assert!(
        !plan.stdout.contains("named data streams"),
        "{}",
        plan.stdout
    );
    let marked = w.at("notes/todo.md:Zone.Identifier");
    std::fs::write(marked, "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
    let plan = json(&w.reclaim(&["--dry-run", "--json"]));
    assert_eq!(ws_sandbox::int(&plan, &["named_streams", "entries"]), 0);

    std::fs::write(w.at("notes/todo.md:summary"), "mine\n").unwrap();
    std::fs::write(w.at("notes/deep:folder-note"), "mine too\n").unwrap();
    std::fs::write(w.at("build/out.bin:tag"), "x").unwrap();
    let before = everything(&w.tree);
    let human = w.reclaim(&["--dry-run"]);
    assert_eq!(human.code, 0, "{}{}", human.stdout, human.stderr);
    assert!(
        human.stdout.contains("3 entries carry named data streams")
            && human.stdout.contains("notes/todo.md (summary)")
            && human.stdout.contains("notes/deep (folder-note)"),
        "{}",
        human.stdout
    );
    let plan = json(&w.reclaim(&["--dry-run", "--json"]));
    assert_eq!(ws_sandbox::int(&plan, &["named_streams", "entries"]), 3);
    let sample = get(&plan, &["named_streams", "sample"]).as_array().unwrap();
    assert_eq!(sample.len(), 3);
    assert_eq!(text(&sample[0], &["path"]), "build/out.bin");

    w.finishes(&before);
    let record = w.sb.record(&w.id);
    let note = text(&record, &["reclaim", "note"]);
    assert!(
        note.contains("3 entries carry named data streams"),
        "{note}"
    );
    let listed = w.reclaim(&["--yes"]);
    assert_eq!(listed.code, 0);
}

const STREAMS_CHANGED: &str = "ws/streams-changed";

fn add_stream(to: &Path) {
    std::fs::write(format!("{}:late", to.display()), "written since\n").unwrap();
}

/// No checkpoint holds a stream, so one that was added after the plan told
/// what goes is not deleted without a word: the tree is back in its place, and
/// a run whose plan tells it goes on.
#[test]
fn a_stream_added_after_the_plan_brings_the_tree_back() {
    // Nothing told; something told that is no longer all; and as many as were
    // told, but not the same.
    for (told, stays) in [(false, false), (true, true), (true, false)] {
        let w = World::new("complete-late-stream");
        let old = w.at("build/sub/lib.o:old");
        if told {
            std::fs::write(&old, "mine\n").unwrap();
        }
        let out = w.paused("ws-reclaim:intent-recorded-before-rename", &[], || {
            if told && !stays {
                std::fs::remove_file(&old).unwrap();
            }
            add_stream(&w.at("build/out.bin"));
        });
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        let refusal = json(&out);
        assert_eq!(text(&refusal, &["code"]), STREAMS_CHANGED);
        let message = text(&refusal, &["message"]);
        assert!(message.contains("build/out.bin (late)"), "{message}");
        let before = everything(&w.tree);
        w.untouched(&before);
        let late = std::fs::read_to_string(w.at("build/out.bin:late")).unwrap();
        assert_eq!(late, "written since\n");
        let plan = w.reclaim(&["--dry-run"]);
        assert!(plan.stdout.contains("build/out.bin (late)"));
        w.finishes(&before);
    }
}

/// One that comes after the last look goes with its file, and the output, the
/// JSON and the record all say how many really did.
#[test]
fn the_report_counts_the_streams_that_were_really_deleted() {
    for flags in [&["--yes"][..], &["--yes", "--json"]] {
        let w = World::new("complete-counted");
        std::fs::write(w.at("notes/todo.md:summary"), "mine\n").unwrap();
        let seam = "ws-reclaim:deleting-recorded-before-delete";
        let out = w.paused_with(flags, seam, &[], || {
            add_stream(&w.trashed().join("build/out.bin"));
        });
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let said = "2 entries were deleted with named data streams";
        if flags.contains(&"--json") {
            let count = ws_sandbox::int(&json(&out), &["named_streams_deleted"]);
            assert_eq!(count, 2, "{}", out.stdout);
        } else {
            assert!(out.stdout.contains(said), "{}", out.stdout);
        }
        let record = w.sb.record(&w.id);
        let note = text(&record, &["reclaim", "note"]);
        assert!(note.contains(said), "{note}");
    }
}

/// A run that was stopped goes on only with the streams that were told.
#[test]
fn a_stream_added_to_a_stopped_reclaim_is_told_before_it_goes_on() {
    let w = World::new("complete-stopped-stream");
    let before = everything(&w.tree);
    w.killed("ws-reclaim:deleting-recorded-nothing-deleted");
    add_stream(&w.trashed().join("build/out.bin"));
    let out = w.reclaim(&["--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let refusal = json(&out);
    assert_eq!(text(&refusal, &["code"]), STREAMS_CHANGED);
    let message = text(&refusal, &["message"]);
    assert!(message.contains("build/out.bin (late)"), "{message}");
    if !w.tree.exists() {
        // It stays in the trash, whole, and the next run takes it as told.
        let trashed = w.trashed();
        assert!(message.contains(trashed.to_str().unwrap()), "{message}");
        assert!(trashed.join("build/out.bin:late").exists());
    }
    w.finishes(&before);

    // With the streams it was told of, one that had begun just goes on, and
    // does not claim to know what the killed run deleted.
    let w = World::new("complete-stopped-told");
    // Whichever file went first, it had one.
    for (path, entry) in everything(&w.tree) {
        if entry.0 == "file" {
            std::fs::write(w.at(&format!("{path}:old")), "mine\n").unwrap();
        }
    }
    let before = everything(&w.tree);
    let files = before.values().filter(|entry| entry.0 == "file").count() as i64;
    w.killed("ws-reclaim:mid-delete");
    assert!(everything(&w.trashed()).len() < before.len());
    let out = w.reclaim(&["--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let done = json(&out);
    let count = ws_sandbox::int(&done, &["named_streams_deleted"]);
    assert!((1..files).contains(&count), "{count} of {files}");
    let least = get(&done, &["named_streams_deleted_at_least"]);
    assert_eq!(least, &JsonValue::Bool(true));
    let note = text(&done, &["note"]);
    assert!(
        note.contains(&format!("at least {count} entr")) && note.contains("before the delete, "),
        "{note}"
    );
    w.rescue_holds(&before);
}

/// One has gone with its file, and another came on a file that is left: as
/// many as were told, or fewer, and still not the ones that were told.
#[test]
fn a_stream_added_after_the_delete_began_is_told_before_it_goes_on() {
    let w = World::new("complete-swapped-stream");
    for (path, entry) in everything(&w.tree) {
        if entry.0 == "file" {
            std::fs::write(w.at(&format!("{path}:old")), "mine\n").unwrap();
        }
    }
    let before = everything(&w.tree);
    w.killed("ws-reclaim:mid-delete");
    let left = everything(&w.trashed());
    let mut files = left.iter().filter(|(_, entry)| entry.0 == "file");
    let (path, _) = files.next().unwrap();
    std::fs::remove_file(w.trashed().join(format!("{path}:old"))).unwrap();
    add_stream(&w.trashed().join(path));
    let left = everything(&w.trashed());
    let out = w.reclaim(&["--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let refusal = json(&out);
    assert_eq!(text(&refusal, &["code"]), STREAMS_CHANGED);
    let trashed = w.trashed();
    let message = text(&refusal, &["message"]);
    assert!(message.contains(trashed.to_str().unwrap()), "{message}");
    same(&everything(&trashed), &left);
    assert!(trashed.join(format!("{path}:late")).exists());
    w.finishes(&before);
}

/// A run that a program stopped says how many it had deleted, so the one that
/// finishes gives the number of both.
#[test]
fn the_count_of_streams_goes_on_after_a_run_that_stopped() {
    let w = World::new("complete-summed");
    super::in_use::dll(&w.at("build/lib.dll"));
    for (path, entry) in everything(&w.tree) {
        if entry.0 == "file" {
            std::fs::write(w.at(&format!("{path}:old")), "mine\n").unwrap();
        }
    }
    let before = everything(&w.tree);
    let files = before.values().filter(|entry| entry.0 == "file").count() as i64;
    let mut program = None;
    let out = w.paused("ws-reclaim:deleting-recorded-before-delete", &[], || {
        let lib = w.trashed().join("build/lib.dll");
        program = Some(super::holder::Holder::new(super::holder::Hold::Load, &lib));
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let left = everything(&w.trashed());
    let left = left.values().filter(|entry| entry.0 == "file").count() as i64;
    let record = w.sb.record(&w.id);
    let counted = ws_sandbox::int(&record, &["reclaim", "streams", "deleted"]);
    assert_eq!(counted, files - left);
    program.unwrap().release();
    let out = w.reclaim(&["--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let done = json(&out);
    let count = ws_sandbox::int(&done, &["named_streams_deleted"]);
    assert_eq!(count, files, "{}", out.stdout);
    let least = get(&done, &["named_streams_deleted_at_least"]);
    assert_eq!(least, &JsonValue::Bool(false));
    w.rescue_holds(&before);
}

/// Who may use `path`, as SIDs.
fn allowed(path: &Path) -> Vec<String> {
    let script = format!(
        "(Get-Acl -LiteralPath '{}').GetAccessRules($true, $true, \
         [System.Security.Principal.SecurityIdentifier]) | ForEach-Object {{ \
         \"$($_.AccessControlType) $($_.IdentityReference.Value)\" }}",
        path.to_str().unwrap().replace('\'', "''")
    );
    let out = powershell(path, &script);
    assert_eq!(out.code, 0, "{}", out.stderr);
    out.stdout
        .lines()
        .map(|line| line.trim().to_string())
        .collect()
}

fn me() -> String {
    let script = "[System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value";
    powershell(&std::env::temp_dir(), script)
        .stdout
        .trim()
        .to_string()
}

/// A workspace of an older ckpt, whose folder has its parent's access list
/// (every one made before private staging, and every adopted one): it is
/// reclaimed like any other, and the trash it goes through is this user's and
/// SYSTEM's alone.
#[test]
fn an_older_workspace_goes_through_a_private_trash() {
    let sb = Sandbox::new("complete-older");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let w = World { sb, tree, id };
    let mine = [format!("Allow {}", me()), format!("Allow {SID_OF_SYSTEM}")];
    assert!(
        allowed(&w.tree).iter().any(|who| !mine.contains(who)),
        "this folder is private already, so the test shows nothing"
    );
    let before = everything(&w.tree);
    let mut seen = Vec::new();
    let out = w.paused("ws-reclaim:deleting-recorded-before-delete", &[], || {
        seen = allowed(&w.trash());
        same(&everything(&w.trashed()), &before);
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    seen.sort();
    let mut mine = mine.to_vec();
    mine.sort();
    // Run as SYSTEM, they are one.
    mine.dedup();
    assert_eq!(seen, mine);
    assert_eq!(w.state(), "reclaimed");
    assert!(!w.tree.exists() && !w.trash().exists());
    let came: Vec<(String, String)> = w.sb.restored(&w.id, &w.sb.0.join("back"));
    assert!(came
        .iter()
        .any(|(path, text)| { path == "docs/notes.md" && text == "uncommitted thoughts\n" }));
}

/// Two workspaces in one folder share the trash: the first to finish leaves
/// the other's tree, and the folder, alone.
#[test]
fn a_private_trash_with_another_tree_in_it_is_used_and_kept() {
    let sb = Sandbox::new("complete-shared");
    let (one, two) = (sb.tree("alpha"), sb.tree("beta"));
    let (first, second) = (sb.adopt(&one), sb.adopt(&two));
    let out = sb.ckpt_crash(
        "ws-reclaim:renamed-to-trash-unverified",
        &["ws", "reclaim", "beta", "--yes"],
    );
    assert!(out.stdout.contains("CRASH-POINT"), "{}", out.stdout);
    let held = trash_of(&sb.ws_dir());
    let before = everything(&held);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&first), &["state"]), "reclaimed");
    same(&everything(&held), &before);
    let out = sb.ckpt(&["ws", "reclaim", "beta", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&second), &["state"]), "reclaimed");
    assert!(!sb.ws_dir().join(".ckpt-trash").exists());
}

/// The workspace's worktree registration goes from the project's repository,
/// and nothing else of it does.
#[test]
fn the_worktree_registration_goes_and_the_project_stays() {
    let w = World::new("complete-worktree");
    let project = w.sb.project();
    let registered = project.join(".git/worktrees");
    assert_eq!(std::fs::read_dir(&registered).unwrap().count(), 1);
    let other = w.sb.ckpt(&["ws", "new", "beta", "--json"]);
    assert_eq!(other.code, 0, "{}{}", other.stdout, other.stderr);
    let beta = PathBuf::from(text(&json(&other), &["workspace", "path"]));
    let work = everything(&w.tree);
    let (kept, sources) = (everything(&beta), everything(&project.join("src")));
    w.finishes(&work);
    let listing = git(&project, &["worktree", "list", "--porcelain"]);
    assert_eq!(
        std::fs::read_dir(&registered).unwrap().count(),
        1,
        "{listing}"
    );
    assert!(!listing.contains("prunable"), "{listing}");
    same(&everything(&beta), &kept);
    same(&everything(&project.join("src")), &sources);
    git(&project, &["fsck", "--no-progress"]);
}
