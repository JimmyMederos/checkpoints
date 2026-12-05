//! Library restore boundaries on Linux and both staged APFS volume types.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod common;
#[path = "../src/plan/floors.rs"]
mod floor_resolution;

#[cfg(target_os = "macos")]
use checkpoint_cas::BlobReader;
#[cfg(target_os = "macos")]
use checkpoint_format::RecordId;
#[cfg(target_os = "macos")]
use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
#[cfg(target_os = "macos")]
use checkpoint_history::records::RecordStoreReader;
#[cfg(target_os = "macos")]
use checkpoint_reconcile::announce::Announcement;
#[cfg(target_os = "macos")]
use checkpoint_verbs::load::load_save_file;
#[cfg(target_os = "macos")]
use checkpoint_verbs::plan::{build_restore_plan, PlannedRestore};
#[cfg(target_os = "macos")]
use common::{capture_files, capture_files_and_state_floors, epoch_ms};
#[cfg(target_os = "macos")]
use std::collections::BTreeMap;

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

use checkpoint_format::CheckpointError;
use checkpoint_fs::apfs::{ApfsBoundaryPolicy, ApfsNamePolicy};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS;
use checkpoint_reconcile::LiveTreeAuthority;
use checkpoint_verbs::interrupted::RestoreRun;
use checkpoint_verbs::restore_files::{restore_files, RestoreFilesOutcome, RestoreFilesRequest};

use common::{
    capture_files_and_state, name_head, open_store, set_current, write_file, StoreFixture, TempDir,
};

struct Fixture {
    root: PathBuf,
    store: StoreFixture,
    record: String,
    _base: TempDir,
}

impl Fixture {
    fn with_floor(tag: &str, declare: impl FnOnce(&Path, &Path) -> PathBuf) -> Self {
        Self::with_root_and_floor(tag, "project", declare)
    }

    fn with_root_and_floor(
        tag: &str,
        root_name: &str,
        declare: impl FnOnce(&Path, &Path) -> PathBuf,
    ) -> Self {
        let base = TempDir::new(tag);
        let store = open_store(&base.0);
        let root = base.0.join(root_name);
        let source = base.0.join("source");
        write_file(&root.join("state/floor"), b"live floor");
        write_file(&root.join("state/stray"), b"floor stray");
        write_file(&root.join("ordinary"), b"live ordinary");
        write_file(&source.join("state/floor"), b"saved floor");
        write_file(&source.join("ordinary"), b"saved ordinary");
        let floor = declare(&base.0, &root);
        let record = capture_files_and_state(&store, &source, &floor);
        name_head(&store, "main", &record);
        set_current(&store, "main");
        Self {
            root,
            store,
            record,
            _base: base,
        }
    }

    fn restore(&self) -> Result<RestoreFilesOutcome, CheckpointError> {
        restore(&self.store, &self.root, &self.record)
    }
}

fn restore(
    store: &StoreFixture,
    root: &Path,
    source_id: &str,
) -> Result<RestoreFilesOutcome, CheckpointError> {
    restore_files(&RestoreFilesRequest {
        publisher: &store.publisher,
        source_id,
        source_head: None,
        reference: source_id,
        root,
        accept_different_root: true,
        dry_run: false,
        yes: true,
        confirm_unusual: true,
        thresholds: DEFAULT_DELETE_THRESHOLDS,
        run: &RestoreRun::default(),
    })
}

#[test]
fn a_declared_floor_symlink_survives_restore_when_absent_from_the_checkpoint() {
    let fixture = Fixture::with_floor("restore-floor-link", |_, root| {
        let link = root.join("floor");
        symlink("./state", &link).unwrap();
        link
    });
    let outcome = fixture.restore().unwrap();
    assert!(!outcome
        .announcement
        .delete_paths()
        .contains(&"floor".into()));
    let target = fs::read_link(fixture.root.join("floor")).unwrap();
    assert_eq!(target.as_os_str().as_encoded_bytes(), b"./state");
    assert_eq!(
        fs::read(fixture.root.join("ordinary")).unwrap(),
        b"saved ordinary"
    );
    assert_symlink_floor_contents(&fixture.root);
}

