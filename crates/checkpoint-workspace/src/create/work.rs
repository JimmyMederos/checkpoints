//! What is in the private folder of a run that stopped, before its tree was
//! public: ckpt's and Git's own files, or somebody's work (HAZARDS H165).
//!
//! The commit says what Git writes. A file is ckpt's to remove when the commit
//! has its bytes. While the checkout was under way, or when a power loss can
//! have come after it, also when it is such a file cut short: every byte of it
//! is the commit's, up to where it ends or is zeros, and it is no longer than
//! the whole one. Once the checkout was whole and the machine ran on, only
//! somebody changes a file. Neither a kill nor a power loss gives a file another
//! kind or makes it a program, and Git puts nothing in the folder of a submodule.
//! Everything else is somebody's, whatever it is called; and what cannot be
//! compared is not told to be either.

use super::held::{above, read, shown, Held, Spelled, MOST};
use super::reach::{not_a_registration, some, Reach};
use super::*;
use crate::git::GitError;
use crate::register::admin;
use crate::register::engine;
use crate::register::evidence::{Evidence, Target, SENTINEL};
use crate::register::resume::Next;
use crate::registry::{Marker, MARKER_FILE};
use checkpoint_fs::{EntryKind, EntryMeta};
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

/// Does a line of `<id> <path>` carry `path` to Git as it is? Git ends the line
/// at a line feed, can drop a carriage return before it, and takes all the blanks
/// after the id for one.
fn is_carried(path: &[u8]) -> bool {
    !path.contains(&b'\n')
        && !path.contains(&b'\r')
        && !path.starts_with(b" ")
        && !path.starts_with(b"\t")
}

/// How much of the commit is asked for at once, and for how long in all. What is
/// left then is not compared, so it cannot be told.
const AT_ONCE: u64 = 64 << 20;
const COMPARING: Duration = Duration::from_secs(300);

/// Is `found` what is left of `whole` when writing it was cut short? It may end
/// early, and a page that never reached the disk is zeros. Nothing in it is
/// then anybody's work.
pub(crate) fn cut_short(found: &[u8], whole: &[u8]) -> bool {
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
    /// The same tree, held open.
    held: &'a Held,
    index: Scratch,
    commit: &'a str,
    /// How much of a checkout is held in memory at once: what Git's filters make
    /// of a small object can be any size.
    most: u64,
}

/// A file to be compared with the commit: its path, its object there and how
/// long it is.
type Compared<'a> = (Spelled, &'a str, u64);

