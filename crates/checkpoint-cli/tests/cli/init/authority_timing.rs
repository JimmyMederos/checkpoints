use std::process::Command;

use super::support::{config, init_args, rust, World, BIN};

#[test]
fn two_real_initializers_converge_on_one_config() {
    let world = World::new("concurrent");
    let args = init_args(&world, &["init", "--project", "concurrent"]);
    let mut first = Command::new(BIN)
        .args(&args)
        .current_dir(&world.root)
        .env_remove("CHECKPOINT_ENV_KEY")
        .spawn()
        .unwrap();
    let mut second = Command::new(BIN)
        .args(&args)
        .current_dir(&world.root)
        .env_remove("CHECKPOINT_ENV_KEY")
        .spawn()
        .unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    let stored = config(&world.store);
    assert_eq!(
        stored
            .get("project_id")
            .and_then(checkpoint_format::JsonValue::as_str),
        Some("concurrent")
    );
    assert_eq!(
        stored
            .get("root_id")
            .and_then(checkpoint_format::JsonValue::as_str),
        Some("concurrent")
    );
    assert_eq!(rust(&world, &args).code, 0);
}

#[test]
fn non_directory_store_component_refuses_without_replacement() {
    let world = World::new("store-file");
    std::fs::write(&world.store, b"sentinel").unwrap();
    let args = init_args(&world, &["init", "--project", "hostile"]);
    let out = rust(&world, &args);
    assert_eq!(out.code, 1);
    assert_eq!(std::fs::read(&world.store).unwrap(), b"sentinel");
}

#[test]
fn held_bootstrap_lock_refuses_without_stealing_owner() {
    let world = World::new("held-lock");
    std::fs::create_dir_all(&world.store).unwrap();
    let mut lock = checkpoint_store::StoreLock::new(&world.store).unwrap();
    lock.acquire("held-by-test").unwrap();
    let owner = std::fs::read(lock.file()).unwrap();
    let args = init_args(&world, &["init", "--project", "locked"]);
    let out = rust(&world, &args);
    assert_eq!(out.code, 1);
    assert!(out.stderr.starts_with("REFUSED [lock/held]"));
    assert_eq!(std::fs::read(lock.file()).unwrap(), owner);
    assert!(lock.release().unwrap());
}

#[cfg(unix)]
#[test]
fn filesystem_root_default_project_refuses_before_store_creation() {
    let world = World::new("root-cwd");
    let selected = world.root.join("must-stay-absent");
    let output = Command::new(BIN)
        .args(["--store", selected.to_str().unwrap(), "init"])
        .current_dir("/")
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .starts_with("REFUSED [store/no-project]"));
    assert!(!selected.exists());
}

#[cfg(unix)]
#[test]
fn symlinked_store_root_refuses_without_touching_target() {
    use std::os::unix::fs::symlink;

    let world = World::new("symlink-root");
    let target = world.root.join("outside");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("sentinel"), b"untouched").unwrap();
    symlink(&target, &world.store).unwrap();
    let args = init_args(&world, &["init", "--project", "hostile"]);
    let out = rust(&world, &args);
    assert_eq!(out.code, 1);
    assert_eq!(
        std::fs::read(target.join("sentinel")).unwrap(),
        b"untouched"
    );
    assert_eq!(
        std::fs::read_dir(&target)
            .unwrap()
            .map(Result::unwrap)
            .map(|entry| entry.file_name())
            .collect::<Vec<_>>(),
        ["sentinel"]
    );
}

#[cfg(unix)]
#[test]
fn symlinked_ancestor_refuses_without_touching_target() {
    use std::os::unix::fs::symlink;

    let world = World::new("symlink-ancestor");
    let target = world.root.join("outside-parent");
    let link = world.root.join("linked-parent");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("sentinel"), b"untouched").unwrap();
    symlink(&target, &link).unwrap();
    let selected = link.join("store");
    let args = [
        "--store",
        selected.to_str().unwrap(),
        "init",
        "--project",
        "hostile",
    ];
    let out = rust(&world, &args);
    assert_eq!(out.code, 1);
    assert_eq!(
        std::fs::read(target.join("sentinel")).unwrap(),
        b"untouched"
    );
    assert!(!target.join("store").exists());
}
