//! Bounded, local Git queries. Disable configured conversion drivers before
//! asking about working files. Their commands are never part of discovery.

use super::{stamp, Facts, Project};
use crate::git;
use checkpoint_format::Sha256;
use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const MOST: u64 = 32 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Names {
    pub tracked: BTreeSet<String>,
    pub head: String,
    pub untracked: HashSet<String>,
}

impl Names {
    // Check the index as well as the directory. Removing a whole sentinel
    // directory from a tracked layout must not turn off verification.
    pub fn tracks_store(&self, prefix: &str) -> bool {
        self.tracked.contains(&format!("{prefix}store.json"))
            && ["heads", "records", "objects"].iter().all(|dir| {
                let start = format!("{prefix}{dir}/");
                self.tracked
                    .range(start.clone()..)
                    .next()
                    .is_some_and(|p| p.starts_with(&start))
            })
    }
}

fn query(
    tree: &Path,
    extra: &[&str],
    input: Option<Vec<u8>>,
    args: &[&str],
) -> Result<git::RawOut, String> {
    let mut config = vec![
        "core.hooksPath=/dev/null",
        "core.untrackedCache=false",
        git::SPARSE_ADVICE,
    ];
    config.extend_from_slice(extra);
    let out = git::run_raw_most(
        tree,
        &config,
        &[
            ("GIT_NO_LAZY_FETCH", OsStr::new("1")),
            ("GIT_ALLOW_PROTOCOL", OsStr::new("")),
            ("GIT_NO_REPLACE_OBJECTS", OsStr::new("1")),
        ],
        None,
        input,
        args,
        Some(MOST),
    )
    .map_err(|e| e.reason())?;
    if !out.stderr.is_empty() || !(0..=1).contains(&out.code) {
        return Err(format!(
            "git {} could not reliably inspect this worktree",
            args[0]
        ));
    }
    Ok(out)
}

pub(super) fn run(tree: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = query(tree, &[], None, args)?;
    if out.code != 0 {
        return Err(format!("git {} could not inspect this worktree", args[0]));
    }
    Ok(out.stdout)
}

