//! `.ckptignore` inheritance for workspaces, through the compiled binary.
//!
//! An adopted git worktree has no `.ckptignore` of its own (the project file
//! is usually not committed), so without inheritance the first `ws save`
//! stores `target/` and `node_modules/` as project data and `ws reclaim`
//! then "rescues" gigabytes of build output. The effective policy of a tree
//! is its own `.ckptignore`, else the project's at the store's project root.
//! These tests prove the one policy drives status, save, the reclaim plan,
//! the rescue and the freed-bytes measurement alike.
#![cfg(any(target_os = "linux", windows))]

use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;

use super::ws_sandbox::{get, int, json, text, write, Sandbox};

const PROJECT_POLICY: &str = "# the project's policy\ntarget/\nnode_modules/\n";

/// A project whose saved head carries `.ckptignore`, and a tree with source,
/// notes and two kinds of build output but no policy file of its own.
struct World {
    sb: Sandbox,
}

impl World {
    fn new(tag: &str) -> World {
        let sb = Sandbox::new(tag);
        write(&sb.project(), ".ckptignore", PROJECT_POLICY);
        let root = sb.project();
        let out = sb.ckpt(&["save", "--files", "--root", root.to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        World { sb }
    }

    fn policy_file(&self) -> PathBuf {
        self.sb.project().join(".ckptignore")
    }

    /// A tree with no `.ckptignore`: 2 files of project data, 3 ignored files
    /// (250_000 + 50_000 + 7_000 bytes).
    fn bare_tree(&self, name: &str) -> PathBuf {
        let dir = self.sb.ws_dir().join(name);
        write(&dir, "src/lib.rs", "pub fn a() {}\n");
        write(&dir, "docs/notes.md", "uncommitted thoughts\n");
        write(&dir, "target/debug/big.bin", &"x".repeat(250_000));
        write(&dir, "target/deep/er/y.o", &"y".repeat(50_000));
        write(&dir, "node_modules/pkg/index.js", &"z".repeat(7_000));
        dir
    }

    fn status(&self, tree: &Path) -> super::ws_sandbox::Out {
        self.sb.ckpt(&[
            "ws",
            "status",
            tree.to_str().unwrap(),
            "--store",
            self.sb.store().to_str().unwrap(),
            "--json",
        ])
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn ignored_bytes(doc: &JsonValue) -> i64 {
    int(doc, &["classes", "ignored", "bytes"])
}

#[test]
fn status_applies_the_project_policy_to_a_tree_without_one_and_names_it() {
    let w = World::new("policy-status");
    let tree = w.bare_tree("alpha");
    let out = w.status(&tree);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(ignored_bytes(&doc), 307_000, "{doc:?}");
    assert_eq!(int(&doc, &["classes", "ignored", "files"]), 3);
    assert_eq!(int(&doc, &["classes", "project_data", "files"]), 2);
    assert_eq!(text(&doc, &["policy", "source"]), "project");
    assert_eq!(
        text(&doc, &["policy", "file"]),
        w.policy_file().to_str().unwrap()
    );
    assert_eq!(get(&doc, &["policy", "inherited"]), &JsonValue::Bool(true));

    let human = w.sb.ckpt(&[
        "ws",
        "status",
        tree.to_str().unwrap(),
        "--store",
        w.sb.store().to_str().unwrap(),
    ]);
    assert!(
        human.stdout.contains(&format!(
            "policy: {} (inherited from project)",
            w.policy_file().display()
        )),
        "{}",
        human.stdout
    );
}

#[test]
fn a_trees_own_policy_wins_over_the_project_one() {
    let w = World::new("policy-own");
    let tree = w.bare_tree("beta");
    write(&tree, ".ckptignore", "docs/\n");
    let doc = json(&w.status(&tree));
    assert_eq!(text(&doc, &["policy", "source"]), "tree");
    assert_eq!(get(&doc, &["policy", "inherited"]), &JsonValue::Bool(false));
    assert_eq!(
        text(&doc, &["policy", "file"]),
        tree.join(".ckptignore").to_str().unwrap()
    );
    // docs/ is ignored (1 file), target/ and node_modules/ are not.
    assert_eq!(int(&doc, &["classes", "ignored", "files"]), 1);
    assert_eq!(int(&doc, &["classes", "project_data", "files"]), 5);
}

#[test]
fn an_empty_own_policy_is_a_decision_not_an_absence() {
    let w = World::new("policy-empty");
    let tree = w.bare_tree("gamma");
    write(&tree, ".ckptignore", "");
    let doc = json(&w.status(&tree));
    assert_eq!(text(&doc, &["policy", "source"]), "tree");
    assert_eq!(ignored_bytes(&doc), 0);
}

#[test]
fn ws_save_keeps_build_output_out_of_the_store_and_records_the_effective_hash() {
    let w = World::new("policy-save");
    let tree = w.bare_tree("delta");
    let id = w.sb.adopt(&tree);
    let out = w.sb.ckpt(&["ws", "save", "delta", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["policy", "source"]), "project");
    // 2 files of project data plus the marker's neighbours: nothing under
    // target/ or node_modules/ was saved.
    let restored = w.sb.restored(&id, &w.sb.0.join("restored"));
    let names: Vec<&str> = restored.iter().map(|(n, _)| n.as_str()).collect();
    assert!(
        names.contains(&"src/lib.rs") && names.contains(&"docs/notes.md"),
        "{names:?}"
    );
    assert!(
        names
            .iter()
            .all(|n| !n.starts_with("target/") && !n.starts_with("node_modules/")),
        "build output was stored: {names:?}"
    );
    // The registry records the hash of the file that actually governed.
    let record = w.sb.record(&id);
    let want = checkpoint_format::sha256_hex(PROJECT_POLICY.as_bytes());
    assert_eq!(text(&record, &["policy_hash"]), want);
}

#[test]
fn reclaim_rescues_measures_and_frees_under_the_same_inherited_policy() {
    let w = World::new("policy-reclaim");
    let tree = w.bare_tree("eps");
    let id = w.sb.adopt(&tree);

    let dry = w.sb.ckpt(&["ws", "reclaim", "eps", "--dry-run", "--json"]);
    assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
    let plan = json(&dry);
    // The plan names the policy file...
    assert_eq!(text(&plan, &["policy", "source"]), "project");
    assert_eq!(
        text(&plan, &["policy", "file"]),
        w.policy_file().to_str().unwrap()
    );
    // ...measures what that policy frees without rescue...
    assert_eq!(int(&plan, &["ignored", "bytes"]), 307_000);
    assert_eq!(int(&plan, &["ignored", "files"]), 3);
    let human = w.sb.ckpt(&["ws", "reclaim", "eps", "--dry-run"]);
    assert!(
        human.stdout.contains(&format!(
            "policy: {} (inherited from project)",
            w.policy_file().display()
        )),
        "{}",
        human.stdout
    );

    // ...and the real run rescues exactly the rest and frees exactly that.
    let done = w.sb.ckpt(&["ws", "reclaim", "eps", "--yes", "--json"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(!tree.exists(), "the tree must be gone");
    let restored = w.sb.restored(&id, &w.sb.0.join("restored"));
    let names: Vec<&str> = restored.iter().map(|(n, _)| n.as_str()).collect();
    assert!(
        names.contains(&"src/lib.rs") && names.contains(&"docs/notes.md"),
        "{names:?}"
    );
    assert!(
        names
            .iter()
            .all(|n| !n.starts_with("target/") && !n.starts_with("node_modules/")),
        "the rescue held build output: {names:?}"
    );
    let record = w.sb.record(&id);
    assert_eq!(int(&record, &["reclaim", "ignored_bytes"]), 307_000);
    assert_eq!(int(&record, &["reclaim", "ignored_files"]), 3);
    assert_eq!(
        text(&record, &["policy_hash"]),
        checkpoint_format::sha256_hex(PROJECT_POLICY.as_bytes())
    );
}

fn ok(sb: &Sandbox, args: &[&str]) -> super::ws_sandbox::Out {
    let out = sb.ckpt(args);
    assert_eq!(out.code, 0, "{args:?} {}{}", out.stdout, out.stderr);
    out
}

/// Copy the store into `dir`, whose `.ckptignore` names the source as output,
/// and look at a tree from there: that file is not the project's, for `why`.
fn lends_nothing_from(w: &World, dir: &Path, why: &str) -> (PathBuf, String) {
    write(dir, ".ckptignore", "src/\n");
    let copy = dir.join(".checkpoints");
    copy_dir(&w.sb.store(), &copy);
    let store = copy.to_str().unwrap().to_string();
    let tree = w.bare_tree(&format!("beside-{}", dir.file_name().unwrap().display()));
    let shown = tree.to_str().unwrap();
    let doc = json(
        &w.sb
            .ckpt(&["ws", "status", shown, "--store", &store, "--json"]),
    );
    assert_eq!(text(&doc, &["policy", "source"]), "none", "{doc:?}");
    let note = text(&doc, &["policy", "note"]);
    assert!(note.contains(why), "{note}");
    (tree, store)
}

/// A rescue is of the folder that was restored into, which need not be the
/// project: its `.ckptignore` would free source that no save has.
#[test]
fn a_rescue_of_another_folder_does_not_make_it_the_project() {
    let w = World::new("policy-rescue-head");
    let other = w.sb.0.join("other");
    write(&other, "own.txt", "of the other folder\n");
    let root = other.to_str().unwrap();
    let into = [
        "--root",
        root,
        "--accept-different-root",
        "--confirm-unusual",
        "--yes",
    ];
    ok(&w.sb, &[&["restore-files", "main"], &into[..]].concat());
    let heads = fs::read_dir(w.sb.store().join("heads")).unwrap();
    let mut heads = heads.map(|head| head.unwrap().file_name().into_string().unwrap());
    let rescue = heads.find(|name| name.starts_with("pre-restore-")).unwrap();

    let why = "head \"main\" was saved from a different root";
    let (tree, store) = lends_nothing_from(&w, &other, why);
    let shown = tree.to_str().unwrap();
    let doc = json(&ok(
        &w.sb,
        &["ws", "adopt", shown, "--store", &store, "--json"],
    ));
    let id = text(&doc, &["workspace", "workspace_id"]).to_string();
    ok(&w.sb, &["ws", "reclaim", &id, "--store", &store, "--yes"]);
    assert!(!tree.exists());
    let back = w.sb.0.join("back");
    fs::create_dir(&back).unwrap();
    let into = [
        "--root",
        back.to_str().unwrap(),
        "--accept-different-root",
        "--yes",
    ];
    ok(
        &w.sb,
        &[&["restore-files", &id, "--store", &store], &into[..]].concat(),
    );
    assert!(
        back.join("src/lib.rs").exists(),
        "the source was freed unsaved"
    );

    // Nor while it is the current head.
    let rescue = rescue.trim_end_matches(".json");
    let head = format!("{{\"name\":\"{rescue}\"}}");
    fs::write(w.sb.store().join("current-head.json"), head).unwrap();
    fs::remove_dir_all(other.join(".checkpoints")).unwrap();
    fs::remove_dir_all(&back).unwrap();
    lends_nothing_from(&w, &other, why);
}

#[test]
fn an_old_branch_does_not_make_the_place_the_project_moved_from_the_project() {
    let w = World::new("policy-moved-project");
    ok(&w.sb, &["fork", "main", "old-branch", "--yes"]);
    let (old, new) = (w.sb.project(), w.sb.0.join("moved"));
    let store = new.join(".checkpoints");
    let (store, root) = (store.to_str().unwrap(), new.to_str().unwrap());
    fs::rename(&old, &new).unwrap();
    fs::create_dir(&old).unwrap();
    ok(
        &w.sb,
        &["save", "--files", "--root", root, "--store", store],
    );
    copy_dir(&new.join(".checkpoints"), &w.sb.store());
    write(&old, ".ckptignore", "src/\n");
    let doc = json(&w.status(&w.bare_tree("one")));
    assert_eq!(text(&doc, &["policy", "source"]), "none", "{doc:?}");
    let note = text(&doc, &["policy", "note"]);
    assert!(
        note.contains("head \"main\" was saved from a different root"),
        "{note}"
    );
}

/// A killed `ws save` leaves the workspace's head without its `workspace`.
#[test]
fn an_untagged_head_of_a_workspace_is_not_the_projects() {
    let w = World::new("policy-untagged");
    let (one, two) = (w.bare_tree("one"), w.bare_tree("two"));
    let id = w.sb.adopt(&one);
    let died =
        w.sb.ckpt_crash("ws-save:saved-head-untagged", &["ws", "save", "one"]);
    assert_ne!(died.code, 0, "{}", died.stdout);
    let head = w.sb.head(&id).expect("the head was saved");
    assert!(
        head.as_object().unwrap().get("workspace").is_none(),
        "{head:?}"
    );
    let head = format!("{{\"name\":\"{id}\"}}");
    fs::write(w.sb.store().join("current-head.json"), head).unwrap();
    let doc = json(&w.status(&two));
    assert_eq!(text(&doc, &["policy", "source"]), "project", "{doc:?}");
    lends_nothing_from(&w, &one, "head \"main\" was saved from a different root");
    // Nor when the project has no head of its own.
    fs::remove_file(w.sb.store().join("heads/main.json")).unwrap();
    fs::remove_dir_all(one.join(".checkpoints")).unwrap();
    lends_nothing_from(&w, &one, "no saved project yet");
}

/// A load moves the current head to a workspace's: the project is still the
/// project, also with a damaged head beside its own.
#[test]
fn the_policy_does_not_depend_on_which_head_is_current() {
    let w = World::new("policy-current");
    let (one, two) = (w.bare_tree("one"), w.bare_tree("two"));
    let (one_id, _) = (w.sb.adopt(&one), w.sb.adopt(&two));
    let ok = |args: &[&str]| ok(&w.sb, args);
    ok(&["ws", "save", "one"]);
    let root = one.to_str().unwrap();
    ok(&["load", &one_id, "--root", root, "--yes"]);
    let doc = json(&ok(&["ws", "save", "two", "--json"]));
    assert_eq!(text(&doc, &["policy", "source"]), "project", "{doc:?}");
    let heads = w.sb.store().join("heads");
    fs::write(heads.join("broken.json"), "{").unwrap();
    let doc = json(&w.status(&two));
    assert_eq!(text(&doc, &["policy", "source"]), "project", "{doc:?}");
    // Nor is detection turned off, where the project has no file.
    fs::remove_file(w.policy_file()).unwrap();
    let doc = json(&w.status(&two));
    let note = text(&doc, &["policy", "note"]);
    assert!(note.contains("none at the project root"), "{note}");
    // The project's own head cannot be passed over, and is named.
    fs::write(heads.join("main.json"), "{").unwrap();
    let doc = json(&w.status(&two));
    let note = text(&doc, &["policy", "note"]);
    assert!(
        note.contains("the project's head \"main\" could not be read"),
        "{note}"
    );
}

#[test]
fn a_store_that_is_not_the_projects_does_not_lend_its_neighbour_policy() {
    // A copy of the store beside a different .ckptignore: the project head
    // was saved from another root, so that file is not "the project's".
    let w = World::new("policy-wrong-root");
    let elsewhere = w.sb.0.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    write(&elsewhere, ".ckptignore", "everything-here/\ntarget/\n");
    copy_dir(&w.sb.store(), &elsewhere.join(".checkpoints"));
    let tree = w.bare_tree("zeta");
    let out = w.sb.ckpt(&[
        "ws",
        "status",
        tree.to_str().unwrap(),
        "--store",
        elsewhere.join(".checkpoints").to_str().unwrap(),
        "--json",
    ]);
    let doc = json(&out);
    assert_eq!(text(&doc, &["policy", "source"]), "none", "{doc:?}");
    assert_eq!(ignored_bytes(&doc), 0);
    let note = text(&doc, &["policy", "note"]);
    assert!(
        note.contains("different root") || note.contains("not the project"),
        "{note}"
    );
}

#[test]
fn an_unreadable_project_policy_is_cannot_tell_never_an_empty_policy() {
    let w = World::new("policy-unreadable");
    let tree = w.bare_tree("eta");
    fs::remove_file(w.policy_file()).unwrap();
    fs::create_dir(w.policy_file()).unwrap();
    let out = w.status(&tree);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["verdict"]), "cannot_tell");
    let id = w.sb.adopt(&tree);
    if !cfg!(windows) {
        let saved = w.sb.ckpt(&["ws", "save", "eta"]);
        assert_ne!(
            saved.code, 0,
            "a policy that cannot be read must not save everything"
        );
    }
    assert!(
        w.sb.head(&id).is_none(),
        "nothing may be written to the workspace head"
    );
    let dry = w.sb.ckpt(&["ws", "reclaim", "eta", "--yes"]);
    assert_ne!(dry.code, 0);
    assert!(tree.exists(), "nothing may be deleted");
}

#[test]
fn utf16_rules_block_status_and_reclaim_even_without_a_byte_order_mark() {
    let w = World::new("policy-encoding");
    let tree = w.bare_tree("encoded");
    w.sb.adopt(&tree);
    let rules: Vec<u8> = "target/\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    fs::write(w.policy_file(), rules).unwrap();
    let out = w.status(&tree);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["verdict"]), "cannot_tell");
    let reason = text(&doc, &["policy", "note"]);
    assert!(
        reason.contains("UTF-8") && reason.contains(".ckptignore"),
        "{reason}"
    );
    let reclaimed = w.sb.ckpt(&["ws", "reclaim", "encoded", "--yes", "--json"]);
    assert_ne!(reclaimed.code, 0, "{}", reclaimed.stdout);
    assert!(tree.join("target/debug/big.bin").exists());
}

#[test]
fn no_policy_anywhere_warns_when_the_tree_holds_toolchain_output() {
    let sb = Sandbox::new("policy-warn");
    let tree = sb.ws_dir().join("theta");
    write(&tree, "Cargo.toml", "[package]\nname = \"t\"\n");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    write(&tree, "target/debug/big.bin", &"x".repeat(1000));
    let store = sb.store();
    let out = sb.ckpt(&[
        "ws",
        "status",
        tree.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
        "--json",
    ]);
    let doc = json(&out);
    assert_eq!(text(&doc, &["policy", "source"]), "none");
    let warning = text(&doc, &["policy", "warning"]);
    assert!(
        warning.contains("target/") && warning.contains(".ckptignore"),
        "{warning}"
    );
    assert!(!warning.contains('\n'), "one line: {warning}");
    let human = sb.ckpt(&[
        "ws",
        "status",
        tree.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]);
    assert!(
        human.stdout.contains("warning:") && human.stdout.contains("target/"),
        "{}",
        human.stdout
    );

    // No toolchain output, no warning.
    let plain = sb.ws_dir().join("iota");
    write(&plain, "notes.md", "n\n");
    let doc = json(&sb.ckpt(&[
        "ws",
        "status",
        plain.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
        "--json",
    ]));
    assert_eq!(get(&doc, &["policy", "warning"]), &JsonValue::Null);
    // Toolchain marker but no output directory yet: nothing to warn about.
    let young = sb.ws_dir().join("kappa");
    write(&young, "Cargo.toml", "[package]\n");
    let doc = json(&sb.ckpt(&[
        "ws",
        "status",
        young.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
        "--json",
    ]));
    assert_eq!(get(&doc, &["policy", "warning"]), &JsonValue::Null);
}

#[test]
fn ws_list_status_shows_where_each_policy_came_from() {
    let w = World::new("policy-list");
    let tree = w.bare_tree("lambda");
    w.sb.adopt(&tree);
    let out = w.sb.ckpt(&["ws", "list", "--status"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stdout.contains(&format!(
            "policy: {} (inherited from project)",
            w.policy_file().display()
        )),
        "{}",
        out.stdout
    );
    let doc = json(&w.sb.ckpt(&["ws", "list", "--status", "--json"]));
    let first = &get(&doc, &["workspaces"]).as_array().unwrap()[0];
    assert_eq!(text(first, &["status", "policy", "source"]), "project");
}

#[test]
fn a_resumed_reclaim_refuses_when_the_inherited_policy_changed_since_it_began() {
    let w = World::new("policy-resume");
    let tree = w.bare_tree("mu");
    let id = w.sb.adopt(&tree);
    // The policy in force when the reclaim begins is not the one at adopt.
    let began_under = format!("{PROJECT_POLICY}*.log\n");
    fs::write(w.policy_file(), &began_under).unwrap();
    let crashed = w.sb.ckpt_crash(
        "ws-reclaim:renamed-to-trash-unverified",
        &["ws", "reclaim", "mu", "--yes"],
    );
    assert_ne!(crashed.code, 0, "the seam must abort the run");
    assert!(!tree.exists(), "the tree is in the trash area");
    let record = w.sb.record(&id);
    assert_eq!(text(&record, &["state"]), "reclaiming");
    assert_eq!(
        text(&record, &["policy_hash"]),
        checkpoint_format::sha256_hex(began_under.as_bytes()),
        "the intent records the hash of the policy in force"
    );
    let trash = text(&record, &["reclaim", "trash_path"]).to_string();

    // A different policy would verify the rescue against something the
    // operator was never shown: refuse, and leave the tree where it is.
    fs::write(w.policy_file(), "docs/\n").unwrap();
    let refused = w.sb.ckpt(&["ws", "reclaim", "mu", "--yes"]);
    assert_ne!(refused.code, 0, "{}{}", refused.stdout, refused.stderr);
    assert!(
        refused.stderr.contains("ws/policy-changed"),
        "{}",
        refused.stderr
    );
    assert!(Path::new(&trash).exists(), "nothing may be deleted");

    // The refusal says how to get out: put the policy back, or move the tree
    // back to its path and reclaim afresh under the policy now in force.
    assert!(
        refused.stderr.contains(&if cfg!(windows) {
            format!(
                "Move-Item -LiteralPath '{trash}' -Destination '{}'",
                tree.display()
            )
        } else {
            format!("mv {trash} {}", tree.display())
        }),
        "{}",
        refused.stderr
    );
    assert!(
        refused.stderr.contains(&format!(
            "sha256 {}",
            checkpoint_format::sha256_hex(began_under.as_bytes())
        )),
        "{}",
        refused.stderr
    );

    // Put the policy back and the same command finishes the job.
    fs::write(w.policy_file(), &began_under).unwrap();
    let done = w.sb.ckpt(&["ws", "reclaim", "mu", "--yes"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(!Path::new(&trash).exists());
    assert_eq!(text(&w.sb.record(&id), &["state"]), "reclaimed");
}

#[test]
fn a_case_variant_sibling_is_not_the_project_root() {
    // `cp -a proj PROJ` copies the store, whose project head was saved from
    // `proj`. PROJ has its own .ckptignore naming src/. It must not be taken
    // for the project's, or a reclaim would free src/ without rescue.
    let w = World::new("policy-case");
    let upper = w.sb.0.join("PROJECT");
    if fs::create_dir(&upper).is_err() {
        return; // case-insensitive volume
    }
    fs::remove_dir(&upper).unwrap();
    copy_dir(&w.sb.project(), &upper);
    fs::write(
        upper.join(".ckptignore"),
        "src/
",
    )
    .unwrap();
    let tree = w.bare_tree("wt2");
    let store = upper.join(".checkpoints");
    let out = w.sb.ckpt(&[
        "ws",
        "status",
        tree.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
        "--json",
    ]);
    let doc = json(&out);
    assert_eq!(text(&doc, &["policy", "source"]), "none", "{doc:?}");
    assert_eq!(int(&doc, &["classes", "ignored", "files"]), 0);
}

#[test]
fn restore_refuses_a_case_variant_sibling_of_the_saved_root() {
    let w = World::new("restore-case");
    let upper = w.sb.0.join("PROJECT");
    if fs::create_dir(&upper).is_err() {
        return;
    }
    write(
        &upper,
        "other.txt",
        "x
",
    );
    let out = w.sb.ckpt(&[
        "restore-files",
        "--root",
        upper.to_str().unwrap(),
        "--dry-run",
    ]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("files/root-mismatch"), "{}", out.stderr);
}

#[test]
fn the_other_way_out_of_a_policy_change_moves_the_tree_back_and_reclaims_afresh() {
    let w = World::new("policy-moveback");
    let tree = w.bare_tree("nu");
    let id = w.sb.adopt(&tree);
    let crashed = w.sb.ckpt_crash(
        "ws-reclaim:renamed-to-trash-unverified",
        &["ws", "reclaim", "nu", "--yes"],
    );
    assert_ne!(crashed.code, 0);
    let trash = text(&w.sb.record(&id), &["reclaim", "trash_path"]).to_string();
    fs::write(w.policy_file(), "docs/\n").unwrap();
    let refused = w.sb.ckpt(&["ws", "reclaim", "nu", "--yes"]);
    assert!(
        refused.stderr.contains("ws/policy-changed"),
        "{}",
        refused.stderr
    );

    // Follow the message: move the tree back, then reclaim again.
    fs::rename(&trash, &tree).unwrap();
    let dry = w.sb.ckpt(&["ws", "reclaim", "nu", "--dry-run", "--json"]);
    assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
    // The new policy ignores docs/ only, so target/ and node_modules/ are rescued.
    assert_eq!(int(&json(&dry), &["ignored", "files"]), 1);
    let done = w.sb.ckpt(&["ws", "reclaim", "nu", "--yes"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(!tree.exists());
    assert_eq!(text(&w.sb.record(&id), &["state"]), "reclaimed");
}

/// The same way out from every crash between the move into the trash and the
/// first unlink, `deleting` recorded included (H170: the in-place resume took
/// only an `intent` record as its own, so after `ws-reclaim:deleting-recorded-
/// nothing-deleted` the fresh reclaim refused `ws/busy` and nothing got out).
#[test]
fn every_crash_before_the_first_unlink_keeps_the_policy_change_way_out() {
    for seam in [
        "ws-reclaim:renamed-to-trash-unverified",
        "ws-reclaim:trash-verified-rescue-unstamped",
        "ws-reclaim:deleting-recorded-nothing-deleted",
    ] {
        let w = World::new("policy-moveback-seams");
        let tree = w.bare_tree("nu");
        let id = w.sb.adopt(&tree);
        let crashed = w.sb.ckpt_crash(seam, &["ws", "reclaim", "nu", "--yes"]);
        assert_ne!(crashed.code, 0, "{seam}");
        let record = w.sb.record(&id);
        assert_eq!(text(&record, &["state"]), "reclaiming", "{seam}");
        assert!(!get(&record, &["reclaim", "delete_started"])
            .as_bool()
            .unwrap_or(false));
        let phase = if seam == "ws-reclaim:deleting-recorded-nothing-deleted" {
            "deleting"
        } else {
            "intent"
        };
        assert_eq!(text(&record, &["reclaim", "phase"]), phase, "{seam}");
        let trash = text(&record, &["reclaim", "trash_path"]).to_string();
        fs::write(w.policy_file(), "docs/\n").unwrap();
        let refused = w.sb.ckpt(&["ws", "reclaim", "nu", "--yes"]);
        assert!(
            refused.stderr.contains("ws/policy-changed"),
            "{seam}: {}",
            refused.stderr
        );

        // Follow the message: move the tree back, look, then reclaim again.
        fs::rename(&trash, &tree).unwrap_or_else(|err| panic!("{seam}: {err}"));
        let dry = w.sb.ckpt(&["ws", "reclaim", "nu", "--dry-run", "--json"]);
        assert_eq!(dry.code, 0, "{seam}: {}{}", dry.stdout, dry.stderr);
        // The fresh plan is made under the new policy (docs/ only).
        assert_eq!(int(&json(&dry), &["ignored", "files"]), 1, "{seam}");
        let done = w.sb.ckpt(&["ws", "reclaim", "nu", "--yes"]);
        assert_eq!(done.code, 0, "{seam}: {}{}", done.stdout, done.stderr);
        assert!(!tree.exists(), "{seam}");
        assert_eq!(text(&w.sb.record(&id), &["state"]), "reclaimed", "{seam}");
    }
}
