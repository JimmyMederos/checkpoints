//! `ckpt ws adopt` and `ckpt ws list` end to end through the compiled
//! binary: registration, the marker, idempotence, moved and missing trees,
//! the stable `--json` documents, and the promise that nothing else in a
//! tree is touched.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::JsonValue;

use super::support::BIN;

/// A scratch directory holding a project (with an initialised store) and
/// any number of trees beside it.
struct Sandbox(PathBuf);

impl Sandbox {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-ws-registry-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("project")).unwrap();
        let sb = Sandbox(dir);
        assert_eq!(sb.ckpt(&["init", "--project", "demo"]).code, 0);
        sb
    }

    fn project(&self) -> PathBuf {
        self.0.join("project")
    }

    fn tree(&self, name: &str) -> PathBuf {
        let dir = self.0.join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/lib.rs"), "fn main() {}").unwrap();
        dir
    }

    fn ckpt(&self, args: &[&str]) -> Out {
        let output = Command::new(BIN)
            .current_dir(self.project())
            .args(args)
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .output()
            .expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn adopt(&self, tree: &Path) -> JsonValue {
        let out = self.ckpt(&["ws", "adopt", tree.to_str().unwrap(), "--json"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        json(&out)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn json(out: &Out) -> JsonValue {
    checkpoint_format::parse_json(&out.stdout)
        .unwrap_or_else(|err| panic!("not json ({err:?}): {}", out.stdout))
}

fn get<'a>(value: &'a JsonValue, path: &[&str]) -> &'a JsonValue {
    let mut here = value;
    for key in path {
        here = here
            .as_object()
            .and_then(|object| object.get(key))
            .unwrap_or_else(|| panic!("missing {key} in {path:?}"));
    }
    here
}

fn text<'a>(value: &'a JsonValue, path: &[&str]) -> &'a str {
    get(value, path)
        .as_str()
        .unwrap_or_else(|| panic!("{path:?} is not a string"))
}

fn workspaces(doc: &JsonValue) -> &[JsonValue] {
    get(doc, &["workspaces"]).as_array().unwrap()
}

