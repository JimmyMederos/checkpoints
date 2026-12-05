//! Native restore admission on both staged APFS images.
#![cfg(target_os = "macos")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_cas::BlobReader;
use checkpoint_format::layout::layout;
use checkpoint_format::{sha256_hex, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::StdRootedDir;
use checkpoint_reconcile::announce::{ManifestEntry as Write, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_reconcile::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_reconcile::{
    plan_reconcile, Conflict, Effect, LiveTreeAuthority, ManifestEntry, ObservedEntry,
    ReconcilePolicy, RescueDigests, RescueRef, RescueSink, TreeManifest, TreeObservation,
};

#[derive(Debug, PartialEq, Eq)]
enum Node {
    Directory,
    File(Vec<u8>),
    Link(PathBuf),
}

fn snapshot(root: &Path) -> BTreeMap<String, Node> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Node>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            let kind = entry.file_type().unwrap();
            let node = if kind.is_dir() {
                walk(root, &path, out);
                Node::Directory
            } else if kind.is_symlink() {
                Node::Link(fs::read_link(path).unwrap())
            } else {
                Node::File(fs::read(path).unwrap())
            };
            out.insert(rel, node);
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

const RESCUE_HEAD: &str = "heads/rescue-test.json";
const RESTORED: &[u8] = b"bytes from the checkpoint\n";

struct Fixture {
    tree: PathBuf,
    store: PathBuf,
    authority: LiveTreeAuthority,
    blobs: BlobReader,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let tree =
            std::env::temp_dir().join(format!("ckpt-apfs-restore-{tag}-{}", std::process::id()));
        fs::create_dir_all(tree.parent().unwrap()).unwrap();
        fs::create_dir(&tree).unwrap();
        let store = tree.join(".checkpoints");
        fs::create_dir_all(store.join("heads")).unwrap();
        fs::write(store.join("heads/main.json"), b"store sentinel").unwrap();
        fs::write(tree.join("delete-me"), b"unsaved target data").unwrap();
        let rooted = StdRootedDir::open(&tree).unwrap();
        assert!(rooted
            .apfs_name_policy()
            .expect("test directory must be APFS")
            .folds_case());
        let authority = LiveTreeAuthority::from_rooted(rooted, &tree).unwrap();
        let blobs = BlobReader::new(&layout(&store));
        let blob_path = blobs.path_for(&ContentHash::new(sha256_hex(RESTORED)).unwrap());
        fs::create_dir_all(blob_path.parent().unwrap()).unwrap();
        fs::write(blob_path, RESTORED).unwrap();
        Self {
            tree,
            store,
            authority,
            blobs,
        }
    }

    fn policy(&self) -> ReconcilePolicy {
        ReconcilePolicy {
            apfs_names: self.authority.apfs_names(),
            store_prefix: Some(".checkpoints".into()),
            ..ReconcilePolicy::default()
        }
    }

    fn plan(&self, writes: Vec<Write>, deletes: &[&str]) -> RestorePlan {
        RestorePlan {
            delete_paths: deletes.iter().map(|path| (*path).to_string()).collect(),
            source_tip: None,
            entries: writes,
            store_root_real: Some(self.authority.root_real().join(".checkpoints")),
            floor_paths: Vec::new(),
            protected_by_boundary: Vec::new(),
            inert_by_boundary: Vec::new(),
            root_override: None,
        }
    }

    fn assert_refuses(&self, plan: &RestorePlan, code: &str) {
        let store = snapshot(&self.store);
        let target = snapshot(&self.tree);
        for dry_run in [true, false] {
            let err = execute_restore(
                &self.authority,
                plan,
                &ExecuteArgs {
                    control_dir: self.store.join("restore"),
                    control: None,
                    dry_run,
                },
                None,
                Some(self),
                Some(&self.blobs),
                None,
                DEFAULT_DELETE_THRESHOLDS,
            )
            .expect_err("unsafe restore was admitted");
            assert_eq!(err.code, code, "{err}");
            assert_eq!(snapshot(&self.store), store);
            assert_eq!(snapshot(&self.tree), target);
            assert!(!self.store.join("restore/restore-intent.json").exists());
            assert!(!self.store.join(RESCUE_HEAD).exists());
        }
    }

    fn execute(&self, plan: &RestorePlan) {
        let args = ExecuteArgs {
            control_dir: self.store.join("restore"),
            control: None,
            dry_run: true,
        };
        execute_restore(
            &self.authority,
            plan,
            &args,
            None,
            Some(self),
            Some(&self.blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap();
        let confirmation =
            confirm_plan(&self.authority, plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
        let outcome = execute_restore(
            &self.authority,
            plan,
            &ExecuteArgs {
                dry_run: false,
                ..args
            },
            Some(&confirmation),
            Some(self),
            Some(&self.blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap();
        assert_eq!(outcome.rescue_head.as_deref(), Some("rescue-test"));
        assert!(self.store.join(RESCUE_HEAD).is_file());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tree);
    }
}

impl RescueSink for Fixture {
    fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
        let entries = snapshot(root)
            .into_iter()
            .filter_map(|(path, node)| {
                let row = match node {
                    Node::Directory => return None,
                    Node::File(bytes) => JsonObject::from([
                        ("kind", JsonValue::from("file")),
                        ("hash", JsonValue::from(sha256_hex(&bytes))),
                        ("size", JsonValue::Int(bytes.len() as i64)),
                    ]),
                    Node::Link(target) => JsonObject::from([
                        ("kind", JsonValue::from("link")),
                        ("target", JsonValue::from(target.to_str().unwrap())),
                    ]),
                };
                let mut row = row;
                row.set("path", JsonValue::from(path));
                Some(JsonValue::Object(row))
            })
            .collect();
        let payload = JsonValue::Object(JsonObject::from([("entries", JsonValue::Array(entries))]));
        fs::write(self.store.join(RESCUE_HEAD), b"fixture rescue").unwrap();
        Ok(RescueRef {
            ref_: "rescue-test".into(),
            head: Some("rescue-test".into()),
            id: None,
            digests: Some(RescueDigests::from_payload(&payload)),
        })
    }
}

fn write(path: &str) -> Write {
    Write::File {
        path: path.into(),
        digest: sha256_hex(RESTORED),
        size: RESTORED.len() as u64,
        mode: None,
    }
}

fn manifest(paths: &[&str]) -> TreeManifest {
    TreeManifest::new(
        None,
        Vec::new(),
        None,
        paths
            .iter()
            .map(|path| ManifestEntry::File {
                path: (*path).into(),
                hash: Some(sha256_hex(RESTORED)),
                size: Some(RESTORED.len() as u64),
                mode: None,
            })
            .collect(),
    )
    .unwrap()
}

#[test]
fn canonical_aliases_refuse_before_rescue() {
    let fixture = Fixture::new("canonical");
    for paths in [
        ["Café", "Cafe\u{301}"],
        ["Café/a", "Cafe\u{301}/b"],
        ["Café", "Cafe\u{301}/b"],
        ["a\u{200d}b", "ab"],
        ["Straße", "STRASSE"],
    ] {
        let error = plan_reconcile(
            &manifest(&paths),
            &TreeObservation::empty(),
            &fixture.policy(),
        )
        .unwrap_err();
        assert_eq!(error.code, "files/apfs-name-collision", "{paths:?}");
        fixture.assert_refuses(
            &fixture.plan(paths.map(write).to_vec(), &["delete-me"]),
            error.code,
        );
    }
}

#[test]
fn case_pairs_follow_the_apfs_volume() {
    let fixture = Fixture::new("case");
    let error = plan_reconcile(
        &manifest(&["Widget", "widget"]),
        &TreeObservation::empty(),
        &fixture.policy(),
    )
    .unwrap_err();
    assert_eq!(error.code, "files/apfs-name-collision");
    fixture.assert_refuses(
        &fixture.plan(vec![write("Widget"), write("widget")], &["delete-me"]),
        error.code,
    );

    fs::write(fixture.tree.join("Widget"), b"old bytes").unwrap();
    fs::write(fixture.tree.join("other"), b"old bytes").unwrap();
    let native_folds = fixture.tree.join("widget").is_file();
    match std::env::var("CKPT_TEST_APFS_CASE").as_deref() {
        Ok("sensitive") => assert!(!native_folds),
        Ok("insensitive") => assert!(native_folds),
        Err(_) => {}
        Ok(other) => panic!("unexpected staged APFS case rule {other}"),
    }
    let plan = fixture.plan(vec![write("widget"), write("Other")], &[]);
    if native_folds {
        fixture.execute(&plan);
        assert_eq!(
            snapshot(&fixture.tree).get("Widget"),
            Some(&Node::File(RESTORED.to_vec()))
        );
        assert!(!snapshot(&fixture.tree).contains_key("widget"));
        assert_eq!(
            snapshot(&fixture.tree).get("other"),
            Some(&Node::File(RESTORED.to_vec()))
        );
        assert!(!snapshot(&fixture.tree).contains_key("Other"));
    } else {
        fixture.assert_refuses(&plan, "restore/apfs-name-unproven");
        let exact = fixture.plan(vec![write("Widget")], &[]);
        fixture.execute(&exact);
        assert_eq!(fs::read(fixture.tree.join("Widget")).unwrap(), RESTORED);
    }
}

#[test]
fn protected_aliases_are_never_effects() {
    let fixture = Fixture::new("protected");
    let floor = "Café";
    let aliases = [
        ".G\u{200d}IT/config",
        ".CHECKPOINT-WORKSPACE",
        ".Check\u{200d}points/heads/main.json",
        "Cafe\u{301}/state",
    ];
    let mut policy = fixture.policy();
    policy.floor_prefixes = vec![floor.into()];
    let plan = plan_reconcile(&manifest(&aliases), &TreeObservation::empty(), &policy).unwrap();
    assert!(plan.effects.is_empty());
    assert_eq!(
        plan.conflicts
            .iter()
            .filter(|c| matches!(c, Conflict::InertByBoundary { .. }))
            .count(),
        aliases.len()
    );

    for path in aliases {
        let mut direct = fixture.plan(vec![write(path)], &["delete-me"]);
        direct.floor_paths = vec![fixture.authority.root_real().join(floor)];
        fixture.assert_refuses(&direct, "restore/write-boundary-escape");
        direct.entries.clear();
        direct.delete_paths.push(path.into());
        fixture.assert_refuses(&direct, "restore/boundary-escape");
    }
}

#[test]
fn selectors_and_execution_use_the_same_equivalence() {
    let fixture = Fixture::new("selection");
    let original_dir = "Café";
    let original_leaf = "é.txt";
    let decomposed = "Cafe\u{301}/e\u{301}.txt";
    fs::create_dir(fixture.tree.join(original_dir)).unwrap();
    fs::write(
        fixture.tree.join(original_dir).join(original_leaf),
        b"old bytes",
    )
    .unwrap();
    let original_spelling = snapshot(&fixture.tree)
        .into_iter()
        .find_map(|(path, node)| (node == Node::File(b"old bytes".to_vec())).then_some(path))
        .unwrap();
    let stored_path = if original_spelling == decomposed {
        "Café/é.txt"
    } else {
        decomposed
    };
    let cache_path = format!(
        "{}/cache.tmp",
        original_spelling.rsplit_once('/').unwrap().0
    );
    let observed = TreeObservation {
        root_id: None,
        entries: vec![
            ObservedEntry::File {
                path: original_spelling.clone(),
                size: 9,
                hash: None,
                mode: None,
            },
            ObservedEntry::File {
                path: cache_path.clone(),
                size: 0,
                hash: None,
                mode: None,
            },
        ],
        specials: Vec::new(),
    };
    let mut policy = fixture.policy();
    let selectors = vec!["CAFÉ".into()];
    policy.scope = Some(selectors.clone());
    assert!(checkpoint_capture::in_selection_for(
        &selectors,
        stored_path,
        policy.apfs_names
    ));
    let entries = manifest(&[stored_path, "outside.txt"]).entries().to_vec();
    let source = TreeManifest::new(None, vec!["/CAFE\u{301}/*.TMP".into()], None, entries).unwrap();
    let plan = plan_reconcile(&source, &observed, &policy).unwrap();
    assert!(
        matches!(plan.effects.as_slice(), [Effect::WriteFile { path, .. }] if path == stored_path)
    );

    // Without a scope the existing spelling is still claimed, never deleted.
    policy.scope = None;
    let full = plan_reconcile(&source, &observed, &policy).unwrap();
    assert!(!full
        .effects
        .iter()
        .any(|effect| matches!(effect, Effect::Delete { .. })));
    assert!(full.conflicts.iter().any(|conflict| matches!(
        conflict,
        Conflict::ProtectedByIgnore { path, .. } if path == &cache_path
    )));

    fixture.execute(&fixture.plan(vec![write(stored_path)], &[]));
    let after = snapshot(&fixture.tree);
    assert_eq!(
        after.get(&original_spelling),
        Some(&Node::File(RESTORED.to_vec()))
    );
    assert!(!after.contains_key(stored_path));
    assert!(!after.contains_key("outside.txt"));

    // An alias that changes after preflight loses its witness even if the
    // replacement has the same bytes as the file the rescue captured.
    struct Rebind<'a>(&'a Fixture);
    impl RescueSink for Rebind<'_> {
        fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
            let rescue = self.0.capture(root)?;
            fs::rename(root.join("Café"), root.join("moved-aside")).unwrap();
            fs::write(root.join("Café"), b"old bytes").unwrap();
            Ok(rescue)
        }
    }
    let race = Fixture::new("rebinding");
    fs::write(race.tree.join("Café"), b"old bytes").unwrap();
    let plan = race.plan(vec![write("Cafe\u{301}")], &[]);
    let token = confirm_plan(
        &race.authority,
        &plan,
        None,
        DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    let error = execute_restore(
        &race.authority,
        &plan,
        &ExecuteArgs {
            control_dir: race.store.join("restore"),
            control: None,
            dry_run: false,
        },
        Some(&token),
        Some(&Rebind(&race)),
        Some(&race.blobs),
        None,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .expect_err("the alias lost its witnessed identity");
    assert_eq!(error.code, "restore/apfs-name-unproven");
    assert_eq!(fs::read(race.tree.join("Café")).unwrap(), b"old bytes");
    assert!(race.store.join(RESCUE_HEAD).is_file());
    assert!(!race.store.join("restore/restore-intent.json").exists());
}

#[test]
fn an_unwritable_apfs_component_refuses_before_rescue() {
    let fixture = Fixture::new("unwritable");
    let replacement = "candidate-\u{fffd}";
    fs::write(fixture.tree.join(replacement), b"existing sibling").unwrap();
    let overlong = format!("candidate-{}", "é".repeat(128));
    for path in [overlong.clone(), format!("{overlong}/child")] {
        let err = plan_reconcile(
            &manifest(&[&path]),
            &TreeObservation::empty(),
            &fixture.policy(),
        )
        .unwrap_err();
        assert_eq!(err.code, "fs/apfs-name-unwritable");
        fixture.assert_refuses(&fixture.plan(vec![write(&path)], &["delete-me"]), err.code);
    }
    fixture.assert_refuses(
        &fixture.plan(vec![write("candidate-\0")], &[]),
        "fs/apfs-name-unwritable",
    );
    assert_eq!(
        fs::read(fixture.tree.join(replacement)).unwrap(),
        b"existing sibling"
    );
}
