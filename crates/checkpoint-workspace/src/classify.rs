//! The pure core: which class a path belongs to, and the tally of a tree.
//!
//! Workspaces v1 §3 defines four classes. Everything under a project root is
//! **project data** except what the project's `.ckptignore` names
//! (**ignored**) and what is already safe in version control
//! (**vcs-tracked**: tracked and unmodified). A path that cannot be read or
//! classified is **cannot-tell**, which is a verdict in its own right and
//! never folded into another class. Protected metadata (`.git`, `.jj`, `.sl`,
//! the Checkpoints store) is not a class at all: it is never payload and is
//! reported separately.
//!
//! Nothing here touches the filesystem or runs a program. The inputs are
//! plain values (what the walk saw, what a VCS said), so every rule below is
//! unit-tested with synthetic trees; `observe.rs` and `git.rs` produce the
//! inputs from the real world.

use std::collections::HashSet;

use checkpoint_capture::ignore::{is_ignored, IgnoreSet};
use checkpoint_capture::walk::{protected_boundary, Boundary};

/// Names, at any depth, that are not project data: other version-control
/// tools own `.jj` and `.sl`, and the workspace marker is registry
/// metadata. `.git` and the store are protected by the capture boundary
/// itself; these are not yet
/// part of it, so an observation adds them (see
/// [`checkpoint_capture::ObserveOptions`]).
pub const EXTRA_PROTECTED_NAMES: [&str; 3] = [".jj", ".sl", crate::registry::MARKER_FILE];

/// What the content policy says about one path, before any VCS is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathVerdict {
    /// Never payload: `.git`, `.jj`, `.sl`, the store, a declared floor.
    Protected,
    /// Matched by `.ckptignore`: never saved, removed without rescue.
    Ignored,
    /// Everything else: saved, rescued before it is ever removed.
    Data,
}

/// The content policy: one visible ignore file plus the protected metadata.
/// There is no hidden built-in list.
#[derive(Debug, Clone)]
pub struct Policy {
    pub ignore: IgnoreSet,
    pub boundary: Boundary,
}

impl Policy {
    /// Protection is checked BEFORE the ignore set, exactly as capture does,
    /// so no ignore line can turn protected metadata into project data.
    pub fn verdict(&self, rel: &str) -> PathVerdict {
        if protected_boundary(&self.boundary, rel).is_some()
            || rel
                .split('/')
                .any(|segment| EXTRA_PROTECTED_NAMES.contains(&segment))
        {
            PathVerdict::Protected
        } else if is_ignored(rel, &self.ignore) {
            PathVerdict::Ignored
        } else {
            PathVerdict::Data
        }
    }
}

/// The four classes of Workspaces v1 §3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    VcsTracked,
    ProjectData,
    Ignored,
    CannotTell,
}

impl Class {
    /// The spelling used in `--json` output.
    pub fn as_str(self) -> &'static str {
        match self {
            Class::VcsTracked => "vcs_tracked",
            Class::ProjectData => "project_data",
            Class::Ignored => "ignored",
            Class::CannotTell => "cannot_tell",
        }
    }
}

/// What a version-control system said about the tree: the paths it tracks
/// and, among them, the ones that differ from what is committed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VcsView {
    /// Root-relative POSIX paths tracked by the VCS.
    pub tracked: HashSet<String>,
    /// Root-relative paths whose content differs from the committed state
    /// (staged or not). Always a statement about tracked paths.
    pub modified: HashSet<String>,
}

impl VcsView {
    /// Tracked AND unmodified: the only state in which the VCS already
    /// holds the content. Anything else the VCS knows nothing safe about.
    pub fn is_clean_tracked(&self, path: &str) -> bool {
        self.tracked.contains(path) && !self.modified.contains(path)
    }
}

/// One readable, non-ignored, non-protected file (or link) of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeFile {
    pub path: String,
    /// Regular-file size; a symlink is recorded as itself and weighs 0.
    pub bytes: u64,
}

/// An outermost ignored path with what lies beneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredRoot {
    pub path: String,
    pub files: u64,
    pub bytes: u64,
}

/// A path that could not be read or classified, and why (an errno spelling
/// such as `EACCES`, or `invalid-name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CannotTell {
    pub path: String,
    pub code: String,
}

/// A file count and its byte total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub files: u64,
    pub bytes: u64,
}

