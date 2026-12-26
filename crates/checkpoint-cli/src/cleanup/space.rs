//! Measure the impact on each involved volume once for the whole batch.
//! Free-space deltas include concurrent writes and delayed block release.
use super::*;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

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
            let change = before.zip(after).and_then(|(a,b)| i64::try_from(i128::from(b) - i128::from(a)).ok());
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
