//! `HeadStoreReader` — the read side of head handling.
//!
//! Read-only nucleus: no create/move/setPromoted/delete/setCurrent.
//!
//! Behaviors:
//! - `read`/`exists`/`current`: plain `JSON.parse` semantics (no
//!   field validation here); ENOENT is the one recognized absence —
//!   `head/missing` for `read`, `false` for `exists`, `None` for `current`;
//!   every other I/O error propagates;
//! - `list`: every `*.json` file parsed, sorted by
//!   `name.localeCompare(name)` — implemented as `locale_compare_ascii` (ICU
//!   root collation over ASCII; see the crate docs). A head file whose
//!   `name` is not a string is the typed `head/bad-shape`
//!   refusal.
//!
//! `divergence` is an ancestry walk over the RECORD DAG, not a head
//! operation — it lives in [`crate::graph`] with the other DAG walks.

use std::path::Path;

use checkpoint_format::heads::head_filename;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, EntryKind};

use crate::error::{refusal, Error};
use crate::js::js_strict_eq;
use crate::store_fs::{eisdir, member_rel, split_root, StoreFs};
use crate::text::locale_compare_ascii;

/// What `current-head.json` said, with the ECMAScript undefined/null distinction
/// preserved: an absent FILE reads as `null` (emitted as
/// `"current":null`), while a present file with no `name` key yields
/// `undefined` (the key is OMITTED by `JSON.stringify`). Different bytes —
/// so different variants here.
#[derive(Debug, Clone, PartialEq)]
pub enum CurrentHead {
    /// No `current-head.json` (`null`).
    Absent,
    /// The file parsed but carried no usable `name` (`undefined`).
    NoName,
    /// The `name` value, exactly as stored (unvalidated).
    Name(JsonValue),
}

/// The read side of `HeadStore`. All reads go through [`StoreFs`] (the
/// rooted handle at the store root): a symlinked `heads/` directory, head
/// file, or `current-head.json` is a typed refusal, never followed;
/// head bytes are read under `ByteBudget::HEAD`, the current-head file under
/// `ByteBudget::CURRENT_HEAD` (§8/B1).
pub struct HeadStoreReader {
    fs: StoreFs,
    /// The heads directory's own name as a rooted-path prefix (`"heads"`).
    prefix: String,
    /// `current-head.json` as a root-relative path.
    current_rel: String,
}

impl HeadStoreReader {
    pub(crate) fn from_authority(
        authority: &checkpoint_fs::PlatformRootedDir,
        current_file: impl AsRef<Path>,
    ) -> Result<Self, checkpoint_format::CheckpointError> {
        Ok(HeadStoreReader {
            fs: StoreFs::from_authority(authority)?,
            prefix: "heads".to_string(),
            current_rel: current_file
                .as_ref()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        })
    }

    pub fn new(heads_dir: impl AsRef<Path>, current_file: impl AsRef<Path>) -> Self {
        let (root, prefix) = split_root(heads_dir.as_ref());
        let current_rel = current_file
            .as_ref()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        HeadStoreReader {
            fs: StoreFs::open(&root),
            prefix,
            current_rel,
        }
    }

    /// `heads/<encodeURIComponent(name)>.json` after the name gate.
    fn rel_for(&self, name: &str) -> Result<String, Error> {
        Ok(member_rel(&self.prefix, &head_filename(name)?))
    }

    /// A head is the file spelled EXACTLY by its name, as the writer has it
    /// (`checkpoint-store`'s `HeadStore::refuse_alias`, docs/HAZARDS.md W8,
    /// M3): where the heads directory may fold case, `heads/MAIN.json`
    /// opens `heads/main.json`, and a reader would then report head `main`
    /// as `MAIN`. macOS also checks normalized aliases on case-sensitive
    /// volumes. A file found by its name counts only if that spelling is
    /// among the directory's entries; otherwise `head/name-alias`.
    fn refuse_alias(&self, name: &str, rel: &str) -> Result<(), Error> {
        if !cfg!(target_os = "macos") && !self.fs.dir_folds(&self.prefix) {
            return Ok(());
        }
        let file = rel
            .strip_prefix(&self.prefix)
            .map(|rest| rest.trim_start_matches('/'))
            .unwrap_or(rel);
        let spelled_exactly = self
            .fs
            .read_dir(&self.prefix)?
            .is_some_and(|entries| entries.iter().any(|entry| entry.name == file));
        if spelled_exactly {
            return Ok(());
        }
        Err(refusal(
            "head/name-alias",
            format!(
                "head {name} resolves to a file with a different spelling on this filesystem. \
                 Choose a name the filesystem treats as distinct."
            ),
            JsonObject::from([
                ("name", JsonValue::from(name)),
                ("file", JsonValue::from(file)),
            ]),
        ))
    }

