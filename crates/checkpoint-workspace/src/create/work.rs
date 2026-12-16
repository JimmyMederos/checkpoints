//! What is in the private folder of a run that stopped, before its tree was
//! public: ckpt's and Git's own files, or somebody's work (HAZARDS H165).
//!
//! The commit says what Git writes. A file is ckpt's to remove when the commit
//! has its bytes. While the checkout was under way, or when a power loss can
//! have come after it, also when it is such a file cut short: every byte of it
//! is the commit's, up to where it ends or is zeros, and it is no longer than
//! the whole one. Once the checkout was whole and the machine ran on, only
//! somebody changes a file. Everything else is somebody's, whatever it is
//! called; and what cannot be compared is not told to be either.

use super::reach::{not_a_registration, some, Reach};
use super::*;
use crate::register::engine;
use crate::register::evidence::{Evidence, Target, SENTINEL};
use crate::register::resume::Next;
use crate::registry::{Marker, MARKER_FILE};
use checkpoint_fs::ntfs::fold_for_ntfs;
use checkpoint_fs::EntryKind;
use std::collections::{BTreeMap, BTreeSet};

/// The run's private folder cannot be used: what is in it, or who may use it,
/// is not what ckpt left.
pub(super) const CHANGED: &str = "ws/new-staging-changed";

/// What [`look`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Work {
    /// Entries of the tree that are not proven to be ckpt's, as paths in it.
    pub others: Vec<String>,
    /// The same beside the tree, in its folder. They never come to be in the
    /// workspace.
    pub beside: Vec<String>,
    /// Files of the commit are missing or cut short.
    pub damaged: bool,
    /// Whole files of ckpt's that have the name they are written under, as paths
    /// in the folder: a kill came before they got their own.
    pub unfinished: Vec<String>,
}

impl Work {
    /// All that is not proven to be ckpt's.
    pub fn everything(mut self) -> Vec<String> {
        self.beside.append(&mut self.others);
        self.beside
    }
}

/// How much of the commit is asked for at once, and for how long in all. What is
/// left then is not compared, so it cannot be told.
const AT_ONCE: u64 = 64 << 20;
/// No file larger than this is read to be compared.
const MOST: u64 = 256 << 20;
const COMPARING: Duration = Duration::from_secs(300);

