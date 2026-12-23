//! `ckpt protect --auto` and `ckpt protect off`: a systemd timer of the user's own
//! that does `ckpt protect --run` for one project.
//!
//! Two files for each project, a `.timer` and a `.service`, named after the path of
//! its store; systemd keeps the list, so ckpt has none. Each begins with a checksum
//! of its rest: one that says otherwise was changed by hand, and is never written
//! over or deleted (docs/HAZARDS.md H220).
//!
//! The service names the ckpt that wrote it. An update in its place is what runs
//! from then on; one that was moved or deleted runs no more, and [`state`] says so.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{iso_ms_utc, parse_iso_ms_utc, sha256_hex, shell_quote, JsonObject};
use checkpoint_fs::ntfs::{real_path, same_path};
use checkpoint_reconcile::restore_command::fenced;
use checkpoint_workspace::session::{systemctl, user_systemd};

use crate::log_view::age;
use crate::store::{now_ms, CliError, DEFAULT_STORE_DIR};

const PREFIX: &str = "ckpt-protect-";
const SERVICE: &str = "service";
const TIMER: &str = "timer";
/// systemd takes no file with this name for a unit.
const TMP: &str = ".tmp";
const SEAL: &str = "# `ckpt protect --auto` wrote this and `ckpt protect off` deletes it, unless \
                    it was changed. sha256 of the rest: ";
const STORE_LINE: &str = "# store: ";
const CKPT_LINE: &str = "# ckpt: ";
const AUTO: &str = "`ckpt protect --auto`";

fn refused(code: &'static str, message: String) -> CliError {
    refusal(code, message, JsonObject::new()).into()
}

/// What is at the path of a unit file.
enum Unit {
    Absent,
    /// As ckpt wrote it: what follows the checksum.
    Ours(String),
    /// Changed, a link, or not to be read.
    Foreign,
}

fn read(path: &Path) -> Unit {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Unit::Absent,
        Ok(meta) if meta.is_file() => {}
        _ => return Unit::Foreign,
    }
    // waits: no, `ckpt protect` is refused on Windows.
    let text = std::fs::read_to_string(path).unwrap_or_default();
    match text.strip_prefix(SEAL).and_then(|t| t.split_once('\n')) {
        Some((sum, rest)) if sum == sha256_hex(rest.as_bytes()) => Unit::Ours(rest.to_string()),
        _ => Unit::Foreign,
    }
}

fn sealed(rest: &str) -> String {
    format!("{SEAL}{}\n{rest}", sha256_hex(rest.as_bytes()))
}

/// Put `text` at `path`, whole or not at all.
fn put(path: &Path, text: &str) -> Result<(), String> {
    let new = PathBuf::from(format!("{}.{}{TMP}", path.display(), std::process::id()));
    // waits: no, `ckpt protect` is refused on Windows.
    let put = std::fs::write(&new, text).and_then(|()| std::fs::rename(&new, path));
    put.map_err(|err| format!("{}: {err}", path.display()))
}

/// Where the user's own units are.
fn units() -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    let config = var("XDG_CONFIG_HOME").filter(|dir| dir.is_absolute());
    let config = config.or_else(|| Some(var("HOME")?.join(".config")))?;
    config.is_absolute().then(|| config.join("systemd/user"))
}

/// The files named `name` in the folders of `PATH`.
fn on_path(name: &'static str) -> impl Iterator<Item = PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<_> = std::env::split_paths(&path).collect();
    let files = dirs.into_iter().map(move |dir| dir.join(name));
    files.filter(|file| file.is_absolute() && file.is_file())
}

/// This ckpt: by its name in `PATH` where that leads to it, for the file it leads to
/// can have another name after an update.
fn this_ckpt() -> Result<PathBuf, CliError> {
    let own = std::env::current_exe().and_then(|own| real_path(&own));
    let own = own.map_err(|err| cannot_name("this ckpt", &format!("cannot be found: {err}")))?;
    let mut named = on_path("ckpt");
    let named = named.find(|file| real_path(file).is_ok_and(|file| same_path(&file, &own)));
    Ok(named.unwrap_or(own))
}

fn cannot_name(what: &str, why: &str) -> CliError {
    refused(
        "protect/auto-path",
        format!("{what} {why}, so no unit file can name it. Nothing was changed"),
    )
}