impl Asked<'_> {
    fn git(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        self.git_with(None, args)
    }

    fn git_with(&self, input: Option<Vec<u8>>, args: &[&str]) -> Result<Vec<u8>, String> {
        let out = self.run(input, args, None)?.ok_or("git said too much")?;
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

    /// `None`: it says more than the `most` bytes that are given.
    fn run(
        &self,
        input: Option<Vec<u8>>,
        args: &[&str],
        most: Option<u64>,
    ) -> Result<Option<crate::git::RawOut>, String> {
        let env = [
            ("GIT_DIR", self.git_dir.as_os_str()),
            ("GIT_WORK_TREE", self.tree.as_os_str()),
            // Attributes as the commit has them, whether or not they were
            // written yet (Git 2.41; older ones do not know it).
            ("GIT_ATTR_SOURCE", std::ffi::OsStr::new(self.commit)),
        ];
        let settings = ["core.hooksPath=/dev/null", "core.splitIndex=false"];
        let index = Some(self.index.0.as_path());
        match crate::git::run_raw_most(&self.tree, &settings, &env, index, input, args, most) {
            Ok(out) => Ok(Some(out)),
            Err(GitError::TooMuch { .. }) => Ok(None),
            Err(err) => Err(err.reason()),
        }
    }

    /// What Git lists, in the bytes it has.
    fn paths(&self, which: &str) -> Result<Vec<Spelled>, String> {
        let out = self.git(&["ls-files", "-z", which])?;
        let paths = out.split(|byte| *byte == 0).filter(|path| !path.is_empty());
        let mut paths: Vec<Spelled> = paths.map(<[u8]>::to_vec).collect();
        paths.dedup();
        Ok(paths)
    }

    /// The setting `key` of the repository, or `unset`.
    fn says(&self, key: &str, unset: bool) -> Result<bool, String> {
        let args = ["config", "--type=bool", "--get", key];
        let out = self.run(None, &args, None)?.ok_or("git said too much")?;
        match (out.code, out.stdout.trim_ascii()) {
            (0, b"true") => Ok(true),
            (0, b"false") => Ok(false),
            (1, _) => Ok(unset),
            _ => Err(format!("git did not say what {key} is")),
        }
    }

    /// What the index, which is the commit's, has at each path.
    fn listed(&self) -> Result<BTreeMap<Spelled, Listed>, String> {
        // `<mode> <id> <stage>\t<path>`
        let parse = |line: Spelled| {
            let tab = line.iter().position(|byte| *byte == b'\t')?;
            let mut head = std::str::from_utf8(&line[..tab]).ok()?.split(' ');
            let (mode, id) = (head.next()?.to_string(), head.next()?.to_string());
            Some((line[tab + 1..].to_vec(), Listed { mode, id }))
        };
        let lines = self.paths("--stage")?.into_iter();
        let listed: Option<_> = lines.map(parse).collect();
        listed.ok_or_else(|| "git did not say what the commit holds".to_string())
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
    /// order. `None`: more than is held at once.
    fn written(&self, files: &[(&[u8], &str)]) -> Result<Option<Vec<Vec<u8>>>, String> {
        // Git tells the size of the object, not of what it makes of it, so each
        // one ends where the next begins, by a line that no file can know.
        let mark = new_hex(16).map_err(|err| err.message)?;
        let input = files
            .iter()
            .flat_map(|(path, id)| [id.as_bytes(), b" ", path, b"\n"].concat());
        let batch = format!("--batch={mark} %(objectname)");
        let args = ["cat-file", "--filters", &batch];
        // Each is led by a line of its own.
        let most = self.most + files.len() as u64 * 128;
        let Some(out) = self.run(Some(input.collect()), &args, Some(most))? else {
            return Ok(None);
        };
        let ids = files.iter().map(|(_, id)| *id);
        let all = taken_apart(&out.stdout, &mark, ids).filter(|_| out.code == 0);
        all.map(Some).ok_or_else(|| {
            "git did not say what every file of the commit looks like in a tree".to_string()
        })
    }

    /// Which of `files` are the commit's, cut short. Every other one is
    /// somebody's. `Err`: not all were compared.
    fn cut_short(&self, files: &[Compared<'_>]) -> Result<BTreeSet<Spelled>, String> {
        let until = Instant::now() + COMPARING;
        // What Git says of another name would be taken for what is in this one.
        if let Some((path, ..)) = files.iter().find(|(path, ..)| !is_carried(path)) {
            let path = path.escape_ascii();
            return Err(format!("git cannot be asked for a file called {path}"));
        }
        let ids: Vec<&str> = files.iter().map(|(_, id, _)| *id).collect();
        let sizes = if ids.is_empty() {
            Vec::new()
        } else {
            self.sizes(&ids)?
        };
        if let Some(((path, ..), _)) = files.iter().zip(&sizes).find(|(_, size)| **size > MOST) {
            let path = shown(path);
            return Err(format!("{path} is too large in the commit to compare"));
        }
        // As much at once as the objects say; less where more comes of them.
        let mut batches = Vec::new();
        let mut rest = files.iter().zip(&sizes).peekable();
        while rest.peek().is_some() {
            let (mut some, mut size) = (Vec::new(), 0);
            while let Some(((path, id, found), whole)) =
                rest.next_if(|((_, _, found), whole)| size == 0 || size + found + *whole <= AT_ONCE)
            {
                size += found + whole + 1;
                some.push((path.as_slice(), *id));
            }
            batches.push(some);
        }
        let mut cut = BTreeSet::new();
        while let Some(mut some) = batches.pop() {
            if Instant::now() >= until {
                return Err(format!(
                    "comparing {} files with the commit took too long",
                    files.len()
                ));
            }
            let Some(written) = self.written(&some)? else {
                if let [(path, _)] = some[..] {
                    let path = shown(path);
                    return Err(format!("{path} is too large in a checkout to compare"));
                }
                batches.push(some.split_off(some.len() / 2));
                batches.push(some);
                continue;
            };
            for ((path, _), whole) in some.iter().zip(written) {
                let found = self.held.read(path)?;
                if found.is_some_and(|found| cut_short(&found, &whole)) {
                    cut.insert(path.to_vec());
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

/// What the file system and the repository say of files: do files there say
/// whether they are programs, and does Git write a link as a file?
struct Kinds {
    programs: bool,
    links_are_files: bool,
}

impl Listed {
    /// Can `found`, in its place, be what is left of this entry when writing it
    /// was cut short? Its kind is there from the first moment, and nothing but
    /// somebody makes a program of it, or no program.
    fn can_be_cut(&self, found: &EntryMeta, kinds: &Kinds) -> bool {
        let program = match self.mode.as_str() {
            "100644" => false,
            "100755" => true,
            "120000" if kinds.links_are_files => return found.kind == EntryKind::File,
            _ => return false,
        };
        let is_program = found.mode.map(|mode| mode & 0o100 != 0);
        let same = !kinds.programs || is_program.is_none_or(|is| is == program);
        found.kind == EntryKind::File && same
    }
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
    let lead = format!("gitdir: {}/worktrees/", admin::git_path_text(common));
    let id = String::from_utf8_lossy(found);
    let id = id.strip_prefix(&lead).unwrap_or("").lines().next();
    let id = id.filter(|id| !id.contains(std::path::is_separator));
    let id = id.unwrap_or("");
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
    let container = staging::reopen_to_look(&parent, &parent_path, &name).map_err(said)?;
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
            // A kill before it was whole leaves nothing of anybody's in it.
            true => read(&container, &entry.name)?.map_or(Own::No, |found| {
                own_write(&found, &[b"placing\n".to_vec()], true)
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
    let tree = staging::reopen_to_look(&container, &staging, "tree").map_err(said)?;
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
    // Where the run may have been ended by another project already, which keeps
    // what is somebody's and takes the marker out, only what is exact is ckpt's.
    let can_be_cut =
        (!whole || run.create().tree_possibly_torn()) && !reach::began_where_another_is(run);

    let private = PathBuf::from(&run.register_info().private);
    // (One that is not ckpt's any more is not followed.)
    let built = ["index", "commondir"].map(|name| private.join(name).is_file());
    let git_dir = if built == [true, true] && not_a_registration(&private).is_none() {
        private
    } else {
        common.to_path_buf()
    };
    let held = Held::new(tree);
    let asked = Asked {
        git_dir,
        tree: staging.join("tree"),
        held: &held,
        index: Scratch::new(&run.plan.request.store)?,
        commit: &run.plan.commit,
        most: MOST,
    };
    asked.git(&["read-tree", asked.commit])?;
    let listed = asked.listed()?;

    let found = held.untold()?;
    let mut others = found.repositories;
    // No `ws new` puts anything in the folder of a submodule, and Git does not
    // look into one.
    for (path, _) in listed.iter().filter(|(_, entry)| entry.mode == "160000") {
        others.extend(held.inside(path)?);
    }
    // The links of the commit are compared with it below, like its files.
    let is_link = |path: &Spelled| listed.get(path).is_some_and(|entry| entry.mode == "120000");
    // Where Git writes them as files, a link in the place of one is somebody's.
    let links_are_files = || asked.says("core.symlinks", cfg!(unix)).map(|links| !links);
    let of_the_commit = found.links.iter().any(is_link) && !links_are_files()?;
    others.extend(
        found
            .links
            .into_iter()
            .filter(|path| !(of_the_commit && is_link(path))),
    );
    if !found.empty.is_empty() {
        // One that the commit has was made before its files.
        let folded = |path: &[u8]| match cfg!(any(windows, target_os = "macos")) {
            true => checkpoint_fs::ntfs::fold_for_ntfs(&shown(path)).into_bytes(),
            false => path.to_vec(),
        };
        let mut of_the_commit = BTreeSet::new();
        for (path, entry) in &listed {
            of_the_commit.extend(above(path).map(folded));
            if entry.mode == "160000" {
                of_the_commit.insert(folded(path));
            }
        }
        let mut theirs = found.empty;
        theirs.retain(|path| !of_the_commit.contains(&folded(path)));
        others.extend(theirs);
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
    if held.meta(b".git")?.is_some() {
        untracked.push(b".git".to_vec());
    }
    for path in untracked {
        let unfinished = is_unfinished_write(&shown(&path));
        let (gitfile_there, marker_there) = (path == b".git", path == MARKER_FILE.as_bytes());
        let found = if unfinished || gitfile_there || marker_there {
            held.read(&path)?
        } else {
            None
        };
        let own = found.map_or(Own::No, |found| {
            let mut written = Vec::new();
            if !gitfile_there {
                written.push(marker.clone());
                written.extend(own.rewritten(&found));
            }
            if !marker_there {
                written.push(gitfile(&found, &recorded));
            }
            own_write(&found, &written, can_be_cut)
        });
        match own {
            Own::No => others.push(path),
            _ if unfinished => work.unfinished.push(format!("tree/{}", shown(&path))),
            _ => {}
        }
    }

    let modified = asked.paths("--modified")?;
    let kinds = match can_be_cut && !modified.is_empty() {
        true => Kinds {
            programs: asked.says("core.fileMode", cfg!(unix))?,
            links_are_files: links_are_files()?,
        },
        // Nothing is compared then.
        false => Kinds {
            programs: true,
            links_are_files: false,
        },
    };
    let mut compare: Vec<Compared<'_>> = Vec::new();
    for path in modified {
        let meta = match held.meta(&path)? {
            // What is in a folder in its place was listed above.
            Some(meta) if meta.kind != EntryKind::Dir => meta,
            _ => {
                work.damaged = true;
                continue;
            }
        };
        match listed.get(&path) {
            Some(entry) if can_be_cut && entry.can_be_cut(&meta, &kinds) => {
                compare.push((path, entry.id.as_str(), meta.len));
            }
            _ => others.push(path),
        }
    }
    let cut = asked.cut_short(&compare)?;
    work.damaged |= !cut.is_empty();
    let compared = compare.into_iter().map(|(path, ..)| path);
    others.extend(compared.filter(|path| !cut.contains(path)));
    work.others.extend(others.iter().map(|path| shown(path)));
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
            let why = if run.create().tree_possibly_torn() {
                "the machine was restarted since this run wrote its tree, which may not be whole \
                 on the disk"
            } else {
                "this run stopped before its tree was whole"
            };
            return Err(fail(
                CHANGED,
                format!(
                    "{why}, and the private folder {} holds \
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
    fn a_name_that_a_line_does_not_carry_is_not_asked_by() {
        for name in ["a b.txt", "a\tb", "caf\u{e9}", "a ", "-a"] {
            assert!(is_carried(name.as_bytes()), "{name:?}");
        }
        for name in ["a\nb", "\na", "a\r", "a\rb", " a", "\ta"] {
            assert!(!is_carried(name.as_bytes()), "{name:?}");
        }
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
        // A backslash is a separator on Windows and a letter elsewhere.
        let (common, named) = match cfg!(windows) {
            true => (r"C:\p\.git", "C:/p/.git"),
            false => (r"/a\b/.git", r"/a\b/.git"),
        };
        let common = Path::new(common);
        let line = |more: &str| format!("gitdir: {named}/worktrees/{more}").into_bytes();
        let ours = line("w1\n");
        let own = |found: &[u8], can| own_write(found, &[gitfile(found, common)], can);
        assert_eq!(own(&ours, false), Own::Whole);
        assert_eq!(own(&ours[..12], true), Own::CutShort);
        assert_eq!(own(&ours[..12], false), Own::No);
        assert_eq!(own(b"", false), Own::No);
        for other in [
            b"gitdir: C:/q/.git/worktrees/w1\n".to_vec(),
            line("w1/x\n"),
            line("w1\nmine\n"),
        ] {
            assert_eq!(own(&other, true), Own::No);
        }
    }

    /// A repository in a folder of its own, gone when dropped.
    struct Repo(PathBuf);

    impl Repo {
        fn new(tag: &str) -> Repo {
            let name = format!("ckpt-work-{tag}-{}", std::process::id());
            let at = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&at);
            std::fs::create_dir_all(at.join("tree")).unwrap();
            let repo = Repo(at);
            repo.git(&["init", "-q"]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let config = ["user.name=t", "user.email=t@example.com"];
            let out = crate::git::run_raw(&self.0, &config, &[], None, None, args);
            let out = out.map_err(|err| err.reason()).unwrap();
            assert_eq!(out.code, 0, "{args:?}: {}", out.stderr);
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = checkpoint_testdir::remove_tree(&self.0);
        }
    }

    /// What a filter makes of a small object can be large: no more of it is held
    /// than is meant to be, and one that is too large alone cannot be told.
    #[test]
    fn what_a_filter_writes_is_held_within_its_bound() {
        let repo = Repo::new("filter");
        // (Git runs a filter with its own shell, on Windows too.)
        let many = "cat >&2; for n in 0 1 2 3 4 5 6 7 8 9; do for m in 0 1 2 3 4 5 6 7 8 9; do \
                    printf 0123456789; done; done";
        repo.git(&["config", "filter.big.smudge", many]);
        std::fs::write(repo.0.join(".gitattributes"), "*.big filter=big\n").unwrap();
        for n in 0..9 {
            std::fs::write(repo.0.join(format!("{n}.big")), format!("{n}")).unwrap();
        }
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "one"]);
        let commit = repo.git(&["rev-parse", "HEAD"]);
        let tree = repo.0.join("tree");
        let held = Held::new(PlatformRootedDir::open(&tree).unwrap());
        for (most, told) in [(100_000, true), (2_000, true), (500, false)] {
            let asked = Asked {
                git_dir: repo.0.join(".git"),
                tree: tree.clone(),
                held: &held,
                index: Scratch::new(&repo.0).unwrap(),
                commit: &commit,
                most,
            };
            asked.git(&["read-tree", &commit]).unwrap();
            let listed = asked.listed().unwrap();
            let mut files: Vec<Compared<'_>> = Vec::new();
            for (path, entry) in listed.iter().filter(|(path, _)| path.ends_with(b".big")) {
                std::fs::write(tree.join(shown(path)), "01234567890123").unwrap();
                files.push((path.clone(), &entry.id, 14));
            }
            std::fs::write(tree.join("4.big"), "mine").unwrap();
            let cut = asked.cut_short(&files);
            if told {
                let cut = cut.unwrap();
                assert_eq!(cut.len(), 8, "{most}: {cut:?}");
                assert!(!cut.contains(b"4.big".as_slice()), "{most}");
            } else {
                let why = cut.unwrap_err();
                assert!(why.contains("too large in a checkout"), "{why}");
            }
        }
    }
}