/// Is `found` what is left of `whole` when writing it was cut short? It may end
/// early, and a page that never reached the disk is zeros. Nothing in it is
/// then anybody's work.
pub(super) fn cut_short(found: &[u8], whole: &[u8]) -> bool {
    const PAGE: usize = 4096;
    let zeros = |bytes: &[u8]| bytes.iter().all(|byte| *byte == 0);
    found.len() <= whole.len()
        && found
            .chunks(PAGE)
            .zip(whole.chunks(PAGE))
            .all(|(page, rest)| {
                // A page can end in zeros where the writing stopped within it.
                let same = page.iter().zip(rest).take_while(|(a, b)| a == b).count();
                zeros(&page[same..])
            })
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
        self.git_with(None, args)
    }

    fn git_with(&self, input: Option<Vec<u8>>, args: &[&str]) -> Result<Vec<u8>, String> {
        let env = [
            ("GIT_DIR", self.git_dir.as_os_str()),
            ("GIT_WORK_TREE", self.tree.as_os_str()),
            // Attributes as the commit has them, whether or not they were
            // written yet (Git 2.41; older ones do not know it).
            ("GIT_ATTR_SOURCE", std::ffi::OsStr::new(self.commit)),
        ];
        let settings = ["core.hooksPath=/dev/null", "core.splitIndex=false"];
        let index = Some(self.index.0.as_path());
        let out = crate::git::run_raw(&self.tree, &settings, &env, index, input, args)
            .map_err(|err| err.reason())?;
        if out.code == 0 {
            return Ok(out.stdout);
        }
        Err(format!(
            "git {} failed (exit {}): {}",
            args.first().copied().unwrap_or(""),
            out.code,
            crate::git::failure_line(&out.stderr)
        ))
    }

    fn paths(&self, which: &str) -> Result<Vec<String>, String> {
        let out = self.git(&["ls-files", "-z", which])?;
        let mut paths = crate::git::parse_nul_paths(&out);
        paths.dedup();
        Ok(paths)
    }

    /// What the index, which is the commit's, has at each path.
    fn listed(&self) -> Result<BTreeMap<String, Listed>, String> {
        // `<mode> <id> <stage>\t<path>`
        let parse = |line: String| {
            let (head, path) = line.split_once('\t')?;
            let mut head = head.split(' ');
            let (mode, id) = (head.next()?.to_string(), head.next()?.to_string());
            Some((path.to_string(), Listed { mode, id }))
        };
        let lines = self.paths("--stage")?.into_iter();
        Ok(lines.filter_map(parse).collect())
    }

    /// The size of each of these objects, in order.
    fn sizes(&self, ids: &[&str]) -> Result<Vec<u64>, String> {
        let input = ids.iter().flat_map(|id| [id.as_bytes(), b"\n"].concat());
        let args = ["cat-file", "--batch-check=%(objectsize)"];
        let out = self.git_with(Some(input.collect()), &args)?;
        let out = String::from_utf8_lossy(&out).into_owned();
        let sizes: Vec<u64> = out.lines().map_while(|line| line.parse().ok()).collect();
        match sizes.len() == ids.len() {
            true => Ok(sizes),
            false => Err("git does not have every file of the commit".to_string()),
        }
    }

    /// What a checkout writes for each of `files` (a path and its object), in
    /// order.
    fn written(&self, files: &[(&str, &str)]) -> Result<Vec<Vec<u8>>, String> {
        // Git tells the size of the object, not of what it makes of it, so each
        // one ends where the next begins, by a line that no file can know.
        let mark = new_hex(16).map_err(|err| err.message)?;
        let input = files
            .iter()
            .flat_map(|(path, id)| format!("{id} {path}\n").into_bytes());
        let batch = format!("--batch={mark} %(objectname)");
        let args = ["cat-file", "--filters", &batch];
        let out = self.git_with(Some(input.collect()), &args)?;
        let ids = files.iter().map(|(_, id)| *id);
        taken_apart(&out, &mark, ids).ok_or_else(|| {
            "git did not say what every file of the commit looks like in a tree".to_string()
        })
    }

    /// Which of `files` are the commit's, cut short: a path, its object and its
    /// bytes each. Every other one is somebody's. `Err`: not all were compared.
    fn cut_short(&self, files: Vec<(String, &str, u64)>) -> Result<BTreeSet<String>, String> {
        let until = Instant::now() + COMPARING;
        let ids: Vec<&str> = files.iter().map(|(_, id, _)| *id).collect();
        let sizes = if ids.is_empty() {
            Vec::new()
        } else {
            self.sizes(&ids)?
        };
        if let Some(((path, ..), _)) = files.iter().zip(&sizes).find(|(_, size)| **size > MOST) {
            return Err(format!("{path} is too large in the commit to compare"));
        }
        let mut cut = BTreeSet::new();
        let mut rest = files.iter().zip(&sizes).peekable();
        while rest.peek().is_some() {
            if Instant::now() >= until {
                return Err(format!(
                    "comparing {} files with the commit took too long",
                    files.len()
                ));
            }
            let (mut some, mut size) = (Vec::new(), 0);
            while let Some(((path, id, found), whole)) =
                rest.next_if(|((_, _, found), whole)| size == 0 || size + found + *whole <= AT_ONCE)
            {
                size += found + whole + 1;
                some.push((path.as_str(), *id));
            }
            for ((path, _), whole) in some.iter().zip(self.written(&some)?) {
                let found = read(&self.tree.join(path))?;
                if found.is_some_and(|found| cut_short(&found, &whole)) {
                    cut.insert(path.to_string());
                }
            }
        }
        Ok(cut)
    }
}

/// One entry of the commit.
struct Listed {
    mode: String,
    id: String,
}

