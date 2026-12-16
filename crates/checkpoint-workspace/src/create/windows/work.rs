//! What is in the private folder of a run that stopped, before its tree was
//! public: ckpt's and Git's own files, or somebody's work (HAZARDS H165).
//!
//! The commit says what Git writes. A file is ckpt's to remove when the commit
//! has its bytes, or when it is such a file that a kill or a power loss cut
//! short: every byte of it is the commit's, up to where it ends or is zeros.
//! Everything else is somebody's, whatever it is called.

use super::*;
use crate::register::evidence::SENTINEL;
use crate::registry::{Marker, MARKER_FILE};
use checkpoint_fs::EntryKind;

/// What [`look`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::create) struct Work {
    /// Entries that are not proven to be ckpt's, as paths in the container.
    pub others: Vec<String>,
    /// Files of the commit are missing or cut short.
    pub damaged: bool,
}

/// How many files are compared with the commit one by one. Git is asked for
/// each; with more than this the rest count as somebody's.
const COMPARED: usize = 200;

/// The first few of `paths`, and how many more there are.
pub(super) fn some(paths: &[String]) -> String {
    let mut shown: Vec<String> = paths
        .iter()
        .take(5)
        .map(|path| path.escape_debug().to_string())
        .collect();
    if paths.len() > shown.len() {
        shown.push(format!("and {} more", paths.len() - shown.len()));
    }
    shown.join(", ")
}

/// Is `found` what is left of `whole` when writing it was cut short? It may end
/// early, and a page that never reached the disk is zeros. Nothing in it is
/// then anybody's work.
pub(super) fn cut_short(found: &[u8], whole: &[u8]) -> bool {
    const PAGE: usize = 4096;
    let zeros = |bytes: &[u8]| bytes.iter().all(|byte| *byte == 0);
    found.chunks(PAGE).enumerate().all(|(at, page)| {
        let rest = whole.get(at * PAGE..).unwrap_or_default();
        // A page can end in zeros where the writing stopped within it.
        let same = page.iter().zip(rest).take_while(|(a, b)| a == b).count();
        zeros(&page[same..])
    })
}

/// [`cut_short`] without regard to carriage returns: which of them a checkout
/// writes depends on attributes that may not have been written yet.
fn cut_short_lines(found: &[u8], whole: &[u8]) -> bool {
    let plain = |bytes: &[u8]| -> Vec<u8> {
        bytes
            .iter()
            .copied()
            .filter(|byte| *byte != b'\r')
            .collect()
    };
    cut_short(&plain(found), &plain(whole))
}

/// An index of the commit alone, in the store's `tmp`, gone when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(store: &Path) -> Result<Scratch, String> {
        let tmp = store.join("tmp");
        std::fs::create_dir_all(&tmp).map_err(|err| err.to_string())?;
        let name = new_hex(8).map_err(|err| err.message)?;
        Ok(Scratch(tmp.join(format!(
            "wsnew-index-{:x}-{name}.tmp",
            std::process::id()
        ))))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for left in [self.0.clone(), self.0.with_extension("tmp.lock")] {
            let _ = checkpoint_fs::wait_limit::bounded(|| std::fs::remove_file(&left));
        }
    }
}

/// Git, asked about the staged tree.
struct Asked<'a> {
    git_dir: PathBuf,
    tree: PathBuf,
    index: Scratch,
    commit: &'a str,
}

impl Asked<'_> {
    fn git(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let env = [
            ("GIT_DIR", self.git_dir.as_os_str()),
            ("GIT_WORK_TREE", self.tree.as_os_str()),
            // Attributes as the commit has them, whether or not they were
            // written yet (Git 2.41; older ones do not know it).
            ("GIT_ATTR_SOURCE", std::ffi::OsStr::new(self.commit)),
        ];
        crate::register::gitio::write_with(
            &self.tree,
            &["core.splitIndex=false"],
            &env,
            Some(&self.index.0),
            args,
        )
    }

    fn paths(&self, which: &str) -> Result<Vec<String>, String> {
        let out = self.git(&["ls-files", "-z", which])?;
        let mut paths = crate::git::parse_nul_paths(&out);
        paths.dedup();
        Ok(paths)
    }

    /// Is the file `path`, whose bytes are `found`, the commit's, cut short?
    fn commits(&self, path: &str, found: &[u8]) -> bool {
        let named = format!("{}:{path}", self.commit);
        [
            &["cat-file", "--filters", &named][..],
            &["cat-file", "blob", &named],
        ]
        .iter()
        .any(|args| {
            self.git(args)
                .is_ok_and(|whole| cut_short_lines(found, &whole))
        })
    }
}

