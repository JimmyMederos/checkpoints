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

    pub fn assert_unchanged(&self, before: &Inventory) {
        self.assert_stranded();
        check_inventory(before, &self.inventory()).unwrap();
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
        let _ = checkpoint_testdir::remove_tree(&self.root);
    }
}

fn check_inventory(before: &Inventory, after: &Inventory) -> Result<(), String> {
    for (path, bytes) in before {
        if after.get(path) != Some(bytes) {
            return Err(format!(
                "existing store path changed or disappeared: {}",
                path.display()
            ));
        }
    }
    // The restore guard is a lock, not state: a command that takes it leaves it empty.
    let is_guard = |path: &Path, bytes: &Option<Vec<u8>>| match bytes {
        None => path == Path::new("restore"),
        Some(bytes) => path == Path::new("restore/restore.guard") && bytes.is_empty(),
    };
    let mut after = after.iter();
    let added = after.find(|(path, bytes)| !before.contains_key(*path) && !is_guard(path, bytes));
    if let Some((path, _)) = added {
        return Err(format!("unexpected added path: {}", path.display()));
    }
    Ok(())
}

#[test]
fn inventory_guard_does_not_hide_other_changes() {
    let existing = PathBuf::from("objects/blob");
    let marker = PathBuf::from("tmp/lock-release-2a-0000000000000000.tmp");
    let before = Inventory::from([(existing.clone(), Some(b"original".to_vec()))]);
    assert!(check_inventory(&before, &before).is_ok());

    let mut changed = before.clone();
    changed.insert(marker, Some(Vec::new()));
    assert!(check_inventory(&before, &changed).is_err());

    let mut changed = before.clone();
    changed.insert(existing.clone(), Some(b"changed".to_vec()));
    assert!(check_inventory(&before, &changed).is_err());
    changed.remove(&existing);
    assert!(check_inventory(&before, &changed).is_err());
}
