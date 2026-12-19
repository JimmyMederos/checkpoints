//! The repositories a registration ckpt builds by hand can serve (R2.5),
//! judged from configuration before anything is written.
//!
//! **Conditional includes.** An `includeIf "gitdir:..."` (or `gitdir/i:`)
//! can match the private admin directory P and the published one A
//! differently, so the checkout made through P would not be what git does
//! through A. Git resolves includes in the invoking worktree's context
//! (its HEAD, its path), but P has the planned branch's HEAD and its own
//! path: an include that is inactive now (`onbranch:<the new branch>`) can
//! become active at P and reach a `gitdir:` condition behind it (finding 4
//! of the implementation review). So the question is asked of the whole
//! include closure, every include followed whatever its condition: any
//! `gitdir:` condition anywhere in it refuses. Equivalence of P and A is
//! never computed; a configuration whose closure cannot be read is Unknown.
//!
//! **Layouts.** Sparse checkout, partial clones and promisor remotes are
//! refused (R2.5: a hand-made registration's checkout and index would not
//! be git's), when in effect now or set anywhere in the include closure.

use std::path::{Path, PathBuf};

use super::gitio::{self, Answer};

/// Git's own bound on include depth.
const DEPTH: usize = 10;

fn is_include(key: &str) -> bool {
    key == "include.path" || (key.starts_with("includeif.") && key.ends_with(".path"))
}

fn is_gitdir_condition(key: &str) -> bool {
    key.starts_with("includeif.gitdir:") || key.starts_with("includeif.gitdir/i:")
}

/// Where an include's `path` value leads, from the file that names it.
fn resolve(value: &str, from: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(rest) = value.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| format!("include {value:?} needs HOME, which is not set"))?;
        return Ok(PathBuf::from(home).join(rest));
    }
    if value.starts_with('%') || value.starts_with('~') {
        return Err(format!("include {value:?} is not a path ckpt resolves"));
    }
    let path = PathBuf::from(value);
    if path.is_absolute() {
        return Ok(path);
    }
    match from.and_then(Path::parent) {
        Some(dir) => Ok(dir.join(path)),
        None => Err(format!(
            "include {value:?} is relative to no file (it is not set in a file)"
        )),
    }
}

/// An include row adds the file it names to `queue`.
fn follow(
    queue: &mut Vec<(PathBuf, usize)>,
    file: Option<&Path>,
    key: &str,
    value: &Option<String>,
    depth: usize,
) -> Result<(), String> {
    if let (true, Some(value)) = (is_include(key), value) {
        queue.push((resolve(value, file)?, depth));
    }
    Ok(())
}

/// One configuration row: the file that holds it (when git names one),
/// the key (lowercased section and name, as git prints it) and the value.
type Row = (Option<PathBuf>, String, Option<String>);

/// Every row of every file in the include closure of the configuration in
/// effect at `root`: the base files (system, global, the repository's, the
/// worktree's), then every include, followed whatever its condition says
/// now (finding 4). Unknown when any file of it cannot be read.
fn closure(root: &Path) -> Answer<Vec<Row>> {
    let base = match gitio::config_list(root, &["--show-origin", "--no-includes"]) {
        Answer::Yes(rows) => rows,
        Answer::No => Vec::new(),
        Answer::Unknown(why) => return Answer::Unknown(why),
    };
    let mut all: Vec<Row> = Vec::new();
    let mut queue: Vec<(PathBuf, usize)> = Vec::new();
    for (origin, key, value) in base {
        // Git names the repository's own files relative to where it ran.
        let file = origin.strip_prefix("file:").map(|f| {
            let f = PathBuf::from(f);
            if f.is_relative() {
                root.join(f)
            } else {
                f
            }
        });
        if let Err(why) = follow(&mut queue, file.as_deref(), &key, &value, 1) {
            return Answer::Unknown(why);
        }
        all.push((file, key, value));
    }
    // A file is read once per directory its relative includes resolve
    // from: the same file reached through two symlinks in different
    // directories can name a different `nested.inc` from each (finding 1
    // of the third implementation check).
    let mut seen: Vec<(PathBuf, PathBuf)> = Vec::new();
    while let Some((file, depth)) = queue.pop() {
        if depth > DEPTH {
            return Answer::Unknown(format!(
                "the configuration's includes nest deeper than git follows (at {})",
                file.display()
            ));
        }
        // Git follows a symlinked include and skips a missing one. A
        // relative include inside the file resolves from the directory of
        // the path as named (git joins the strings; the kernel resolves the
        // join from that directory itself, so its real path identifies it).
        let canonical = |path: &Path| match checkpoint_fs::ntfs::real_path(path) {
            Ok(real) => Ok(Some(real)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!(
                "the included configuration {} cannot be looked at ({e})",
                file.display()
            )),
        };
        let real = match canonical(&file) {
            Ok(Some(real)) => real,
            Ok(None) => continue,
            Err(why) => return Answer::Unknown(why),
        };
        let context = match file.parent().map(canonical) {
            Some(Ok(Some(dir))) => dir,
            Some(Err(why)) => return Answer::Unknown(why),
            _ => {
                return Answer::Unknown(format!(
                    "the directory of the included configuration {} cannot be looked at",
                    file.display()
                ))
            }
        };
        let key = (real.clone(), context);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let path = real.to_string_lossy().into_owned();
        let rows = match gitio::config_list(root, &["--file", &path, "--no-includes"]) {
            Answer::Yes(rows) => rows,
            Answer::No => Vec::new(),
            Answer::Unknown(why) => return Answer::Unknown(why),
        };
        for (_, key, value) in rows {
            if let Err(why) = follow(&mut queue, Some(&file), &key, &value, depth + 1) {
                return Answer::Unknown(why);
            }
            all.push((Some(file.clone()), key, value));
        }
    }
    Answer::Yes(all)
}