#[test]
fn adopt_and_list_need_a_store_and_sane_arguments() {
    let dir = std::env::temp_dir().join(format!("ckpt-ws-registry-nostore-{}", std::process::id()));
    let _ = checkpoint_testdir::remove_tree(&dir);
    fs::create_dir_all(&dir).unwrap();
    let dir = checkpoint_testdir::TestDir::adopt(dir);
    for args in [&["ws", "list"][..], &["ws", "adopt", "."][..]] {
        let out = Command::new(BIN)
            .current_dir(&dir)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("cli/no-project"), "{stderr}");
    }
    let _ = fs::remove_dir_all(&dir);

    let sb = Sandbox::new("usage");
    let out = sb.ckpt(&["ws", "adopt", "a", "b"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("REFUSED [cli/usage]"), "{}", out.stderr);
    let out = sb.ckpt(&["ws", "list", "extra"]);
    assert_eq!(out.code, 2);
    let out = sb.ckpt(&["ws", "list", "--stale"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("cli/usage"), "{}", out.stderr);
    let out = sb.ckpt(&["ws", "adopt", "/definitely/not/here"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("ws/no-such-path"), "{}", out.stderr);
}

#[test]
fn an_empty_registry_lists_nothing() {
    let sb = Sandbox::new("empty");
    let out = sb.ckpt(&["ws", "list", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(get(&doc, &["count"]).as_int(), Some(0));
    assert!(workspaces(&doc).is_empty());
    let human = sb.ckpt(&["ws", "list"]);
    assert!(human.stdout.contains("0 workspace(s)"), "{}", human.stdout);
}

#[test]
fn adopt_registers_a_tree_and_list_shows_it() {
    let sb = Sandbox::new("basic");
    let tree = sb.tree("agent-1");
    let adopted = sb.adopt(&tree);
    assert_eq!(text(&adopted, &["action"]), "registered");
    assert_eq!(text(&adopted, &["workspace", "name"]), "agent-1");
    assert_eq!(text(&adopted, &["workspace", "project_id"]), "demo");
    assert_eq!(text(&adopted, &["workspace", "backend"]), "adopted");
    assert!(
        get(&adopted, &["workspace"])
            .as_object()
            .unwrap()
            .get("marker_nonce")
            .is_none(),
        "the nonce is not printed"
    );
    // The tree gained the marker and nothing else.
    let mut names: Vec<_> = fs::read_dir(&tree)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, [".checkpoint-workspace", "src"]);
    assert_eq!(
        fs::read_to_string(tree.join("src/lib.rs")).unwrap(),
        "fn main() {}"
    );

    let out = sb.ckpt(&["ws", "list", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(get(&doc, &["schema"]).as_int(), Some(1));
    assert_eq!(get(&doc, &["count"]).as_int(), Some(1));
    let row = &workspaces(&doc)[0];
    assert_eq!(
        text(row, &["workspace_id"]),
        text(&adopted, &["workspace", "workspace_id"])
    );
    assert_eq!(text(row, &["health"]), "ok");
    assert_eq!(text(row, &["live", "path"]), "ok");
    assert_eq!(text(row, &["live", "marker"]), "ok");
    assert!(row.as_object().unwrap().get("status").is_none());
    assert!(get(&doc, &["damaged"]).as_array().unwrap().is_empty());

    let human = sb.ckpt(&["ws", "list"]);
    assert_eq!(human.code, 0);
    assert!(human.stdout.contains("agent-1"), "{}", human.stdout);
    assert!(human.stdout.contains("ok"), "{}", human.stdout);
}

#[test]
#[cfg(target_os = "linux")]
fn adopt_opens_git_exclude_for_append_from_the_start() {
    let sb = Sandbox::new("append-only-exclude");
    let tree = sb.tree("tree");
    let git = |args: &[&str]| Command::new("git").current_dir(&tree).args(args).output();
    assert!(git(&["init", "--quiet", "--template="])
        .unwrap()
        .status
        .success());
    let exclude = tree.join(".git/info/exclude");
    fs::create_dir(exclude.parent().unwrap()).unwrap();
    fs::write(&exclude, "existing-rule\n").unwrap();

    let chattr = |flag: &str| Command::new("chattr").arg(flag).arg(&exclude).output();
    let append_only = chattr("+a").is_ok_and(|out| out.status.success());
    let trace = sb.0.join("adopt.trace");
    let mut cmd = if append_only {
        Command::new(BIN)
    } else {
        // CI uses tmpfs and runs as an unprivileged user. Check the initial
        // open itself there: looking at the returned fd would miss a late fcntl.
        let mut cmd = Command::new("strace");
        cmd.args(["-e", "trace=openat,openat2", "-o"])
            .arg(&trace)
            .args(["--", BIN]);
        cmd
    };
    let out = cmd
        .current_dir(sb.project())
        .args(["ws", "adopt", tree.to_str().unwrap(), "--json"])
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .output();
    if append_only {
        let cleared = chattr("-a").unwrap();
        assert!(cleared.status.success(), "{:?}", cleared.stderr);
    }
    let adopted = match out {
        Err(err) if !append_only && err.kind() == std::io::ErrorKind::NotFound => sb.adopt(&tree),
        out => {
            let out = out.unwrap();
            assert!(out.status.success(), "{:?}", out.stderr);
            if !append_only {
                let trace = fs::read_to_string(trace).unwrap();
                let open = trace
                    .lines()
                    .find(|line| {
                        line.contains("\"exclude\"")
                            && (line.contains("O_RDWR") || line.contains("O_WRONLY"))
                    })
                    .expect("expected a writable open of .git/info/exclude");
                assert!(
                    open.contains("O_APPEND") && open.contains("O_NOFOLLOW"),
                    "{open}"
                );
            }
            checkpoint_format::parse_json(std::str::from_utf8(&out.stdout).unwrap()).unwrap()
        }
    };
    assert_eq!(get(&adopted, &["git_excluded"]).as_bool(), Some(true));
    let ignored = git(&["check-ignore", ".checkpoint-workspace"]).unwrap();
    assert!(ignored.status.success(), "{:?}", ignored.stderr);
}

#[test]
fn adopting_again_changes_nothing_and_an_explicit_name_is_kept() {
    let sb = Sandbox::new("again");
    let tree = sb.tree("t");
    let out = sb.ckpt(&[
        "ws",
        "adopt",
        tree.to_str().unwrap(),
        "--name",
        "mine",
        "--json",
    ]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let first = json(&out);
    assert_eq!(text(&first, &["workspace", "name"]), "mine");
    let again = sb.adopt(&tree);
    assert_eq!(text(&again, &["action"]), "already_registered");
    assert_eq!(
        text(&again, &["workspace", "workspace_id"]),
        text(&first, &["workspace", "workspace_id"])
    );
    let other = sb.tree("u");
    let out = sb.ckpt(&["ws", "adopt", other.to_str().unwrap(), "--name", "mine"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("ws/name-taken"), "{}", out.stderr);
    assert!(!other.join(".checkpoint-workspace").exists());
    assert_eq!(
        workspaces(&json(&sb.ckpt(&["ws", "list", "--json"]))).len(),
        1
    );
}

#[test]
fn a_vanished_tree_stays_listed_and_a_moved_one_is_followed() {
    let sb = Sandbox::new("moved");
    let tree = sb.tree("old");
    let first = sb.adopt(&tree);
    let id = text(&first, &["workspace", "workspace_id"]).to_string();
    let new_home = sb.0.join("new");
    fs::rename(&tree, &new_home).unwrap();

    let out = sb.ckpt(&["ws", "list", "--json"]);
    assert_eq!(out.code, 0, "a missing tree is a fact, not a failure");
    let doc = json(&out);
    assert_eq!(workspaces(&doc).len(), 1);
    assert_eq!(text(&workspaces(&doc)[0], &["health"]), "missing");
    let human = sb.ckpt(&["ws", "list"]);
    assert!(human.stdout.contains("MISSING"), "{}", human.stdout);

    let again = sb.adopt(&new_home);
    assert_eq!(text(&again, &["action"]), "moved");
    assert_eq!(text(&again, &["workspace", "workspace_id"]), id);
    let doc = json(&sb.ckpt(&["ws", "list", "--json"]));
    assert_eq!(workspaces(&doc).len(), 1);
    assert_eq!(text(&workspaces(&doc)[0], &["health"]), "ok");
}

/// The folder of one workspace has the tree, and the marker, of another: the
/// marker is not written over, or a reclaim of the first would take the files of
/// the second. Both ways out that the refusal gives work.
#[test]
fn a_tree_with_the_marker_of_another_workspace_is_not_taken_for_this_one() {
    const MARKER: &str = ".checkpoint-workspace";
    let sb = Sandbox::new("mixed");
    let (a, b) = (sb.tree("a"), sb.tree("b"));
    fs::write(b.join("b.txt"), "the work of b\n").unwrap();
    let id = |doc: &JsonValue| text(doc, &["workspace", "workspace_id"]).to_string();
    let (first, second) = (id(&sb.adopt(&a)), id(&sb.adopt(&b)));
    fs::remove_dir_all(&a).unwrap();
    fs::rename(&b, &a).unwrap();
    let marker = fs::read(a.join(MARKER)).unwrap();
    let records = || {
        let registry = sb.project().join(".checkpoints/workspaces");
        [&first, &second].map(|id| fs::read(registry.join(format!("{id}.json"))).unwrap())
    };
    let before = records();
    let refused = || {
        let out = sb.ckpt(&["ws", "adopt", a.to_str().unwrap()]);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/marker-of-another")
                && out.stderr.contains(&first)
                && out.stderr.contains(&second),
            "{}",
            out.stderr
        );
        assert_eq!(fs::read(a.join(MARKER)).unwrap(), marker);
        assert_eq!(records(), before);
    };
    refused();
    // It is the tree of b: at a new path it is b.
    let c = sb.0.join("c");
    fs::rename(&a, &c).unwrap();
    let moved = sb.adopt(&c);
    assert_eq!(text(&moved, &["action"]), "moved");
    assert_eq!(id(&moved), second);
    // A copy of it at the path of a, which is to be a's.
    let before = records();
    fs::create_dir(&a).unwrap();
    fs::copy(c.join(MARKER), a.join(MARKER)).unwrap();
    let out = sb.ckpt(&["ws", "adopt", a.to_str().unwrap()]);
    assert!(
        out.stderr.contains("ws/marker-of-another"),
        "{}",
        out.stderr
    );
    assert_eq!(records(), before);
    fs::remove_file(a.join(MARKER)).unwrap();
    let repaired = sb.adopt(&a);
    assert_eq!(text(&repaired, &["action"]), "marker_repaired");
    assert_eq!(id(&repaired), first);
}

/// The folder above a workspace has its marker, and the workspace lost its own:
/// the workspace does not become the whole folder, which a reclaim would then
/// delete. Both ways out that the refusal gives work.
#[test]
fn a_workspace_is_not_widened_to_the_folder_that_holds_it() {
    const MARKER: &str = ".checkpoint-workspace";
    let sb = Sandbox::new("widened");
    let outer = sb.0.join("outer");
    let tree = sb.tree("outer/w");
    let id = |doc: &JsonValue| text(doc, &["workspace", "workspace_id"]).to_string();
    let first = id(&sb.adopt(&tree));
    let path = |doc: &JsonValue| text(doc, &["workspace", "path"]).to_string();
    fs::rename(tree.join(MARKER), outer.join(MARKER)).unwrap();
    let marker = fs::read(outer.join(MARKER)).unwrap();
    let record = sb
        .project()
        .join(format!(".checkpoints/workspaces/{first}.json"));
    let before = fs::read(&record).unwrap();

    let out = sb.ckpt(&["ws", "adopt", outer.to_str().unwrap()]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/contains-workspace"),
        "{}",
        out.stderr
    );
    assert_eq!(fs::read(&record).unwrap(), before);
    assert_eq!(fs::read(outer.join(MARKER)).unwrap(), marker);

    // The workspace is where it was.
    let repaired = sb.adopt(&tree);
    assert_eq!(text(&repaired, &["action"]), "marker_repaired");
    assert_eq!(id(&repaired), first);
    // Its files are one folder up now, and its own folder is gone.
    fs::remove_dir_all(&tree).unwrap();
    let moved = sb.adopt(&outer);
    assert_eq!(text(&moved, &["action"]), "moved");
    assert_eq!(id(&moved), first);
    assert!(path(&moved).ends_with("outer"), "{}", path(&moved));
}

/// A folder above a workspace was moved, and a link left in its place: the old
/// path still leads to the tree. Adopted by its new path it is the workspace
/// that it was, also when its marker is gone, and not a second one.
#[cfg(unix)]
#[test]
fn a_workspace_whose_old_path_still_leads_to_it_is_followed_not_made_twice() {
    for marked in [true, false] {
        let sb = Sandbox::new("left-link");
        let (old, new) = (sb.0.join("old"), sb.0.join("new"));
        let tree = sb.tree("old/w");
        let id = |doc: &JsonValue| text(doc, &["workspace", "workspace_id"]).to_string();
        let first = id(&sb.adopt(&tree));
        fs::rename(&old, &new).unwrap();
        std::os::unix::fs::symlink(&new, &old).unwrap();
        let now = new.join("w");
        if !marked {
            fs::remove_file(now.join(".checkpoint-workspace")).unwrap();
        }
        let moved = sb.adopt(&now);
        assert_eq!(text(&moved, &["action"]), "moved", "{marked}");
        assert_eq!(id(&moved), first);
        assert_eq!(
            text(&moved, &["workspace", "path"]),
            fs::canonicalize(&now).unwrap().to_str().unwrap()
        );
        let records = fs::read_dir(sb.project().join(".checkpoints/workspaces")).unwrap();
        let records = records.filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().ends_with(".json")
        });
        assert_eq!(records.count(), 1);
        // A copy that stands beside it is another workspace, as before.
        let copy = sb.0.join("copy");
        fs::create_dir(&copy).unwrap();
        let marker = now.join(".checkpoint-workspace");
        fs::copy(marker, copy.join(".checkpoint-workspace")).unwrap();
        assert_eq!(text(&sb.adopt(&copy), &["action"]), "copied");
    }
}

/// The same where the folder has the marker of another workspace that stands:
/// whose files they are is not for ckpt to say. Both workspaces stay as they are.
#[cfg(unix)]
#[test]
fn a_folder_that_is_followed_with_the_marker_of_another_workspace() {
    const MARKER: &str = ".checkpoint-workspace";
    let sb = Sandbox::new("left-link-marked");
    let (old, new) = (sb.0.join("old"), sb.0.join("new"));
    let tree = sb.tree("old/w");
    sb.adopt(&tree);
    let other = sb.tree("other");
    sb.adopt(&other);
    let theirs = fs::read(other.join(MARKER)).unwrap();
    fs::rename(&old, &new).unwrap();
    std::os::unix::fs::symlink(&new, &old).unwrap();
    let now = new.join("w");
    fs::write(now.join(MARKER), &theirs).unwrap();
    let records = || {
        let all = fs::read_dir(sb.project().join(".checkpoints/workspaces")).unwrap();
        let mut all: Vec<_> = all.map(|e| e.unwrap().path()).collect();
        all.retain(|path| path.extension().is_some_and(|ext| ext == "json"));
        all.sort();
        let read = |path: PathBuf| (fs::read(&path).unwrap(), path);
        all.into_iter().map(read).collect::<Vec<_>>()
    };
    let before = records();
    assert_eq!(before.len(), 2);
    let out = sb.ckpt(&["ws", "adopt", now.to_str().unwrap()]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/marker-of-another"),
        "{}",
        out.stderr
    );
    assert_eq!(records(), before);
    for folder in [&other, &now] {
        assert_eq!(fs::read(folder.join(MARKER)).unwrap(), theirs);
    }
}

/// Whether the path of a ready workspace leads to the folder cannot be asked:
/// that is no "yes". The folder is another workspace, and the record stays.
#[cfg(unix)]
#[test]
fn a_ready_workspace_whose_path_cannot_be_read_is_not_followed() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new("left-unread");
    let hidden = sb.tree("hidden/w");
    let id = |doc: &JsonValue| text(doc, &["workspace", "workspace_id"]).to_string();
    let first = id(&sb.adopt(&hidden));
    let above = hidden.parent().unwrap().to_path_buf();
    fs::set_permissions(&above, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&above).is_ok() {
        eprintln!("SKIP-LOUD: this user reads every folder; nothing to ask");
        fs::set_permissions(&above, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let tree = sb.tree("plain");
    let out = sb.ckpt(&["ws", "adopt", tree.to_str().unwrap(), "--json"]);
    fs::set_permissions(&above, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let made = json(&out);
    assert_eq!(text(&made, &["action"]), "registered");
    assert_ne!(id(&made), first);
    let again = sb.adopt(&hidden);
    assert_eq!(text(&again, &["action"]), "already_registered");
    assert_eq!(id(&again), first);
}

#[test]
fn a_lost_marker_is_reported_and_repaired_by_adopting_again() {
    let sb = Sandbox::new("marker");
    let tree = sb.tree("t");
    sb.adopt(&tree);
    fs::remove_file(tree.join(".checkpoint-workspace")).unwrap();
    let doc = json(&sb.ckpt(&["ws", "list", "--json"]));
    assert_eq!(text(&workspaces(&doc)[0], &["health"]), "marker_missing");
    assert_eq!(text(&sb.adopt(&tree), &["action"]), "marker_repaired");
    let doc = json(&sb.ckpt(&["ws", "list", "--json"]));
    assert_eq!(text(&workspaces(&doc)[0], &["health"]), "ok");
}

#[test]
fn a_damaged_registry_file_is_named_and_exits_cannot_tell() {
    let sb = Sandbox::new("damaged");
    sb.adopt(&sb.tree("t"));
    fs::write(
        sb.project()
            .join(".checkpoints/workspaces/ws-0badc0de.json"),
        "{ torn",
    )
    .unwrap();
    let out = sb.ckpt(&["ws", "list", "--json"]);
    assert_eq!(out.code, 3, "{}", out.stderr);
    let doc = json(&out);
    assert_eq!(workspaces(&doc).len(), 1);
    let damaged = get(&doc, &["damaged"]).as_array().unwrap();
    assert_eq!(damaged.len(), 1);
    assert!(text(&damaged[0], &["file"]).ends_with("ws-0badc0de.json"));
    let human = sb.ckpt(&["ws", "list"]);
    assert_eq!(human.code, 3);
    assert!(human.stdout.contains("DAMAGED"), "{}", human.stdout);
}

#[test]
fn list_status_adds_the_status_document_and_ignores_the_marker() {
    let sb = Sandbox::new("status");
    let tree = sb.tree("t");
    fs::write(tree.join(".ckptignore"), "target/\n").unwrap();
    fs::create_dir_all(tree.join("target")).unwrap();
    fs::write(tree.join("target/out"), "0123456789").unwrap();
    let gone = sb.tree("gone");
    sb.adopt(&tree);
    sb.adopt(&gone);
    fs::remove_dir_all(&gone).unwrap();

    let out = sb.ckpt(&["ws", "list", "--status", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let doc = json(&out);
    let rows = workspaces(&doc);
    assert_eq!(rows.len(), 2);
    let live = rows.iter().find(|r| text(r, &["name"]) == "t").unwrap();
    assert_eq!(text(live, &["status", "verdict"]), "ok");
    // src/lib.rs and .ckptignore are data; the marker is not.
    assert_eq!(
        get(live, &["status", "classes", "project_data", "files"]).as_int(),
        Some(2)
    );
    assert_eq!(
        get(live, &["status", "classes", "ignored", "bytes"]).as_int(),
        Some(10)
    );
    let missing = rows.iter().find(|r| text(r, &["name"]) == "gone").unwrap();
    assert_eq!(text(missing, &["health"]), "missing");
    assert!(missing.as_object().unwrap().get("status").is_none());

    let human = sb.ckpt(&["ws", "list", "--status"]);
    assert_eq!(human.code, 0);
    assert!(human.stdout.contains("saved:"), "{}", human.stdout);
    assert!(human.stdout.contains("MISSING"), "{}", human.stdout);
}

#[test]
fn the_usage_text_lists_adopt_and_list() {
    let sb = Sandbox::new("help");
    let overview = sb.ckpt(&["--help"]);
    assert!(
        overview.stdout.contains("ckpt help ws"),
        "{}",
        overview.stdout
    );
    let out = sb.ckpt(&["help", "ws"]);
    assert!(out.stdout.contains("ckpt ws adopt"), "{}", out.stdout);
    assert!(out.stdout.contains("ckpt ws list"), "{}", out.stdout);
}