/// The contents in `out`, where each is led by a line of `mark` and its id, and
/// ended by a line feed. `None`: they are not the ones of `ids`.
fn taken_apart<'a>(
    out: &[u8],
    mark: &str,
    ids: impl Iterator<Item = &'a str>,
) -> Option<Vec<Vec<u8>>> {
    let heads: Vec<Vec<u8>> = ids
        .map(|id| format!("{mark} {id}\n").into_bytes())
        .collect();
    let mut all = Vec::new();
    let mut rest = match heads.first() {
        Some(first) => out.strip_prefix(first.as_slice())?,
        None => return out.is_empty().then_some(all),
    };
    for head in &heads[1..] {
        let next = [b"\n", head.as_slice()].concat();
        let at = rest.windows(next.len()).position(|part| part == next)?;
        all.push(rest[..at].to_vec());
        rest = &rest[at + next.len()..];
    }
    all.push(rest.strip_suffix(b"\n")?.to_vec());
    Some(all)
}

/// What a file is that ckpt writes in the tree or beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Own {
    Whole,
    CutShort,
    /// Not ckpt's.
    No,
}

/// Is `found` one of those that ckpt writes there (`written`), or, where that
/// `can` be, such a one cut short?
fn own_write(found: &[u8], written: &[Vec<u8>], can: bool) -> Own {
    if written.iter().any(|whole| found == whole) {
        Own::Whole
    } else if can && written.iter().any(|whole| cut_short(found, whole)) {
        Own::CutShort
    } else {
        Own::No
    }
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

/// How a file that ckpt writes in one step is called until it is whole:
/// `write-<process>-<16 hex digits>.tmp`.
fn is_unfinished_write(name: &str) -> bool {
    let hex = |text: &str, most: usize| {
        (1..=most).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    name.strip_prefix("write-")
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(process, random)| hex(process, 8) && random.len() == 16 && hex(random, 16))
}

/// The entries of a tree that Git does not tell of. No link is followed.
#[derive(Default)]
struct Untold {
    /// Git follows them when they lead to a folder.
    links: Vec<String>,
    /// Repositories below the top.
    repositories: Vec<String>,
    /// Folders with nothing but folders in them.
    empty: Vec<String>,
}

fn untold(tree: &PlatformRootedDir) -> Result<Untold, String> {
    let mut found = Untold::default();
    let mut folders = vec![String::new()];
    let mut used = BTreeSet::new();
    let mut at = 0;
    while let Some(folder) = folders.get(at).cloned() {
        at += 1;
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
            if entry.kind == EntryKind::Dir && !(name.eq_ignore_ascii_case(".git") && at > 1) {
                folders.push(path);
                continue;
            }
            used.extend(above(&path).map(str::to_string));
            if !folder.is_empty() && name.eq_ignore_ascii_case(".git") {
                found.repositories.push(path);
            } else if entry.kind != EntryKind::File {
                found.links.push(path);
            }
        }
    }
    let folders = folders.into_iter().skip(1);
    found.empty = folders.filter(|path| !used.contains(path)).collect();
    Ok(found)
}

/// The folders that the entry `path` is in, the deepest first.
fn above(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('/').map(|(at, _)| &path[..at])
}

/// What no commit holds and no listing shows, with what to say of it: named
/// streams, and entries that a removal refuses. Only Windows has them.
#[cfg(windows)]
fn hidden(container: &PlatformRootedDir) -> Result<Vec<(String, String)>, String> {
    let survey = container.survey_for_removal(
        &|_| false,
        std::thread::available_parallelism().map_or(4, |n| n.get().min(16)),
    );
    if let Some((path, why)) = survey.unread.sample.first() {
        return Err(format!("{path}: {}", why.message));
    }
    let refused = survey.refused.sample.into_iter();
    let mut found: Vec<_> = refused.map(|(path, _)| (path, String::new())).collect();
    for (path, streams) in survey.streams.sample {
        found.push((path, format!(" ({})", streams.join(", "))));
    }
    Ok(found)
}