fn place(file: &Option<PathBuf>) -> String {
    file.as_deref()
        .map_or("the command line or environment".to_string(), |f| {
            f.display().to_string()
        })
}

/// The first `gitdir:` condition in the include closure, matched now or
/// not. Yes: the key and the file that holds it.
#[cfg(all(test, unix))]
pub(crate) fn gitdir_include(root: &Path) -> Answer<String> {
    gitdir_in(&closure(root))
}

fn gitdir_in(closure: &Answer<Vec<Row>>) -> Answer<String> {
    match closure {
        Answer::Yes(rows) => rows
            .iter()
            .find(|(_, key, _)| is_gitdir_condition(key))
            .map_or(Answer::No, |(file, key, _)| {
                Answer::Yes(format!("{key}, in {}", place(file)))
            }),
        Answer::No => Answer::No,
        Answer::Unknown(why) => Answer::Unknown(why.clone()),
    }
}

/// Git's false spellings; anything else set (a value-less key included)
/// may be true somewhere, and counts.
fn may_be_true(value: &Option<String>) -> bool {
    !matches!(
        value.as_deref().map(str::to_ascii_lowercase).as_deref(),
        Some("false" | "no" | "off" | "0" | "")
    )
}

/// A key that makes a layout the registration cannot serve, wherever in
/// the closure it is set (an include that is inactive now can be active
/// for the planned branch: `onbranch:`).
fn layout_key(key: &str, value: &Option<String>) -> Option<&'static str> {
    if key == "core.sparsecheckout" && may_be_true(value) {
        return Some("sparse checkout (core.sparseCheckout)");
    }
    if key == "extensions.partialclone" {
        return Some("a partial clone (extensions.partialClone)");
    }
    if key.starts_with("remote.") {
        if key.ends_with(".promisor") && may_be_true(value) {
            return Some("a promisor remote (remote.<name>.promisor)");
        }
        if key.ends_with(".partialclonefilter") {
            return Some("a partial clone filter (remote.<name>.partialCloneFilter)");
        }
    }
    None
}

/// A layout the registration ckpt makes cannot serve: sparse checkout, a
/// partial clone or a promisor remote, in effect now (`root`'s typed
/// answers) or set anywhere in the include closure, whatever the include's
/// condition. Yes: what it is, in words.
#[cfg(all(test, unix))]
pub(crate) fn unsupported_layout(root: &Path, common: &Path) -> Answer<String> {
    unsupported_layout_and_gitdir(root, common).0
}

/// `unsupported_layout` and `gitdir_include` from one read of the include
/// closure, not one each (each is a git run per file of it). When the layout
/// is answered before the closure is read, the second answer is `No`: the
/// caller stops at the first.
pub(crate) fn unsupported_layout_and_gitdir(
    root: &Path,
    common: &Path,
) -> (Answer<String>, Answer<String>) {
    let early = early_layout(root, common);
    if !matches!(early, Answer::No) {
        return (early, Answer::No);
    }
    let closure = closure(root);
    (layout_in(&closure), gitdir_in(&closure))
}