    /// `exists`: ENOENT is the one recognized absence; the name-gate refusal
    /// and every other I/O error propagate (this answer is a write
    /// permission in the full engine — it must not guess). A read
    /// probe fails EISDIR on a directory named like a head; a
    /// symlinked head file is the typed refusal, never followed.
    pub fn exists(&self, name: &str) -> Result<bool, Error> {
        let rel = self.rel_for(name)?;
        match self.fs.metadata(&rel)? {
            None => Ok(false),
            Some(meta) => match meta.kind {
                EntryKind::File => {
                    self.refuse_alias(name, &rel)?;
                    Ok(true)
                }
                EntryKind::Dir => Err(eisdir().into()),
                other => {
                    Err(
                        checkpoint_fs::error::type_mismatch(&rel, "regular file", other.describe())
                            .into(),
                    )
                }
            },
        }
    }

    /// `read`: plain parse, no field validation. ENOENT →
    /// `head/missing`; malformed JSON propagates as the typed `json/*`
    /// spelling of a raw `SyntaxError`. Read under `ByteBudget::HEAD`.
    pub fn read(&self, name: &str) -> Result<JsonValue, Error> {
        let rel = self.rel_for(name)?;
        let bytes = match self.fs.read_file(&rel, ByteBudget::HEAD)? {
            Some(bytes) => {
                self.refuse_alias(name, &rel)?;
                bytes
            }
            None => {
                return Err(refusal(
                    "head/missing",
                    format!("no head named {name}"),
                    JsonObject::from([("name", JsonValue::from(name))]),
                ));
            }
        };
        let text = String::from_utf8(bytes).map_err(|_| {
            refusal(
                "json/invalid-utf8",
                "input is not valid UTF-8",
                JsonObject::new(),
            )
        })?;
        Ok(checkpoint_format::parse_json(&text)?)
    }

    /// `list`: every `*.json` head file, parsed and sorted by
    /// `name.localeCompare(name)`. An absent heads directory is an empty
    /// store; an unreadable one propagates.
    pub fn list(&self) -> Result<Vec<JsonValue>, Error> {
        Ok(self
            .list_with_filenames()?
            .into_iter()
            .map(|(_, head)| head)
            .collect())
    }

    /// The same listing with each directory entry's spelling, for callers
    /// that need to bind the head's stored name back to its filename.
    pub fn list_with_filenames(&self) -> Result<Vec<(String, JsonValue)>, Error> {
        let entries = match self.fs.read_dir(&self.prefix)? {
            Some(entries) => entries,
            None => return Ok(Vec::new()),
        };
        let mut heads = Vec::new();
        for entry in entries {
            let name = entry.name.to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            // A directory named `*.json` fails the read probe EISDIR —
            // reproduce it; a symlinked entry is the typed refusal.
            let rel = member_rel(&self.prefix, &name);
            let is_dir = match entry.kind {
                EntryKind::Dir => true,
                EntryKind::Unknown => matches!(
                    self.fs.metadata(&rel)?,
                    Some(meta) if meta.kind == EntryKind::Dir
                ),
                _ => false,
            };
            if is_dir {
                return Err(eisdir().into());
            }
            // A vanished entry is ENOENT propagated, exactly as the old
            // `std::fs::read(entry.path())?` did (R3 race, never a panic).
            let bytes = match self.fs.read_file(&rel, ByteBudget::HEAD)? {
                Some(bytes) => bytes,
                None => {
                    return Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
                }
            };
            let text = String::from_utf8(bytes).map_err(|_| {
                refusal(
                    "json/invalid-utf8",
                    "input is not valid UTF-8",
                    JsonObject::new(),
                )
            })?;
            heads.push((name, checkpoint_format::parse_json(&text)?));
        }
        // The sort key is `a.name`; a head file whose `name` is not a
        // string is spelled as a typed refusal BEFORE sorting, so the
        // comparator stays total.
        for (_, head) in &heads {
            if crate::js::js_field(head, "name")
                .and_then(JsonValue::as_str)
                .is_none()
            {
                return Err(refusal(
                    "head/bad-shape",
                    "head field \"name\" must be a string",
                    JsonObject::from([
                        ("field", JsonValue::from("name")),
                        ("expected", JsonValue::from("a string")),
                    ]),
                ));
            }
        }
        // ECMAScript stable-sorts by a.name.localeCompare(b.name). Rust's sort_by is
        // stable as well; residual ICU-equal ties are impossible for distinct
        // ASCII names (primary+tertiary distinguish case variants), and for
        // out-of-alphabet names the residual order is the readdir order — the
        // same platform-dependent input a locale sort falls back to.
        heads.sort_by(|(_, a), (_, b)| {
            let an = crate::js::js_field(a, "name")
                .and_then(JsonValue::as_str)
                .expect("names pre-checked");
            let bn = crate::js::js_field(b, "name")
                .and_then(JsonValue::as_str)
                .expect("names pre-checked");
            locale_compare_ascii(an, bn)
        });
        Ok(heads)
    }