#[cfg(not(windows))]
fn hidden(_: &PlatformRootedDir) -> Result<Vec<(String, String)>, String> {
    Ok(Vec::new())
}

/// Look at the container of `run`, which is ckpt's alone (the caller asked
/// [`staging::lost`]). `common`: the repository the commit is read from. `Err`:
/// it could not be told.
pub(super) fn look(run: &Run<'_>, common: &Path) -> Result<Work, String> {
    let mut work = Work::default();
    let staging = run.staging_path();
    let said = |err: CheckpointError| err.message;
    let parent_path = run.parent_path();
    let parent = PlatformRootedDir::open(&parent_path).map_err(said)?;
    let name = run.staging_name().unwrap_or_default();
    let container = staging::reopen(&parent, &parent_path, &name).map_err(said)?;
    for (path, more) in hidden(&container)? {
        match path.strip_prefix("tree") {
            Some("") => work.others.push(format!("the folder itself{more}")),
            Some(inside) if inside.starts_with('/') => {
                work.others.push(format!("{}{more}", &inside[1..]));
            }
            _ if path == "." => work.beside.push(format!("the folder itself{more}")),
            _ => work.beside.push(format!("{path}{more}")),
        }
    }

    let mut has_tree = false;
    for entry in container.root_entries().map_err(said)? {
        let name = entry.name.to_string_lossy().into_owned();
        if name == "tree" {
            has_tree = true;
            continue;
        }
        let own = match is_unfinished_write(&name) {
            true => read(&staging.join(&name))?.map_or(Own::No, |found| {
                own_write(&found, &[b"placing\n".to_vec()], false)
            }),
            false => Own::No,
        };
        match own {
            Own::No if name == SENTINEL => {}
            Own::No => work.beside.push(name),
            _ => work.unfinished.push(name),
        }
    }
    work.beside.sort();
    work.beside.dedup();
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
    // ckpt writes its marker once the checkout is whole.
    let own = Marker {
        workspace_id: run.record.workspace_id.clone(),
        marker_nonce: run.create().marker_nonce.clone(),
    };
    let whole = crate::registry::read_marker_at(&tree)
        .map_err(said)?
        .as_ref()
        == Some(&own);
    let can_be_cut = !whole || run.create().tree_possibly_torn();

    let private = PathBuf::from(&run.register_info().private);
    // (One that is not ckpt's any more is not followed.)
    let built = ["index", "commondir"].map(|name| private.join(name).is_file());
    let git_dir = if built == [true, true] && not_a_registration(&private).is_none() {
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
    let listed = asked.listed()?;

    let found = untold(&tree)?;
    work.others.extend(found.repositories);
    // The links of the commit are compared with it below, like its files.
    let is_link = |path: &String| listed.get(path).is_some_and(|entry| entry.mode == "120000");
    work.others
        .extend(found.links.into_iter().filter(|path| !is_link(path)));
    if !found.empty.is_empty() {
        // One that the commit has was made before its files.
        let folded = |path: &str| fold_for_ntfs(path);
        let mut of_the_commit = BTreeSet::new();
        for (path, entry) in &listed {
            of_the_commit.extend(above(path).map(folded));
            if entry.mode == "160000" {
                of_the_commit.insert(folded(path));
            }
        }
        let mut theirs = found.empty;
        theirs.retain(|path| !of_the_commit.contains(&folded(path)));
        work.others.extend(theirs);
    }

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
    if !staging::gone(&asked.tree.join(".git")) {
        untracked.push(".git".to_string());
    }
    for path in untracked {
        let unfinished = is_unfinished_write(&path);
        let found = if unfinished || path == ".git" || path == MARKER_FILE {
            read(&asked.tree.join(&path))?
        } else {
            None
        };
        let own = found.map_or(Own::No, |found| {
            let mut written = Vec::new();
            if path != ".git" {
                written.push(marker.clone());
                written.extend(own.rewritten(&found));
            }
            if path != MARKER_FILE {
                written.push(gitfile(&found, &recorded));
            }
            own_write(&found, &written, can_be_cut)
        });
        match own {
            Own::No => work.others.push(path),
            _ if unfinished => work.unfinished.push(format!("tree/{path}")),
            _ => {}
        }
    }

    let mut compare = Vec::new();
    for path in asked.paths("--modified")? {
        let at = asked.tree.join(&path);
        let meta = match std::fs::symlink_metadata(&at) {
            Err(err) if staging::is_gone(&err) => {
                work.damaged = true;
                continue;
            }
            Err(err) => return Err(format!("{}: {err}", at.display())),
            // What is in a folder in its place was listed above.
            Ok(meta) if meta.is_dir() => {
                work.damaged = true;
                continue;
            }
            Ok(meta) => meta,
        };
        match listed.get(&path) {
            Some(entry) if can_be_cut && meta.is_file() => {
                compare.push((path, entry.id.as_str(), meta.len()));
            }
            _ => work.others.push(path),
        }
    }
    let all: Vec<String> = compare.iter().map(|(path, ..)| path.clone()).collect();
    let cut = asked.cut_short(compare)?;
    work.damaged |= !cut.is_empty();
    work.others
        .extend(all.into_iter().filter(|path| !cut.contains(path)));
    work.others.sort();
    work.others.dedup();
    Ok(work)
}

/// What is in the place of this run's private folders and is not ckpt's, or
/// cannot be read, is found before anything is decided on it.
///
/// While nothing was public the run cannot go on with it: it stops here. A tree
/// that is in its place needs neither folder any more, so a look at one that
/// failed then stops nothing.
pub(super) fn without_what_changed(
    run: &Run<'_>,
    ev: &mut Evidence,
) -> Result<(), CheckpointError> {
    let placed = ev.may_have_been_public() && ev.target == Target::Ours;
    let unread = ev.staging_io.is_some();
    if let Some(why) = staging::lost(&run.staging_path()) {
        if !ev.may_have_been_public() || (unread && !placed) {
            return Err(fail(CHANGED, why));
        }
        ev.leave_staging();
    }
    if let Some(why) = not_a_registration(Path::new(&run.register_info().private)) {
        if !ev.may_have_been_public() {
            return Err(fail(CHANGED, why));
        }
        ev.io = None;
    }
    Ok(())
}

/// What a resume asks of the private folder before it goes on with what
/// [`resume::next`] answered, while nothing was public: the next step, or why
/// there is none. What ckpt cannot prove to be its own is never built over.
///
/// [`resume::next`]: crate::register::resume::next
pub(super) fn go_on(
    run: &mut Run<'_>,
    next: Next,
    ev: &mut Evidence,
) -> Result<Next, CheckpointError> {
    if ev.may_have_been_public() {
        return Ok(next);
    }
    let staging = run.staging_path();
    if !ev.staging {
        return Ok(next);
    }
    let mut found = look(run, &run.plan.common_dir)
        .map_err(|why| engine::unanswered(engine::Verb::New, &why))?;
    let rebuild = next == Next::Restart || found.damaged;
    // The folder itself is made again then, so what is beside the tree counts.
    if rebuild {
        found.others.append(&mut found.beside);
    }
    if !found.others.is_empty() {
        let named = some(&found.others);
        if rebuild {
            return Err(fail(
                CHANGED,
                format!(
                    "this run stopped before its tree was whole, and the private folder {} holds \
                     files that ckpt did not put there, or that were changed since ({named}). \
                     Building the tree again would remove them, so nothing was changed. Move \
                     them out of it, then go on",
                    staging.display()
                ),
            ));
        }
        run.notes.push(format!(
            "while the run was stopped, files were put or changed in the folder it was building \
             the workspace in; they are in the workspace as they were: {named}"
        ));
    }
    if !found.beside.is_empty() {
        run.notes.push(format!(
            "while the run was stopped, something was put beside the tree, in the folder {}: {}. \
             It is not in the workspace: it stays there",
            staging.display(),
            some(&found.beside)
        ));
    }
    if !rebuild && !found.unfinished.is_empty() {
        // A kill came before these got their names; nobody else's are in there.
        let parent = PlatformRootedDir::open(&run.parent_path())?;
        for path in &found.unfinished {
            let name = run.staging_name().unwrap_or_default();
            let _ = parent.remove_entry(&format!("{name}/{path}"));
        }
    }
    if found.damaged {
        // Not whole any more: built again, as a torn one is (H168).
        ev.staged_torn = true;
        return flow::decide_on(run, ev);
    }
    Ok(next)
}

/// The bytes of the regular file at `path`. `None`: it is none. `Err` also: it is
/// too large to compare.
fn read(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let meta =
        std::fs::symlink_metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
    if !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > MOST {
        return Err(format!("{} is too large to compare", path.display()));
    }
    checkpoint_fs::wait_limit::bounded(|| std::fs::read(path))
        .map(Some)
        .map_err(|err| format!("{}: {err}", path.display()))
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

    /// What a power loss does not do: a file does not get longer.
    #[test]
    fn a_file_longer_than_the_commits_is_not_cut_short() {
        assert!(cut_short(&[0; 4096], &[1; 4096]));
        assert!(!cut_short(&[0; 4097], &[1; 4096]));
        assert!(!cut_short(b"\0", b""));
        assert!(!cut_short(b"a\r\n", b"a\nb\n"));
        assert!(cut_short(b"a\r\n", b"a\r\nb\r\n"));
    }

    #[test]
    fn only_the_exact_name_is_an_unfinished_write() {
        assert!(is_unfinished_write("write-1f-0123456789abcdef.tmp"));
        for other in [
            "write-notes.tmp",
            "write-1f-00.tmp",
            "write-1F-0123456789abcdef.tmp",
            "write--0123456789abcdef.tmp",
            "write-123456789-0123456789abcdef.tmp",
            "write-1f-0123456789abcdef0.tmp",
            "write-1f-0123456789abcdef",
        ] {
            assert!(!is_unfinished_write(other), "{other}");
        }
    }

    #[test]
    fn what_git_says_of_many_files_is_taken_apart() {
        let apart = |out: &[u8], ids: &[&str]| taken_apart(out, "m", ids.iter().copied());
        assert_eq!(apart(b"", &[]), Some(vec![]));
        let out = b"m a1\n\nm a2\nm a1\nx\n\nm a3\nend\n";
        assert_eq!(
            apart(out, &["a1", "a2", "a3"]),
            Some(vec![vec![], b"m a1\nx\n".to_vec(), b"end".to_vec()])
        );
        for ids in [
            &["a1"][..],
            &["a1", "a3"],
            &["a2"],
            &["a1", "a2", "a3", "a4"],
        ] {
            let found = apart(out, ids);
            assert!(found.is_none_or(|all| all.len() == ids.len()), "{ids:?}");
        }
        assert_eq!(apart(b"a1 missing\n", &["a1"]), None);
        assert_eq!(apart(b"m a1\ncut", &["a1"]), None);
    }

    #[test]
    fn a_gitfile_is_ckpts_only_with_the_repository_of_the_run() {
        let common = Path::new(r"C:\p\.git");
        let ours = b"gitdir: C:/p/.git/worktrees/w1\n";
        let own = |found: &[u8], can| own_write(found, &[gitfile(found, common)], can);
        assert_eq!(own(ours, false), Own::Whole);
        assert_eq!(own(&ours[..12], true), Own::CutShort);
        assert_eq!(own(&ours[..12], false), Own::No);
        assert_eq!(own(b"", false), Own::No);
        for other in [
            &b"gitdir: C:/q/.git/worktrees/w1\n"[..],
            b"gitdir: C:/p/.git/worktrees/w1/x\n",
            b"gitdir: C:/p/.git/worktrees/w1\nmine\n",
        ] {
            assert_eq!(own(other, true), Own::No);
        }
    }
}