/// `path` as a setting has it: `%` is systemd's own there.
fn setting(path: &Path) -> Result<String, CliError> {
    let text = path.to_str().filter(|text| {
        !text.contains(char::is_control) && !text.ends_with(['\\', ' ']) && path.is_absolute()
    });
    let text = text.ok_or_else(|| {
        let why = "is not UTF-8, has a control character, or ends in a space or a backslash";
        cannot_name(&format!("{path:?}"), why)
    })?;
    Ok(text.replace('%', "%%"))
}

/// A [`setting`] in the quotes that a list of words needs.
fn quoted(setting: &str) -> String {
    format!("\"{}\"", setting.replace('\\', "\\\\").replace('"', "\\\""))
}

fn systemd(args: &[&str]) -> Result<String, String> {
    let out = systemctl(&[&["--user"], args].concat())?;
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let failed = String::from_utf8_lossy(&out.stderr);
    out.status.success().then_some(said).ok_or_else(|| {
        let args = args.join(" ");
        format!("systemctl --user {args}: {}", failed.trim())
    })
}

/// Whether a project is saved by itself, for a person.
pub(crate) struct State {
    /// `None`: it cannot be told.
    pub on: Option<bool>,
    pub said: String,
    /// The ckpt that the timer runs, if it is not there.
    ckpt_gone: Option<PathBuf>,
    /// When (ms) systemd last began a run that is not at work any more.
    began: Option<i64>,
    service: String,
}

/// The timer of one project.
pub(crate) struct Timer {
    pub store: PathBuf,
    name: String,
    /// The timer's file and the service's.
    files: [PathBuf; 2],
}

impl Timer {
    /// Of the project whose folder is `project`, with its links resolved. `None`:
    /// where the user's units are is not known.
    fn find(project: &Path) -> Option<Timer> {
        let store = project.join(DEFAULT_STORE_DIR);
        let hash = sha256_hex(store.as_os_str().as_encoded_bytes());
        let name = format!("{PREFIX}{}", &hash[..16]);
        let dir = units()?;
        let files = [TIMER, SERVICE].map(|kind| dir.join(format!("{name}.{kind}")));
        Some(Timer { store, name, files })
    }

    pub(crate) fn of(project: &Path) -> Result<Timer, CliError> {
        Self::find(project).ok_or_else(|| cannot_name("the home folder", "is not known"))
    }

    /// What the two files are to say.
    fn texts(&self) -> Result<[String; 2], CliError> {
        let (ckpt, store) = (this_ckpt()?, setting(&self.store)?);
        let run = setting(&ckpt)?;
        if run.contains(['$', '"', '\'', '\\']) {
            let why = "has a `$`, a quote or a backslash in its path";
            return Err(cannot_name(&format!("this ckpt, {},", ckpt.display()), why));
        }
        let git = on_path("git").next();
        let git = git.as_deref().and_then(Path::parent);
        let git = git.ok_or_else(|| cannot_name("git", "is in no absolute folder of PATH"))?;
        let path = format!("PATH={}:/usr/local/bin:/usr/bin:/bin", setting(git)?);
        let unit = format!(
            "{STORE_LINE}{}\n{CKPT_LINE}{}\n[Unit]\nDescription=ckpt protect --run for {store}\n",
            self.store.display(),
            ckpt.display()
        );
        let timer =
            "[Timer]\nOnCalendar=*:0/2\nAccuracySec=15s\n\n[Install]\nWantedBy=timers.target";
        // Exit 1: a worktree is not protected, often because Git is just making it.
        let limits = "SuccessExitStatus=1\nNice=19\nIOSchedulingClass=idle\nTimeoutStartSec=1h";
        let service = format!(
            "ConditionPathIsDirectory={store}\n\n[Service]\nType=oneshot\nWorkingDirectory={store}\n\
             Environment={}\nExecStart={} protect --run --store {}\n{limits}",
            quoted(&path),
            quoted(&run),
            quoted(&store).replace('$', "$$"),
        );
        Ok([format!("{unit}\n{timer}\n"), format!("{unit}{service}\n")])
    }

