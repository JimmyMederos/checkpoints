//! Typed tree manifests — the planner's inputs.
//!
//! The planner's inputs are the decoded FILES payload
//! (`{root_id, captured_at, ignore, scope?, entries, skipped}` —
//! the capture output) and a live walk of the
//! target tree. Both arrive here as DATA:
//!
//! - [`TreeManifest`] is the checkpoint side: typed entries, validated at
//!   construction so a [`ReconcilePlan`](crate::plan::ReconcilePlan) can
//!   never carry a path outside the validated relative form
//!   (checkpoint-fs C5).
//! - [`TreeObservation`] is the dest side: what a caller observed walking
//!   the tree through `checkpoint-fs`. The OBSERVER hashes destination
//!   files (streaming, under the role budget) and records
//!   `hash: None` where it could not — the asymmetric predicate
//!   (metadata may prove CHANGED, never unchanged) then fails
//!   closed (an unreadable file never matches).
//!
//! Entry shape, from the walk and the writer: a file entry is `{path, kind: "file", size, hash,
//! mode?}`; a link entry is `{path, kind: "link", target}`. `mode` is
//! OMITTED (not null) where the platform cannot observe POSIX modes
//! historical entries may carry a `size` that disagrees
//! with the blob length — the planner therefore
//! treats `size` as a claim that can be absent, never as a fact about the
//! blob.

use checkpoint_format::{CheckpointError, ContentHash, JsonObject, JsonValue};
use std::collections::HashMap;

use crate::policy::validate_selectors;

/// Permission bits only — `MODE_MASK`. One
/// definition, owned by the fs layer (which masks inside `chmod`); the
/// planner uses the same value when masking a claim into a `Chmod` effect.
pub const MODE_MASK: u32 = checkpoint_fs::MODE_MASK;

/// One entry of a checkpoint's FILES manifest, typed.
///
/// `hash` stays a raw `Option<String>` rather than a [`ContentHash`]
/// because the matcher must distinguish "no hash recorded" and "a hash
/// recorded that is not a manifest digest" from a valid one — the
/// predicate tests `/^[0-9a-f]{64}$/` and fails closed on anything else
/// so a hostile or
/// corrupt manifest entry degrades to "rewrite it", never to a panic or a
/// trusted bad value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestEntry {
    /// A regular file: content address, the capture-time size claim, and
    /// the optional POSIX mode claim.
    File {
        path: String,
        hash: Option<String>,
        size: Option<u64>,
        mode: Option<u32>,
    },
    /// A symlink: its identity IS its target;
    /// a link has no content object (`blobRefs`, `:1072-1079`).
    Link { path: String, target: String },
}

impl ManifestEntry {
    pub fn path(&self) -> &str {
        match self {
            ManifestEntry::File { path, .. } | ManifestEntry::Link { path, .. } => path,
        }
    }
}

/// What the observer found at one path in the dest tree.
///
/// Files and links only — the two kinds `walkTree` emits
/// Directories are descended, never
/// emitted; special files are reported separately as [`SpecialEntry`].
///
/// `hash: None` on a file means NOT PROVEN — either the observer was not
/// asked to hash (diff's `--detail files` zoom reads no content)
/// or the file could not be read. The
/// planner never treats it as "same" (the asymmetric predicate).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservedEntry {
    File {
        path: String,
        size: u64,
        hash: Option<ContentHash>,
        mode: Option<u32>,
    },
    Link {
        path: String,
        target: String,
    },
}

impl ObservedEntry {
    pub fn path(&self) -> &str {
        match self {
            ObservedEntry::File { path, .. } | ObservedEntry::Link { path, .. } => path,
        }
    }
}

/// What a non-file, non-directory, non-link walk entry was
/// Special files are never
/// claimed by a capture and never deleted by a restore; the planner NAMES
/// them (see `DESIGN-NOTES.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SpecialKind {
    Fifo,
    Socket,
    BlockDevice,
    CharacterDevice,
    Unknown,
}

