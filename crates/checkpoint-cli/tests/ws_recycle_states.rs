//! The states a stopped recycle can be met in (docs/HAZARDS.md H151, H155):
//! every crash seam, times what an owner or another program may do to the tree,
//! its staging folder or the repository meanwhile, times what is run next
//! (`--continue`, and `--abandon` if that refused; or `--abandon` at once).
//! Whatever ckpt does, in every cell:
//!
//! - nothing the owner wrote is lost: its bytes are in a file that stands
//!   somewhere, or in the rescue;
//! - nor is anything the previous agent left: it is in the tree of a workspace
//!   that is `ready`, or comes back from the rescue of a `recycled` one;
//! - the build output is the same file as before;
//! - a recycle that says it finished made exactly the new commit's tree;
//! - there is a way out: no record is left unfinished;
//! - every command ckpt prints, followed as printed, keeps the first two.
//!
//! Each cell prints its outcome, so that two systems can be compared.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/resume_follow.rs"]
mod follow;
#[path = "cli/resume_matrix.rs"]
mod matrix;
#[path = "cli/recycle_support.rs"]
mod recycle;
#[path = "cli/recycle_os.rs"]
mod recycle_os;
#[path = "cli/ws_new_support.rs"]
mod support;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use recycle::{assert_exact, kill, setup, state_of};
use recycle_os::{identity, sudo_ok};
use support::World;

/// What happens between the kill and the next command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Nothing,
    /// A file at a path nobody knows.
    NewFile,
    /// A file where the new commit has one.
    FileOfTheCommit,
    /// A folder, with a file, where the new commit has a file.
    FolderForAFile,
    /// A tracked file that stays is edited.
    EditKept,
    /// A file that goes is edited, or made again.
    EditGoing,
    /// A tracked file that stays is deleted.
    DeleteKept,
    /// The build output grows, with a time later than any source's.
    Build,
    /// Every file of the tree, and what is staged, becomes read-only.
    ReadOnly,
    /// A file that goes gets a named stream.
    #[cfg(windows)]
    Stream,
    /// The same content by a name outside the tree, which is then read-only.
    LinkOutside,
    DeleteTree,
    MoveTree,
    /// The tree moved, and a link to it left at its place.
    LinkTree,
    /// An empty folder where the tree was.
    EmptyTree,
    DeleteMarker,
    /// The marker of another workspace.
    ForeignMarker,
    DeleteStaging,
    /// A file of the owner's in the staging folder.
    FileInStaging,
    /// A file that ckpt staged is edited there.
    EditStaged,
    /// A folder of the owner's with the name of the staging folder.
    OwnStaging,
    Stage,
    Commit,
    SwitchBranch,
    Detach,
    DeleteDotGit,
    OwnRepository,
    BranchTaken,
    IndexLock,
    Lock,
}

const ACTIONS: &[Action] = &[
    Action::Nothing,
    Action::NewFile,
    Action::FileOfTheCommit,
    Action::FolderForAFile,
    Action::EditKept,
    Action::EditGoing,
    Action::DeleteKept,
    Action::Build,
    Action::ReadOnly,
    #[cfg(windows)]
    Action::Stream,
    Action::LinkOutside,
    Action::DeleteTree,
    Action::MoveTree,
    Action::LinkTree,
    Action::EmptyTree,
    Action::DeleteMarker,
    Action::ForeignMarker,
    Action::DeleteStaging,
    Action::FileInStaging,
    Action::EditStaged,
    Action::OwnStaging,
    Action::Stage,
    Action::Commit,
    Action::SwitchBranch,
    Action::Detach,
    Action::DeleteDotGit,
    Action::OwnRepository,
    Action::BranchTaken,
    Action::IndexLock,
    Action::Lock,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Continue,
    Abandon,
}

/// What the owner wrote and where, and what they threw away themselves.
#[derive(Default)]
struct Owner {
    wrote: Vec<(PathBuf, String)>,
    /// They deleted the tree, with the build output in it.
    threw_away_the_tree: bool,
    /// They replaced the previous agent's `.env` themselves.
    replaced: Vec<&'static str>,
    /// The commit they made: a ref has it, or the HEAD of a worktree.
    commit: Option<String>,
    /// A file outside the tree that is one with a file in it.
    outside: Option<(PathBuf, String)>,
}