#[test]
fn a_declared_floor_resolves_through_two_symlinks() {
    let fixture = Fixture::with_floor("restore-floor-chain", |_, root| {
        let link = root.join("floor");
        symlink("./relay", &link).unwrap();
        symlink("./state", root.join("relay")).unwrap();
        link
    });
    fixture.restore().unwrap();
    let target = fs::read_link(fixture.root.join("floor")).unwrap();
    assert_eq!(target.as_os_str().as_encoded_bytes(), b"./relay");

    #[cfg(target_os = "macos")]
    {
        let relay = fs::read_link(fixture.root.join("relay")).unwrap();
        assert_eq!(relay.as_os_str().as_encoded_bytes(), b"./state");
    }
    #[cfg(target_os = "linux")]
    assert_eq!(
        fs::symlink_metadata(fixture.root.join("relay"))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        fs::read(fixture.root.join("ordinary")).unwrap(),
        b"saved ordinary"
    );
    assert_symlink_floor_contents(&fixture.root);
}

#[test]
fn floor_walk_agrees_with_native_resolution_and_protects_each_traversed_link() {
    fn pick(seed: &mut u64, choices: usize) -> usize {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((*seed >> 32) as usize) % choices
    }

    let base = TempDir::new("floor-walk-property");
    let base = fs::canonicalize(&base.0).unwrap();
    let mut seed = 0x38a7_34ac_9142_6d90;
    for case in 0..300 {
        let root = base.join(format!("case-{case}"));
        let directories = pick(&mut seed, 3) + 2;
        for index in 0..directories {
            let dir = root.join(format!("d-{index}"));
            fs::create_dir_all(dir.join("nested")).unwrap();
            fs::write(dir.join("floor"), b"fixture").unwrap();
        }
        let first = pick(&mut seed, directories);
        let second = pick(&mut seed, directories);
        let chain_target = ["relay/step", "relay/../nested/step"][pick(&mut seed, 2)];
        let links = [
            (root.join("relay"), format!("d-{first}/nested"), ""),
            (
                root.join(format!("d-{first}/nested/step")),
                format!("d-{second}/nested"),
                "../../",
            ),
            (root.join("chain"), chain_target.into(), ""),
        ];
        for (link, target, upward) in &links {
            let target = if pick(&mut seed, 2) == 0 {
                PathBuf::from(format!("{upward}{target}"))
            } else {
                root.join(target)
            };
            symlink(target, link).unwrap();
        }

        let declarations = [
            "relay/../floor".to_string(),
            "chain/../floor".to_string(),
            "relay/step/.././floor".to_string(),
            "relay/../../chain/../floor".to_string(),
            format!("d-{first}/nested/step/../floor"),
            format!("d-{second}/nested/../floor"),
        ];
        let declared = root.join(&declarations[pick(&mut seed, declarations.len())]);
        let native = fs::canonicalize(&declared).unwrap();
        let mut expected = BTreeSet::from([native.clone()]);
        for (link, _, _) in &links {
            // Removing a traversed link makes this otherwise valid lookup
            // fail. This lets the kernel identify the links independently
            // of the component walk used to build the protection list.
            let moved = link.with_file_name("link-held-aside");
            fs::rename(link, &moved).unwrap();
            let without_link = fs::canonicalize(&declared);
            fs::rename(&moved, link).unwrap();
            match without_link {
                Ok(resolved) => assert_eq!(resolved, native),
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{declared:?}");
                    expected.insert(link.clone());
                }
            }
        }

        let authority =
            LiveTreeAuthority::from_rooted(PlatformRootedDir::open(&root).unwrap(), &root).unwrap();
        let policy = ApfsBoundaryPolicy::for_destination(
            Some(ApfsNamePolicy::CONSERVATIVE),
            authority.name_semantics(),
        );
        let protected = floor_resolution::resolve_macos_floors(
            &authority,
            policy,
            std::slice::from_ref(&declared),
        )
        .unwrap();
        assert_eq!(protected.len(), expected.len(), "{declared:?}");
        assert_eq!(BTreeSet::from_iter(protected), expected, "{declared:?}");
    }
}