impl SpecialKind {
    /// Convert capture's pinned skipped-kind label into the planner's typed
    /// vocabulary.
    pub fn from_capture_label(kind: &str) -> Self {
        match kind {
            "fifo" => Self::Fifo,
            "socket" => Self::Socket,
            "block-device" => Self::BlockDevice,
            "character-device" => Self::CharacterDevice,
            _ => Self::Unknown,
        }
    }

    /// The pinned strings of `specialKind`.
    pub fn as_str(self) -> &'static str {
        match self {
            SpecialKind::Fifo => "fifo",
            SpecialKind::Socket => "socket",
            SpecialKind::BlockDevice => "block-device",
            SpecialKind::CharacterDevice => "character-device",
            SpecialKind::Unknown => "unknown",
        }
    }
}

/// A special file the dest walk could not claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecialEntry {
    pub path: String,
    pub kind: SpecialKind,
}

/// The checkpoint side of a reconciliation: a decoded FILES payload,
/// typed and validated.
///
/// Validation at construction (all refusals typed, nothing half-built):
///
/// - every entry path must satisfy checkpoint-fs C5
///   (`validate_rel_path`). Refusing an escaping path at construction is
///   the same answer as the executor's mid-restore refusal
///   (`restore/write-escape`), earlier, before anything is planned — a
///   safety rule: malformed control data fails safely. Valid
///   stores never contain such a path: capture mints repo-relative POSIX
///   paths only.
/// - duplicate entry paths refuse (`reconcile/duplicate-path`). A silent
///   last-wins is not a behavior worth having: capture mints unique
///   paths, so this is
///   unreachable from a valid store, and silent last-wins is not a
///   behavior worth porting.
/// - the scope, if present, must be a list of validated selectors — the
///   decode-side law that an unreadable scope must never widen into full
///   delete authority (`files/bad-scope`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeManifest {
    root_id: Option<String>,
    ignore_patterns: Vec<String>,
    scope: Option<Vec<String>>,
    resolved_selectors: Option<Vec<String>>,
    entries: Vec<ManifestEntry>,
    /// Path → position in `entries`: membership tests stay O(1) on trees
    /// with hundreds of thousands of entries.
    index: HashMap<String, usize>,
}

impl TreeManifest {
    pub fn new(
        root_id: Option<String>,
        ignore_patterns: Vec<String>,
        scope: Option<Vec<String>>,
        entries: Vec<ManifestEntry>,
    ) -> Result<TreeManifest, CheckpointError> {
        if let Some(scope) = &scope {
            validate_selectors(scope)?;
        }
        let mut index: HashMap<String, usize> = HashMap::with_capacity(entries.len());
        for (position, entry) in entries.iter().enumerate() {
            let path = entry.path();
            checkpoint_fs::validate_rel_path(path)?;
            if index.insert(path.to_string(), position).is_some() {
                return Err(duplicate_path(path));
            }
        }
        Ok(TreeManifest {
            root_id,
            ignore_patterns,
            scope,
            resolved_selectors: None,
            entries,
            index,
        })
    }

    /// A whole-tree manifest of this one's entries, each file's mode
    /// replaced by `mode(old)`: its root id, and NO ignore patterns, scope
    /// or resolved selectors (a fresh checkout writes every entry). The
    /// paths are this manifest's, already validated and indexed, so neither
    /// is done again.
    pub fn unscoped_with_file_modes(
        &self,
        mode: impl Fn(Option<u32>) -> Option<u32>,
    ) -> TreeManifest {
        let entries = self
            .entries
            .iter()
            .map(|entry| match entry {
                ManifestEntry::File {
                    path,
                    hash,
                    size,
                    mode: old,
                } => ManifestEntry::File {
                    path: path.clone(),
                    hash: hash.clone(),
                    size: *size,
                    mode: mode(*old),
                },
                other => other.clone(),
            })
            .collect();
        TreeManifest {
            root_id: self.root_id.clone(),
            ignore_patterns: Vec::new(),
            scope: None,
            resolved_selectors: None,
            entries,
            index: self.index.clone(),
        }
    }

