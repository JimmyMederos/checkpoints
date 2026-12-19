//! A recycle under the auto-detected policy: with no `.ckptignore` anywhere,
//! only what git ignores AND carries a toolchain fingerprint is carried
//! forward unsaved; everything else git ignores is rescued and removed.

use super::*;

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
    # This file is a cache directory tag created by cargo.\n";

/// A project with no `.ckptignore`, whose released `agent-1` holds detected
/// build output (`target/` with its tag, `node_modules/` beside
/// `package.json`) and git-ignored files with no fingerprint.
fn detected(tag: &str) -> (World, String, PathBuf) {
    let w = World::new(tag);
    let proj = w.proj();
    write(
        &proj,
        ".gitignore",
        "target/\nnode_modules/\n.env\nbuild/\n",
    );
    write(&proj, "package.json", "{}\n");
    as_committed(&w);
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c1"]);
    let c1 = head(&w, "HEAD");
    assert!(!proj.join(".ckptignore").exists(), "no starter file here");
    let out = ck(&w, &["save", "-m", "project"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);

    ok(&w, &["ws", "new", "agent-1", "--rev", &c1, "--no-sync"]);
    let ws = w.ws("agent-1");
    write(&ws, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&ws, "target/debug/app", "binary\n");
    write(
        &ws,
        "node_modules/left-pad/index.js",
        "module.exports = 1;\n",
    );
    write(&ws, ".env", "SECRET=hunter2\n");
    write(&ws, "build/report.md", "hand-written, no fingerprint\n");
    let out = ck(&w, &["ws", "release", "agent-1"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    (w, c1, ws)
}

/// What a recycle says it carried: the detected roots only, counted by
/// name, and (on Linux, where the names are not stat-ed) no size.
fn carried_is_the_detected_output(doc: &checkpoint_format::JsonValue) {
    let roots: Vec<String> = get(doc, &["carried", "roots"])
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap().trim_matches('/').to_string())
        .collect();
    assert_eq!(roots, ["node_modules", "target"], "{doc:?}");
    let files = get(doc, &["carried", "files"]).as_int().unwrap();
    let bytes = get(doc, &["carried", "bytes"]);
    if cfg!(target_os = "linux") {
        assert_eq!(files, 3, "{doc:?}");
        assert!(bytes.is_null(), "{doc:?}");
    } else {
        assert!(files >= 3, "{doc:?}");
        assert!(bytes.as_int().is_some_and(|b| b > 0), "{doc:?}");
    }
}

#[test]
fn recycling_carries_forward_only_detected_build_output() {
    if !sudo_ok("recycling_carries_forward_only_detected_build_output") {
        return;
    }
    let (w, c1, ws) = detected("recycle-auto");
    let built = identity(&ws.join("target/debug/app"));
    let module = identity(&ws.join("node_modules/left-pad/index.js"));

    let plan = ck(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--sudo-scan",
            "--rev",
            &c1,
            "--dry-run",
        ],
    );
    assert_eq!(plan.code, 0, "{}{}", plan.stdout, plan.stderr);
    assert!(
        plan.stdout
            .contains("policy: auto-detected build output (2 roots; "),
        "{}",
        plan.stdout
    );
    assert!(
        plan.stdout.contains("/target  (CACHEDIR.TAG)"),
        "{}",
        plan.stdout
    );

    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--sudo-scan",
            "--rev",
            &c1,
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled", "{doc:?}");
    carried_is_the_detected_output(&doc);
    // Warm: the detected output is the very same files.
    assert_eq!(identity(&ws.join("target/debug/app")), built);
    assert_eq!(identity(&ws.join("node_modules/left-pad/index.js")), module);
    // What git ignores without a fingerprint was not carried forward.
    assert!(!ws.join(".env").exists());
    assert!(!ws.join("build").exists());

    let old = w
        .records()
        .into_iter()
        .find(|r| text(r, &["name"]) == "agent-1")
        .unwrap();
    let back = w.base.join("agent-1-back");
    let id = text(&old, &["workspace_id"]).to_string();
    let out = ck(
        &w,
        &[
            "ws",
            "restore",
            &id,
            "--to",
            back.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join(".env")).unwrap(),
        "SECRET=hunter2\n"
    );
    assert_eq!(
        fs::read_to_string(back.join("build/report.md")).unwrap(),
        "hand-written, no fingerprint\n"
    );
    assert!(!back.join("target").exists(), "build output is not rescued");
    assert!(!back.join("node_modules").exists());
}

/// Interrupted in the clearing under the detected policy, `--continue` reads
/// the policy back from the rescue and finishes: the detected output is still
/// carried (a file built meanwhile included), a note written meanwhile is
/// saved as one more rescue checkpoint before it is removed.
#[test]
fn an_interrupted_recycle_of_detected_output_continues() {
    if !sudo_ok("an_interrupted_recycle_of_detected_output_continues") {
        return;
    }
    let (w, _c1, ws) = detected("recycle-auto-resume");
    let proj = w.proj();
    write(&proj, "src/lib.rs", "pub fn c2() {}\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c2"]);
    let c2 = head(&w, "HEAD");
    let built = identity(&ws.join("target/debug/app"));
    let seam = "ws-recycle:mid-clear";
    let out = w.ckpt_crash(
        seam,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {seam}")),
        "{}{}",
        out.stdout,
        out.stderr
    );
    write(&ws, "target/debug/built-meanwhile", "built\n");
    write(&ws, "notes.md", "written meanwhile\n");
    let doc = ok(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(text(&doc, &["action"]), "recycled", "{doc:?}");
    assert_eq!(get(&doc, &["resumed"]).as_bool(), Some(true), "{doc:?}");
    assert_eq!(identity(&ws.join("target/debug/app")), built);
    assert_eq!(
        fs::read_to_string(ws.join("target/debug/built-meanwhile")).unwrap(),
        "built\n"
    );
    assert!(ws.join("node_modules/left-pad/index.js").exists());
    assert!(!ws.join("notes.md").exists());
    assert!(!ws.join(".env").exists());
    assert_eq!(
        fs::read_to_string(ws.join("src/lib.rs")).unwrap(),
        "pub fn c2() {}\n"
    );
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");

    let old = w
        .records()
        .into_iter()
        .find(|r| text(r, &["name"]) == "agent-1")
        .unwrap();
    let back = w.base.join("agent-1-back");
    let id = text(&old, &["workspace_id"]).to_string();
    let out = ck(
        &w,
        &[
            "ws",
            "restore",
            &id,
            "--to",
            back.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join("notes.md")).unwrap(),
        "written meanwhile\n"
    );
    assert_eq!(
        fs::read_to_string(back.join(".env")).unwrap(),
        "SECRET=hunter2\n"
    );
    assert!(!back.join("target").exists(), "build output is not rescued");
}