/// Some system Git installations enable LFS even for plain text projects.
/// Block a tree with a configured filter on tracked paths, not every tree
/// on that machine. No value of a configured command is read or displayed.
fn filter_overrides(tree: &Path, names: &Names, facts: &mut Facts) -> Result<Vec<String>, String> {
    let keys = run(tree, &["config", "--name-only", "--null", "--list"])?;
    let mut settings = Vec::new();
    for key in std::str::from_utf8(&keys)
        .map_err(|_| "unsupported Git configuration")?
        .split_terminator('\0')
    {
        if key == "extensions.partialclone"
            || (key.starts_with("remote.") && key.ends_with(".promisor"))
        {
            return Err("partial clone requires a separate local inspection".into());
        }
        let Some(("filter", rest)) = key.split_once('.') else {
            continue;
        };
        if rest.ends_with(".clean") || rest.ends_with(".process") {
            settings.push(format!("{key}="));
        } else if rest.ends_with(".required") {
            settings.push(format!("{key}=false"));
        }
        if crate::git_attrs::ambiguous_filter_driver(key).is_some() {
            return Err("ambiguous Git filter driver".into());
        }
    }
    if settings.is_empty() {
        return Ok(settings);
    }
    let mut input = Vec::new();
    for path in &names.tracked {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    let attrs = query(
        tree,
        &[],
        Some(input),
        &["check-attr", "--stdin", "-z", "filter"],
    )?;
    if attrs.code != 0 {
        return Err("could not check Git filter attributes".into());
    }
    if attrs
        .stdout
        .split(|c| *c == 0)
        .skip(2)
        .step_by(3)
        .any(|value| !matches!(value, b"unset" | b"unspecified"))
    {
        facts
            .unknown
            .push("tracked files use Git filters that the inventory cannot run".into());
    }
    Ok(settings)
}

pub(super) fn read(
    project: &Project,
    tree: &Path,
    admin: &Path,
    facts: &mut Facts,
    digest: &mut Sha256,
) -> Result<Names, String> {
    let unlocked = || {
        if crate::staging::gone(&admin.join("index.lock")) {
            Ok(())
        } else {
            Err("the Git index is busy or unreadable")
        }
    };
    unlocked()?;
    let index = fs::symlink_metadata(admin.join("index")).map_err(|e| e.to_string())?;
    if !index.is_file() {
        return Err("the Git index is not a regular file".into());
    }
    stamp(digest, "index", &index);
    digest.update(admin.as_os_str().as_encoded_bytes());
    digest.update([0]);
    facts.in_progress = git::in_progress(admin).map(str::to_string);

    let files = run(
        tree,
        &[
            "ls-files",
            "-v",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    let mut names = Names::default();
    let mut hidden = false;
    for row in files
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
    {
        let [tag, b' ', raw @ ..] = row else {
            return Err("invalid Git file listing".into());
        };
        let path = std::str::from_utf8(raw).map_err(|_| "non-UTF-8 Git path")?;
        if *tag == b'?' {
            names.untracked.insert(path.to_string());
        } else {
            hidden |= *tag == b'S' || tag.is_ascii_lowercase();
            names.tracked.insert(path.to_string());
        }
    }
    if hidden {
        facts
            .unknown
            .push("the Git index hides changes to some files".into());
    }
    let settings = filter_overrides(tree, &names, facts)?;
    let overrides: Vec<_> = settings.iter().map(String::as_str).collect();
    let status = query(
        tree,
        &overrides,
        None,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "--no-ahead-behind",
            "-z",
            "--untracked-files=no",
            "--ignore-submodules=all",
            "--no-renames",
        ],
    )?;
    if status.code != 0 {
        return Err("Git did not report the working changes".into());
    }
    let parsed = git::parse_status_v2(&status.stdout, "");
    let head = parsed.oid.ok_or("worktree has no commit")?;
    digest.update(&head);
    digest.update(parsed.branch.as_deref().unwrap_or_default());
    digest.update([0]);
    facts.modified = parsed.modified.len() as u64;
    facts.changes.tracked(&status.stdout, parsed.modified.len());
    facts.staged = query(tree, &overrides, None, git::STAGED_DIFF)?.code == 1;
    unlocked()?;
    let after = fs::symlink_metadata(admin.join("index")).map_err(|e| e.to_string())?;
    if (index.ino(), index.ctime(), index.ctime_nsec())
        != (after.ino(), after.ctime(), after.ctime_nsec())
    {
        return Err("the Git index changed during inspection".into());
    }

    facts.merged = Some(
        query(
            &project.common,
            &[],
            None,
            &["merge-base", "--is-ancestor", &head, "HEAD"],
        )?
        .code
            == 0,
    );
    facts.has_remote_refs = !run(
        tree,
        &[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "refs/remotes/",
        ],
    )?
    .is_empty();
    let ahead = run(tree, &["rev-list", "--count", &head, "--not", "--remotes"])?;
    facts.unpushed = Some(
        String::from_utf8_lossy(&ahead)
            .trim()
            .parse()
            .map_err(|_| "invalid commit count")?,
    );
    if let Some(branch) = parsed.branch {
        let tracking = run(
            tree,
            &[
                "for-each-ref",
                "--format=%(upstream:track)",
                &format!("refs/heads/{branch}"),
            ],
        )?;
        facts.upstream_gone = tracking == b"[gone]\n";
    }
    // In particular, moving the main checkout away from a previously
    // merged commit must invalidate a handoff selected on that evidence.
    digest.update([
        u8::from(facts.merged == Some(true)),
        u8::from(facts.upstream_gone),
    ]);
    facts.observed_head.clone_from(&head);
    names.head = head;
    Ok(names)
}
