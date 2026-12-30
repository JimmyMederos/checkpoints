//! Measure the impact on each involved volume once for the whole batch.
//! Free-space deltas include concurrent writes and delayed block release.
use super::*;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

fn change(before: Option<u64>, after: Option<u64>) -> Option<i64> {
    i64::try_from(i128::from(after?) - i128::from(before?)).ok()
}

#[derive(Default)]
pub(super) struct Volumes(BTreeMap<u64, (PathBuf, Option<u64>)>);

impl Volumes {
    pub fn observe(&mut self, dir: &Path) {
        if let Ok(meta) = dir.metadata() {
            self.0
                .entry(meta.dev())
                .or_insert_with(|| (dir.to_owned(), checkpoint_fs::available_space(dir).ok()));
        }
    }

    pub fn finish(self, lines: &mut Vec<String>) -> Value {
        use crate::emit::bytes;
        let number = |n: Option<u64>| {
            n.and_then(|v| i64::try_from(v).ok())
                .map_or(Value::Null, Value::Int)
        };
        Value::Array(self.0.into_iter().map(|(dev, (path, before))| {
            let after = path.metadata().ok().filter(|m| m.dev() == dev)
                .and_then(|_| checkpoint_fs::available_space(&path).ok());
            let change = change(before, after);
            if let Some(delta) = change {
                let sign = if delta < 0 { "-" } else { "+" };
                lines.push(format!("Free space on device {dev} changed by {sign}{} (includes other activity).", bytes(delta.unsigned_abs() as f64)));
            } else {
                lines.push(format!("Free space change on device {dev} unavailable."));
            }
            Value::Object(JsonObject::from([
                ("device", number(Some(dev))),
                ("available_before", number(before)),
                ("available_after", number(after)),
                ("change_bytes", change.map_or(Value::Null, Value::Int)),
            ]))
        }).collect())
    }
}

// Measure each affected store once on each side of the whole operation.
// Includes metadata and concurrent changes. A measurement failure must
// never mask an action receipt or be mistaken for a zero-byte store.
pub(super) struct Stores(BTreeMap<PathBuf, Option<Size>>);

struct Size {
    parent: checkpoint_fs::HandleIdentity,
    store: Option<checkpoint_fs::HandleIdentity>,
    bytes: u64,
}

fn size(root: &Path, left: &mut u64) -> Result<Size, CliError> {
    let main = checkpoint_fs::PlatformRootedDir::open(root)?;
    let mut result = Size {
        parent: main.identity(),
        store: None,
        bytes: 0,
    };
    if main.metadata(DEFAULT_STORE_DIR)?.is_some() {
        let dir = main.open_child_root(DEFAULT_STORE_DIR)?;
        let path = root.join(DEFAULT_STORE_DIR);
        if !checkpoint_fs::mounts::nested_mounts(&path).is_ok_and(|m| m.is_empty()) {
            return Err(error("cleanup/changed", "cannot measure nested storage"));
        }
        result.bytes = accounting::walk(&dir, &path, left, 0)?;
        result.store = Some(dir.identity());
    }
    main.assert_path_binding(root)?;
    Ok(result)
}

impl Stores {
    pub(super) fn observe<'a>(roots: impl Iterator<Item = &'a Path>) -> Self {
        let mut remaining = 2_000_000;
        let mut stores = BTreeMap::new();
        for root in roots {
            stores
                .entry(root.to_owned())
                .or_insert_with(|| size(root, &mut remaining).ok());
        }
        Self(stores)
    }

    pub(super) fn finish(self, lines: &mut Vec<String>) -> Value {
        let mut remaining = 2_000_000;
        let mut rows = Vec::new();
        for (root, before) in self.0 {
            let after = before.as_ref().and_then(|old| {
                size(&root, &mut remaining).ok().filter(|new| {
                    old.parent == new.parent && (old.store.is_none() || old.store == new.store)
                })
            });
            let before = before.map(|s| s.bytes);
            let after = after.map(|s| s.bytes);
            let delta = change(before, after);
            if let Some(n) = delta {
                lines.push(format!(
                    "Store in {root:?}  ·  {n:+} allocated bytes including metadata and other writers"
                ));
            } else {
                lines.push(format!("Store change unavailable in {root:?}"));
            }
            rows.push(
                JsonObject::from([
                    ("project", root.to_string_lossy().as_ref().into()),
                    ("allocated_before", before.map_or(Value::Null, view::number)),
                    ("allocated_after", after.map_or(Value::Null, view::number)),
                    ("change_bytes", delta.map_or(Value::Null, Value::Int)),
                ])
                .into(),
            );
        }
        Value::Array(rows)
    }
}
