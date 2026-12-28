//! Which `.ckptignore` governs a working tree.
//!
//! The content policy of Workspaces v1 is one file: everything is project
//! data except what `.ckptignore` names. An adopted git worktree usually has
//! no such file of its own (the project's is rarely committed), so without
//! more the first `ws save` would store `target/` and `node_modules/` as
//! project data, and `ws reclaim` would then rescue all of it. The effective
//! policy of a tree is therefore, in this order:
//!
//! 1. the tree's own `.ckptignore`, if the file exists (an empty file is a
//!    decision to ignore nothing, not an absence, and turns detection off);
//! 2. otherwise the project's `.ckptignore`, at the store's project root;
//! 3. otherwise the build output the tree's toolchains made, recognised by
//!    git ignoring it AND a toolchain fingerprint ([`detect`]), each
//!    directory an anchored pattern;
//! 4. otherwise none (everything is project data), with a warning when the
//!    tree visibly holds toolchain output that this would store.
//!
//! # The project root
//!
//! The store does not record a project path. It records a root identity: the
//! files lane of each checkpoint carries `root_id`, a hash of the lexical
//! root path it was captured from. The project root is therefore taken from
//! the layout `ckpt init` creates (the store directory is
//! `<project>/.checkpoints`) and then CONFIRMED against the store: the
//! project's head must have been captured from that very path. That is the
//! current head; while that is a workspace's or a rescue (after a load of
//! one) it is `main`, or else the other head that was updated last. A store
//! that was copied or moved beside some other `.ckptignore`, or one with no
//! saved project yet, does not lend that file out. The direction matters: inheriting the wrong file would free content without rescue,
//! while not inheriting only saves more than needed, and says so.
//!
//! # One resolution per operation
//!
//! [`resolve`] is called once per operation and its result drives everything
//! that depends on the policy: the walk that measures, the capture that
//! rescues, the check that proves the rescue, and the hash the registry
//! records. A reclaim compares the policy it resolved at the moment it
//! starts with the one its plan showed, and a resumed reclaim with the hash
//! recorded when it began; any difference refuses before a byte is deleted.
//! A detected policy has a hash too: of its patterns, in order, under a
//! fixed header, marked so no file's hash can equal it ([`auto_hash`]), so
//! the same check covers it.

pub mod detect;

use std::path::{Path, PathBuf};

use checkpoint_capture::ignore::read_ignore_text;
use checkpoint_capture::{is_legacy_root_identity, root_identity, IgnoreSet, IGNORE_FILE};
use checkpoint_format::error::refusal;
use checkpoint_format::{sha256_hex, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{lexical_resolve, PlatformRootedDir};

use crate::saved;
use crate::starter;
use detect::DetectedRoot;

/// The directory name `ckpt init` gives a store inside its project.
const STORE_DIR: &str = ".checkpoints";

/// Where the effective policy came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicySource {
    /// The tree's own `.ckptignore`.
    Tree,
    /// The project's `.ckptignore`, at the store's project root.
    Project,
    /// No `.ckptignore`; the build output detected in the tree.
    Auto,
    /// No `.ckptignore` found: everything is project data.
    None,
}

/// The policy a tree is governed by, and the evidence for it.
#[derive(Debug, Clone)]
pub struct ResolvedPolicy {
    /// What the walk and the capture apply.
    pub ignore: IgnoreSet,
    pub source: PolicySource,
    /// The effective file, absolute.
    pub file: Option<PathBuf>,
    /// The effective policy identity from `file_hash` or [`auto_hash`].
    pub hash: Option<String>,
    /// The detected build output, for [`PolicySource::Auto`]; else empty.
    pub roots: Vec<DetectedRoot>,
    /// Why the project's file was not used, when the tree had none.
    pub note: Option<String>,
    /// Set only when there is no policy and the tree holds toolchain output.
    pub warning: Option<String>,
}

/// An ignore file that exists but cannot be read. The caller must not fall
/// back to an empty policy: that would call ignored output project data
/// (or, worse, the reverse).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyUnreadable {
    pub path: String,
    pub code: String,
}

