use super::{
    ckpt_as_user, fs, home_store, in_private_mounts, mounts_available, run_as, sh_quote, user_name,
    Command, World, BIN,
};

#[test]
fn h68_no_verb_adopts_the_home_directorys_store_for_a_directory_under_it() {
    let (w, newproj) = home_store("home-store");
    let store = w.home().join(".checkpoints");
    let before = w.heads(&w.home());
    let cases: Vec<Vec<&str>> = vec![
        vec!["save"],
        vec!["undo"],
        vec!["delete", "main", "--force"],
        vec!["gc", "--yes"],
        vec!["overwrite", "main", "main", "--yes"],
        vec!["fork", "main", "x", "--yes"],
        vec!["load", "main", "--yes"],
        vec!["heads"],
        vec!["log"],
        vec!["ws", "adopt", "."],
    ];
    for args in cases {
        let out = w.run(&newproj, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.starts_with("REFUSED [cli/discovered-home]"),
            "{args:?}: {}",
            out.stderr
        );
        assert!(out.stderr.contains("--store"), "{args:?}: {}", out.stderr);
    }
    assert_eq!(
        w.heads(&w.home()),
        before,
        "something acted on the home store"
    );
    assert!(!newproj.join(".checkpoint-workspace").exists());
    // Stating the store is the person's own decision.
    let stated = w.run(&newproj, &["heads", "--store", store.to_str().unwrap()]);
    assert_eq!(stated.code, 0, "{}{}", stated.stdout, stated.stderr);
    // And from the home directory itself it is simply its store.
    assert_eq!(w.run(&w.home(), &["heads"]).code, 0);
    // A project under home with its own store is untouched by the rule.
    assert_eq!(w.run(&newproj, &["init", "--project", "newproj"]).code, 0);
    assert_eq!(w.run(&newproj, &["save"]).code, 0);
}

// ------------------- H68: a discovered store is named by the verbs that change it

#[test]
fn h68_a_verb_that_changes_a_store_found_above_you_names_it() {
    let w = World::initialised_and_saved("names-store");
    let store = w.store();
    let deep = w.proj().join("src/deep");
    let text = w.run(&deep, &["fork", "main", "side", "--yes"]);
    assert_eq!(text.code, 0, "{}{}", text.stdout, text.stderr);
    assert!(
        text.stdout
            .lines()
            .any(|l| l == format!("store: {}", store.display())),
        "{}",
        text.stdout
    );
    let json = w.run(&deep, &["delete", "side", "--json"]);
    assert_eq!(json.code, 0, "{}{}", json.stdout, json.stderr);
    let doc = checkpoint_format::parse_json(&json.stdout).unwrap();
    assert_eq!(
        doc.as_object()
            .and_then(|d| d.get("store"))
            .and_then(|s| s.as_str()),
        Some(store.to_str().unwrap())
    );
    // Stated, or right here, there is nothing to announce.
    let here = w.run(&w.proj(), &["fork", "main", "again", "--yes"]);
    assert!(!here.stdout.contains("store:"), "{}", here.stdout);
    let stated = w.run(
        &deep,
        &[
            "fork",
            "main",
            "third",
            "--yes",
            "--store",
            store.to_str().unwrap(),
        ],
    );
    assert!(!stated.stdout.contains("store:"), "{}", stated.stdout);
    // Read-only verbs do not add lines.
    assert!(!w.run(&deep, &["heads"]).stdout.contains("store:"));
}

#[test]
fn a_relative_home_still_blocks_discovery_of_its_store_on_unix() {
    let (w, _) = home_store("relative-home");
    let out = run_as(&w, &w.proj(), &["heads"], Some(".."), Some(&w.base));
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [cli/discovered-home]"),
        "{}",
        out.stderr
    );
}

#[test]
fn h68_an_unset_empty_or_nonexistent_home_still_recognises_the_account_home() {
    let (w, newproj) = home_store("home-unresolved");
    let before = w.heads(&w.home());
    for home_env in [None, Some(""), Some("/nonexistent-home-for-ckpt")] {
        for args in [vec!["save"], vec!["undo"], vec!["gc", "--yes"]] {
            let out = run_as(&w, &newproj, &args, home_env, Some(&w.home()));
            assert_eq!(
                out.code, 1,
                "HOME={home_env:?} {args:?}: {}{}",
                out.stdout, out.stderr
            );
            assert!(
                out.stderr.starts_with("REFUSED [cli/discovered-home]"),
                "HOME={home_env:?} {args:?}: {}",
                out.stderr
            );
            // Recognised as home through the account database, not merely
            // refused for being unable to tell.
            assert!(
                out.stderr.contains("in your home directory"),
                "HOME={home_env:?} {args:?}: {}",
                out.stderr
            );
        }
    }
    assert_eq!(
        w.heads(&w.home()),
        before,
        "something acted on the home store"
    );
}

#[test]
fn h68_with_no_home_known_at_all_a_store_found_above_is_refused() {
    let (w, newproj) = home_store("home-unknown");
    let before = w.heads(&w.home());
    for home_env in [None, Some(""), Some("/nonexistent-home-for-ckpt")] {
        for args in [
            vec!["save"],
            vec!["undo"],
            vec!["gc", "--yes"],
            vec!["heads"],
        ] {
            let out = run_as(&w, &newproj, &args, home_env, None);
            assert_eq!(
                out.code, 1,
                "HOME={home_env:?} {args:?}: {}{}",
                out.stdout, out.stderr
            );
            assert!(
                out.stderr.starts_with("REFUSED [cli/discovered-home]"),
                "{}",
                out.stderr
            );
            assert!(
                out.stderr
                    .contains("cannot tell where your home directory is"),
                "{}",
                out.stderr
            );
        }
    }
    assert_eq!(w.heads(&w.home()), before);
    // A store in the working directory is never in question, home known or not.
    let here = run_as(&w, &w.home(), &["heads"], None, None);
    assert_eq!(here.code, 0, "{}{}", here.stdout, here.stderr);
}

