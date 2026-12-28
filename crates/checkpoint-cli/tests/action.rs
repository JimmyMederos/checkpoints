//! Linux black-box drills. Each invocation starts with only an account and a
//! project path. No in-process handles or remembered checkpoint references.
#![cfg(target_os = "linux")]
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::JsonValue as Value;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use ws_sandbox::{get, git, json, text, Out, Sandbox};

fn command(s: &Sandbox) -> Command {
    let mut c = s.command(&["action"]);
    c.env("XDG_STATE_HOME", s.0.join("state"))
        .env("HOME", &s.0)
        .env_remove("CKPT_AGENT_SESSION");
    c
}
fn run(s: &Sandbox, args: &[&str]) -> Out {
    let o = command(s).arg("--json").args(args).output().unwrap();
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8(o.stdout).unwrap(),
        stderr: String::from_utf8(o.stderr).unwrap(),
    }
}
fn success(s: &Sandbox, args: &[&str]) -> Value {
    let out = run(s, args);
    assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
    json(&out)
}
fn refuses(s: &Sandbox, args: &[&str]) {
    let out = run(s, args);
    assert_ne!(out.code, 0, "{args:?}: {}", out.stdout);
}
fn list(s: &Sandbox) -> Vec<Value> {
    get(&success(s, &["history"]), &["actions"])
        .as_array()
        .unwrap()
        .to_vec()
}
fn select(s: &Sandbox, direction: &str, id: &str, paths: &[&str]) -> String {
    let mut args = vec![direction, id, "--"];
    args.extend(paths);
    let doc = success(s, &args);
    text(&doc, &["selection"]).to_string()
}

#[test]
fn reviewed_paths_keep_unrelated_edits_index_and_drafts_across_undo_redo() {
    let s = Sandbox::bare("action-files");
    let root = s.project();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("main.py"), "staged\n").unwrap();
    git(&root, &["add", "main.py"]);
    let index = fs::read(root.join(".git/index")).unwrap();
    fs::write(root.join("main.py"), "draft\n").unwrap();
    fs::write(root.join("test.ts"), "test\n").unwrap();
    fs::write(root.join("keep.go"), "original\n").unwrap();
    let out=run(&s,&["run","--task","parser","--","sh","-c","echo output; echo replacement > main.py; rm test.ts; echo new > '-a b'; echo edit > keep.go; exit 23"]);
    assert_eq!(out.code, 23, "{}", out.stdout);
    assert!(out.stderr.contains("output"));
    let row = json(&out);
    assert_eq!(get(&row, &["exit_code"]).as_int(), Some(23));
    let id = text(&row, &["id"]);
    let report = run(&s, &["diff", id, "--", "main.py"]);
    assert!(report.stdout.contains("replacement") && !report.stdout.contains("keep.go"));
    assert!(!run(&s, &["history"]).stdout.contains("echo output"));
    fs::write(root.join("keep.go"), "later human edit\n").unwrap();
    let preview = success(&s, &["undo", id]);
    assert_eq!(get(&preview, &["selection"]), &Value::Null);
    assert!(get(&preview, &["rows"])
        .as_array()
        .unwrap()
        .iter()
        .any(|r| text(r, &["path"]) == "keep.go" && text(r, &["state"]) == "conflict"));
    let files = ["main.py", "test.ts", "-a b"];
    let pick = select(&s, "undo", id, &files);
    refuses(&s, &["undo", id, "--pick", &pick, "--yes", "--", "main.py"]);
    refuses(&s, &["undo", id, "--pick", &pick, "--yes"]);
    refuses(&s, &["undo", id, "--yes", "--", "main.py"]);
    assert_eq!(fs::read(root.join("main.py")).unwrap(), b"replacement\n");
    let undo = [
        "undo", id, "--pick", &pick, "--yes", "--", "main.py", "test.ts", "-a b",
    ];
    success(&s, &undo);
    assert_eq!(fs::read(root.join("main.py")).unwrap(), b"draft\n");
    assert_eq!(fs::read(root.join("test.ts")).unwrap(), b"test\n");
    assert!(!root.join("-a b").exists());
    refuses(&s, &["redo", id, "--", "keep.go"]);
    let redo = select(&s, "redo", id, &files);
    success(
        &s,
        &[
            "redo", id, "--pick", &redo, "--yes", "--", "main.py", "test.ts", "-a b",
        ],
    );
    refuses(&s, &undo);
    assert_eq!(fs::read(root.join("main.py")).unwrap(), b"replacement\n");
    assert!(!root.join("test.ts").exists());
    assert_eq!(fs::read(root.join("-a b")).unwrap(), b"new\n");
    assert_eq!(
        fs::read(root.join("keep.go")).unwrap(),
        b"later human edit\n"
    );
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
}

