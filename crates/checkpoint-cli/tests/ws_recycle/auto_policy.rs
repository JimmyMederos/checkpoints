//! A recycle under the auto-detected policy: with no `.ckptignore` anywhere,
//! only what git ignores AND carries a toolchain fingerprint is carried
//! forward unsaved; everything else git ignores is rescued and removed.

use super::*;

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
    # This file is a cache directory tag created by cargo.\n";

#[test]
fn recycling_carries_forward_only_detected_build_output() {
    if !sudo_ok("recycling_carries_forward_only_detected_build_output") {
        return;
    }
    let w = World::new("recycle-auto");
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