impl PolicyUnreadable {
    pub(crate) fn message(&self) -> String {
        format!(
            "the ignore file {} could not be read ({}). Make it a readable UTF-8 text file without NUL bytes",
            self.path, self.code
        )
    }
}

impl From<PolicyUnreadable> for CheckpointError {
    fn from(err: PolicyUnreadable) -> Self {
        refusal(
            "ws/policy-unreadable",
            err.message(),
            JsonObject::from([
                ("path", JsonValue::from(err.path.as_str())),
                ("code", JsonValue::from(err.code.as_str())),
            ]),
        )
    }
}

impl ResolvedPolicy {
    /// The policy a rescue checkpoint was made under, read back from it.
    pub(crate) fn read_back(ignore: IgnoreSet, hash: Option<String>) -> ResolvedPolicy {
        ResolvedPolicy {
            ignore,
            source: PolicySource::None,
            file: None,
            hash,
            roots: Vec::new(),
            note: Some("read back from the rescue checkpoint".to_string()),
            warning: None,
        }
    }

    /// No policy, with why (`status` when the ignore file cannot be read).
    pub(crate) fn none_because(note: String) -> ResolvedPolicy {
        ResolvedPolicy {
            ignore: IgnoreSet::none(),
            source: PolicySource::None,
            file: None,
            hash: None,
            roots: Vec::new(),
            note: Some(note),
            warning: None,
        }
    }

    /// Is this the same effective policy (same file, same bytes)?
    pub fn same_as(&self, other: &ResolvedPolicy) -> bool {
        self.file == other.file && self.hash == other.hash
    }

    pub fn inherited(&self) -> bool {
        self.source == PolicySource::Project
    }

    /// The line every verb prints: `policy: <path> (inherited from project)`.
    pub fn describe(&self) -> String {
        match (&self.source, &self.file) {
            (PolicySource::Project, Some(file)) => {
                format!("policy: {} (inherited from project)", file.display())
            }
            (PolicySource::Tree, Some(file)) => {
                format!("policy: {} (the tree's own)", file.display())
            }
            (PolicySource::Auto, _) => format!(
                "policy: auto-detected build output ({} root{}{})",
                self.roots.len(),
                if self.roots.len() == 1 { "" } else { "s" },
                self.note
                    .as_deref()
                    .map_or(String::new(), |note| format!("; {note}"))
            ),
            _ => match &self.note {
                Some(note) => format!("policy: none ({note})"),
                None => {
                    "policy: none (no .ckptignore in the tree or at the project root)".to_string()
                }
            },
        }
    }

    /// What the ignored files are ignored by, in words: `.ckptignore`,
    /// `auto-detected build output`, or `no policy`.
    pub fn basis(&self) -> &'static str {
        match self.source {
            PolicySource::Tree | PolicySource::Project => IGNORE_FILE,
            PolicySource::Auto => "auto-detected build output",
            PolicySource::None => "no policy",
        }
    }

    /// [`Self::describe`], then one indented line per detected root with
    /// its fingerprint: what a plan or a status prints.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.describe()];
        lines.extend(
            self.roots
                .iter()
                .map(|root| format!("  {}  ({})", root.pattern(), root.fingerprint)),
        );
        lines
    }

    /// This detected policy without the roots of `kind`; `None`: there is no other.
    pub fn without(mut self, kind: detect::Kind) -> Option<ResolvedPolicy> {
        self.roots.retain(|root| root.kind != kind);
        (!self.roots.is_empty()).then(|| detected(self.roots, self.note))
    }

    /// The `policy` object of the `--json` documents (additive to schema 1):
    ///
    /// ```text
    /// { "source": "tree" | "project" | "auto" | "none",
    ///   "file": "<abs path>" | null,
    ///   "inherited": bool, "hash": "<sha256>" | "bom-sha256:<sha256>" | "auto-sha256:<sha256>" | null, "patterns": n,
    ///   "roots": [{ "path": "/src/Foo/obj", "kind": "dotnet-obj",
    ///               "fingerprint": "<in words>" }],
    ///   "note": "<why the project file was not used>" | null,
    ///   "warning": "<one line>" | null }
    /// ```
    pub fn to_json(&self) -> JsonValue {
        let text = |value: Option<&str>| value.map_or(JsonValue::Null, JsonValue::from);
        JsonValue::Object(JsonObject::from([
            (
                "source",
                JsonValue::from(match self.source {
                    PolicySource::Tree => "tree",
                    PolicySource::Project => "project",
                    PolicySource::Auto => "auto",
                    PolicySource::None => "none",
                }),
            ),
            ("file", text(self.file.as_ref().and_then(|f| f.to_str()))),
            ("inherited", JsonValue::Bool(self.inherited())),
            ("hash", text(self.hash.as_deref())),
            (
                "patterns",
                JsonValue::Int(i64::try_from(self.ignore.patterns().len()).unwrap_or(i64::MAX)),
            ),
            (
                "roots",
                JsonValue::Array(
                    self.roots
                        .iter()
                        .map(|root| {
                            JsonValue::Object(JsonObject::from([
                                ("path", JsonValue::from(root.pattern())),
                                ("kind", JsonValue::from(root.kind.name())),
                                ("fingerprint", JsonValue::from(root.fingerprint.as_str())),
                            ]))
                        })
                        .collect(),
                ),
            ),
            ("note", text(self.note.as_deref())),
            ("warning", text(self.warning.as_deref())),
        ]))
    }

    /// The one-line warning, as printed.
    pub fn warning_line(&self) -> Option<String> {
        self.warning.as_ref().map(|w| format!("warning: {w}"))
    }
}