    /// Write both files and start the timer, or leave all as it was. What was written.
    pub(crate) fn switch_on(&self) -> Result<Vec<(&Path, String)>, CliError> {
        let new = self.texts()?.map(|text| sealed(&text));
        let before = self.files.each_ref().map(|file| read(file));
        let is_foreign = |unit: &Unit| matches!(unit, Unit::Foreign);
        if let Some(at) = before.iter().position(is_foreign) {
            let file = self.files[at].display();
            return Err(refused(
                "protect/auto-edited",
                format!(
                    "{file} is not as ckpt wrote it, and is left alone. Nothing was changed. Move \
                     it away and run this again; a change of yours is safe in {file}.d/, where \
                     `systemctl --user edit` puts it"
                ),
            ));
        }
        user_systemd().map_err(|why| self.no_systemd(&why))?;
        let [timer, service] = &self.files;
        let unit = format!("{}.{TIMER}", self.name);
        let start = || {
            let dir = timer.parent().unwrap_or(timer);
            std::fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
            put(service, &new[1])?;
            put(timer, &new[0])?;
            systemd(&["daemon-reload"])?;
            systemd(&["enable", "--now", &unit])?;
            let is_on = self.ask()?.0;
            is_on
                .then_some(())
                .ok_or("the timer does not run".to_string())
        };
        if let Err(why) = start() {
            if matches!(before[0], Unit::Absent) {
                let _ = systemd(&["disable", "--now", &unit]);
            }
            for (file, before) in self.files.iter().zip(&before) {
                let _ = match before {
                    Unit::Ours(text) => put(file, &sealed(text)),
                    // waits: no, `ckpt protect` is refused on Windows.
                    _ => std::fs::remove_file(file).map_err(|err| err.to_string()),
                };
            }
            let _ = systemd(&["daemon-reload"]);
            return Err(self.no_systemd(&why));
        }
        let files = self.files.iter().map(PathBuf::as_path);
        Ok(files.zip(new).collect())
    }

    /// Stop the timer, and delete what is as ckpt wrote it. What of it is left.
    pub(crate) fn switch_off(&self) -> Result<Vec<PathBuf>, CliError> {
        let unit = format!("{}.{TIMER}", self.name);
        let is_absent = |file: &PathBuf| matches!(read(file), Unit::Absent);
        // `disable` wants the file; without it the timer can run all the same.
        let said = if is_absent(&self.files[0]) {
            systemd(&["stop", &unit])
        } else {
            systemd(&["disable", "--now", &unit])
        };
        match self.ask() {
            Ok((false, _)) => {}
            Err(_) if self.files.iter().all(is_absent) => {}
            asked => {
                let why = said.err().or(asked.err()).unwrap_or_default();
                return Err(self.no_systemd(&why));
            }
        }
        let mut left = Vec::new();
        let dir = self.files[0]
            .parent()
            .and_then(|dir| std::fs::read_dir(dir).ok());
        for entry in dir.into_iter().flatten().flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            let name = name.to_string_lossy();
            if !name.starts_with(&format!("{}.", self.name)) {
                continue;
            }
            // One of an `--auto` that was killed, too.
            if name.ends_with(TMP) || matches!(read(&path), Unit::Ours(_)) {
                // waits: no, `ckpt protect` is refused on Windows.
                std::fs::remove_file(&path)?;
            } else {
                left.push(path);
            }
        }
        let _ = systemd(&["daemon-reload"]);
        Ok(left)
    }

    fn no_systemd(&self, why: &str) -> CliError {
        let store = shell_quote(&self.store.to_string_lossy());
        refused(
            "protect/no-systemd",
            format!(
                "that did not work: {why}. The timer's files are as they were. This needs a \
                 login session of your own account, with systemd in it. Where there is none, let \
                 something else repeat {}",
                fenced(&format!("ckpt protect --run --store {store}"))
            ),
        )
    }

    /// Whether the timer is on, and when (ms) systemd last began a run, if that is not
    /// still at work.
    fn ask(&self) -> Result<(bool, Option<i64>), String> {
        let show = |kind| {
            let unit = format!("{}.{kind}", self.name);
            let what = "--property=ActiveState,ExecMainStartTimestamp";
            let said = systemd(&["show", what, &unit])?;
            let field = |key| {
                said.lines()
                    .find_map(|l| Some(l.strip_prefix(key)?.to_string()))
            };
            let state = field("ActiveState=").ok_or(format!("nothing is said of {unit}"))?;
            Ok::<_, String>((state, field("ExecMainStartTimestamp=")))
        };
        let ((timer, _), (service, began)) = (show(TIMER)?, show(SERVICE)?);
        // `Tue 2026-12-22 16:42:01 UTC`
        let words: Vec<_> = began.iter().flat_map(|at| at.split(' ')).collect();
        let began = match words[..] {
            [_, day, time, "UTC"] => parse_iso_ms_utc(&format!("{day}T{time}.000Z")),
            _ => None,
        };
        let has_ended = ["inactive", "failed"].contains(&service.as_str());
        let is_off = ["inactive", "failed"].contains(&timer.as_str());
        Ok((!is_off, began.filter(|_| has_ended)))
    }
}