    /// Build from a decoded FILES lane payload (`JsonValue`), re-running
    /// the codec's own decode validation so there is exactly one
    /// definition of "is this a files payload"
    /// (`checkpoint_history::lanes::decode_lane_payload`).
    ///
    /// Entry fields are read tolerantly, as the predicate
    /// and planner consume them: a non-integer `size` or an out-of-range
    /// `mode` becomes NO CLAIM rather than a refusal (the ECMAScript comparisons
    /// fail closed the same way — `observed.size !== entry.size` is never
    /// equal for a nonsense size, and `Number.isInteger(entry.mode)`
    /// gates the mode claim). A missing or
    /// non-string `path`, an unknown `kind`, or a link without a string
    /// `target` refuses `reconcile/bad-entry`: the shipped writer never
    /// mints any of those, and malformed control data fails safe.
    pub fn from_payload(payload: &JsonValue) -> Result<TreeManifest, CheckpointError> {
        let payload = checkpoint_history::lanes::decode_lane_payload(
            checkpoint_history::lanes::FILES_LANE,
            Some(payload.clone()),
        )
        .map_err(history_err)?;
        let object = payload
            .as_object()
            .expect("decode returned an object payload");

        let root_id = object
            .get("root_id")
            .and_then(JsonValue::as_str)
            .map(str::to_string);
        let ignore_patterns = object
            .get("ignore")
            .and_then(JsonValue::as_object)
            .and_then(|ignore| ignore.get("patterns"))
            .and_then(JsonValue::as_array)
            .expect("decode checked ignore.patterns")
            .iter()
            .map(|pattern| pattern.as_str().unwrap_or_default().to_string())
            .collect();
        let scope = match object.get("scope") {
            None | Some(JsonValue::Null) => None,
            Some(scope) => {
                // The codec's decode already validated the shape; normalize
                // to the typed selector list via the same rules.
                checkpoint_history::lanes::normalize_scope_selectors(Some(scope.clone()))
                    .map_err(history_err)?
            }
        };

        let raw_entries = object
            .get("entries")
            .and_then(JsonValue::as_array)
            .expect("decode checked entries");
        let mut entries = Vec::with_capacity(raw_entries.len());
        for raw in raw_entries {
            entries.push(parse_entry(raw)?);
        }
        let mut manifest = TreeManifest::new(root_id, ignore_patterns, scope, entries)?;
        if let Some(resolved) = object
            .get("scope")
            .and_then(JsonValue::as_object)
            .and_then(|scope| scope.get("resolved_selectors"))
        {
            use checkpoint_fs::ntfs::fold_for_ntfs;

            let names =
                checkpoint_history::lanes::normalize_scope_selectors(Some(resolved.clone()))
                    .map_err(history_err)?;
            let Some(names) = names.filter(|names| {
                manifest.scope().is_some_and(|selectors| {
                    let folded_selectors: Vec<String> =
                        selectors.iter().map(|s| fold_for_ntfs(s)).collect();
                    let folded_names: Vec<String> =
                        names.iter().map(|n| fold_for_ntfs(n)).collect();
                    folded_names
                        .iter()
                        .all(|actual| folded_selectors.contains(actual))
                        && folded_selectors
                            .iter()
                            .all(|selector| folded_names.contains(selector))
                })
            }) else {
                return Err(checkpoint_format::error::refusal(
                    "files/bad-scope",
                    "the resolved spellings do not match the checkpoint's selectors",
                    JsonObject::new(),
                ));
            };
            validate_selectors(&names)?;
            manifest.resolved_selectors = Some(names);
        }
        Ok(manifest)
    }