/// Older binaries treated a leading BOM as part of the first pattern.
/// A reclaim begun under that interpretation must stop even when the file
/// bytes are identical. Keep every other explicit policy's identity stable.
pub(crate) fn file_hash(text: &str) -> String {
    let hash = sha256_hex(text.as_bytes());
    if text.starts_with('\u{feff}') {
        format!("bom-sha256:{hash}")
    } else {
        hash
    }
}

fn unreadable(path: &Path, err: &CheckpointError) -> PolicyUnreadable {
    PolicyUnreadable {
        path: path.display().to_string(),
        code: err
            .detail
            .get("code")
            .and_then(JsonValue::as_str)
            .unwrap_or(err.code)
            .to_string(),
    }
}

/// Resolve the policy of the tree at `tree` (already opened as `rooted`) for
/// the store at `store`. See the module docs for the order and the rules.
pub fn resolve_in(
    rooted: &PlatformRootedDir,
    tree: &Path,
    store: &Path,
) -> Result<ResolvedPolicy, PolicyUnreadable> {
    let tree = lexical_resolve(tree);
    let own_path = tree.join(IGNORE_FILE);

    // 1. the tree's own file.
    match read_ignore_text(rooted) {
        Ok(Some(text)) => {
            return Ok(ResolvedPolicy {
                ignore: IgnoreSet::from_text(&text),
                source: PolicySource::Tree,
                file: Some(own_path),
                hash: Some(file_hash(&text)),
                roots: Vec::new(),
                note: None,
                warning: None,
            });
        }
        Ok(None) => {}
        Err(err) => return Err(unreadable(&own_path, &err)),
    }

    // 2. the project's file.
    let mut note = None;
    // Detection runs only when it is KNOWN that no `.ckptignore` applies. A
    // project root that cannot be confirmed may hold one (an empty one opts
    // out of detection), so then nothing is detected: everything is saved.
    let mut no_file_applies = true;
    match project_root(&tree, store) {
        Ok(Some(project)) => {
            let project_path = project.join(IGNORE_FILE);
            let opened = PlatformRootedDir::open(&project).map_err(|e| unreadable(&project, &e))?;
            match read_ignore_text(&opened) {
                Ok(Some(text)) => {
                    return Ok(ResolvedPolicy {
                        ignore: IgnoreSet::from_text(&text),
                        source: PolicySource::Project,
                        file: Some(project_path),
                        hash: Some(file_hash(&text)),
                        roots: Vec::new(),
                        note: None,
                        warning: None,
                    });
                }
                Ok(None) => {
                    note = Some(format!(
                        "no .ckptignore in the tree, and none at the project root {}",
                        project.display()
                    ));
                }
                Err(err) => return Err(unreadable(&project_path, &err)),
            }
        }
        // The tree is the project root itself: nothing to inherit from.
        Ok(None) => {}
        Err(why) => {
            no_file_applies = false;
            note = Some(format!(
                "no .ckptignore in the tree; {why}, so its .ckptignore cannot be read and build \
                 output is not detected either"
            ));
        }
    }

    // 3. the build output detected in the tree.
    let roots = if no_file_applies {
        detect::detect(&tree)
    } else {
        Vec::new()
    };
    if !roots.is_empty() {
        return Ok(detected(roots, note));
    }

    // 4. none.
    let fix_dir = fix_dir(&tree, store);
    Ok(ResolvedPolicy {
        ignore: IgnoreSet::none(),
        source: PolicySource::None,
        file: None,
        hash: None,
        roots: Vec::new(),
        warning: toolchain_warning(&tree, &fix_dir),
        note,
    })
}

