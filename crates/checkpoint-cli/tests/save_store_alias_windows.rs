//! Windows: a capture root that is inside the store refuses
//! `files/root-inside-store`, however it is spelled: through a junction, or
//! in another case (NTFS folds case). The check compares the paths the two
//! held handles report, component by component, so a sibling whose name
//! merely starts like the store's is not inside it.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn ckpt(cwd: &Path, args: &[&str]) -> (i32, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("spawn ckpt");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code().unwrap_or(-1), text)
}

fn save_root(project: &Path, root: &str) -> (i32, String) {
    ckpt(
        project,
        &[
            "save",
            "--store",
            ".checkpoints",
            "--root",
            root,
            "--allow-unchanged",
        ],
    )
}

#[test]
fn a_root_inside_the_store_refuses_however_it_is_spelled() {
    let scratch = Scratch(
        std::env::temp_dir().join(format!("ckpt-root-in-store-win-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&scratch.0);
    let project = scratch.0.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("README.md"), b"hello\n").unwrap();
    let (code, out) = ckpt(&project, &["init", "--project", "rootalias"]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = ckpt(&project, &["save", "-m", "first"]);
    assert_eq!(code, 0, "{out}");

    // A junction outside the project to the store's heads directory.
    let link = scratch.0.join("heads-junction");
    let made = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(project.join(".checkpoints").join("heads"))
        .output()
        .expect("run mklink");
    assert!(made.status.success(), "{made:?}");
    for root in [
        link.to_str().unwrap().to_string(),
        ".CHECKPOINTS\\Heads".to_string(),
    ] {
        let (code, out) = save_root(&project, &root);
        assert_ne!(code, 0, "{root}: {out}");
        assert!(out.contains("files/root-inside-store"), "{root}: {out}");
    }

    // A sibling whose name starts like the store's is outside it.
    let sibling = project.join(".checkpoints-other");
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(sibling.join("notes.txt"), b"mine\n").unwrap();
    let (code, out) = save_root(&project, ".checkpoints-other");
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains("root-inside-store"), "{out}");
}