/// Is `found`, a file at the top of the tree or of its container, one of those
/// that ckpt writes there, or such a write cut short?
fn own_write(found: &[u8], written: &[Vec<u8>]) -> bool {
    written.iter().any(|whole| cut_short(found, whole))
}

/// The text a gitfile of this repository has, for the registration that `found`
/// names.
fn gitfile(found: &[u8], common: &Path) -> Vec<u8> {
    let lead = format!(
        "gitdir: {}/worktrees/",
        common.to_string_lossy().replace('\\', "/")
    );
    let id = String::from_utf8_lossy(found);
    let id = id.strip_prefix(&lead).unwrap_or("").lines().next();
    let id = id.filter(|id| !id.contains(['/', '\\'])).unwrap_or("");
    format!("{lead}{id}\n").into_bytes()
}

/// How a file that ckpt writes in one step is called until it is whole.
fn is_unfinished_write(name: &str) -> bool {
    name.starts_with("write-") && name.ends_with(".tmp")
}

/// The entries of `tree` that Git does not tell of: links, which it follows when
/// they lead to a folder, and a repository below the top. No link is followed.
fn untold(tree: &PlatformRootedDir) -> Result<(Vec<String>, Vec<String>), String> {
    let (mut links, mut repositories) = (Vec::new(), Vec::new());
    let mut folders = vec![String::new()];
    while let Some(folder) = folders.pop() {
        let entries = if folder.is_empty() {
            tree.root_entries().map(Some)
        } else {
            tree.read_dir(&folder)
        };
        let entries = entries.map_err(|err| format!("{folder}: {}", err.message))?;
        for entry in entries.ok_or_else(|| format!("{folder} is gone"))? {
            let name = entry.name.to_string_lossy();
            let path = if folder.is_empty() {
                name.to_string()
            } else {
                format!("{folder}/{name}")
            };
            if !folder.is_empty() && name.eq_ignore_ascii_case(".git") {
                repositories.push(path);
                continue;
            }
            match entry.kind {
                EntryKind::File => {}
                EntryKind::Dir => folders.push(path),
                _ => links.push(path),
            }
        }
    }
    Ok((links, repositories))
}