/// The policy that leaves out `roots`.
fn detected(roots: Vec<DetectedRoot>, note: Option<String>) -> ResolvedPolicy {
    let patterns: Vec<String> = roots.iter().map(DetectedRoot::pattern).collect();
    ResolvedPolicy {
        hash: Some(auto_hash(&patterns)),
        ignore: IgnoreSet::explicit(Some(AUTO_SOURCE.to_string()), patterns),
        source: PolicySource::Auto,
        file: None,
        roots,
        note,
        warning: None,
    }
}

/// The `source` a capture under a detected policy records (where a
/// `.ckptignore` records `.ckptignore`).
pub const AUTO_SOURCE: &str = "auto-detected build output";

/// The hash of a detected policy: `auto-sha256:` and the sha256 of a fixed
/// header line, then each pattern on a line of its own. The prefix keeps it
/// apart from every `.ckptignore`'s hash (bare hex or `bom-sha256:`): no file, whatever its
/// bytes, records the same policy hash as a detection.
pub fn auto_hash(patterns: &[String]) -> String {
    let mut text = String::from("# ckpt auto-detected build output, v1\n");
    for pattern in patterns {
        text.push_str(pattern);
        text.push('\n');
    }
    format!("{AUTO_HASH_PREFIX}{}", sha256_hex(text.as_bytes()))
}

/// What begins the hash of a detected policy ([`auto_hash`]).
pub const AUTO_HASH_PREFIX: &str = "auto-sha256:";

/// [`resolve_in`] for a path, as a typed refusal.
pub fn resolve(tree: &Path, store: &Path) -> Result<ResolvedPolicy, CheckpointError> {
    let rooted = PlatformRootedDir::open(&lexical_resolve(tree))?;
    Ok(resolve_in(&rooted, tree, store)?)
}

/// The patterns of what a restore into `root`, which has no `.ckptignore`, leaves
/// alone: the build output that is detected there (but for the `bin/` of .NET in the
/// project itself, which `ckpt save` keeps), and in a linked Git worktree of the
/// project of `store` what the project's `.ckptignore` names.
pub fn left_out_of(root: &Path, store: &Path) -> Result<Vec<String>, CheckpointError> {
    let root = lexical_resolve(root);
    let project = store_project_dir(store);
    let is_project = project.as_ref().is_some_and(|dir| same_dir(dir, &root));
    let detected = detect::detect(&root).into_iter();
    let detected = detected.filter(|root| !is_project || root.kind != detect::Kind::DotnetBin);
    let mut patterns: Vec<String> = detected.map(|root| root.pattern()).collect();
    let theirs = crate::registry::worktree::linked(&root)?.and_then(|git| git.store());
    let is_theirs = theirs.is_some_and(|theirs| same_dir(&theirs, store));
    if let Some(project) = project.filter(|_| is_theirs) {
        let file = project.join(IGNORE_FILE);
        let read = PlatformRootedDir::open(&project).and_then(|dir| read_ignore_text(&dir));
        let text = read
            .map_err(|err| unreadable(&file, &err))?
            .unwrap_or_default();
        let named = IgnoreSet::from_text(&text);
        patterns.extend_from_slice(named.patterns());
    }
    Ok(patterns)
}