/// What the typed answers in effect at `root` say of the layout.
fn early_layout(root: &Path, common: &Path) -> Answer<String> {
    match gitio::config_bool(root, "core.sparsecheckout") {
        Answer::Yes(()) => {
            return Answer::Yes("sparse checkout is on (core.sparseCheckout)".into())
        }
        Answer::No => {}
        Answer::Unknown(why) => return Answer::Unknown(why),
    }
    match gitio::config_get(common, "extensions.partialclone") {
        Answer::Yes(remote) => {
            return Answer::Yes(format!(
                "it is a partial clone (extensions.partialClone = {remote})"
            ))
        }
        Answer::No => {}
        Answer::Unknown(why) => return Answer::Unknown(why),
    }
    Answer::No
}

/// A layout key set anywhere in the include closure.
fn layout_in(closure: &Answer<Vec<Row>>) -> Answer<String> {
    match closure {
        Answer::Yes(rows) => rows
            .iter()
            .find_map(|(file, key, value)| {
                layout_key(key, value).map(|what| format!("{what} is set in {}", place(file)))
            })
            .map_or(Answer::No, Answer::Yes),
        Answer::No => Answer::No,
        Answer::Unknown(why) => Answer::Unknown(why.clone()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Command;

    fn repo(label: &str) -> checkpoint_testdir::TestDir {
        let base = std::env::temp_dir().join(format!("ckpt-config-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(&base)
            .args(["init", "-q", "-b", "main"])
            .status()
            .unwrap()
            .success());
        checkpoint_testdir::TestDir::adopt(base)
    }

    fn git(base: &Path, args: &[&str]) {
        assert!(Command::new("git")
            .arg("-C")
            .arg(base)
            .args(args)
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn a_gitdir_include_counts_matched_or_not_and_onbranch_does_not() {
        let base = repo("include");
        assert_eq!(gitdir_include(&base), Answer::No);
        git(
            &base,
            &["config", "includeIf.onbranch:agent.path", "/nowhere"],
        );
        assert_eq!(gitdir_include(&base), Answer::No);
        git(
            &base,
            &[
                "config",
                "includeIf.gitdir:/never/matches/.path",
                "/nowhere",
            ],
        );
        assert!(matches!(gitdir_include(&base), Answer::Yes(_)));
        assert_eq!(
            gitio::files_ref_backend(&base.join(".git")),
            Answer::Yes("files".into())
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Finding 4: a `gitdir:` include reached only through an include that
    /// is inactive now (`onbranch:` the branch the run will make).
    #[test]
    fn a_gitdir_include_behind_an_inactive_include_counts() {
        let base = repo("nested");
        let outer = base.join("outer.inc");
        let inner = base.join("inner.inc");
        std::fs::write(&inner, "[core]\n\tautocrlf = true\n").unwrap();
        std::fs::write(
            &outer,
            format!(
                "[includeIf \"gitdir:**/ckpt-staging/**\"]\n\tpath = {}\n",
                inner.display()
            ),
        )
        .unwrap();
        git(
            &base,
            &["config", "includeIf.onbranch:agent.path", "outer.inc"],
        );
        // Relative to the repository's config file, as git resolves it.
        std::fs::rename(&outer, base.join(".git/outer.inc")).unwrap();
        assert!(matches!(gitdir_include(&base), Answer::Yes(k) if k.contains("gitdir:")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sparse_checkout_and_partial_clones_are_named() {
        let base = repo("layout");
        let common = base.join(".git");
        assert_eq!(unsupported_layout(&base, &common), Answer::No);
        git(&base, &["config", "core.sparseCheckout", "yes"]);
        assert!(matches!(unsupported_layout(&base, &common), Answer::Yes(_)));
        git(&base, &["config", "core.sparseCheckout", "false"]);
        git(&base, &["config", "extensions.partialClone", "origin"]);
        assert!(matches!(unsupported_layout(&base, &common), Answer::Yes(_)));
        let _ = std::fs::remove_dir_all(&base);
    }
    /// A relative include inside a symlinked include file resolves from the
    /// symlink's directory, as git resolves it (re-review follow-up): the
    /// `gitdir:` condition there counts; the decoy beside the target, which
    /// git never reads, does not.
    #[test]
    fn a_symlinked_include_resolves_its_nested_include_where_git_does() {
        let base = repo("symlink");
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(
            elsewhere.join("real.inc"),
            "[include]\n\tpath = nested.inc\n",
        )
        .unwrap();
        std::fs::write(elsewhere.join("nested.inc"), "[core]\n\tautocrlf = true\n").unwrap();
        std::fs::write(
            base.join(".git/nested.inc"),
            "[includeIf \"gitdir:/nowhere/\"]\n\tpath = /nowhere.inc\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("../elsewhere/real.inc", base.join(".git/link.inc")).unwrap();
        git(&base, &["config", "include.path", "link.inc"]);
        assert!(matches!(gitdir_include(&base), Answer::Yes(k) if k.contains("gitdir:")));
        // Swapped: the condition only beside the target, where git never looks.
        std::fs::write(base.join(".git/nested.inc"), "[core]\n\tautocrlf = true\n").unwrap();
        std::fs::write(
            elsewhere.join("nested.inc"),
            "[includeIf \"gitdir:/nowhere/\"]\n\tpath = /nowhere.inc\n",
        )
        .unwrap();
        assert_eq!(gitdir_include(&base), Answer::No);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Sparse checkout or a promisor remote set behind an include that is
    /// inactive now (`onbranch:` the planned branch) counts: it can be in
    /// effect for the registration (re-review follow-ups).
    #[test]
    fn a_layout_behind_an_inactive_include_counts() {
        for (body, what) in [
            ("[core]\n\tsparseCheckout = yes\n", "sparse"),
            ("[core]\n\tsparseCheckout\n", "sparse"),
            ("[remote \"origin\"]\n\tpromisor = true\n", "promisor"),
            (
                "[remote \"origin\"]\n\tpartialCloneFilter = blob:none\n",
                "filter",
            ),
        ] {
            let base = repo("layout-inc");
            let common = base.join(".git");
            std::fs::write(common.join("branch.inc"), body).unwrap();
            git(
                &base,
                &["config", "includeIf.onbranch:agent.path", "branch.inc"],
            );
            assert!(
                matches!(unsupported_layout(&base, &common), Answer::Yes(w) if w.contains(what)),
                "{body:?}: {:?}",
                unsupported_layout(&base, &common)
            );
            std::fs::write(
                common.join("branch.inc"),
                "[core]\n\tsparseCheckout = off\n",
            )
            .unwrap();
            assert_eq!(unsupported_layout(&base, &common), Answer::No, "{body:?}");
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn a_promisor_remote_in_effect_is_named() {
        let base = repo("promisor");
        let common = base.join(".git");
        git(&base, &["config", "remote.origin.promisor", "true"]);
        assert!(
            matches!(unsupported_layout(&base, &common), Answer::Yes(w) if w.contains("promisor"))
        );
        let _ = std::fs::remove_dir_all(&base);
    }
    /// Finding 1 of the third implementation check: one file reached
    /// through two symlinks in different directories, whose relative
    /// include names a different file from each. The declaration behind
    /// the inactive route counts, whichever route the walk takes first.
    #[test]
    fn one_file_through_two_aliases_is_read_from_each_directory() {
        let gitdir = "[includeIf \"gitdir:/nowhere/\"]\n\tpath = /nowhere.inc\n";
        let promisor = "[remote \"origin\"]\n\tpromisor = true\n";
        for (hidden, what) in [(gitdir, "gitdir"), (promisor, "promisor")] {
            for inactive_first in [true, false] {
                let base = repo("aliases");
                let common = base.join(".git");
                for dir in ["a", "b", "shared"] {
                    std::fs::create_dir(base.join(dir)).unwrap();
                }
                std::fs::write(
                    base.join("shared/outer.inc"),
                    "[include]\n\tpath = nested.inc\n",
                )
                .unwrap();
                for dir in ["a", "b"] {
                    std::os::unix::fs::symlink(
                        "../shared/outer.inc",
                        base.join(dir).join("outer.inc"),
                    )
                    .unwrap();
                }
                std::fs::write(base.join("b/nested.inc"), "[core]\n\tautocrlf = true\n").unwrap();
                std::fs::write(base.join("a/nested.inc"), hidden).unwrap();
                let a = base.join("a/outer.inc").display().to_string();
                let b = base.join("b/outer.inc").display().to_string();
                let inactive = [
                    "config",
                    "--add",
                    "includeIf.onbranch:agent.path",
                    a.as_str(),
                ];
                let active = ["config", "--add", "include.path", b.as_str()];
                if inactive_first {
                    git(&base, &inactive);
                    git(&base, &active);
                } else {
                    git(&base, &active);
                    git(&base, &inactive);
                }
                let found = if what == "gitdir" {
                    gitdir_include(&base)
                } else {
                    unsupported_layout(&base, &common)
                };
                assert!(
                    matches!(&found, Answer::Yes(w) if w.contains(what)),
                    "{what}, inactive first {inactive_first}: {found:?}"
                );
                let _ = std::fs::remove_dir_all(&base);
            }
        }
    }
}