/// Whether the project in `project` is saved by itself. systemd is asked only when a
/// file of the timer is there.
pub(crate) fn state(project: &Path) -> State {
    let state = |on, said| State {
        on,
        said,
        ckpt_gone: None,
        began: None,
        service: String::new(),
    };
    let off = format!("NOTHING RUNS THIS BY ITSELF: {AUTO} lets systemd do it every 2 minutes");
    let is_there = |file: &PathBuf| !matches!(read(file), Unit::Absent);
    let timer = Timer::find(project).filter(|timer| timer.files.iter().any(is_there));
    let Some(timer) = timer else {
        return state(Some(false), off);
    };
    let began = match timer.ask() {
        Ok((true, began)) => began,
        Ok((false, _)) => return state(Some(false), off),
        Err(why) => {
            let said = format!("WHETHER THIS RUNS BY ITSELF CANNOT BE TOLD: {why}");
            return state(None, said);
        }
    };
    let ckpt = match read(&timer.files[1]) {
        Unit::Ours(text) => {
            let mut lines = text.lines();
            lines.find_map(|line| line.strip_prefix(CKPT_LINE).map(PathBuf::from))
        }
        _ => None,
    };
    State {
        on: Some(true),
        said: "runs by itself every 2 minutes (`ckpt protect off` ends that)".to_string(),
        ckpt_gone: ckpt.filter(|ckpt| !ckpt.is_file()),
        began,
        service: format!("{}.{SERVICE}", timer.name),
    }
}

impl State {
    /// Why no run comes to its end. `last`: when the last whole run began, of those that
    /// ended, read after [`state`] was: else one that ended meanwhile is called missed.
    pub(crate) fn problem(&self, last: Option<&str>) -> Option<String> {
        if let Some(ckpt) = &self.ckpt_gone {
            let ckpt = ckpt.display();
            return Some(format!(
                "NO RUN CAN START: {ckpt} is not there. {AUTO} makes it this ckpt"
            ));
        }
        let last = last.and_then(parse_iso_ms_utc);
        let began = self.began.filter(|&began| Some(began) > last)?;
        Some(format!(
            "THE LAST RUN DID NOT FINISH ({}): {} says why",
            age(Some(&iso_ms_utc(began)), now_ms()),
            fenced(&format!("journalctl --user -n 20 -u {}", self.service))
        ))
    }
}

/// The timers whose store is not there: of a project that was moved or deleted, or on
/// a disk that is not attached.
pub(crate) fn strays() -> Vec<String> {
    let entries = units().and_then(|dir| std::fs::read_dir(dir).ok());
    let files = entries.into_iter().flatten().flatten();
    let files = files.filter(|file| file.file_name().to_string_lossy().starts_with(PREFIX));
    let store = |file: std::fs::DirEntry| match read(&file.path()) {
        Unit::Ours(text) => Some(text.lines().next()?.strip_prefix(STORE_LINE)?.to_string()),
        _ => None,
    };
    let stores: BTreeSet<String> = files.filter_map(store).collect();
    let gone = stores.iter().filter(|store| !Path::new(store).is_dir());
    let said = gone.map(|store| {
        let off = fenced(&format!("ckpt protect off --store {}", shell_quote(store)));
        format!("a timer is there for {store}, which is not there now. If it stays away: {off}")
    });
    said.collect()
}
