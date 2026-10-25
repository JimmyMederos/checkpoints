#![cfg(all(feature = "linked-archive-prototype", target_os = "linux"))]
mod common;
use checkpoint_format::{canonicalize, JsonObject, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::recover_linked_bundle;
use common::{mode_of, put_blob, put_record, record_json, tree_snapshot, TempDir};
use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "user.name=Bundle Test",
            "-c",
            "user.email=bundle@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn archive(store: &Path, root: &Path, id: &str) {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_str().unwrap();
            if entry.file_type().unwrap().is_dir() {
                dirs.push(JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(relative)),
                    ("mode", JsonValue::Int(mode_of(&path).into())),
                ])));
                pending.push(path);
            } else {
                assert!(entry.file_type().unwrap().is_file());
                let bytes = std::fs::read(&path).unwrap();
                files.push(JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(relative)),
                    ("kind", JsonValue::from("file")),
                    ("mode", JsonValue::Int(mode_of(&path).into())),
                    ("size", JsonValue::Int(bytes.len() as i64)),
                    ("hash", JsonValue::from(put_blob(store, &bytes))),
                ])));
            }
        }
    }
    let value = JsonValue::Object(JsonObject::from([(
        "payload",
        JsonValue::Object(JsonObject::from([
            ("entries", JsonValue::Array(files)),
            ("skipped", JsonValue::Array(vec![])),
            (
                "linked_archive",
                JsonValue::Object(JsonObject::from([
                    ("version", JsonValue::Int(1)),
                    ("root_mode", JsonValue::Int(mode_of(root).into())),
                    ("directories", JsonValue::Array(dirs)),
                ])),
            ),
        ])),
    )]));
    let hash = put_blob(store, canonicalize(&value).unwrap().as_bytes());
    put_record(store, id, &record_json(&hash));
}

#[test]
fn bundle_restores_usable_git_without_touching_originals_or_retaining_live_registrations() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new("linked-bundle");
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let main = temp.path().join("main");
    std::fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    std::fs::write(main.join("a.txt"), b"committed\n").unwrap();
    git(&main, &["add", "a.txt"]);
    git(&main, &["commit", "-qm", "initial"]);
    let lane = temp.path().join("lane");
    let sibling = temp.path().join("sibling");
    git(
        &main,
        &["worktree", "add", "-b", "lane", lane.to_str().unwrap()],
    );
    git(
        &main,
        &[
            "worktree",
            "add",
            "-b",
            "sibling",
            sibling.to_str().unwrap(),
        ],
    );
    std::fs::write(lane.join("a.txt"), b"working edit\n").unwrap();
    std::fs::write(lane.join("notes.txt"), b"untracked\0notes\n").unwrap();
    std::fs::write(lane.join(".checkpoint-workspace"), b"original marker").unwrap();
    let head = git(&lane, &["rev-parse", "HEAD"]);
    let original = tree_snapshot(temp.path());
    let store = temp.path().join("store");
    let work_id = "a".repeat(64);
    let common_id = "b".repeat(64);
    archive(&store, &lane, &work_id);
    archive(&store, &main.join(".git"), &common_id);
    let out = temp.path().join("bundle");
    let receipt = recover_linked_bundle(
        &store,
        &work_id,
        &common_id,
        "lane",
        &out,
        &BudgetPolicy::new(),
    )
    .unwrap();
    assert_eq!(
        receipt.get("archive_pins_released"),
        Some(&JsonValue::Bool(false))
    );
    let recovered = out.join("workspace");
    assert_eq!(git(&recovered, &["rev-parse", "HEAD"]), head);
    git(&recovered, &["fsck", "--full"]);
    assert_eq!(git(&recovered, &["show", "HEAD:a.txt"]), b"committed\n");
    assert_eq!(
        std::fs::read(recovered.join("a.txt")).unwrap(),
        b"working edit\n"
    );
    assert_eq!(
        std::fs::read(recovered.join("notes.txt")).unwrap(),
        b"untracked\0notes\n"
    );
    assert!(!recovered.join(".checkpoint-workspace").exists());
    assert_eq!(
        std::fs::read(out.join("original-metadata/workspace-marker")).unwrap(),
        b"original marker"
    );
    assert_eq!(
        std::fs::read(out.join("original-metadata/common.config")).unwrap(),
        std::fs::read(main.join(".git/config")).unwrap()
    );
    assert!(out
        .join("original-metadata/other-worktrees/sibling/gitdir")
        .is_file());
    assert!(!out.join("git-common/worktrees/sibling").exists());
    let list = String::from_utf8(git(&recovered, &["worktree", "list", "--porcelain"])).unwrap();
    assert!(!list.contains(sibling.to_str().unwrap()));
    for (path, hash) in original {
        assert_eq!(
            checkpoint_format::sha256_hex(&std::fs::read(temp.path().join(path)).unwrap()),
            hash
        );
    }
    let before = tree_snapshot(&out);
    assert!(recover_linked_bundle(
        &store,
        &work_id,
        &common_id,
        "lane",
        &out,
        &BudgetPolicy::new()
    )
    .is_err());
    assert_eq!(tree_snapshot(&out), before);
    let invalid = temp.path().join("invalid");
    assert!(recover_linked_bundle(
        &store,
        &work_id,
        &common_id,
        "../lane",
        &invalid,
        &BudgetPolicy::new()
    )
    .is_err());
    assert!(!invalid.exists());
}