/// The sha256 the registry records for `tree`'s effective policy; `None`
/// when there is no policy or it cannot be read (recording is best effort).
pub fn effective_hash(tree: &Path, store: &Path) -> Option<String> {
    resolve(tree, store).ok().and_then(|policy| policy.hash)
}

/// The directory a new `.ckptignore` belongs in: the project root when the
/// store sits in one, else the tree.
fn fix_dir(tree: &Path, store: &Path) -> PathBuf {
    match store_project_dir(store) {
        Some(project) if project != tree => project,
        _ => tree.to_path_buf(),
    }
}

/// `<project>` for a store at `<project>/.checkpoints` (on Windows in any
/// letter case: it is the same folder).
pub(crate) fn store_project_dir(store: &Path) -> Option<PathBuf> {
    let store = lexical_resolve(store);
    if !checkpoint_fs::ntfs::same_path(Path::new(store.file_name()?), Path::new(STORE_DIR)) {
        return None;
    }
    store.parent().map(Path::to_path_buf)
}

/// The project root for `store`, confirmed against the store.
///
/// `Ok(None)`: the tree is the project root. `Err(why)`: the project root
/// could not be established, in words for the operator.
fn project_root(tree: &Path, store: &Path) -> Result<Option<PathBuf>, String> {
    let Some(candidate) = store_project_dir(store) else {
        return Err(format!(
            "the store {} is not <project>/{STORE_DIR}, so the project root is not known",
            store.display()
        ));
    };
    if same_dir(&candidate, tree) {
        return Ok(None);
    }
    let store = lexical_resolve(store);
    // real-path: raw on purpose. `root_identity` hashes the canonical text a
    // save recorded (verbatim on Windows); a plain form would hash otherwise.
    let canonical = std::fs::canonicalize(&candidate).ok();
    let is_it = |id: &str| {
        id == root_identity(&candidate)
            || canonical.as_deref().is_some_and(|c| id == root_identity(c))
    };
    let head = match saved::project_head(&store) {
        Ok(head) => head,
        Err(saved::Saved::CannotTell { reason }) => {
            return Err(format!(
                "{reason}, so {} is not confirmed as the project root",
                candidate.display()
            ));
        }
        Err(_) => {
            return Err(format!(
                "the store has no saved project yet, so {} is not confirmed as the project root \
                 (save the project first)",
                candidate.display()
            ));
        }
    };
    let (name, captured) = (head.name, head.root_id.as_deref());
    if captured.is_some_and(is_it) {
        return Ok(Some(candidate));
    }
    // A legacy (case-folded) identity cannot confirm a directory: it also
    // names every case-variant sibling. Fail safe: no inheritance until the
    // next save of the project records a current identity.
    if captured.is_some_and(is_legacy_root_identity) {
        return Err(format!(
            "the project's head {name:?} was last saved by an older version whose root identity ignores letter case, so {} cannot be confirmed as the project root (save the project again to record a current identity)",
            candidate.display()
        ));
    }
    Err(format!(
        "the project's head {name:?} was saved from a different root than {}, so that is not the \
         project root",
        candidate.display()
    ))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    use checkpoint_fs::ntfs::{real_path, same_path};
    same_path(a, b)
        || match (real_path(a), real_path(b)) {
            (Ok(a), Ok(b)) => same_path(&a, &b),
            _ => false,
        }
}