impl Totals {
    fn add(&mut self, bytes: u64) {
        self.files += 1;
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

/// The tally of one tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Classification {
    pub vcs_tracked: Totals,
    pub project_data: Totals,
    pub ignored: Totals,
    /// Every outermost ignored path, largest first (ties by path).
    pub ignored_roots: Vec<IgnoredRoot>,
    /// Sorted by path.
    pub cannot_tell: Vec<CannotTell>,
}

impl Classification {
    /// The observation verdict: any unreadable or unclassifiable path
    /// makes the whole answer `cannot_tell`.
    pub fn is_cannot_tell(&self) -> bool {
        !self.cannot_tell.is_empty()
    }
}

/// Which class one readable file falls in. Without VCS facts nothing can be
/// called vcs-tracked: unknown is never promoted to safe.
pub fn class_of(path: &str, vcs: Option<&VcsView>) -> Class {
    match vcs {
        Some(vcs) if vcs.is_clean_tracked(path) => Class::VcsTracked,
        _ => Class::ProjectData,
    }
}

/// Tally a tree. `files` holds only paths that were readable, not ignored
/// and not protected (the walk's output); `ignored_roots` and `cannot_tell`
/// are what it pruned and what it could not read.
pub fn classify(
    files: &[TreeFile],
    vcs: Option<&VcsView>,
    mut ignored_roots: Vec<IgnoredRoot>,
    mut cannot_tell: Vec<CannotTell>,
) -> Classification {
    let mut out = Classification::default();
    for file in files {
        match class_of(&file.path, vcs) {
            Class::VcsTracked => out.vcs_tracked.add(file.bytes),
            Class::ProjectData => out.project_data.add(file.bytes),
            Class::Ignored | Class::CannotTell => unreachable!("class_of never returns these"),
        }
    }
    for root in &ignored_roots {
        out.ignored.files += root.files;
        out.ignored.bytes = out.ignored.bytes.saturating_add(root.bytes);
    }
    ignored_roots.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| checkpoint_capture::utf16_code_unit_cmp(&a.path, &b.path))
    });
    cannot_tell.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(&a.path, &b.path));
    out.ignored_roots = ignored_roots;
    out.cannot_tell = cannot_tell;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(patterns: &[&str], store: Option<&str>) -> Policy {
        let mut boundary = Boundary::new("/proj");
        if let Some(store) = store {
            boundary = boundary.with_store_root(store);
        }
        Policy {
            ignore: IgnoreSet::explicit(
                Some(".ckptignore".to_string()),
                patterns.iter().map(|p| p.to_string()).collect(),
            ),
            boundary,
        }
    }

    #[test]
    fn everything_is_data_unless_ckptignore_names_it() {
        let policy = policy(&["target/"], None);
        assert_eq!(policy.verdict("src/main.rs"), PathVerdict::Data);
        assert_eq!(policy.verdict("docs/internal/plan.md"), PathVerdict::Data);
        // Being gitignored is not being ignored here: `.env` is project data.
        assert_eq!(policy.verdict(".env"), PathVerdict::Data);
        assert_eq!(policy.verdict("target/debug/app"), PathVerdict::Ignored);
        assert_eq!(policy.verdict("target"), PathVerdict::Ignored);
    }

    #[test]
    fn with_no_ignore_file_nothing_is_ignored() {
        let policy = Policy {
            ignore: IgnoreSet::none(),
            boundary: Boundary::new("/proj"),
        };
        assert_eq!(policy.verdict("target/debug/app"), PathVerdict::Data);
        assert_eq!(policy.verdict("node_modules/x/index.js"), PathVerdict::Data);
    }

    #[test]
    fn nested_ignores_match_at_any_depth_and_anchoring_is_honoured() {
        let policy = policy(&["node_modules/", "/build/", "*.log"], None);
        assert_eq!(
            policy.verdict("web/node_modules/left-pad/index.js"),
            PathVerdict::Ignored
        );
        assert_eq!(
            policy.verdict("a/b/c/node_modules/z.js"),
            PathVerdict::Ignored
        );
        assert_eq!(policy.verdict("build/out.o"), PathVerdict::Ignored);
        // Anchored: only the root-level `build/`.
        assert_eq!(policy.verdict("sub/build/out.o"), PathVerdict::Data);
        assert_eq!(policy.verdict("logs/today.log"), PathVerdict::Ignored);
        assert_eq!(policy.verdict("logs/today.txt"), PathVerdict::Data);
    }

    #[test]
    fn protected_metadata_is_never_project_data_even_when_named_by_nothing() {
        let policy = policy(&[], Some("/proj/.checkpoints"));
        assert_eq!(policy.verdict(".git/config"), PathVerdict::Protected);
        assert_eq!(
            policy.verdict("vendor/dep/.git/HEAD"),
            PathVerdict::Protected
        );
        assert_eq!(policy.verdict(".jj/repo/store"), PathVerdict::Protected);
        assert_eq!(policy.verdict(".sl/store"), PathVerdict::Protected);
        assert_eq!(
            policy.verdict(".checkpoint-workspace"),
            PathVerdict::Protected
        );
        assert_eq!(
            policy.verdict(".checkpoints/objects/ab/cd"),
            PathVerdict::Protected
        );
        assert_eq!(policy.verdict(".gitignore"), PathVerdict::Data);
        assert_eq!(
            policy.verdict(".github/workflows/ci.yml"),
            PathVerdict::Data
        );
    }

    #[test]
    fn protection_wins_over_the_ignore_file() {
        // An ignore line that names protected metadata cannot reclassify it,
        // and `!` is a literal character, never a negation.
        let policy = policy(&[".git/", "!.git/config"], None);
        assert_eq!(policy.verdict(".git/config"), PathVerdict::Protected);
    }

    fn file(path: &str, bytes: u64) -> TreeFile {
        TreeFile {
            path: path.to_string(),
            bytes,
        }
    }

    fn view(tracked: &[&str], modified: &[&str]) -> VcsView {
        VcsView {
            tracked: tracked.iter().map(|p| p.to_string()).collect(),
            modified: modified.iter().map(|p| p.to_string()).collect(),
        }
    }

    #[test]
    fn clean_tracked_modified_tracked_and_untracked_land_in_the_right_classes() {
        let vcs = view(&["a.rs", "b.rs"], &["b.rs"]);
        let files = [
            file("a.rs", 10),
            file("b.rs", 20),
            file("notes.md", 30),
            file("link", 0),
        ];
        let out = classify(&files, Some(&vcs), Vec::new(), Vec::new());
        assert_eq!(
            out.vcs_tracked,
            Totals {
                files: 1,
                bytes: 10
            }
        );
        // Modified-tracked, untracked and the link are all project data.
        assert_eq!(
            out.project_data,
            Totals {
                files: 3,
                bytes: 50
            }
        );
        assert_eq!(out.ignored, Totals::default());
        assert!(!out.is_cannot_tell());
    }

    #[test]
    fn without_vcs_facts_nothing_is_called_tracked() {
        let files = [file("a.rs", 10), file("b.rs", 20)];
        let out = classify(&files, None, Vec::new(), Vec::new());
        assert_eq!(out.vcs_tracked, Totals::default());
        assert_eq!(
            out.project_data,
            Totals {
                files: 2,
                bytes: 30
            }
        );
    }

    #[test]
    fn ignored_roots_are_summed_and_ordered_largest_first() {
        let roots = vec![
            IgnoredRoot {
                path: "web/node_modules".into(),
                files: 5,
                bytes: 100,
            },
            IgnoredRoot {
                path: "target".into(),
                files: 7,
                bytes: 900,
            },
            IgnoredRoot {
                path: "a/cache".into(),
                files: 1,
                bytes: 100,
            },
        ];
        let out = classify(&[], None, roots, Vec::new());
        assert_eq!(
            out.ignored,
            Totals {
                files: 13,
                bytes: 1100
            }
        );
        let order: Vec<&str> = out.ignored_roots.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(order, ["target", "a/cache", "web/node_modules"]);
    }

    #[test]
    fn one_unreadable_path_makes_the_whole_verdict_cannot_tell() {
        let unreadable = vec![
            CannotTell {
                path: "z/locked".into(),
                code: "EACCES".into(),
            },
            CannotTell {
                path: "a/locked".into(),
                code: "EACCES".into(),
            },
        ];
        let out = classify(&[file("ok.txt", 1)], None, Vec::new(), unreadable);
        assert!(out.is_cannot_tell());
        // Named, sorted, and never counted as any other class.
        assert_eq!(out.cannot_tell[0].path, "a/locked");
        assert_eq!(out.project_data.files, 1);
    }
}