/// Look at the container of `run`, which is ckpt's alone (the caller asked
/// [`staging::lost`]). `common`: the repository the commit is read from. `Err`:
/// it could not be told.
pub(in crate::create) fn look(run: &Run<'_>, common: &Path) -> Result<Work, String> {
    let mut work = Work::default();
    let staging = run.staging_path();
    let said = |err: CheckpointError| err.message;
    let parent_path = run.parent_path();
    let parent = PlatformRootedDir::open(&parent_path).map_err(said)?;
    let name = run.staging_name().unwrap_or_default();
    let container = staging::reopen(&parent, &parent_path, &name).map_err(said)?;
    let mut has_tree = false;
    for entry in container.root_entries().map_err(said)? {
        let name = entry.name.to_string_lossy().into_owned();
        if name == "tree" {
            has_tree = true;
        } else if name != SENTINEL
            && !(is_unfinished_write(&name)
                && read(&staging.join(&name))?
                    .is_some_and(|found| own_write(&found, &[b"placing\n".to_vec()])))
        {
            work.others.push(name);
        }
    }
    if !has_tree {
        work.damaged = true;
        return Ok(work);
    }
    let tree = staging::private_tree(&container, &staging)
        .map_err(said)?
        .ok_or("the staged tree is gone")?;
    if tree.root_entries().map_err(said)?.is_empty() {
        work.damaged = true;
        return Ok(work);
    }
    // What no commit holds: named streams, and entries that a removal refuses.
    let survey = tree.survey_for_removal(
        &|_| false,
        std::thread::available_parallelism().map_or(4, |n| n.get().min(16)),
    );
    if let Some((path, why)) = survey.unread.sample.first() {
        return Err(format!("{path}: {}", why.message));
    }
    for (path, _) in &survey.refused.sample {
        work.others.push(path.clone());
    }
    for (path, streams) in &survey.streams.sample {
        work.others.push(format!("{path} ({})", streams.join(", ")));
    }

    let private = PathBuf::from(&run.register_info().private);
    let git_dir = if private.join("index").is_file() && private.join("commondir").is_file() {
        private
    } else {
        common.to_path_buf()
    };
    let asked = Asked {
        git_dir,
        tree: staging.join("tree"),
        index: Scratch::new(&run.plan.request.store)?,
        commit: &run.plan.commit,
    };
    asked.git(&["read-tree", asked.commit])?;

    let (links, repositories) = untold(&tree)?;
    work.others.extend(repositories);
    if !links.is_empty() {
        // `<mode> <id> <stage>\t<path>`: the links of the commit are compared
        // with it below, like its files.
        let listed = asked.paths("--stage")?;
        let committed = |path: &String| {
            let mut links = listed.iter().filter(|line| line.starts_with("120000 "));
            links.any(|line| line.split_once('\t').is_some_and(|(_, at)| at == path))
        };
        work.others
            .extend(links.into_iter().filter(|path| !committed(path)));
    }

    let own = Marker {
        workspace_id: run.record.workspace_id.clone(),
        marker_nonce: run.create().marker_nonce.clone(),
    };
    let marker = run
        .registry
        .marker_bytes(&run.record.workspace_id, &run.create().marker_nonce)
        .map_err(said)?;
    // The gitfile in the tree names the repository as it was then.
    let recorded = match &run.plan.reach {
        Reach::Moved(_, was) => was.clone(),
        _ => PathBuf::from(&run.create().common_dir),
    };
    let mut untracked = asked.paths("--others")?;
    // Git does not list the one at the top.
    if std::fs::symlink_metadata(asked.tree.join(".git")).is_ok() {
        untracked.push(".git".to_string());
    }
    for path in untracked {
        let ckpts = path == ".git" || path == MARKER_FILE || is_unfinished_write(&path);
        let found = if ckpts {
            read(&asked.tree.join(&path))?
        } else {
            None
        };
        let ckpts = found.is_some_and(|found| {
            let mut written = Vec::new();
            if path != ".git" {
                written.push(marker.clone());
                written.extend(own.rewritten(&found));
            }
            if path != MARKER_FILE {
                written.push(gitfile(&found, &recorded));
            }
            own_write(&found, &written)
        });
        if !ckpts {
            work.others.push(path);
        }
    }

    let mut compared = 0;
    for path in asked.paths("--modified")? {
        let at = asked.tree.join(&path);
        match std::fs::symlink_metadata(&at) {
            Err(err) if is_absent(&err) => {
                work.damaged = true;
                continue;
            }
            Err(err) => return Err(format!("{}: {err}", at.display())),
            // What is in a folder in its place was listed above.
            Ok(meta) if meta.is_dir() => {
                work.damaged = true;
                continue;
            }
            Ok(_) => {}
        }
        let found = read(&at)?;
        let torn = match &found {
            Some(found) if found.iter().all(|byte| *byte == 0) => true,
            Some(found) if compared < COMPARED => {
                compared += 1;
                asked.commits(&path, found)
            }
            _ => false,
        };
        if torn {
            work.damaged = true;
        } else {
            work.others.push(path);
        }
    }
    work.others.sort();
    work.others.dedup();
    Ok(work)
}

