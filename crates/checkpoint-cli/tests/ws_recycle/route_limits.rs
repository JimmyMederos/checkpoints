//! What the automatic route leaves for `--recycle`: build output its tool does
//! not check again (HAZARDS H154), and a tree with much to save first.

use super::auto_route::{considered, route, still_released};
use super::*;

const CARGO_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
    # This file is a cache directory tag created by cargo.\n";
const UV_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
    # This file is a cache directory tag created by uv.\n";

/// A project without `.ckptignore`, and `agent-1` at its commit with a
/// `target/` worth recycling.
fn undeclared(tag: &str) -> (World, String, PathBuf) {
    let w = World::new(tag);
    let proj = w.proj();
    write(
        &proj,
        ".gitignore",
        "target/\nnode_modules/\nout/\n.venv/\n",
    );
    write(&proj, "package.json", "{}\n");
    as_committed(&w);
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c1"]);
    let c1 = head(&w, "HEAD");
    let out = ck(&w, &["save", "-m", "project"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    ok(&w, &["ws", "new", "agent-1", "--rev", &c1, "--no-sync"]);
    let ws = w.ws("agent-1");
    write(&ws, "target/CACHEDIR.TAG", CARGO_TAG);
    for i in 0..20 {
        write(&ws, &format!("target/debug/deps/u{i:02}.o"), "object\n");
    }
    (w, c1, ws)
}

#[test]
fn output_its_tool_does_not_check_again_needs_recycle_asked_for() {
    if !sudo_ok("output_its_tool_does_not_check_again_needs_recycle_asked_for") {
        return;
    }
    let kinds: [(&str, &[(&str, &str)]); 3] = [
        (
            "node_modules",
            &[
                ("node_modules/left-pad/index.js", "patched by hand\n"),
                ("node_modules/.env", "TOKEN=1\n"),
            ],
        ),
        (
            "out",
            &[(
                "out/CMakeCache.txt",
                "# This is the CMakeCache file.\nFEATURE:BOOL=ON\n",
            )],
        ),
        // `uv` tags its environments as Cargo tags `target/`.
        (
            ".venv",
            &[
                (".venv/CACHEDIR.TAG", UV_TAG),
                (".venv/pyvenv.cfg", "home = /usr/bin\n"),
            ],
        ),
    ];
    for (root, files) in kinds {
        let (w, c1, ws) = undeclared(&format!("route-kind-{}", root.trim_start_matches('.')));
        for (path, body) in files {
            write(&ws, path, body);
        }
        ok(&w, &["ws", "release", "agent-1"]);
        let args = ["ws", "new", "agent-2", "--rev", &c1, "--sudo-scan"];
        let out = ck(&w, &args);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let line = out.stdout.lines().find(|l| l.starts_with("  route"));
        let line = line.unwrap_or_else(|| panic!("{}", out.stdout));
        assert!(line.contains("route    fresh, ckpt's choice"), "{line}");
        assert!(line.contains(root), "{line}");
        assert!(line.contains("--recycle"), "{line}");
        assert!(!w.ws("agent-2").join(root).exists());
        still_released(&w, &ws);

        let doc = ok(&w, &["ws", "new", "agent-3", "--rev", &c1, "--sudo-scan"]);
        let row = &considered(&doc)[0];
        assert_eq!(text(row, &["code"]), "ws/recycle-ask-first");
        assert_eq!(get(row, &["eligible"]).as_bool(), Some(true));
        assert_eq!(text(row, &["estimate", "verdict"]), "pays");
        assert_eq!(
            get(route(&doc), &["warm_build_lost"]).as_bool(),
            Some(false)
        );

        // Asked for: carried, and one line names what was.
        let kept = identity(&ws.join(files[0].0));
        let args = ["ws", "new", "agent-4", "--recycle", "--rev", &c1];
        let out = ck(&w, &[&args[..], &["--sudo-scan"]].concat());
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let line = out.stdout.lines().find(|l| l.starts_with("  carried"));
        let line = line.unwrap_or_else(|| panic!("{}", out.stdout));
        assert!(line.contains(root) && line.contains("target"), "{line}");
        assert_eq!(w.ws("agent-4"), ws);
        assert_eq!(identity(&ws.join(files[0].0)), kept);
    }
}

/// The project's `.ckptignore` names it: the owner chose.
#[test]
fn output_a_ckptignore_names_is_carried_by_the_automatic_route() {
    if !sudo_ok("output_a_ckptignore_names_is_carried_by_the_automatic_route") {
        return;
    }
    let (w, c1, ws) = undeclared("route-declared");
    write(&ws, "node_modules/left-pad/index.js", "x\n");
    let ignore = "target/\nnode_modules/\n";
    fs::write(w.proj().join(".ckptignore"), ignore).unwrap();
    ok(&w, &["ws", "release", "agent-1"]);
    let doc = ok(&w, &["ws", "new", "agent-2", "--rev", &c1, "--sudo-scan"]);
    assert_eq!(text(route(&doc), &["taken"]), "recycled", "{doc:?}");
    assert!(ws.join("node_modules/left-pad/index.js").exists());
}

/// Saving what the previous agent left counts: 200 MiB of git-ignored data
/// (sparse here; the estimate goes by the size) takes longer than a build of
/// two seconds saves.
#[test]
fn what_must_be_saved_first_counts() {
    if !sudo_ok("what_must_be_saved_first_counts") {
        return;
    }
    let (w, c1, _c2) = world("route-saved");
    let ws = agent_day(&w, "agent-1", &c1);
    super::auto_route::warm(&ws);
    w.git(&w.proj(), &["config", "ckpt.buildSeconds", "2"]);
    let args = ["ws", "new", "agent-2", "--rev", &c1, "--sudo-scan"];
    let doc = ok(&w, &[&args[..], &["--dry-run"]].concat());
    assert_eq!(text(route(&doc), &["taken"]), "recycled", "{doc:?}");
    let data = fs::File::create(ws.join("data.local")).unwrap();
    data.set_len(200 << 20).unwrap();
    drop(data);
    let doc = ok(&w, &args);
    assert_eq!(text(route(&doc), &["taken"]), "fresh", "{doc:?}");
    let row = &considered(&doc)[0];
    assert_eq!(text(row, &["code"]), "ws/recycle-slower");
    let bytes = get(row, &["estimate", "rescue_bytes"]).as_int().unwrap();
    assert!((200 << 20..201 << 20).contains(&bytes), "{bytes}");
    assert!(
        text(route(&doc), &["reason"]).contains("200.0 MiB to save first"),
        "{doc:?}"
    );
    still_released(&w, &ws);
}

/// A tree left for `--recycle` does not hide that another one was refused, and
/// what would let ckpt look at it.
#[cfg(target_os = "linux")]
#[test]
fn a_tree_left_for_recycle_does_not_hide_a_refused_one() {
    if !sudo_ok("a_tree_left_for_recycle_does_not_hide_a_refused_one") {
        return;
    }
    let (w, c1, ws) = undeclared("route-both");
    write(&ws, "node_modules/left-pad/index.js", "x\n");
    ok(&w, &["ws", "new", "agent-2", "--rev", &c1, "--no-sync"]);
    let other = w.ws("agent-2");
    write(&other, "target/CACHEDIR.TAG", CARGO_TAG);
    write(&other, "target/debug/deps/u.o", "object\n");
    for name in ["agent-1", "agent-2"] {
        ok(&w, &["ws", "release", name]);
    }
    let admin = w.git(&other, &["rev-parse", "--absolute-git-dir"]);
    write(Path::new(admin.trim()), "sequencer/todo", "pick\n");
    let args = ["ws", "new", "agent-3", "--rev", &c1, "--sudo-scan"];
    let doc = ok(&w, &args);
    let reason = text(route(&doc), &["reason"]);
    for said in ["agent-1", "node_modules", "--recycle", "agent-2", "ws/"] {
        assert!(reason.contains(said), "{said}: {reason}");
    }
}