#[test]
fn floor_dedup_uses_normalized_components() {
    let base = TempDir::new("normalized-floor-boundaries");
    let root = fs::canonicalize(&base.0).unwrap();
    let authority =
        LiveTreeAuthority::from_rooted(PlatformRootedDir::open(&root).unwrap(), &root).unwrap();
    let policy = ApfsBoundaryPolicy::for_destination(
        Some(ApfsNamePolicy::CONSERVATIVE),
        authority.name_semantics(),
    );
    let dotted = root.join("missing/./floor");
    let plain = root.join("missing/floor");
    let floors = floor_resolution::resolve_macos_floors(
        &authority,
        policy,
        &[dotted.clone(), plain.clone()],
    )
    .unwrap();
    assert_eq!(floors.len(), 1);
    assert_eq!(floors[0].as_os_str(), plain.as_os_str());

    for component in ["\u{200d}", ".\u{200d}", "..\u{200d}"] {
        let ambiguous = root.join("missing").join(component).join("floor");
        let error = floor_resolution::resolve_macos_floors(
            &authority,
            policy,
            &[ambiguous, dotted.clone()],
        )
        .unwrap_err();
        assert_eq!(error.code, "verbs/floor-unproven", "{component:?}");
    }
}

fn assert_symlink_floor_contents(root: &Path) {
    #[cfg(target_os = "macos")]
    {
        assert_eq!(fs::read(root.join("state/floor")).unwrap(), b"live floor");
        assert_eq!(fs::read(root.join("state/stray")).unwrap(), b"floor stray");
    }
    #[cfg(target_os = "linux")]
    {
        assert_eq!(fs::read(root.join("state/floor")).unwrap(), b"saved floor");
        assert_eq!(
            fs::symlink_metadata(root.join("state/stray"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }
}

#[cfg(target_os = "macos")]
fn alternate_root_floor(tag: &str) -> Fixture {
    Fixture::with_root_and_floor(tag, "Projéct", |base, root| {
        let case_alias = base.join("PROJÉCT");
        let alias = if case_alias.is_dir() {
            case_alias
        } else {
            base.join("Proje\u{301}ct")
        };
        PlatformRootedDir::open(root)
            .unwrap()
            .assert_path_binding(&alias)
            .unwrap();
        alias.join("state")
    })
}

#[cfg(target_os = "macos")]
fn assert_restored_with_floor(root: &Path, announcement: &Announcement, written: &[String]) {
    assert!(announcement
        .inert_by_boundary
        .iter()
        .any(|(path, reason)| { path == "state/floor" && reason == "state-lane-floor" }));
    assert_eq!(written, ["ordinary"]);
    assert_eq!(fs::read(root.join("ordinary")).unwrap(), b"saved ordinary");
    assert_eq!(fs::read(root.join("state/floor")).unwrap(), b"live floor");
    assert_eq!(fs::read(root.join("state/stray")).unwrap(), b"floor stray");
}

#[cfg(target_os = "macos")]
#[test]
fn library_load_keeps_a_floor_under_an_alternate_root_spelling() {
    let fixture = alternate_root_floor("mac-load-floor");
    let outcome = load_save_file(
        &fixture.store.publisher,
        epoch_ms,
        "main",
        Some(&fixture.root),
        None,
        true,
        true,
        true,
        false,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();
    assert_restored_with_floor(
        &fixture.root,
        &outcome.announcement.unwrap(),
        &outcome.written,
    );
}

#[cfg(target_os = "macos")]
#[test]
fn library_restore_files_keeps_a_floor_under_an_alternate_root_spelling() {
    let fixture = alternate_root_floor("mac-restore-files-floor");
    let outcome = fixture.restore().unwrap();
    assert_restored_with_floor(
        &fixture.root,
        &outcome.announcement,
        &outcome.executed.unwrap().written,
    );
}

#[cfg(target_os = "macos")]
#[test]
fn library_restore_files_protects_the_real_floor_behind_a_root_spelled_symlink() {
    let fixture = Fixture::with_floor("mac-restore-symlink-floor", |base, root| {
        // The insensitive volume cannot hold both `project` and `Project`.
        // Exercise symlink resolution there with a distinct spelling.
        let mut link = base.join("Project");
        if link.exists() {
            link = base.join("project-link");
        }
        symlink(root.join("state"), &link).unwrap();
        link.join("floor")
    });
    let outcome = fixture.restore().unwrap();
    assert!(outcome
        .announcement
        .inert_by_boundary
        .contains(&("state/floor".into(), "state-lane-floor".into())));
    assert_eq!(outcome.executed.unwrap().written, ["ordinary"]);
    assert_eq!(
        fs::read(fixture.root.join("state/floor")).unwrap(),
        b"live floor"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_parent_step_after_a_symlink_protects_the_kernel_resolved_floor() {
    let fixture = Fixture::with_floor("mac-restore-floor-parent-step", |_, root| {
        fs::create_dir(root.join("state/nested")).unwrap();
        symlink("./state/nested", root.join("relay")).unwrap();
        let declared = root.join("relay/../floor");
        assert_eq!(
            fs::canonicalize(&declared).unwrap(),
            fs::canonicalize(root.join("state/floor")).unwrap()
        );
        declared
    });
    let result = fixture.restore().unwrap();
    assert!(result
        .announcement
        .inert_by_boundary
        .contains(&("state/floor".into(), "state-lane-floor".into())));
    assert_eq!(result.executed.unwrap().written, ["ordinary"]);
    assert_eq!(
        fs::read(fixture.root.join("state/floor")).unwrap(),
        b"live floor"
    );
    assert_eq!(
        fs::read_link(fixture.root.join("relay"))
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
        b"./state/nested"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn an_unresolvable_floor_refuses_before_rescue() {
    let fixture = Fixture::with_floor("mac-restore-dangling-floor", |base, root| {
        fs::create_dir(root.join("empty")).unwrap();
        symlink("./ordinary", root.join("shortcut")).unwrap();
        let link = base.join("state-link");
        symlink(root.join("uncreated"), &link).unwrap();
        link.join("floor")
    });
    assert_refuses_floor_before_rescue(&fixture.store, &fixture.root, &fixture.record);
}

#[cfg(target_os = "macos")]
#[test]
fn a_floor_component_that_collapses_to_dot_refuses_before_rescue() {
    assert_dotted_floor_refuses("mac-floor-collapsed-dot", ".\u{200d}");
}

#[cfg(target_os = "macos")]
#[test]
fn a_floor_component_that_collapses_to_parent_refuses_before_rescue() {
    assert_dotted_floor_refuses("mac-floor-collapsed-parent", "..\u{200d}");
}

#[cfg(target_os = "macos")]
fn assert_dotted_floor_refuses(tag: &str, component: &str) {
    let base = TempDir::new(tag);
    let root = base.0.join("project");
    let source = base.0.join("source");
    let store = open_store(&base.0);
    write_file(&root.join("ordinary"), b"live ordinary");
    write_file(&source.join("ordinary"), b"saved ordinary");
    write_file(&source.join("missing/floor/data"), b"checkpoint data");
    let ambiguous = root.join("missing").join(component).join("floor");
    let dotted = root.join("missing/./floor");
    let record = capture_files_and_state_floors(
        &store,
        &source,
        &[("first", &ambiguous), ("second", &dotted)],
    );
    name_head(&store, "main", &record);
    set_current(&store, "main");
    assert_refuses_floor_before_rescue(&store, &root, &record);
}

#[cfg(target_os = "macos")]
fn assert_refuses_floor_before_rescue(store: &StoreFixture, root: &Path, record: &str) {
    let store_before = snapshot(&store.store_root);
    let target_before = snapshot(root);
    let error = match restore(store, root, record) {
        Ok(_) => panic!("restore admitted an unproven floor"),
        Err(error) => error,
    };
    assert_eq!(error.code, "verbs/floor-unproven");
    assert_eq!(snapshot(&store.store_root), store_before);
    assert_eq!(snapshot(root), target_before);
    assert!(!store
        .store_root
        .join("restore/restore-intent.json")
        .exists());
}

#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum Node {
    Directory,
    File(Vec<u8>),
    Link(std::ffi::OsString),
}

#[cfg(target_os = "macos")]
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Node> {
    fn walk(root: &Path, dir: &Path, nodes: &mut BTreeMap<PathBuf, Node>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            let node = if kind.is_dir() {
                walk(root, &path, nodes);
                Node::Directory
            } else if kind.is_symlink() {
                Node::Link(fs::read_link(&path).unwrap().into_os_string())
            } else {
                assert!(kind.is_file(), "unexpected entry type at {path:?}");
                Node::File(fs::read(&path).unwrap())
            };
            nodes.insert(path.strip_prefix(root).unwrap().to_path_buf(), node);
        }
    }
    let mut nodes = BTreeMap::new();
    walk(root, root, &mut nodes);
    nodes
}

#[cfg(target_os = "macos")]
#[test]
fn unrelated_floors_do_not_reach_the_per_target_executor_checks() {
    const FILES: usize = 200;
    let base = TempDir::new("mac-restore-unrelated-floors");
    let root = base.0.join("project");
    let store = open_store(&base.0);
    fs::create_dir(&root).unwrap();
    let mut source = base.0.join("Project");
    if source.exists() {
        source = base.0.join("source");
    }
    let mut floors = Vec::new();
    for index in 0..FILES {
        let file = source.join(format!("file-{index}"));
        write_file(&file, b"saved");
        floors.push(file);
    }
    let absent_floor = fs::canonicalize(&root).unwrap().join("uncreated/state");
    floors.push(absent_floor.clone());
    let planned = plan_with_floors(&store, &source, &root, floors);
    assert_eq!(planned.plan.entries.len(), FILES);
    // One floor per target bounds the executor's floor comparisons by FILES.
    assert_eq!(planned.plan.floor_paths, [absent_floor]);
}

#[cfg(target_os = "macos")]
#[test]
fn shared_relay_reaches_the_executor_once_for_all_declared_floors() {
    const FILES: usize = 200;
    const RELAY: &str = "SharedReláy";
    let base = TempDir::new("mac-restore-shared-floor-relay");
    let root = base.0.join("project");
    let entrance = base.0.join("entrance");
    let external = base.0.join("external");
    let source = base.0.join("source");
    let store = open_store(&base.0);
    fs::create_dir(&root).unwrap();
    fs::create_dir(&external).unwrap();
    symlink(&root, &entrance).unwrap();
    symlink(&external, root.join(RELAY)).unwrap();
    // The staged case-sensitive image still accepts Unicode normalization
    // aliases. Only mix case where the kernel opens the same link for it.
    let folds_case = fs::symlink_metadata(root.join(RELAY.to_uppercase())).is_ok();
    let mut floors = Vec::new();
    for index in 0..FILES {
        let file = format!("floor-{index}");
        write_file(&source.join(&file), b"saved");
        write_file(&external.join(&file), b"external floor");
        let prefix: String = "SharedRel"
            .bytes()
            .enumerate()
            .map(|(bit, byte)| {
                char::from(if folds_case && index & (1 << bit) != 0 {
                    if byte.is_ascii_lowercase() {
                        byte.to_ascii_uppercase()
                    } else {
                        byte.to_ascii_lowercase()
                    }
                } else {
                    byte
                })
            })
            .collect();
        let suffix = if index % 2 == 0 { "áy" } else { "a\u{301}y" };
        floors.push(entrance.join(format!("{prefix}{suffix}")).join(file));
    }
    let planned = plan_with_floors(&store, &source, &root, floors);
    assert_eq!(planned.plan.entries.len(), FILES);
    assert_eq!(
        planned.plan.floor_paths,
        [fs::canonicalize(&root).unwrap().join(RELAY)]
    );
}

#[cfg(target_os = "macos")]
fn plan_with_floors(
    store: &StoreFixture,
    source: &Path,
    root: &Path,
    floors: Vec<PathBuf>,
) -> PlannedRestore {
    let id = RecordId::new(capture_files(store, source)).unwrap();
    let paths = store.publisher.paths();
    let record = RecordStoreReader::new(&paths.records_dir)
        .read(&id)
        .unwrap();
    let payload = read_manifest(
        &BlobReader::new(paths),
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .unwrap();
    let authority =
        LiveTreeAuthority::from_rooted(PlatformRootedDir::open(root).unwrap(), root).unwrap();
    build_restore_plan(
        &store.publisher,
        &payload,
        root,
        &authority,
        Some(&store.store_root),
        floors,
        None,
        true,
    )
    .unwrap()
}

#[cfg(target_os = "macos")]
#[test]
fn ignored_subtree_keeps_files_with_unicode_line_separators() {
    let base = TempDir::new("mac-restore-ignore-separators");
    let root = base.0.join("project");
    let source = base.0.join("source");
    let store = open_store(&base.0);
    write_file(&source.join(".ckptignore"), "/privaté\n".as_bytes());
    write_file(&source.join("ordinary"), b"saved");
    let id = capture_files(&store, &source);
    let paths = ['\u{2028}', '\u{2029}', '\u{0085}']
        .map(|separator| root.join(format!("private\u{301}/notes{separator}old")));
    for path in &paths {
        write_file(path, b"private");
    }
    let outcome = restore(&store, &root, &id).unwrap();
    assert!(outcome.announcement.deletes.is_empty());
    assert_eq!(fs::read(root.join("ordinary")).unwrap(), b"saved");
    for path in paths {
        assert_eq!(fs::read(path).unwrap(), b"private");
    }
}