    /// `current`: the name in `current-head.json`. Absent file →
    /// [`CurrentHead::Absent`] (ECMAScript `null`); every other error — including a
    /// malformed file — propagates rather than reading as "no current head".
    /// Read under `ByteBudget::CURRENT_HEAD`; a symlinked file is refused
    /// typed, never followed.
    pub fn current(&self) -> Result<CurrentHead, Error> {
        let bytes = match self
            .fs
            .read_file(&self.current_rel, ByteBudget::CURRENT_HEAD)?
        {
            Some(bytes) => bytes,
            None => return Ok(CurrentHead::Absent),
        };
        let file = if self.current_rel.is_empty() {
            checkpoint_format::layout::CURRENT_HEAD_FILE
        } else {
            self.current_rel.as_str()
        };
        let text = String::from_utf8(bytes).map_err(|_| {
            refusal(
                "json/invalid-utf8",
                format!("{file}: input is not valid UTF-8"),
                JsonObject::from([("file", JsonValue::from(file))]),
            )
        })?;
        let value = checkpoint_format::parse_json(&text).map_err(|mut err| {
            err.message = format!("{file}: {}", err.message);
            err.detail.set("file", JsonValue::from(file));
            err
        })?;
        if value.is_null() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "current-head.json must contain an object",
            )
            .into());
        }
        // `JSON.parse(...).name` — no validation, undefined if absent.
        Ok(match crate::js::js_field(&value, "name") {
            Some(name) => CurrentHead::Name(name.clone()),
            None => CurrentHead::NoName,
        })
    }
}

/// Shared strict-equality helper for head-name vs current-name comparisons
/// (`head.name === current`), where `current` carries the ECMAScript null/undefined
/// distinction.
pub fn name_is_current(name: &JsonValue, current: &CurrentHead) -> bool {
    match current {
        // `x === null` / `x === undefined` are false for any head name.
        CurrentHead::Absent | CurrentHead::NoName => false,
        CurrentHead::Name(value) => js_strict_eq(name, value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_name_comparison_preserves_null_undefined() {
        let name = JsonValue::from("main");
        assert!(!name_is_current(&name, &CurrentHead::Absent));
        assert!(!name_is_current(&name, &CurrentHead::NoName));
        assert!(name_is_current(
            &name,
            &CurrentHead::Name(JsonValue::from("main"))
        ));
        // `===` has no coercion: a non-string current never matches.
        assert!(!name_is_current(
            &name,
            &CurrentHead::Name(JsonValue::Int(0))
        ));
        assert!(!name_is_current(
            &name,
            &CurrentHead::Name(JsonValue::from("other"))
        ));
        let current = CurrentHead::Name(JsonValue::Array(Vec::new()));
        let CurrentHead::Name(aliased) = &current else {
            unreachable!()
        };
        assert!(!name_is_current(aliased, &current));
    }

    #[test]
    fn list_under_dt_unknown_reads_heads_and_preserves_eisdir_for_dir() {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "ckpt-heads-dt-unknown-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let root = checkpoint_testdir::TestDir::adopt(root);
        let heads_dir = root.join("heads");
        std::fs::create_dir_all(&heads_dir).unwrap();
        std::fs::write(
            heads_dir.join("main.json"),
            r#"{"name":"main","checkpoint_id":"0000000000000000000000000000000000000000000000000000000000000000"}"#,
        )
        .unwrap();

        let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
        let reader = HeadStoreReader::new(&heads_dir, root.join("current-head.json"));
        let listed = reader
            .list()
            .expect("regular head file lists under DT_UNKNOWN");
        assert_eq!(listed.len(), 1);

        // A directory named *.json must still surface the same EISDIR error
        // as on a typed listing (cannot-tell), not fs/type-mismatch (damaged),
        // even under DT_UNKNOWN.
        std::fs::create_dir(heads_dir.join("bogus.json")).unwrap();
        let err = reader.list().expect_err("dir named *.json must error");
        let expected = Error::from(eisdir());
        assert_eq!(err.code_string(), expected.code_string(), "got: {err:?}");
        assert!(
            matches!(err, Error::Io(ref io_err) if io_err.raw_os_error() == eisdir().raw_os_error()),
            "expected eisdir Io error, got: {err:?}"
        );
        #[cfg(unix)]
        assert_eq!(err.code_string(), "EISDIR", "got: {err:?}");
        drop(_unknown);
        let typed_err = reader
            .list()
            .expect_err("typed listing must also error on dir named *.json");
        assert_eq!(err.code_string(), typed_err.code_string());
    }
}