    pub fn root_id(&self) -> Option<&str> {
        self.root_id.as_deref()
    }

    pub fn ignore_patterns(&self) -> &[String] {
        &self.ignore_patterns
    }

    /// The capture-time scope; `None` for a
    /// whole-root capture — omitted from the manifest entirely there.
    pub fn scope(&self) -> Option<&[String]> {
        self.scope.as_deref()
    }

    /// Spellings witnessed when a scoped rescue was captured.
    pub fn resolved_selectors(&self) -> Option<&[String]> {
        self.resolved_selectors.as_deref()
    }

    pub fn entries(&self) -> &[ManifestEntry] {
        &self.entries
    }

    /// Does the manifest hold this path?
    pub fn contains(&self, path: &str) -> bool {
        self.index.contains_key(path)
    }
}

/// The dest side of a reconciliation: what the caller observed walking
/// the target tree.
///
/// `root_id` is the root identity of the target
/// (`sha256(lowercase(resolved path))[..32]`),
/// computed by the CALLER — it needs the absolute path, which a pure
/// planner never sees. `None` reads as "not computed", which the root
/// guard treats as not-equal (an actual identity is always a string; an
/// uncomputed identity can never satisfy an expectation).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeObservation {
    pub root_id: Option<String>,
    pub entries: Vec<ObservedEntry>,
    /// Special files the walk could not claim.
    /// They are named by the planner and never touched.
    pub specials: Vec<SpecialEntry>,
    /// The outermost paths the checkpoint's own ignore rules cover, which the
    /// walk did not look at ([`crate::ignored`]). Named, never touched.
    pub ignored: Vec<String>,
    /// Directories that are, or cannot be told from, linked Git worktrees of
    /// their own. Nothing at, above or below one is planned.
    pub nested_worktrees: Vec<String>,
}

impl TreeObservation {
    /// An observation of nothing — an empty directory. This is prove's
    /// scratch case.
    pub fn empty() -> TreeObservation {
        TreeObservation::default()
    }

    /// The first observed entry at `path`. A linear scan: callers looking
    /// up many paths build [`TreeObservation::index`] once instead.
    pub fn get(&self, path: &str) -> Option<&ObservedEntry> {
        self.entries.iter().find(|entry| entry.path() == path)
    }

    /// Path → entry for every observed path, keeping the FIRST entry at a
    /// path, exactly as [`TreeObservation::get`] answers.
    pub fn index(&self) -> HashMap<&str, &ObservedEntry> {
        let mut index = HashMap::with_capacity(self.entries.len());
        for entry in &self.entries {
            index.entry(entry.path()).or_insert(entry);
        }
        index
    }
}

/// One raw manifest entry → the typed shape. See `from_payload` for the
/// tolerance rules.
fn parse_entry(raw: &JsonValue) -> Result<ManifestEntry, CheckpointError> {
    let bad = |reason: &str| {
        checkpoint_format::error::refusal(
            "reconcile/bad-entry",
            format!("files manifest entry is not restorable data: {reason}"),
            JsonObject::from([("entry", raw.clone())]),
        )
    };
    let Some(object) = raw.as_object() else {
        return Err(bad("an entry is not an object"));
    };
    let Some(path) = object.get("path").and_then(JsonValue::as_str) else {
        return Err(bad("an entry carries no path string"));
    };
    match object.get("kind").and_then(JsonValue::as_str) {
        Some("file") => {
            let hash = object
                .get("hash")
                .and_then(JsonValue::as_str)
                .map(str::to_string);
            // A negative or non-integer size is NO CLAIM: the
            // comparison `observed.size !== entry.size`
            // can only fail closed on it.
            let size = object
                .get("size")
                .and_then(JsonValue::as_int)
                .and_then(|size| u64::try_from(size).ok());
            // Modes are claimed only in the mask's range
            // anything wider is
            // no-claim rather than a masked guess at a hostile value.
            let mode = object
                .get("mode")
                .and_then(JsonValue::as_int)
                .and_then(|mode| u32::try_from(mode).ok())
                .filter(|mode| *mode <= MODE_MASK);
            Ok(ManifestEntry::File {
                path: path.to_string(),
                hash,
                size,
                mode,
            })
        }
        Some("link") => {
            let Some(target) = object.get("target").and_then(JsonValue::as_str) else {
                return Err(bad("a link entry carries no target string"));
            };
            Ok(ManifestEntry::Link {
                path: path.to_string(),
                target: target.to_string(),
            })
        }
        _ => Err(bad("an entry's kind is neither \"file\" nor \"link\"")),
    }
}