impl Owner {
    /// Write a file of their own.
    fn write(&mut self, path: &Path, what: &str) {
        let body = format!("the owner's own: {what}\n");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, &body).unwrap();
        self.wrote.push((path.to_path_buf(), body));
    }
}

fn staging_of(tree: &Path) -> Option<PathBuf> {
    let parent = tree.parent().unwrap();
    let mut found = support::names(parent).into_iter();
    let name = found.find(|name| name.starts_with(".ckpt-recycle-"))?;
    Some(parent.join(name))
}

fn first_file(dir: &Path) -> Option<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(dir).ok()?.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    entries.iter().find_map(|entry| {
        let kind = entry.file_type().unwrap();
        match kind.is_dir() {
            true => first_file(&entry.path()),
            false => kind.is_file().then(|| entry.path()),
        }
    })
}

fn all_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            all_files(&entry.path(), found);
        } else if kind.is_file() {
            found.push(entry.path());
        }
    }
}

fn read_only(path: &Path, on: bool) {
    let mut now = fs::metadata(path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    now.set_readonly(on);
    fs::set_permissions(path, now).unwrap();
}

/// Do it, or say that it cannot be done in this state.
fn act(w: &World, tree: &Path, c1: &str, action: Action) -> Option<Owner> {
    let mut owner = Owner::default();
    let staging = staging_of(tree);
    let aside = tree.with_file_name("moved-away");
    let git = |args: &[&str]| w.git_out(tree, args).code == 0;
    match action {
        Action::Nothing => {}
        Action::NewFile => owner.write(&tree.join("owner/notes.md"), "a new file"),
        Action::FileOfTheCommit => {
            let path = tree.join("gen/g07.txt");
            if path.exists() {
                return None;
            }
            owner.write(&path, "where the commit has one");
        }
        Action::FolderForAFile => {
            let path = tree.join("gen/g08.txt");
            if path.exists() {
                return None;
            }
            owner.write(&path.join("mine.md"), "in a folder");
        }
        Action::EditKept => owner.write(&tree.join("keep/k05.txt"), "an edit"),
        Action::EditGoing => {
            owner.replaced.push(".env");
            owner.write(&tree.join(".env"), "another secret");
        }
        Action::DeleteKept => fs::remove_file(tree.join("keep/k06.txt")).unwrap(),
        Action::Build => {
            fs::write(tree.join("target/debug/later"), "built since\n").unwrap();
        }
        Action::ReadOnly => {
            let mut files = Vec::new();
            all_files(tree, &mut files);
            if let Some(staging) = &staging {
                all_files(staging, &mut files);
            }
            for file in files.iter().filter(|file| !file.ends_with(".git")) {
                read_only(file, true);
            }
        }
        #[cfg(windows)]
        Action::Stream => {
            let path = tree.join(".env");
            if !path.exists() {
                return None;
            }
            let stream = format!("{}:mine", path.display());
            fs::write(&stream, "the owner's own: a stream\n").unwrap();
            owner
                .wrote
                .push((stream.into(), "the owner's own: a stream\n".into()));
        }
        Action::LinkOutside => {
            let inside = ["two.txt", "keep/k07.txt"].map(|path| tree.join(path));
            let inside = inside.into_iter().find(|path| path.is_file())?;
            let outside = w.base.join("outside.txt");
            fs::hard_link(&inside, &outside).unwrap();
            read_only(&outside, true);
            let body = fs::read_to_string(&outside).unwrap();
            owner.outside = Some((outside, body));
        }
        Action::DeleteTree => {
            fs::remove_dir_all(tree).unwrap();
            owner.threw_away_the_tree = true;
        }
        Action::MoveTree | Action::LinkTree | Action::EmptyTree => {
            owner.write(&tree.join("owner/moved.md"), "moved with the tree");
            fs::rename(tree, &aside).unwrap();
            owner.wrote[0].0 = aside.join("owner/moved.md");
            match action {
                Action::LinkTree => ws_sandbox::link_dir(&aside, tree),
                Action::EmptyTree => fs::create_dir(tree).unwrap(),
                _ => {}
            }
        }
        Action::DeleteMarker => fs::remove_file(tree.join(".checkpoint-workspace")).ok()?,
        Action::ForeignMarker => fs::write(
            tree.join(".checkpoint-workspace"),
            "{\"schema\":1,\"workspace_id\":\"ws-0000000000000000\",\"marker_nonce\":\"x\"}\n",
        )
        .unwrap(),
        Action::DeleteStaging => fs::remove_dir_all(staging?).unwrap(),
        Action::FileInStaging => owner.write(&staging?.join("mine.md"), "beside what is staged"),
        // Their work, in a folder of ckpt's or not.
        Action::EditStaged => owner.write(&first_file(&staging?)?, "an edit of what is staged"),
        Action::OwnStaging => {
            let staging = staging?;
            fs::remove_dir_all(&staging).unwrap();
            owner.write(&staging.join("bin/run.sh"), "in a folder by that name");
        }
        Action::Stage => {
            owner.write(&tree.join("staged.txt"), "staged");
            if !git(&["add", "-f", "staged.txt"]) {
                return None;
            }
        }
        Action::Commit => {
            owner.write(&tree.join("committed.txt"), "committed");
            if !git(&["add", "-f", "committed.txt"]) || !git(&["commit", "-q", "-m", "theirs"]) {
                return None;
            }
            owner.commit = Some(w.git(tree, &["rev-parse", "HEAD"]).trim().to_string());
        }
        Action::SwitchBranch => {
            if !git(&["switch", "-q", "-c", "owner-side"]) {
                return None;
            }
        }
        Action::Detach => {
            if !git(&["update-ref", "--no-deref", "HEAD", c1]) || !git(&["checkout", "--detach"]) {
                return None;
            }
        }
        Action::DeleteDotGit => fs::remove_file(tree.join(".git")).unwrap(),
        Action::OwnRepository => {
            fs::remove_file(tree.join(".git")).unwrap();
            w.git(tree, &["init", "-q"]);
            owner.write(&tree.join(".git/mine"), "in a repository of their own");
        }
        Action::BranchTaken => {
            if w.git_out(&w.proj(), &["branch", "agent-2", c1]).code != 0 {
                return None;
            }
        }
        Action::IndexLock => {
            let admin = w.git(tree, &["rev-parse", "--absolute-git-dir"]);
            owner.write(&Path::new(admin.trim()).join("index.lock"), "a lock");
        }
        Action::Lock => {
            if w.git_out(&w.proj(), &["worktree", "lock", tree.to_str().unwrap()])
                .code
                != 0
            {
                return None;
            }
        }
    }
    Some(owner)
}

/// Where in `dir` a file with this content stands, following no link.
fn standing(dir: &Path, body: &str, store: &Path) -> Option<PathBuf> {
    let mut files = Vec::new();
    all_files(dir, &mut files);
    files
        .into_iter()
        .filter(|file| !file.starts_with(store))
        .find(|file| fs::read(file).is_ok_and(|bytes| bytes == body.as_bytes()))
}

struct Cell {
    name: String,
    w: World,
    tree: PathBuf,
    built: (u128, i128),
    owner: Owner,
    old: String,
    said: Vec<String>,
    broken: Vec<String>,
    /// The rescue, once it was asked for.
    rescue: Option<PathBuf>,
}

impl Cell {
    fn run(&mut self, args: &[&str]) -> (i32, String) {
        let command = self.w.ckpt_command(args);
        let (code, said) = follow::bounded(command, Duration::from_secs(120));
        self.said.push(said.clone());
        (code, said)
    }

    fn breaks(&mut self, what: String) {
        self.broken.push(format!("{}: {what}", self.name));
    }

    /// The previous workspace's files, from the rescue.
    fn rescued(&mut self) -> Option<PathBuf> {
        if state_of(&self.w, "agent-1") != "recycled" {
            return None;
        }
        if self.rescue.is_none() {
            let to = self.w.base.join("from-the-rescue");
            let at = to.to_str().unwrap().to_string();
            let old = self.old.clone();
            let restore = ["ws", "restore", &old, "--to", &at, "--yes"];
            let (code, said) =
                follow::bounded(self.w.ckpt_command(&restore), Duration::from_secs(120));
            if code != 0 {
                self.breaks(format!("the rescue does not come back: {said}"));
                return None;
            }
            self.rescue = Some(to);
        }
        self.rescue.clone()
    }

    /// A commit or a stash has a file with this content.
    fn on_a_ref(&self, body: &str) -> bool {
        let probe = self.w.base.join("probe");
        fs::write(&probe, body).unwrap();
        let proj = self.w.proj();
        let blob = self.w.git(&proj, &["hash-object", probe.to_str().unwrap()]);
        fs::remove_file(probe).unwrap();
        let held = self.w.git(&proj, &["rev-list", "--all", "--objects"]);
        held.contains(blob.trim())
    }

    /// Nothing that anybody wrote is lost.
    fn nothing_is_lost(&mut self, when: &str) {
        let rescue = self.rescued();
        let store = self.w.store();
        let old_state = state_of(&self.w, "agent-1");
        for (path, body) in std::mem::take(&mut self.owner.wrote) {
            let there = fs::read(&path).is_ok_and(|bytes| bytes == body.as_bytes());
            let found = there.then(|| path.clone());
            let found = found.or_else(|| standing(&self.w.base, &body, &store));
            if found.is_none() && self.on_a_ref(&body) {
                self.owner.wrote.push((path, body));
                continue;
            }
            match found {
                None => self.breaks(format!("{when}: lost: {} {body:?}", path.display())),
                // Moved, so it must be said where it is.
                Some(at) => {
                    let hidden = at.components().any(|part| {
                        part.as_os_str()
                            .to_string_lossy()
                            .starts_with(".ckpt-recycle-")
                    });
                    let staging = at.ancestors().find(|up| {
                        let name = up.file_name().unwrap_or_default().to_string_lossy();
                        name.starts_with(".ckpt-recycle-")
                    });
                    let told = staging.is_some_and(|staging| {
                        let staging = staging.to_str().unwrap();
                        let json = staging.replace('\\', "\\\\");
                        self.said
                            .iter()
                            .any(|said| said.contains(staging) || said.contains(&json))
                    });
                    if hidden && !told {
                        self.breaks(format!("{when}: {} is not told", at.display()));
                    }
                }
            }
            self.owner.wrote.push((path, body));
        }
        if let Some((outside, body)) = &self.owner.outside {
            let same = fs::read_to_string(outside).unwrap() == *body;
            let locked = fs::metadata(outside).unwrap().permissions().readonly();
            // `git worktree remove`, which the owner ran, clears the attribute
            // of what it deletes, and so of every name that the file has.
            if !same || !(locked || self.owner.threw_away_the_tree) {
                self.breaks(format!("{when}: the file outside was changed"));
            }
        }
        // Not all in the tree any more, and no command gives the rescue out yet:
        // asked when the run is over.
        let under_way = old_state == "recycling";
        for (path, body) in [
            (".env", "SECRET=1\n"),
            ("notes/HANDOFF.md", "handoff\n"),
            ("keep/k03.txt", "edited, not committed\n"),
            ("two.txt", "second commit\n"),
        ] {
            let theirs = self.owner.threw_away_the_tree;
            // An edit of theirs is saved over it: the rescue gives the last back.
            let replaced = self.owner.replaced.contains(&path);
            if under_way || replaced || (theirs && rescue.is_none()) {
                continue;
            }
            let from = rescue.clone().unwrap_or_else(|| self.tree.clone());
            let there = fs::read_to_string(from.join(path)).is_ok_and(|now| now == body);
            let somewhere = there || standing(&self.w.base, body, &store).is_some();
            if !somewhere && !self.on_a_ref(body) {
                self.breaks(format!(
                    "{when}: the previous agent's {path} is lost ({old_state})"
                ));
            }
        }
        if let Some(commit) = self.owner.commit.clone() {
            let contains = ["for-each-ref", "--contains", &commit];
            let held = !self.w.git(&self.w.proj(), &contains).trim().is_empty();
            let head = self.w.git_out(&self.tree, &["rev-parse", "HEAD"]).stdout;
            if !held && head.trim() != commit {
                self.breaks(format!("{when}: the owner's commit is on no ref"));
            }
        }
        let aside = self.tree.with_file_name("moved-away");
        let trees = [self.tree.clone(), aside].map(|tree| tree.join("target/debug/app"));
        let kept = trees
            .iter()
            .find(|app| app.exists())
            .map(|app| identity(app));
        if !self.owner.threw_away_the_tree && kept != Some(self.built) {
            self.breaks(format!("{when}: the build output is not what it was"));
        }
    }

    /// No record is in the middle of anything.
    fn is_over(&self) -> bool {
        !["creating", "recycling"].contains(&state_of(&self.w, "agent-2").as_str())
            && state_of(&self.w, "agent-1") != "recycling"
    }
}

fn word(code: i32, said: &str) -> String {
    match code {
        0 => "ok".to_string(),
        _ => format!("{code} {}", matrix::code_word(said)),
    }
}

/// What happened, or `None` if the action cannot be done in this state.
fn cell(seam: &str, action: Action, next: Next) -> Option<Vec<String>> {
    let short = seam.trim_start_matches("ws-recycle:").replace(':', "-");
    let name = format!("{short}/{action:?}/{next:?}");
    let (w, c1, c2) = setup(&format!("rs-{}", name.replace('/', "-").to_lowercase()));
    let tree = w.ws("agent-1");
    let built = identity(&tree.join("target/debug/app"));
    let old = recycle::old_id(&w);
    kill(&w, seam, &c2);
    let owner = act(&w, &tree, &c1, action)?;
    let mut cell = Cell {
        name,
        w,
        tree,
        built,
        owner,
        old,
        said: Vec::new(),
        broken: Vec::new(),
        rescue: None,
    };
    let mut outcome = Vec::new();
    let go_on = ["ws", "new", "agent-2", "--continue", "--sudo-scan"];
    let give_up = ["ws", "new", "agent-2", "--abandon"];
    // From here on the tree is the new workspace's: what is done in it is work.
    let is_new = [
        "marked-records-unfinished",
        "rescue-stamped-records-unfinished",
        "old-recycled-new-unready",
    ]
    .contains(&short.as_str());
    if next == Next::Continue {
        let (code, said) = cell.run(&go_on);
        outcome.push(word(code, &said));
        eprintln!("{}: {}", cell.name, said.lines().next().unwrap_or_default());
        // Windows renames nothing over a read-only file, and flushes none: a raw
        // error, if ckpt did not see to it.
        let finishes = action == Action::Nothing || (cfg!(windows) && action == Action::ReadOnly);
        if finishes && code != 0 {
            cell.breaks(format!("did not finish: {said}"));
        }
        if code == 0 {
            let states = [state_of(&cell.w, "agent-2"), state_of(&cell.w, "agent-1")];
            if states != ["ready", "recycled"] {
                cell.breaks(format!("it finished, and they are {states:?}"));
            }
            // The attribute is the owner's doing, and Git has none on Windows.
            if cfg!(windows) && action == Action::ReadOnly {
                let mut files = Vec::new();
                all_files(&cell.tree, &mut files);
                files.iter().for_each(|file| read_only(file, false));
            }
            // There it is the file's, by whatever name.
            #[cfg(windows)]
            let outside = cell.owner.outside.clone();
            #[cfg(windows)]
            if let Some((outside, _)) = &outside {
                if !fs::metadata(outside).unwrap().permissions().readonly() {
                    cell.breaks("the file outside is not read-only any more".to_string());
                }
                read_only(outside, false);
            }
            let exact = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_exact(&cell.w, &cell.tree, &c2, &cell.name);
            }));
            #[cfg(windows)]
            if let Some((outside, _)) = &outside {
                read_only(outside, true);
            }
            if exact.is_err() && (!is_new || action == Action::Nothing) {
                cell.breaks("it finished, and the tree is not the commit's".to_string());
            }
        }
        cell.nothing_is_lost("after --continue");
    }
    if !cell.is_over() {
        let (code, said) = cell.run(&give_up);
        outcome.push(word(code, &said));
        if said.contains("ws/recycle-abandon-done") {
            // Nothing is left to give up: it says what to run instead.
            let (code, said) = cell.run(&go_on);
            outcome.push(word(code, &said));
        }
        if !cell.is_over() {
            cell.breaks(format!("no way out: {said}"));
        }
        cell.nothing_is_lost("after --abandon");
    }
    let states = [state_of(&cell.w, "agent-1"), state_of(&cell.w, "agent-2")];
    eprintln!(
        "CELL {}: {} => {}",
        cell.name,
        outcome.join(", "),
        states.join(" ")
    );
    // What it printed, done as printed.
    let mut commands: Vec<String> = cell
        .said
        .iter()
        .flat_map(|said| follow::printed_commands(said))
        .collect();
    commands.sort();
    commands.dedup();
    // And what it says to do before that.
    for (path, _) in &cell.owner.wrote {
        let Ok(rel) = path.strip_prefix(&cell.tree) else {
            continue;
        };
        let named = format!("which nothing else holds: {}", rel.display());
        if cell.said.iter().any(|said| said.contains(&named)) {
            fs::copy(path, cell.w.base.join("copied-out")).unwrap();
        }
    }
    if action == Action::IndexLock {
        // Git's own, and it goes with the registration.
        cell.owner.wrote.clear();
    }
    for command in &commands {
        eprintln!("{}: following `{command}`", cell.name);
        let mut shell = follow::shell(command);
        shell.current_dir(cell.w.proj());
        cell.w.env(&mut shell);
        let (code, said) = follow::bounded(shell, Duration::from_secs(60));
        if code == follow::HUNG {
            cell.breaks(format!("`{command}` hung: {said}"));
        }
    }
    if !commands.is_empty() {
        // Build output is made again; only a command that says so removes it.
        cell.built = match cell.tree.join("target/debug/app") {
            app if app.exists() => identity(&app),
            _ => {
                cell.owner.threw_away_the_tree = true;
                cell.built
            }
        };
        cell.nothing_is_lost(&format!("after following {commands:?}"));
    }
    // So that the next test run can remove it.
    let mut files = Vec::new();
    all_files(&cell.w.base, &mut files);
    if matches!(action, Action::ReadOnly | Action::LinkOutside) {
        files.iter().for_each(|file| read_only(file, false));
    }
    let aside = cell.tree.with_file_name("moved-away");
    if action == Action::LinkTree && fs::symlink_metadata(&cell.tree).is_ok_and(|m| m.is_symlink())
    {
        ws_sandbox::unlink_dir(&cell.tree);
        assert!(aside.exists());
    }
    Some(cell.broken)
}

