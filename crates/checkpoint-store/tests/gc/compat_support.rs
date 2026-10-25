//! Shared owned fixtures for library and compiled-CLI compatibility checks.
use checkpoint_format::{canonicalize, parse_json, stamp_config, JsonObject, JsonValue};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const PROJECT: &str = "conformance/project";
pub const NOW: &str = "4102444800000";
pub const RUN: &str = "pending-compatibility";

#[derive(Clone, Copy, Debug)]
pub enum Issue {
    Unsupported,
    Tampered,
    Malformed,
    Missing,
    ForeignProject,
    RescueLimit,
    RescueAge,
}

impl Issue {
    pub fn code(self, cli: bool) -> &'static str {
        match self {
            Self::Unsupported => "store/unknown-schema-major",
            Self::Tampered => "store/config-tampered",
            Self::Malformed => "store/config-unreadable",
            Self::Missing if cli => "store/config-unreadable",
            Self::Missing => "gc/cannot-assess",
            Self::ForeignProject => "store/foreign-store",
            Self::RescueLimit | Self::RescueAge => "store/config-bad-retention",
        }
    }
    pub fn project(self) -> &'static str {
        if matches!(self, Self::ForeignProject) {
            "different/project"
        } else {
            PROJECT
        }
    }
    pub fn apply(self, fixture: &Fixture) {
        let path = fixture.root.join("store.json");
        match self {
            Self::Missing => std::fs::remove_file(path).unwrap(),
            Self::Malformed => std::fs::write(path, b"not JSON\n").unwrap(),
            Self::ForeignProject => {}
            _ => {
                let mut config = parse_json(&std::fs::read_to_string(&path).unwrap())
                    .unwrap()
                    .into_object()
                    .unwrap();
                match self {
                    Self::Unsupported => config.set("schema_version", JsonValue::from("999.0")),
                    Self::Tampered => {
                        config.set("project_id", JsonValue::from("changed-without-stamp"))
                    }
                    Self::RescueLimit | Self::RescueAge => config.set(
                        "retention",
                        JsonValue::Object(JsonObject::from([(
                            if matches!(self, Self::RescueLimit) {
                                "max_rescue_heads"
                            } else {
                                "workspace_rescue_days"
                            },
                            JsonValue::Int(0),
                        )])),
                    ),
                    _ => unreachable!(),
                }
                if !matches!(self, Self::Tampered) {
                    config = stamp_config(&config).unwrap();
                }
                std::fs::write(path, canonicalize(&JsonValue::Object(config)).unwrap()).unwrap();
            }
        }
    }
}

pub type Inventory = BTreeMap<PathBuf, Option<Vec<u8>>>;