#[test]
fn large_selected_removals_need_review_before_recording_undo_or_redo() {
    let names: Vec<_> = (0..11).map(|i| format!("file-{i}")).collect();
    let paths: Vec<_> = names.iter().map(String::as_str).collect();
    for direction in ["undo", "redo"] {
        let s = Sandbox::bare("action-removals");
        let root = s.project();
        let files = |create| {
            for path in &paths {
                if create {
                    fs::write(root.join(path), path).unwrap();
                } else {
                    fs::remove_file(root.join(path)).unwrap();
                }
            }
        };
        if direction == "redo" {
            files(true);
        }
        let row = success(&s, &["start"]);
        let id = text(&row, &["id"]);
        files(direction == "undo");
        success(&s, &["finish", id]);
        if direction == "redo" {
            let pick = select(&s, "undo", id, &paths);
            let mut undo = vec!["undo", id, "--pick", &pick, "--yes", "--"];
            undo.extend(&paths);
            success(&s, &undo);
        }
        fs::write(root.join("unrelated"), "draft").unwrap();
        let history = list(&s);
        let mut args = vec![direction, id, "--"];
        args.extend(&paths);
        let preview = success(&s, &args);
        assert_eq!(
            get(&preview, &["requires_confirm_unusual"]),
            &Value::Bool(true)
        );
        assert!(text(&preview, &["unusual_reason"]).contains("11 of the 11"));
        let human = command(&s).args(&args).output().unwrap();
        assert!(String::from_utf8_lossy(&human.stdout).contains("--yes --confirm-unusual --"));
        let pick = text(&preview, &["selection"]);
        let mut apply = vec![direction, id, "--pick", pick, "--yes", "--"];
        apply.extend(&paths);
        let rejected = run(&s, &apply);
        assert_ne!(rejected.code, 0);
        assert!(
            format!("{}{}", rejected.stderr, rejected.stdout).contains("action/unusual-delete-set")
        );
        assert_eq!(list(&s), history);
        assert!(paths.iter().all(|p| root.join(p).exists()));
        apply.insert(5, "--confirm-unusual");
        fs::write(root.join(paths[0]), "late edit").unwrap();
        refuses(&s, &apply);
        assert_eq!(list(&s), history);
        assert_eq!(fs::read(root.join(paths[0])).unwrap(), b"late edit");
        fs::write(root.join(paths[0]), paths[0]).unwrap();
        let applied = success(&s, &apply);
        assert_eq!(
            get(&applied, &["requires_confirm_unusual"]),
            &Value::Bool(false)
        );
        assert_eq!(get(&applied, &["unusual_reason"]), &Value::Null);
        assert_eq!(get(&applied, &["selection"]), &Value::Null);
        assert!(paths.iter().all(|p| !root.join(p).exists()));
        assert_eq!(fs::read(root.join("unrelated")).unwrap(), b"draft");
        assert_eq!(text(&list(&s)[0], &["state"]), "complete");
    }
}