fn run(seam: &str) {
    if !sudo_ok(seam) {
        return;
    }
    let only = std::env::var("CKPT_TEST_ACTION").ok();
    let mut broken = Vec::new();
    for action in ACTIONS {
        if only
            .as_ref()
            .is_some_and(|only| *only != format!("{action:?}"))
        {
            continue;
        }
        for next in [Next::Continue, Next::Abandon] {
            broken.extend(cell(seam, *action, next).unwrap_or_default());
        }
    }
    assert!(
        broken.is_empty(),
        "{} broken:\n{}",
        broken.len(),
        broken.join("\n")
    );
}

macro_rules! seams {
    ($($test:ident: $seam:literal,)*) => {
        $(
            #[test]
            fn $test() {
                run($seam);
            }
        )*
        const SEAMS: &[&str] = &[$($seam),*];
    };
}

seams! {
    intent_recorded: "ws-recycle:intent-recorded",
    staged: "ws-recycle:staged-tree-untouched",
    clearing_recorded: "ws-recycle:clearing-recorded",
    mid_clear: "ws-recycle:mid-clear",
    cleared: "ws-recycle:cleared-unplaced",
    mid_place: "ws-recycle:mid-place",
    placed: "ws-recycle:placed-git-unswitched",
    config_renewed: "ws-recycle:config-renewed",
    refs_dropped: "ws-recycle:worktree-refs-dropped",
    head_moved: "ws-recycle:head-moved-index-unwritten",
    switched: "ws-recycle:switched-unmarked",
    marked: "ws-recycle:marked-records-unfinished",
    stamped: "ws-recycle:rescue-stamped-records-unfinished",
    old_recycled: "ws-recycle:old-recycled-new-unready",
}

/// The other one is inside the removal of one file (`ws_recycle_crash.rs`).
#[test]
fn every_recycle_seam_is_in_the_matrix() {
    let mut declared = checkpoint_store::seam::WS_RECYCLE_CRASH_POINTS.to_vec();
    declared.retain(|seam| seam.starts_with("ws-recycle:"));
    assert_eq!(SEAMS, declared);
}