#[test]
fn incomplete_or_external_object_archives_never_publish_a_usable_bundle_receipt() {
    use std::os::unix::fs::PermissionsExt;
    for unsupported in [
        "objects/info/alternates",
        "objects/info/http-alternates",
        "shallow",
        "objects/pack/pack-abc.promisor",
        "missing-content",
    ] {
        let temp = TempDir::new("bundle-refusal");
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let source = temp.path().join("source");
        let common = temp.path().join("common");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir_all(common.join("worktrees/lane")).unwrap();
        std::fs::write(source.join(".git"), b"gitdir: /original/worktrees/lane\n").unwrap();
        std::fs::write(source.join("notes"), b"unique data\n").unwrap();
        std::fs::write(common.join("worktrees/lane/gitdir"), b"/original/.git\n").unwrap();
        std::fs::write(common.join("worktrees/lane/commondir"), b"../..\n").unwrap();
        std::fs::write(common.join("config"), b"[core]\nbare = false\n").unwrap();
        if unsupported != "missing-content" {
            let path = common.join(unsupported);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"/outside/original/objects\n").unwrap();
        }
        let store = temp.path().join("store");
        let work_id = "c".repeat(64);
        let common_id = "d".repeat(64);
        archive(&store, &source, &work_id);
        archive(&store, &common, &common_id);
        if unsupported == "missing-content" {
            let hash = checkpoint_format::sha256_hex(b"unique data\n");
            std::fs::remove_file(store.join("objects").join(&hash[..2]).join(hash)).unwrap();
        }
        let before = tree_snapshot(&store);
        let out = temp.path().join("partial");
        let refusal = recover_linked_bundle(
            &store,
            &work_id,
            &common_id,
            "lane",
            &out,
            &BudgetPolicy::new(),
        )
        .unwrap_err();
        let expected = if unsupported == "missing-content" {
            "recovery incomplete"
        } else if unsupported.ends_with(".promisor") {
            "promisor or unsupported pack metadata"
        } else {
            "external or incomplete object database"
        };
        assert!(
            refusal.message.contains(expected),
            "{unsupported}: {refusal}"
        );
        assert!(out.is_dir(), "partial output must remain for inspection");
        assert!(!out.join("RECOVERY.json").exists());
        assert_eq!(tree_snapshot(&store), before);
        assert_eq!(
            std::fs::read(source.join("notes")).unwrap(),
            b"unique data\n"
        );
    }
}