#[test]
fn h68_the_account_database_hook_is_ignored_without_its_gate() {
    let (w, newproj) = home_store("home-hook-gate");
    // The real account database names a home for this user, so with the hook
    // ignored a home is known (and is not the scratch home).
    let uid = String::from_utf8_lossy(&Command::new("id").arg("-u").output().unwrap().stdout)
        .trim()
        .to_string();
    let real = fs::read_to_string("/etc/passwd").unwrap_or_default();
    if !real
        .lines()
        .any(|l| l.split(':').nth(2) == Some(uid.as_str()))
    {
        println!("SKIPPED (no passwd entry for this user): the hook gate");
        return;
    }
    // An empty database would, if honoured, leave no home known and refuse
    // ("cannot tell"). Without the gate it must change nothing: the real
    // database is used, a home is known, and this scratch store is not it.
    let empty = w.base.join("empty-passwd");
    fs::write(&empty, "").unwrap();
    for gate in [None, Some("0"), Some("yes")] {
        let mut command = Command::new(BIN);
        command
            .current_dir(&newproj)
            .args(["heads"])
            .env("PWD", &newproj)
            .env_remove("HOME")
            .env("CHECKPOINT_RS_PASSWD_FILE", &empty);
        match gate {
            Some(value) => command.env("CHECKPOINT_ALLOW_TEST_HOOKS", value),
            None => command.env_remove("CHECKPOINT_ALLOW_TEST_HOOKS"),
        };
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("cannot tell where your home directory is"),
            "gate {gate:?}: the hook was honoured: {stderr}"
        );
    }
    // With the gate, the same call is the "no home known" refusal.
    let gated = run_as(&w, &newproj, &["heads"], None, None);
    assert!(
        gated
            .stderr
            .contains("cannot tell where your home directory is"),
        "{}",
        gated.stderr
    );
}

#[test]
fn h68_a_bind_mount_of_home_is_home_but_a_volumes_own_store_is_used_from_below() {
    if !mounts_available("h68_a_bind_mount_of_home_is_home_but_a_volumes_own_store") {
        return;
    }
    let (w, newproj) = home_store("home-bind");
    let bind = w.base.join("bind");
    fs::create_dir_all(&bind).unwrap();
    let vol = w.base.join("vol");
    fs::create_dir_all(&vol).unwrap();
    let user = user_name();
    let before = w.heads(&w.home());
    let _ = newproj;
    // A volume with a store of its own at its root, and a directory below it.
    let script = format!(
        "mount --bind {home} {bind} || exit 99\n\
         mount -t tmpfs tmpfs {vol} || exit 98\n\
         chown {user} {vol}\n\
         mkdir -p {vol}/deep/er && chown -R {user} {vol}\n\
         echo == init-volume\n\
         {init_vol}\n\
         echo == bind-undo\n\
         {bind_undo}\n\
         echo == bind-gc\n\
         {bind_gc}\n\
         echo == volume-below\n\
         {vol_below}\n\
         echo == volume-heads-below\n\
         {vol_heads}\n\
         echo == volume-itself\n\
         {vol_here}\n",
        home = sh_quote(w.home().to_str().unwrap()),
        bind = sh_quote(bind.to_str().unwrap()),
        vol = sh_quote(vol.to_str().unwrap()),
        init_vol = ckpt_as_user(&w, &vol, &["init", "--project", "vol"]),
        bind_undo = ckpt_as_user(&w, &bind.join("code/newproj"), &["undo"]),
        bind_gc = ckpt_as_user(&w, &bind.join("code/newproj"), &["gc", "--yes"]),
        vol_below = ckpt_as_user(&w, &vol.join("deep/er"), &["save"]),
        vol_here = ckpt_as_user(&w, &vol, &["heads"]),
        vol_heads = ckpt_as_user(&w, &vol.join("deep/er"), &["heads"]),
    );
    let (_, all) = in_private_mounts(&script);
    let section = |name: &str| -> String {
        let start = all
            .find(&format!("== {name}"))
            .unwrap_or_else(|| panic!("{name}:\n{all}"));
        let rest = &all[start..];
        let end = rest[3..].find("\n== ").map_or(rest.len(), |e| e + 3);
        rest[..end].to_string()
    };
    assert!(section("init-volume").contains("RC=0"), "{all}");
    for name in ["bind-undo", "bind-gc"] {
        let text = section(name);
        assert!(
            text.contains("REFUSED [cli/discovered-home]"),
            "{name}: {all}"
        );
        assert!(text.contains("your home directory"), "{name}: {all}");
    }
    // A store at the root of a volume that is not home (a project on its own
    // volume, a Docker bind of the working directory) is an ordinary store:
    // used from below, as git uses a .git, and named in the receipt.
    let below = section("volume-below");
    assert!(
        below.contains("RC=0") && !below.contains("REFUSED"),
        "{all}"
    );
    assert!(
        below.contains(&format!("(root {})", vol.display())),
        "{all}"
    );
    assert!(
        below.contains(&format!("store: {}/.checkpoints", vol.display())),
        "{all}"
    );
    let heads_below = section("volume-heads-below");
    assert!(
        heads_below.contains("RC=0") && !heads_below.contains("REFUSED"),
        "{all}"
    );
    // From the volume's own root it is simply its store.
    assert!(section("volume-itself").contains("RC=0"), "{all}");
    assert_eq!(
        w.heads(&w.home()),
        before,
        "something acted on the home store"
    );
}
