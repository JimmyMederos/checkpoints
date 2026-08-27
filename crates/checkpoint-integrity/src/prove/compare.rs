use super::target::lexical_resolve;
use std::path::Path;

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, PlatformRootedDir};
use checkpoint_history::error::Error;
use checkpoint_reconcile::{ManifestEntry, TreeManifest};

/// AND HOW DOES THIS DIFFER FROM WHAT I HAVE NOW (`compareTree`,
/// `prove-verb.mjs:365-385`): hash the live tree's copy of each entry. A
/// COUNT, not a diff — a file that cannot be read is counted apart from one
/// that differs, because "you have no such file" and "I could not look" are
/// not the same news about your tree. Links are not compared (the JS skips
/// them too).
///
/// The live tree is READ through a `RootedDir` like everything else. A
/// symlink at a manifest path is unreadable here where the JS follows it
/// and hashes the target (possibly outside the tree) — hardening per
/// FS-THREAT-MODEL C3, and only ever a count, never a verdict input.
pub(super) fn compare_tree(manifest: &TreeManifest, root: &Path) -> Result<JsonValue, Error> {
    let root_path = lexical_resolve(root)?;
    let display = root_path.display().to_string();
    let file_entries = manifest
        .entries()
        .iter()
        .filter(|entry| matches!(entry, ManifestEntry::File { .. }))
        .count();
    let tree = match PlatformRootedDir::open(&root_path) {
        Ok(tree) => tree,
        Err(error) => {
            // The JS never opens the root itself; per-file `open` fails
            // ENOENT for a vanished root (every entry absent) and the raw
            // errno otherwise (every entry unreadable).
            let absent = matches!(error.code, "ENOENT" | "ENOTDIR");
            return Ok(JsonValue::Object(JsonObject::from([
                ("root", JsonValue::from(display.as_str())),
                ("same", JsonValue::Int(0)),
                ("differs", JsonValue::Int(0)),
                (
                    "absent",
                    JsonValue::Int(if absent { file_entries as i64 } else { 0 }),
                ),
                (
                    "unreadable",
                    JsonValue::Int(if absent { 0 } else { file_entries as i64 }),
                ),
            ])));
        }
    };
    let mut same = 0i64;
    let mut differs = 0i64;
    let mut absent = 0i64;
    let mut unreadable = 0i64;
    for entry in manifest.entries() {
        let ManifestEntry::File { path, hash, .. } = entry else {
            continue;
        };
        match tree.hash_file_streaming(path, ByteBudget::FILES_CONTENT) {
            Ok(Some((_, hashed))) if hash.as_deref() == Some(hashed.as_str()) => same += 1,
            Ok(Some(_)) => differs += 1,
            Ok(None) => absent += 1,
            Err(_) => unreadable += 1,
        }
    }
    Ok(JsonValue::Object(JsonObject::from([
        ("root", JsonValue::from(display.as_str())),
        ("same", JsonValue::Int(same)),
        ("differs", JsonValue::Int(differs)),
        ("absent", JsonValue::Int(absent)),
        ("unreadable", JsonValue::Int(unreadable)),
    ])))
}