pub struct Fixture {
    pub root: PathBuf,
    canonical: Vec<(PathBuf, Vec<u8>)>,
    staged: Vec<(PathBuf, Vec<u8>)>,
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &to.join(entry.file_name()));
        } else {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

impl Fixture {
    pub fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "ckpt-gc-compat-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../checkpoint-conformance/fixtures/full-lanes"),
            &root,
        );
        // Preserve the normal persistent empty lock sentinel in our comparison;
        // transient lock acquisition/release is still permitted, not zero I/O.
        std::fs::write(root.join("lock.guard"), b"").unwrap();
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        let mut config = parse_json(&std::fs::read_to_string(root.join("store.json")).unwrap())
            .unwrap()
            .into_object()
            .unwrap();
        config.set("schema_version", JsonValue::from("2.0"));
        std::fs::write(
            root.join("store.json"),
            canonicalize(&JsonValue::Object(stamp_config(&config).unwrap())).unwrap(),
        )
        .unwrap();
        let record = root.join(
            "records/98/98415d06c14e0ee2492f8dfb17c09761fbac2a82542db4609cabba0c30b84d5d.json",
        );
        let blob = std::fs::read_dir(root.join("objects"))
            .unwrap()
            .map(Result::unwrap)
            .filter(|e| e.file_type().unwrap().is_dir() && e.file_name() != "pack")
            .flat_map(|e| std::fs::read_dir(e.path()).unwrap().map(Result::unwrap))
            .filter(|e| e.file_type().unwrap().is_file())
            .map(|e| e.path())
            .min()
            .unwrap();
        let blob_bytes = std::fs::read(&blob).unwrap();
        let (pack_bytes, pack_name) = checkpoint_cas::pack::encode_pack(&[(&blob_bytes, 1_000)]);
        let pack = root.join(format!("objects/pack/{pack_name}.pack"));
        std::fs::create_dir_all(pack.parent().unwrap()).unwrap();
        std::fs::write(&pack, pack_bytes).unwrap();
        let pending = root.join(format!("gc/{RUN}"));
        std::fs::create_dir_all(pending.join("removals")).unwrap();
        let mut canonical = Vec::new();
        let mut staged = Vec::new();
        let mut decisions = String::new();
        for (kind, path) in [("record", record), ("blob", blob), ("pack", pack)] {
            let id = path.file_stem().unwrap().to_str().unwrap().to_string();
            let bytes = std::fs::read(&path).unwrap();
            let transition = pending.join(format!("removals/{kind}-{id}"));
            std::fs::rename(&path, &transition).unwrap();
            if kind != "pack" {
                decisions.push_str(&format!(
                    "{{\"verdict\":\"collectable\",\"kind\":\"{kind}\",\"id\":\"{id}\"}}\n"
                ));
            }
            canonical.push((path, bytes.clone()));
            staged.push((transition, bytes));
        }
        std::fs::write(pending.join("decisions.jsonl"), decisions).unwrap();
        std::fs::write(
            pending.join("packs.jsonl"),
            format!("{{\"pack\":\"{pack_name}\"}}\n"),
        )
        .unwrap();
        let fixture = Self {
            root,
            canonical,
            staged,
        };
        fixture.assert_stranded();
        fixture
    }

    pub fn inventory(&self) -> Inventory {
        fn visit(root: &Path, at: &Path, rows: &mut Inventory) {
            for entry in std::fs::read_dir(at).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let key = path.strip_prefix(root).unwrap().to_path_buf();
                if entry.file_type().unwrap().is_dir() {
                    rows.insert(key, None);
                    visit(root, &path, rows);
                } else {
                    assert!(entry.file_type().unwrap().is_file());
                    rows.insert(key, Some(std::fs::read(path).unwrap()));
                }
            }
        }
        let mut rows = Inventory::new();
        visit(&self.root, &self.root, &mut rows);
        rows
    }

    pub fn assert_stranded(&self) {
        for (path, _) in &self.canonical {
            assert!(
                !path.exists(),
                "recovery published before refusal: {}",
                path.display()
            );
        }
        for (path, bytes) in &self.staged {
            assert_eq!(&std::fs::read(path).unwrap(), bytes);
        }
    }

    pub fn assert_unchanged(&self, before: &Inventory, lock_pid: Option<u32>) {
        self.assert_stranded();
        check_inventory(before, &self.inventory(), lock_pid).unwrap();
    }

    pub fn assert_recovered(&self) {
        for (path, bytes) in self.canonical.iter().chain(&self.staged) {
            assert_eq!(&std::fs::read(path).unwrap(), bytes, "{}", path.display());
        }
        assert!(self.root.join(format!("gc/{RUN}/done.json")).is_file());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Lock release can retain exactly one new empty transition. Never exempt a
/// directory, an existing path, another process's marker, or nonempty bytes.
fn check_inventory(
    before: &Inventory,
    after: &Inventory,
    lock_pid: Option<u32>,
) -> Result<(), String> {
    for (path, bytes) in before {
        if after.get(path) != Some(bytes) {
            return Err(format!(
                "existing store path changed or disappeared: {}",
                path.display()
            ));
        }
    }
    let extras: Vec<_> = after
        .iter()
        .filter(|(path, _)| !before.contains_key(*path))
        .collect();
    if extras.is_empty() {
        return Ok(());
    }
    let Some(pid) = lock_pid else {
        return Err("preview added store paths".to_owned());
    };
    if extras.len() != 1 {
        return Err(format!(
            "unexpected added paths: {:?}",
            extras.iter().map(|(p, _)| p).collect::<Vec<_>>()
        ));
    }
    let (path, value) = extras[0];
    let prefix = format!("lock-release-{pid:x}-");
    let suffix = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(&prefix))
        .and_then(|n| n.strip_suffix(".tmp"));
    let named_release = suffix.is_some_and(|n| {
        n.len() == 16
            && n.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    if path.parent() != Some(Path::new("tmp")) || !named_release || value.as_deref() != Some(&[]) {
        return Err(format!(
            "unexpected added path or nonempty release marker: {}",
            path.display()
        ));
    }
    Ok(())
}

#[test]
fn inventory_guard_does_not_hide_other_changes() {
    let pid = 42;
    let prior_marker = PathBuf::from("tmp/lock-release-2a-ffffffffffffffff.tmp");
    let marker = PathBuf::from("tmp/lock-release-2a-0000000000000000.tmp");
    let before = Inventory::from([
        (PathBuf::from("tmp"), None),
        (PathBuf::from("objects/blob"), Some(b"original".to_vec())),
        (prior_marker.clone(), Some(Vec::new())),
    ]);
    assert!(check_inventory(&before, &before, None).is_ok());
    let mut allowed = before.clone();
    allowed.insert(marker.clone(), Some(Vec::new()));
    assert!(check_inventory(&before, &allowed, Some(pid)).is_ok());
    assert!(check_inventory(&before, &allowed, None).is_err());
    assert!(check_inventory(&before, &allowed, Some(pid + 1)).is_err());
    for (name, value) in [
        (marker.clone(), Some(b"not empty".to_vec())),
        (marker.clone(), None),
        (PathBuf::from("tmp/unrelated"), Some(Vec::new())),
        (
            PathBuf::from("objects/lock-release-2a-0000000000000000.tmp"),
            Some(Vec::new()),
        ),
        (
            PathBuf::from("tmp/lock-release-2a-short.tmp"),
            Some(Vec::new()),
        ),
    ] {
        let mut changed = before.clone();
        changed.insert(name, value);
        assert!(check_inventory(&before, &changed, Some(pid)).is_err());
    }
    let mut second = allowed.clone();
    second.insert(
        PathBuf::from("tmp/lock-release-2a-1111111111111111.tmp"),
        Some(Vec::new()),
    );
    assert!(check_inventory(&before, &second, Some(pid)).is_err());
    for path in [prior_marker, PathBuf::from("objects/blob")] {
        let mut changed = allowed.clone();
        changed.insert(path.clone(), Some(b"changed".to_vec()));
        assert!(check_inventory(&before, &changed, Some(pid)).is_err());
        changed.remove(&path);
        assert!(check_inventory(&before, &changed, Some(pid)).is_err());
    }
}
