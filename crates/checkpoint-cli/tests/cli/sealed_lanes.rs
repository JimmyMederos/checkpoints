//! A store an older ckpt wrote, whose first checkpoint holds sealed
//! environment values (`env`) and state cursors (`state`) beside its files.
//! This version writes neither lane and does not open the values. The files
//! in that checkpoint come back all the same, and nothing of it is deleted.

use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;

use super::support::{copy_dir, corpus_dir, field, json_stdout, run_cli, run_cli_at, tempdir};

/// The fixture's first checkpoint (files, env, state) and its child (files).
const SEALED: &str = "982971861fd429ef7b0ccccf101f0fb8094a54734ab130870c9c208a2480e938";
/// The object that holds the sealed values.
const ENV_MANIFEST: &str = "72a3c8099500e3f44b81ac4e70a1a8250d11bb6e8ffa095f1295dc88825f571d";
/// 2026-01-07, a day after the fixture's last checkpoint.
const NOW: f64 = 1_767_744_000_000.0;

struct World {
    dir: checkpoint_testdir::TestDir,
}

impl World {
    /// The fixture, and a tree beside it that holds its latest files.
    fn new(tag: &str) -> World {
        let dir = tempdir(tag);
        copy_dir(
            &corpus_dir().join("fixtures/full-lanes"),
            &dir.join("store"),
        );
        let world = World { dir };
        world.ok(&["materialize", "main", world.path("tree").to_str().unwrap()]);
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn run(&self, args: &[&str]) -> super::support::Outcome {
        run_cli_at(&self.path("store"), NOW, args)
    }

    fn ok(&self, args: &[&str]) -> super::support::Outcome {
        let outcome = self.run(args);
        assert_eq!(
            outcome.code, 0,
            "{args:?}: {}{}",
            outcome.stdout, outcome.stderr
        );
        outcome
    }

    fn notes(&self, tree: &str) -> String {
        std::fs::read_to_string(self.path(tree).join("notes.md")).unwrap()
    }

    fn env_manifest(&self) -> PathBuf {
        self.path("store/objects")
            .join(&ENV_MANIFEST[..2])
            .join(ENV_MANIFEST)
    }

    /// Verify, and expect nothing wrong but the one finding about the values.
    fn verify_says_it_once(&self) {
        let outcome = self.run(&["verify", "--json"]);
        assert_eq!(outcome.code, 3, "{}", outcome.stderr);
        let verdict = json_stdout(&outcome, "verify");
        assert_eq!(field(&verdict, "state"), Some(&"cannot-tell".into()));
        let counts = field(&verdict, "counts").unwrap();
        assert_eq!(field(counts, "damaged"), Some(&JsonValue::Int(0)));
        let findings = field(&verdict, "findings").unwrap().as_array().unwrap();
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(field(&findings[0], "id"), Some(&SEALED.into()));
        assert_eq!(field(&findings[0], "lane"), Some(&"env".into()));
    }
}

fn arg(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn the_views_read_a_checkpoint_with_sealed_values() {
    let world = World::new("sealed-views");
    let log = world.ok(&["log", "--all"]).stdout;
    assert!(log.contains(&SEALED[..8]), "{log}");

    let show = world.ok(&["show", SEALED]).stdout;
    assert!(show.contains("lanes: env, files, state"), "{show}");
    assert_eq!(
        show.matches("sealed environment values").count(),
        1,
        "{show}"
    );
    let show = json_stdout(&world.ok(&["show", SEALED, "--json"]), "show");
    let plan = field(&show, "restore_plan").unwrap();
    let lanes = |key: &str| -> Vec<String> {
        let rows = field(plan, key).unwrap().as_array().unwrap();
        rows.iter()
            .map(|row| field(row, "lane").unwrap().as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(lanes("apply"), ["files"]);
    assert_eq!(lanes("excluded"), ["env", "state"]);

    let diff = world.ok(&["diff", SEALED, "main"]).stdout;
    assert!(diff.contains("notes.md"), "{diff}");

    let verify = world.run(&["verify"]);
    assert_eq!(verify.code, 3);
    assert_eq!(
        verify.stdout.matches("sealed environment value").count(),
        1,
        "{}",
        verify.stdout
    );
    assert!(!verify.stdout.contains("DAMAGED"), "{}", verify.stdout);
    world.verify_says_it_once();
}

#[test]
fn the_files_of_a_checkpoint_with_sealed_values_come_back() {
    let world = World::new("sealed-files");
    let new = world.notes("tree");
    world.ok(&["materialize", SEALED, arg(&world.path("old"))]);
    let old = world.notes("old");
    assert_ne!(old, new);

    let prove = world.ok(&["prove", SEALED, "--no-tree"]);
    assert!(prove.stdout.contains("PROVED"), "{}", prove.stdout);

    let tree = world.path("tree");
    let into_tree = ["--root", arg(&tree), "--yes", "--accept-different-root"];
    let with = |args: &[&'static str]| -> Vec<String> {
        args.iter()
            .chain(into_tree.iter())
            .map(|word| word.to_string())
            .collect()
    };
    let run = |args: Vec<String>, tail: &[&str]| {
        let mut words: Vec<&str> = args.iter().map(String::as_str).collect();
        words.extend(tail);
        world.ok(&words);
    };
    run(with(&["restore-files", SEALED]), &[]);
    assert_eq!(world.notes("tree"), old, "restore-files");

    run(with(&["load", "main"]), &[]);
    assert_eq!(world.notes("tree"), new, "load of the newer checkpoint");

    run(with(&["take", SEALED]), &["--", "notes.md"]);
    assert_eq!(world.notes("tree"), old, "take");

    // A head at that checkpoint loads like any other.
    world.ok(&["fork", SEALED, "first", "--yes"]);
    run(with(&["load", "main"]), &[]);
    run(with(&["load", "first"]), &[]);
    assert_eq!(world.notes("tree"), old, "load of the checkpoint itself");
}

#[test]
fn nothing_of_a_checkpoint_with_sealed_values_is_collected() {
    let world = World::new("sealed-gc");
    let before = std::fs::read(world.env_manifest()).unwrap();
    // Everything in the store is years old by this clock, and an object
    // nothing references is really there to be collected.
    let orphan_hash = checkpoint_format::sha256_hex(b"orphan");
    let orphan = world
        .path("store/objects")
        .join(&orphan_hash[..2])
        .join(&orphan_hash);
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, b"orphan").unwrap();
    let far = 2_000_000_000_000.0;
    let gc = run_cli_at(&world.path("store"), far, &["gc", "--yes"]);
    assert_eq!(gc.code, 0, "{}{}", gc.stdout, gc.stderr);
    assert!(!orphan.exists(), "the collection ran: {}", gc.stdout);
    assert_eq!(std::fs::read(world.env_manifest()).unwrap(), before);
    world.verify_says_it_once();

    let upgrade = world.ok(&["upgrade", "--yes"]);
    assert_eq!(
        std::fs::read(world.env_manifest()).unwrap(),
        before,
        "{}",
        upgrade.stdout
    );
    world.verify_says_it_once();
}

#[test]
fn restore_says_it_was_removed_whatever_follows_it() {
    for args in [
        &["restore"][..],
        &["restore", "main", "--scopes", "process", "--dry-run"],
        &["restore", "--lanes=env", "--key-file", "k"],
        &["restore", "--help"],
        &["help", "restore"],
    ] {
        let outcome = run_cli(args);
        assert_eq!(outcome.code, 2, "{args:?}: {}", outcome.stderr);
        assert!(outcome.stdout.is_empty(), "{args:?}: {}", outcome.stdout);
        let first = outcome.stderr.lines().next().unwrap_or("");
        assert!(
            first.contains("`ckpt restore` was removed"),
            "{args:?}: {}",
            outcome.stderr
        );
        for other in ["`ckpt load`", "`ckpt take`", "`ckpt restore-files`"] {
            assert!(first.contains(other), "{args:?}: {first}");
        }
    }
    // The key it took is refused like any flag that is not there.
    let outcome = run_cli(&["verify", "--key-file", "k"]);
    assert_eq!(outcome.code, 2);
    assert!(
        outcome.stderr.contains("unknown flag: --key-file"),
        "{}",
        outcome.stderr
    );
}