/// The bytes of the regular file at `path`. `None`: it is none, or is too large
/// to compare.
fn read(path: &Path) -> Result<Option<Vec<u8>>, String> {
    const MOST: u64 = 256 << 20;
    let meta =
        std::fs::symlink_metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
    if !meta.is_file() || meta.len() > MOST {
        return Ok(None);
    }
    checkpoint_fs::wait_limit::bounded(|| std::fs::read(path))
        .map(Some)
        .map_err(|err| format!("{}: {err}", path.display()))
}

/// Why the private registration at `private` is not the one this run made, when
/// something is there: a link or a file in its place, or an entry that neither
/// ckpt nor Git writes in one.
pub(super) fn not_a_registration(private: &Path) -> Option<String> {
    let shown = private.display();
    match std::fs::symlink_metadata(private) {
        Err(err) if is_absent(&err) => return None,
        Err(err) => return Some(format!("{shown} cannot be looked at ({err})")),
        Ok(meta) if !meta.is_dir() => {
            return Some(format!(
                "something else is in the place of the folder that ckpt made at {shown}: it was \
                 not followed, changed or removed"
            ))
        }
        Ok(_) => {}
    }
    let listed = std::fs::read_dir(private).and_then(|entries| {
        entries
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<String>, _>>()
    });
    let names = match listed {
        Ok(names) => names,
        Err(err) => return Some(format!("{shown} cannot be listed ({err})")),
    };
    const WRITTEN: [&str; 6] = [
        "commondir",
        "gitdir",
        "HEAD",
        "locked",
        "index",
        "config.worktree",
    ];
    let others: Vec<String> = names
        .into_iter()
        .filter(|name| {
            let plain = name.strip_suffix(".lock").unwrap_or(name);
            !(WRITTEN.contains(&plain) || name.starts_with("sharedindex"))
        })
        .collect();
    (!others.is_empty()).then(|| {
        format!(
            "{shown} holds what neither ckpt nor Git puts there ({}): nothing in it was used or \
             removed",
            some(&others)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_cut_short_holds_nothing_but_the_commits_bytes() {
        let whole: Vec<u8> = (0..10_000u32).map(|n| (n % 251) as u8 + 1).collect();
        assert!(cut_short(b"", &whole));
        assert!(cut_short(&whole, &whole));
        assert!(cut_short(&whole[..5000], &whole));
        // A page that never reached the disk, and the end of one.
        let mut torn = whole.clone();
        torn[4096..8192].fill(0);
        assert!(cut_short(&torn, &whole));
        let mut torn = whole[..6000].to_vec();
        torn.resize(10_000, 0);
        assert!(cut_short(&torn, &whole));
        // One byte of somebody's, anywhere.
        for at in [0, 4095, 4096, 9_999] {
            let mut edited = whole.clone();
            edited[at] = 255;
            assert!(!cut_short(&edited, &whole), "{at}");
        }
        let mut longer = whole.clone();
        longer.extend_from_slice(b"mine");
        assert!(!cut_short(&longer, &whole));
        let mut after_zeros = torn.clone();
        after_zeros[9_999] = 7;
        assert!(!cut_short(&after_zeros, &whole));
    }

    #[test]
    fn line_ends_are_nobodys_work() {
        assert!(cut_short_lines(b"a\r\nb", b"a\nb\nc\n"));
        assert!(cut_short_lines(b"a\nb", b"a\r\nb\r\nc\r\n"));
        assert!(!cut_short_lines(b"a\r\nx", b"a\nb\nc\n"));
    }

    #[test]
    fn a_gitfile_is_ckpts_only_with_the_repository_of_the_run() {
        let common = Path::new(r"C:\p\.git");
        let ours = b"gitdir: C:/p/.git/worktrees/w1\n";
        assert!(own_write(ours, &[gitfile(ours, common)]));
        assert!(own_write(&ours[..12], &[gitfile(&ours[..12], common)]));
        for other in [
            &b"gitdir: C:/q/.git/worktrees/w1\n"[..],
            b"gitdir: C:/p/.git/worktrees/w1/x\n",
            b"gitdir: C:/p/.git/worktrees/w1\nmine\n",
        ] {
            assert!(!own_write(other, &[gitfile(other, common)]));
        }
    }
}