/// A one-line warning when there is no policy and the tree holds output of a
/// toolchain `ckpt init` recognises: the marker (`Cargo.toml`) and the
/// directory it implies (`target/`) both exist at the tree root.
fn toolchain_warning(tree: &Path, fix_dir: &Path) -> Option<String> {
    let mut found: Vec<(String, &'static str)> = Vec::new();
    for detected in starter::detect(&starter::root_names(tree)) {
        for pattern in detected.patterns {
            let dir = pattern.trim_matches('/');
            let is_dir = std::fs::symlink_metadata(tree.join(dir))
                .map(|m| m.is_dir())
                .unwrap_or(false);
            if is_dir && !found.iter().any(|(p, _)| p == pattern) {
                found.push((pattern.to_string(), detected.marker));
            }
        }
    }
    if found.is_empty() {
        return None;
    }
    let names: Vec<String> = found
        .iter()
        .map(|(pattern, marker)| format!("{pattern} ({marker})"))
        .collect();
    let patterns: Vec<&str> = found.iter().map(|(p, _)| p.as_str()).collect();
    Some(format!(
        "no .ckptignore applies, so {} would be saved as project data. Only add {} to {} if you can recreate everything there",
        names.join(", "),
        patterns.join(" and "),
        fix_dir.join(IGNORE_FILE).display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No `.ckptignore`, whatever its bytes, records the hash of a detected
    /// policy, not even one holding the very text a detection hashes.
    #[test]
    fn a_detected_policys_hash_is_never_a_files() {
        let patterns = vec!["/target".to_string()];
        let text = "# ckpt auto-detected build output, v1\n/target\n";
        let auto = auto_hash(&patterns);
        assert!(auto.starts_with(AUTO_HASH_PREFIX), "{auto}");
        assert_ne!(auto, sha256_hex(text.as_bytes()));
        assert!(!sha256_hex(text.as_bytes()).contains(':'));
    }

    fn temp(tag: &str) -> checkpoint_testdir::TestDir {
        let dir = std::env::temp_dir().join(format!("ckpt-ws-policy-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        checkpoint_testdir::TestDir::adopt(dir)
    }

    /// Windows finds the folder by a name in any letter case.
    #[test]
    fn the_projects_store_in_other_letter_case() {
        let at = |name: &str| store_project_dir(&Path::new("/p").join(name)).is_some();
        assert!(at(".checkpoints"));
        assert_eq!(at(".CHECKPOINTS"), cfg!(windows));
        assert!(!at("checkpoints"));
    }

    #[test]
    fn a_trees_own_file_wins_and_an_empty_one_is_still_a_policy() {
        let dir = temp("own");
        std::fs::write(dir.join(".ckptignore"), "").unwrap();
        let policy = resolve(&dir, &dir.join(".checkpoints")).unwrap();
        assert_eq!(policy.source, PolicySource::Tree);
        assert_eq!(policy.file, Some(dir.join(".ckptignore")));
        assert_eq!(policy.hash.as_deref(), Some(sha256_hex(b"").as_str()));
        assert!(policy.ignore.patterns().is_empty());
        assert!(policy.describe().ends_with("(the tree's own)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_project_root_itself_inherits_from_nobody() {
        let dir = temp("self");
        let policy = resolve(&dir, &dir.join(".checkpoints")).unwrap();
        assert_eq!(policy.source, PolicySource::None);
        assert_eq!(policy.note, None);
        assert!(policy.describe().starts_with("policy: none"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_outside_the_init_layout_does_not_guess_a_project_root() {
        let dir = temp("layout");
        let tree = dir.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(dir.join(".ckptignore"), "target/\n").unwrap();
        let policy = resolve(&tree, &dir.join("some-store")).unwrap();
        assert_eq!(policy.source, PolicySource::None);
        let note = policy.note.unwrap();
        assert!(note.contains("project root is not known"), "{note}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_warning_needs_both_the_marker_and_its_output_and_names_the_fix() {
        let dir = temp("warn");
        let fix = dir.join("proj");
        std::fs::write(dir.join("Cargo.toml"), "").unwrap();
        assert_eq!(
            toolchain_warning(&dir, &fix),
            None,
            "a marker alone is not output"
        );
        std::fs::create_dir(dir.join("target")).unwrap();
        let line = toolchain_warning(&dir, &fix).unwrap();
        assert!(!line.contains('\n'));
        assert!(line.contains("target/ (Cargo.toml)"), "{line}");
        assert!(
            line.contains(&fix.join(".ckptignore").display().to_string()),
            "{line}"
        );
        // Output without a marker is not recognised (the detectors read markers).
        let other = temp("warn-nomarker");
        std::fs::create_dir(other.join("target")).unwrap();
        assert_eq!(toolchain_warning(&other, &fix), None);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
    }
}