#[test]
fn stale_selection_and_new_private_rule_refuse_without_writes() {
    let s = Sandbox::bare("action-stale");
    let file = s.project().join("draft");
    fs::write(&file, "one").unwrap();
    let row = success(&s, &["run", "--", "sh", "-c", "printf two > draft"]);
    let id = text(&row, &["id"]);
    let token = select(&s, "undo", id, &["draft"]);
    let apply = ["undo", id, "--pick", &token, "--yes", "--", "draft"];
    fs::write(&file, "three").unwrap();
    refuses(&s, &apply);
    assert_eq!(fs::read(&file).unwrap(), b"three");
    fs::write(&file, "two").unwrap();
    fs::write(s.project().join(".ckptignore"), "draft\n").unwrap();
    refuses(&s, &apply);
    assert_eq!(fs::read(&file).unwrap(), b"two");
}

#[test]
fn preview_is_read_only_and_private_names_are_absent_from_both_images() {
    let s = Sandbox::bare("action-private");
    let root = s.project();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join(".ckptignore"), "\u{feff}/private\n").unwrap();
    for name in ["sub/.env.local", "sub/key.pem", "private", ".env", ".npmrc"] {
        fs::write(root.join(name), "DUMMY-PRIVATE-CONTENT").unwrap();
    }
    fs::write(root.join("include"), "yes").unwrap();
    let preview = success(&s, &["preview"]);
    assert!(!s.0.join("state").exists());
    assert_eq!(get(&preview, &["included"]).as_array().unwrap().len(), 2);
    let row = success(&s, &["run", "--", "true"]);
    assert_eq!(text(&row, &["before"]), text(&row, &["after"]));
    for side in ["before", "after"] {
        let dest = s.0.join(side);
        success(
            &s,
            &[
                "recover",
                text(&row, &["id"]),
                side,
                "--into",
                dest.to_str().unwrap(),
            ],
        );
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 2);
        assert_eq!(fs::read(dest.join("include")).unwrap(), b"yes");
    }
    fs::write(root.join(".ckptignore"), b"p\0r\0").unwrap();
    refuses(&s, &["run", "--", "touch", "never"]);
    assert!(!root.join("never").exists());
}

#[test]
fn pending_and_failed_launch_never_masquerade_as_completed_actions() {
    let s = Sandbox::bare("action-pending");
    let first = success(&s, &["start"]);
    let id = text(&first, &["id"]);
    refuses(&s, &["start"]);
    refuses(&s, &["run", "--", "touch", "never"]);
    assert!(!s.project().join("never").exists());
    refuses(&s, &["finish", "wrong-id"]);
    fs::write(s.project().join("manual"), "added").unwrap();
    success(&s, &["finish", id]);
    refuses(&s, &["finish", id]);
    refuses(&s, &["run", "--", "./nonexistent-test-command"]);
    assert_eq!(text(&list(&s)[1], &["state"]), "abandoned");
    let out = run(&s, &["run", "--", "sh", "-c", "kill -TERM $$"]);
    assert_eq!(out.code, 143, "{} {}", out.stdout, out.stderr);
    let interrupted = json(&out);
    assert_eq!(text(&interrupted, &["state"]), "pending");
    let id = text(&interrupted, &["id"]);
    refuses(&s, &["abandon", id]);
    success(&s, &["abandon", id, "--yes"]);
    let out = run(
        &s,
        &["run", "--", "sh", "-c", "echo 'manual' > .ckptignore"],
    );
    assert_eq!(out.code, 3);
    assert_eq!(text(&json(&out), &["pending_reason"]), "action/policy");
    assert_eq!(text(&list(&s)[3], &["state"]), "pending");
}

