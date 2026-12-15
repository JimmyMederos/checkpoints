use std::fs;

use super::{write, Sandbox};

#[test]
fn reclaim_preview_uses_the_original_store_from_another_project() {
    let original = Sandbox::new("reclaim-advice-store");
    let other = Sandbox::new("reclaim-advice-other");
    let tree = original.tree("alpha");
    write(
        &tree,
        "original-rescue-only.txt",
        "from the original store\n",
    );
    let head = original.adopt(&tree);
    let reclaimed = original.ckpt(&["ws", "reclaim", "alpha", "--store", ".checkpoints", "--yes"]);
    assert_eq!(
        reclaimed.code, 0,
        "{}{}",
        reclaimed.stdout, reclaimed.stderr
    );
    let forked = other.ckpt(&["fork", "main", &head, "--yes"]);
    assert_eq!(forked.code, 0, "{}{}", forked.stdout, forked.stderr);

    let command = reclaimed
        .stdout
        .split('`')
        .find(|part| part.starts_with("ckpt restore-files "))
        .unwrap();
    let store = checkpoint_format::shell_quote(original.store().to_str().unwrap());
    assert!(command.contains(&format!("--store={store}")), "{command}");
    let target = other.0.join("preview");
    fs::create_dir(&target).unwrap();
    let command = command
        .replacen(
            "ckpt",
            &checkpoint_format::shell_quote(env!("CARGO_BIN_EXE_ckpt")),
            1,
        )
        .replace(
            "'<empty dir>'",
            &checkpoint_format::shell_quote(target.to_str().unwrap()),
        );
    // Pasted into the shell the platform's users have.
    let (shell, pasted) = if cfg!(windows) {
        ("powershell", format!("& {command} --json"))
    } else {
        ("sh", format!("{command} --json"))
    };
    let out = std::process::Command::new(shell)
        .args([if cfg!(windows) { "-Command" } else { "-c" }, &pasted])
        .current_dir(other.project())
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success() && stdout.contains("original-rescue-only.txt"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(target.read_dir().unwrap().next().is_none());
}