/// Convert a `checkpoint_history::Error` into the `CheckpointError` this
/// crate speaks. Decode failures are always the checkpoint family; an `Io`
/// arm is handled for completeness.
fn history_err(err: checkpoint_history::Error) -> CheckpointError {
    err.into_checkpoint("lane payload decode hit a raw OS error")
}

/// `reconcile/duplicate-path`. A `Map` would fold duplicates into a
/// `Map` last-wins; capture never mints them.
fn duplicate_path(path: &str) -> CheckpointError {
    checkpoint_format::error::refusal(
        "reconcile/duplicate-path",
        format!("files manifest carries the path {path:?} twice; capture never mints that, so this manifest is not valid capture output"),
        JsonObject::from([("path", JsonValue::from(path))]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_format::JsonObject;

    fn file(path: &str) -> ManifestEntry {
        ManifestEntry::File {
            path: path.to_string(),
            hash: Some("ab".repeat(32)),
            size: Some(3),
            mode: Some(0o644),
        }
    }

    #[test]
    fn unscoped_with_file_modes_is_the_same_as_building_it_afresh() {
        let link = ManifestEntry::Link {
            path: "l".to_string(),
            target: "a".to_string(),
        };
        let mut exec = file("bin/x");
        if let ManifestEntry::File { mode, .. } = &mut exec {
            *mode = Some(0o755);
        }
        let entries = vec![file("a"), exec, link.clone()];
        let scoped = TreeManifest::new(
            Some("root".to_string()),
            vec!["*.log".to_string()],
            Some(vec!["a".to_string()]),
            entries,
        )
        .unwrap();
        let got = scoped.unscoped_with_file_modes(|m| m.map(|m| m & 0o700));
        let want = TreeManifest::new(
            Some("root".to_string()),
            Vec::new(),
            None,
            vec![
                ManifestEntry::File {
                    path: "a".to_string(),
                    hash: Some("ab".repeat(32)),
                    size: Some(3),
                    mode: Some(0o600),
                },
                ManifestEntry::File {
                    path: "bin/x".to_string(),
                    hash: Some("ab".repeat(32)),
                    size: Some(3),
                    mode: Some(0o700),
                },
                link,
            ],
        )
        .unwrap();
        // Equal fields, the path index included.
        assert_eq!(got, want);
        assert!(got.contains("bin/x") && !got.contains("bin"));
        assert_eq!(got.scope(), None);
        assert!(got.ignore_patterns().is_empty());
    }

    #[test]
    fn construction_validates_paths_and_duplicates() {
        let err = TreeManifest::new(None, vec![], None, vec![file("../escape")]).unwrap_err();
        assert_eq!(err.code, "fs/path-invalid");
        let err = TreeManifest::new(None, vec![], None, vec![file("/abs")]).unwrap_err();
        assert_eq!(err.code, "fs/path-invalid");
        let err = TreeManifest::new(None, vec![], None, vec![file("a\\b")]).unwrap_err();
        assert_eq!(err.code, "fs/path-invalid");
        let err = TreeManifest::new(None, vec![], None, vec![file("x"), file("x")]).unwrap_err();
        assert_eq!(err.code, "reconcile/duplicate-path");
    }

    #[test]
    fn from_payload_round_trips_a_decoded_manifest() {
        let payload = JsonValue::Object(JsonObject::from([
            ("root_id", JsonValue::from("abc123")),
            (
                "ignore",
                JsonValue::Object(JsonObject::from([(
                    "patterns",
                    JsonValue::Array(vec![JsonValue::from("build")]),
                )])),
            ),
            (
                "entries",
                JsonValue::Array(vec![
                    JsonValue::Object(JsonObject::from([
                        ("path", JsonValue::from("a.txt")),
                        ("kind", JsonValue::from("file")),
                        ("size", JsonValue::Int(5)),
                        ("hash", JsonValue::from("cd".repeat(32))),
                        ("mode", JsonValue::Int(0o755)),
                    ])),
                    JsonValue::Object(JsonObject::from([
                        ("path", JsonValue::from("ln")),
                        ("kind", JsonValue::from("link")),
                        ("target", JsonValue::from("a.txt")),
                    ])),
                ]),
            ),
        ]));
        let manifest = TreeManifest::from_payload(&payload).unwrap();
        assert_eq!(manifest.root_id(), Some("abc123"));
        assert_eq!(manifest.ignore_patterns(), &["build".to_string()]);
        assert_eq!(
            manifest.entries(),
            &[
                ManifestEntry::File {
                    path: "a.txt".to_string(),
                    hash: Some("cd".repeat(32)),
                    size: Some(5),
                    mode: Some(0o755),
                },
                ManifestEntry::Link {
                    path: "ln".to_string(),
                    target: "a.txt".to_string(),
                },
            ]
        );
    }

    #[test]
    fn from_payload_refuses_what_the_codec_refuses() {
        // No ignore set: the exact decode refusal.
        let payload = JsonValue::Object(JsonObject::from([("entries", JsonValue::Array(vec![]))]));
        let err = TreeManifest::from_payload(&payload).unwrap_err();
        assert_eq!(err.code, "files/no-ignore-set");
        // A corrupt scope must never silently widen to full authority.
        let payload = JsonValue::Object(JsonObject::from([
            ("entries", JsonValue::Array(vec![])),
            (
                "ignore",
                JsonValue::Object(JsonObject::from([("patterns", JsonValue::Array(vec![]))])),
            ),
            ("scope", JsonValue::Array(vec![])),
        ]));
        let err = TreeManifest::from_payload(&payload).unwrap_err();
        assert_eq!(err.code, "files/empty-scope");
    }

    #[test]
    fn from_payload_fails_closed_on_malformed_entries() {
        let with_entry = |entry: JsonValue| {
            JsonValue::Object(JsonObject::from([
                ("entries", JsonValue::Array(vec![entry])),
                (
                    "ignore",
                    JsonValue::Object(JsonObject::from([("patterns", JsonValue::Array(vec![]))])),
                ),
            ]))
        };
        // Unknown kind.
        let err = TreeManifest::from_payload(&with_entry(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from("x")),
            ("kind", JsonValue::from("dir")),
        ]))))
        .unwrap_err();
        assert_eq!(err.code, "reconcile/bad-entry");
        // Link without a target.
        let err = TreeManifest::from_payload(&with_entry(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from("x")),
            ("kind", JsonValue::from("link")),
        ]))))
        .unwrap_err();
        assert_eq!(err.code, "reconcile/bad-entry");
        // Nonsense size/mode degrade to NO CLAIM, not a refusal.
        let manifest =
            TreeManifest::from_payload(&with_entry(JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from("x")),
                ("kind", JsonValue::from("file")),
                ("size", JsonValue::Int(-7)),
                ("mode", JsonValue::Int(0o10000)),
            ]))))
            .unwrap();
        assert_eq!(
            manifest.entries(),
            &[ManifestEntry::File {
                path: "x".to_string(),
                hash: None,
                size: None,
                mode: None,
            }]
        );
    }
}