#[test]
fn claude_hooks_pair_by_session_and_call_never_pass_a_permission_decision() {
    let s = Sandbox::bare("action-hook");
    let root = s.project();
    let hook = |event: &str, session: &str, id: &str, file: &str, code: i32| {
        let mut child = command(&s)
            .args(["hook", "--root", root.to_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Extra host metadata is ordinary JSON, separate from the receipt.
        let payload = format!(
            r#"{{"session_id":"{session}","hook_event_name":"{event}","tool_name":"Write","tool_use_id":"{id}","tool_input":{{"file_path":"{}/{file}","content":"sensitive-input"}},"metadata":{{"elapsed_ms":2.75}}}}"#,
            root.display()
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        assert!(output.stdout.is_empty());
        String::from_utf8(output.stderr).unwrap()
    };
    hook("PreToolUse", "session1", "id1", ".env", 2);
    hook("PreToolUse", "session1", "id1", "../escape", 2);
    hook("PreToolUse", "session1", "id1", ".git/config", 2);
    refuses(&s, &["start", "--path", ".env"]);
    assert!(!s.0.join("state").exists());
    hook("PreToolUse", "session1", "id1", "app.rs", 0);
    hook("PreToolUse", "session1", "id2", "second", 2);
    hook("PostToolUse", "session1", "id2", "app.rs", 2);
    hook("PostToolUse", "session2", "id1", "app.rs", 2);
    hook("PostToolUse", "session1", "id1", "other.rs", 2);
    fs::write(root.join("app.rs"), "new").unwrap();
    hook("PostToolUse", "session1", "id1", "app.rs", 0);
    hook("PostToolUse", "session1", "id1", "app.rs", 2);
    hook("PreToolUse", "session1", "id2", "app.rs", 0);
    hook("PostToolUseFailure", "session1", "id2", "app.rs", 0);
    let actions = list(&s);
    assert_eq!(actions.len(), 2);
    assert!(actions.iter().all(|a| text(a, &["state"]) == "complete"));
    let history = run(&s, &["history"]).stdout;
    assert!(!history.contains("sensitive-input") && !history.contains("elapsed_ms"));
    let out = command(&s).arg("history").output().unwrap();
    let lines = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success() && !lines.contains("sensitive-input"));
    assert_eq!(lines.matches(r#""Write"  target "app.rs""#).count(), 2);
    // A missing receipt can mean concurrent setup or interrupted publication.
    // Neither case authorizes replacing the history or printing tool input.
    let saved = success(&s, &["history"]);
    let receipt = std::path::Path::new(text(&saved, &["store"]))
        .parent()
        .unwrap()
        .join("actions.json");
    let kept = receipt.with_extension("saved");
    fs::rename(&receipt, &kept).unwrap();
    let error = hook("PreToolUse", "session1", "id3", "app.rs", 2);
    assert!(error.contains("action/receipt-missing") && error.contains("First setup"));
    assert!(!error.contains("sensitive-input") && !receipt.exists());
    fs::rename(kept, receipt).unwrap();
    assert_eq!(list(&s), actions);
}

#[test]
fn a_nested_repository_blocks_launch_before_it_can_lose_metadata() {
    let s = Sandbox::bare("action-nested");
    let sub = s.project().join("vendor/lib");
    fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "-q", "-b", "main"]);
    let preview = run(&s, &["preview"]);
    assert_eq!(preview.code, 3);
    assert!(preview.stdout.contains("nested repository"));
    refuses(&s, &["run", "--", "touch", "never"]);
    assert!(!s.project().join("never").exists());
    assert!(sub.join(".git/HEAD").exists());
}

#[test]
fn edits_outside_a_declared_tool_path_are_visible_but_cannot_be_applied() {
    let s = Sandbox::bare("action-tool");
    let row = success(&s, &["start", "--path", "a"]);
    let id = text(&row, &["id"]);
    fs::write(s.project().join("a"), "tool").unwrap();
    fs::write(s.project().join("b"), "person").unwrap();
    success(&s, &["finish", id]);
    let other = success(&s, &["undo", id, "--", "b"]);
    assert_eq!(get(&other, &["selection"]), &Value::Null);
    assert_eq!(
        text(&get(&other, &["rows"]).as_array().unwrap()[0], &["state"]),
        "outside"
    );
    let token = select(&s, "undo", id, &["a"]);
    success(&s, &["undo", id, "--pick", &token, "--yes", "--", "a"]);
    assert_eq!(fs::read(s.project().join("b")).unwrap(), b"person");
    let out = command(&s).arg("history").output().unwrap();
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains(r#"target "a"  undone 1"#));
}

#[test]
fn a_kill_while_replacing_the_receipt_keeps_the_old_history_and_recovery() {
    let s = Sandbox::bare("action-receipt");
    fs::write(s.project().join("draft"), "original").unwrap();
    let row = success(&s, &["start"]);
    let id = text(&row, &["id"]);
    fs::write(s.project().join("draft"), "edited").unwrap();
    let point = "action:receipt-staged";
    let out = command(&s)
        .args(["finish", id])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", point)
        .output()
        .unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stdout).contains(point));
    assert_eq!(list(&s), vec![row.clone()]);
    success(&s, &["recover", id, "before", "--into", "../saved"]);
    assert_eq!(fs::read(s.0.join("saved/draft")).unwrap(), b"original");
    assert_eq!(text(&success(&s, &["finish", id]), &["state"]), "complete");
    assert_eq!(fs::read(s.project().join("draft")).unwrap(), b"edited");
}

#[test]
fn interrupted_reversal_is_durable_and_can_be_reconciled_without_rewriting_files() {
    for point in [
        "action:applied-receipt-pending",
        "restore:deletes-done-writes-pending",
    ] {
        let s = Sandbox::bare("action-crash");
        let file = s.project().join("draft");
        fs::write(&file, "before").unwrap();
        let row = success(
            &s,
            &[
                "run",
                "--",
                "sh",
                "-c",
                "printf after > draft; printf new > created",
            ],
        );
        let id = text(&row, &["id"]);
        let token = select(&s, "undo", id, &["draft", "created"]);
        let undo = [
            "undo", id, "--pick", &token, "--yes", "--", "draft", "created",
        ];
        let out = command(&s)
            .args(undo)
            .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", point)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(point),
            "{point} {out:?}"
        );
        assert_eq!(text(&list(&s)[0], &["state"]), "reversing");
        refuses(&s, &["start"]);
        assert!(!s.project().join("created").exists());
        if point.starts_with("restore:") {
            refuses(&s, &["finish", id]);
            let info = success(&s, &["history"]);
            let store = text(&info, &["store"]);
            let abort = s
                .command(&["restore-files", "--store", store, "--abort", "--yes"])
                .output()
                .unwrap();
            assert!(abort.status.success(), "{abort:?}");
            assert_eq!(fs::read(s.project().join("created")).unwrap(), b"new");
            assert_eq!(fs::read(&file).unwrap(), b"after");
            success(&s, &["finish", id]);
            refuses(&s, &undo);
        } else {
            assert_eq!(fs::read(&file).unwrap(), b"before");
            success(&s, &["finish", id]);
            let pick = select(&s, "redo", id, &["draft", "created"]);
            success(
                &s,
                &[
                    "redo", id, "--pick", &pick, "--yes", "--", "draft", "created",
                ],
            );
            assert_eq!(fs::read(&file).unwrap(), b"after");
        }
    }
}

#[test]
fn linked_checkout_inherits_primary_privacy_rules_and_invalid_text_blocks_a_new_run() {
    let s = Sandbox::bare("action-linked");
    let root = s.project();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join("code"), "initial").unwrap();
    git(&root, &["add", "code"]);
    git(&root, &["commit", "-qm", "init"]);
    let other = s.0.join("linked");
    git(
        &root,
        &[
            "worktree",
            "add",
            "--detach",
            other.to_str().unwrap(),
            "HEAD",
        ],
    );
    fs::write(root.join(".ckptignore"), "private\n").unwrap();
    fs::write(other.join("private"), "dummy").unwrap();
    let path = other.to_str().unwrap();
    let preview = success(&s, &["preview", "--root", path]);
    assert_eq!(text(&preview, &["source"]), "primary");
    assert_eq!(
        get(&preview, &["included"]).as_array().unwrap(),
        &[Value::from("code")]
    );
    fs::write(root.join(".ckptignore"), b"\xff\xfe\0").unwrap();
    refuses(&s, &["run", "--root", path, "--", "touch", "unsafe"]);
    assert!(!other.join("unsafe").exists());
}
