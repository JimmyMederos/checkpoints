//! Setup, capture and restore agree on which rules cover a worktree.

use super::*;

#[test]
fn toolchain_names_never_hide_source_edits_on_setup() {
    for setup in ["init", "protect"] {
        let world = World::new(&format!("source-{setup}"));
        let app = world.app();
        let files = [
            "src/main/java/example/build/Version.java",
            "src/target/Version.java",
            "lib/bin/tool.cs",
            "src/obj/model.cs",
            "target/notes",
            "build/helpers.gradle",
        ];
        for marker in ["Cargo.toml", "pom.xml", "build.gradle", "App.csproj"] {
            fs::write(app.join(marker), "").unwrap();
        }
        for name in files {
            let path = app.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "original").unwrap();
        }
        git(&app, &["add", "-A"]);
        git(&app, &["commit", "-q", "-m", "sources"]);
        for name in files {
            fs::write(app.join(name), "edited").unwrap();
        }
        let out = world.ckpt(&[setup]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert!(!app.join(".ckptignore").exists());
        if setup == "init" {
            world.doc(&["save"], 0);
        }
        let back = world.at("back");
        let out = world.ckpt(&["materialize", "main", back.to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        for name in files {
            assert_eq!(
                fs::read_to_string(back.join(name)).unwrap(),
                "edited",
                "{setup} {name}"
            );
        }
    }
}

#[test]
fn an_inherited_utf16_policy_blocks_save_and_restore_before_changing_files() {
    let world = World::new("bad-inherited");
    let one = world.at("one");
    let workspace = id(&world.set_up(), "one");
    let head = || {
        let name = checkpoint_format::heads::head_filename(&workspace).unwrap();
        fs::read(world.store().join("heads").join(name)).unwrap()
    };
    let before = head();
    let rules: Vec<u8> = "\u{feff}notes/\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    fs::write(world.app().join(".ckptignore"), rules).unwrap();
    fs::create_dir(one.join("notes")).unwrap();
    fs::write(one.join("notes/mine"), "mine").unwrap();
    fs::write(one.join("a.txt"), "edited").unwrap();

    for command in [
        &["ws", "save", &workspace][..],
        &[
            "restore-files",
            "main",
            "--root",
            one.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    ] {
        let refusal = world.doc(command, 3);
        assert_eq!(text(&refusal, &["code"]), "ws/policy-unreadable");
        let reason = text(&refusal, &["message"]);
        assert!(
            reason.contains("UTF-8") && reason.contains(".ckptignore"),
            "{reason}"
        );
        assert_eq!(fs::read_to_string(one.join("notes/mine")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(one.join("a.txt")).unwrap(), "edited");
        assert_eq!(head(), before);
    }
}
