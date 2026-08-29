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
