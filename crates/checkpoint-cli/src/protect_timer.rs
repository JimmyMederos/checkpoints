//! `ckpt protect --auto` and `ckpt protect off`: a systemd timer of the user's own
//! that does `ckpt protect --run` for one project.
//!
//! Two files for each project, a `.timer` and a `.service`, named after the path of
//! its store; systemd keeps the list, so ckpt has none. Each begins with a checksum
//! of its rest: one that says otherwise was changed by hand, and is never written
//! over or deleted (docs/HAZARDS.md H220).
//!
//! Whether that saves anything is not worked out from what systemd says of a unit:
//! [`by_itself`] goes by when a full run last ended that saved a worktree, or had none
//! to save.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_format::{parse_iso_ms_utc, sha256_hex, shell_quote, JsonObject, JsonValue};
use checkpoint_fs::ntfs::{real_path, same_path};
use checkpoint_reconcile::restore_command::fenced;
use checkpoint_workspace::session::{systemctl, user_systemd};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::log_view::age;
use crate::protect_verb::refused;
use crate::store::{now_ms, CliError, DEFAULT_STORE_DIR};

const PREFIX: &str = "ckpt-protect-";
/// systemd takes no file with this name for a unit.
const TMP: &str = "tmp";
const SEAL: &str = "# `ckpt protect --auto` wrote this and `ckpt protect off` deletes it, unless \
                    it was changed. sha256 of the rest: ";
const STORE_LINE: &str = "# store: ";
/// A run that ended longer ago than this (ms) is not one of a timer that works.
const RECENT: i64 = 10 * 60 * 1000;

/// What is at the path of a unit file.
enum Unit {
    Absent,
    /// As ckpt wrote it.
    Ours(String),
    /// Changed, or no file.
    Foreign,
}

fn read(path: &Path) -> Result<Unit, String> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Unit::Absent),
        Err(err) => return Err(format!("{}: {err}", path.display())),
        Ok(meta) if !meta.is_file() => return Ok(Unit::Foreign),
        Ok(_) => {}
    }
    // waits: no, `ckpt protect` is refused on Windows.
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let sealed = text.strip_prefix(SEAL).and_then(|t| t.split_once('\n'));
    Ok(match sealed {
        Some((sum, rest)) if sum == sha256_hex(rest.as_bytes()) => Unit::Ours(text),
        _ => Unit::Foreign,
    })
}

/// Put `text` at `path`, whole or not at all.
fn put(path: &Path, text: &str) -> Result<(), String> {
    let new = path.with_extension(format!("{}.{TMP}", std::process::id()));
    // waits: no, `ckpt protect` is refused on Windows.
    let put = std::fs::write(&new, text).and_then(|()| std::fs::rename(&new, path));
    put.map_err(|err| {
        // waits: no, `ckpt protect` is refused on Windows.
        let _ = std::fs::remove_file(&new);
        format!("{}: {err}", path.display())
    })
}

/// Where the user's own units are.
pub(crate) fn units() -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    let config = var("XDG_CONFIG_HOME").filter(|dir| dir.is_absolute());
    let config = config.or_else(|| Some(var("HOME")?.join(".config")))?;
    config.is_absolute().then(|| config.join("systemd/user"))
}

/// The files named `name` in the folders of `PATH`.
pub(crate) fn on_path(name: &'static str) -> impl Iterator<Item = PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<_> = std::env::split_paths(&path).collect();
    let files = dirs.into_iter().map(move |dir| dir.join(name));
    files.filter(|file| file.is_absolute() && file.is_file())
}

/// This ckpt: by its name in `PATH` where that leads to it, for the file it leads to
/// can have another name after an update.
pub(crate) fn this_ckpt() -> Result<PathBuf, CliError> {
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
pub(crate) fn setting(path: &Path) -> Result<String, CliError> {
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
pub(crate) fn quoted(setting: &str) -> String {
    format!("\"{}\"", setting.replace('\\', "\\\\").replace('"', "\\\""))
}

pub(crate) fn systemd(args: &[&str]) -> Result<String, String> {
    let out = systemctl(&[&["--user"], args].concat())?;
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let failed = String::from_utf8_lossy(&out.stderr);
    out.status.success().then_some(said).ok_or_else(|| {
        let args = args.join(" ");
        format!("systemctl --user {args}: {}", failed.trim())
    })
}

/// The timer of one project.
struct Timer {
    store: PathBuf,
    name: String,
    unit: String,
    dir: PathBuf,
    /// The timer's file and the service's.
    files: [PathBuf; 2],
}

impl Timer {
    /// Of the project whose folder is `project`, with its links resolved. `None`:
    /// where the user's units are is not known.
    fn of(project: &Path) -> Option<Timer> {
        let store = project.join(DEFAULT_STORE_DIR);
        let hash = sha256_hex(store.as_os_str().as_encoded_bytes());
        let name = format!("{PREFIX}{}", &hash[..16]);
        let (unit, dir) = (format!("{name}.timer"), units()?);
        let files = [dir.join(&unit), dir.join(format!("{name}.service"))];
        Some(Timer {
            store,
            name,
            unit,
            dir,
            files,
        })
    }

    /// What the two files are to say.
    fn texts(&self) -> Result<[String; 2], CliError> {
        let (ckpt, store) = (setting(&this_ckpt()?)?, setting(&self.store)?);
        if ckpt.contains(['$', '"', '\'', '\\']) {
            let why = "has a `$`, a quote or a backslash in its path";
            return Err(cannot_name(&format!("this ckpt, {ckpt},"), why));
        }
        let git = on_path("git").next();
        let git = git.as_deref().and_then(Path::parent);
        let git = git.ok_or_else(|| cannot_name("git", "is in no absolute folder of PATH"))?;
        let path = format!("PATH={}:/usr/local/bin:/usr/bin:/bin", setting(git)?);
        let unit = format!(
            "{STORE_LINE}{}\n[Unit]\nDescription=ckpt protect --run for {store}\n",
            self.store.display()
        );
        let timer =
            "[Timer]\nOnCalendar=*:0/2\nAccuracySec=15s\n\n[Install]\nWantedBy=timers.target";
        // Exit 1: a worktree is not protected, often because Git is just making it.
        // stderr goes where stdout does unless it is told otherwise.
        let limits = "SuccessExitStatus=1\nNice=19\nIOSchedulingClass=idle\nTimeoutStartSec=1h\n\
                      StandardOutput=null\nStandardError=journal";
        let service = format!(
            "ConditionPathIsDirectory={store}\n\n[Service]\nType=oneshot\n\
             WorkingDirectory={store}\nEnvironment={}\n\
             ExecStart={} protect --run --store {}\n{limits}",
            quoted(&path),
            quoted(&ckpt),
            quoted(&store).replace('$', "$$"),
        );
        let texts = [format!("{unit}\n{timer}\n"), format!("{unit}{service}\n")];
        Ok(texts.map(|text| format!("{SEAL}{}\n{text}", sha256_hex(text.as_bytes()))))
    }

    /// Keep every other `--auto` and `off` out. `None`: there is no folder of units.
    fn lock(&self) -> Result<Option<std::fs::File>, String> {
        // waits: no, `ckpt protect` is refused on Windows.
        let dir = match std::fs::File::open(&self.dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            dir => dir.and_then(|dir| dir.try_lock().map(|()| dir).map_err(Into::into)),
        };
        let failed = |err| format!("{} cannot be locked: {err}", self.dir.display());
        dir.map(Some).map_err(failed)
    }

    /// Write both files and start the timer. When that fails, one that was not on
    /// before is taken away.
    fn switch_on(&self) -> Result<[String; 2], CliError> {
        let texts = self.texts()?;
        let refuse = |why: String| self.failed(&why, "No unit was changed");
        user_systemd().map_err(refuse)?;
        let made = std::fs::create_dir_all(&self.dir);
        made.map_err(|err| refuse(format!("{}: {err}", self.dir.display())))?;
        let _lock = self.lock().map_err(refuse)?;
        let was_on = self.is_on().map_err(refuse)?;
        for file in &self.files {
            if matches!(read(file).map_err(refuse)?, Unit::Foreign) {
                let file = file.display();
                return Err(refused(
                    "protect/auto-edited",
                    format!(
                        "{file} is not as ckpt wrote it. Nothing was changed. Move it away and run \
                         this again; a change of yours is safe in {file}.d/, where `systemctl \
                         --user edit` puts it"
                    ),
                ));
            }
        }
        let start = || {
            for (file, text) in self.files.iter().zip(&texts).rev() {
                put(file, text)?;
            }
            systemd(&["daemon-reload"])?;
            systemd(&["enable", "--now", &self.unit])?;
            let is_on = self.is_on()?;
            is_on.then_some(()).ok_or("it does not run".to_string())
        };
        start().map_err(|why| {
            if was_on {
                let left = "The timer was on before; its files may be the new ones now, and it \
                            may be off. `ckpt protect --auto` again, or `ckpt protect off`, \
                            settles it";
                return self.failed(&why, left);
            }
            let left = match self.take_away(true) {
                Ok(left) if left.is_empty() => "Nothing of it is left".to_string(),
                Ok(left) => {
                    let left: Vec<_> = left.iter().map(|file| file.to_string_lossy()).collect();
                    format!("Of it is left, not as ckpt wrote it: {}", left.join(", "))
                }
                Err(why) => format!("`ckpt protect off` is to take it away ({why})"),
            };
            self.failed(&why, &left)
        })?;
        Ok(texts)
    }

    /// Stop the timer, and delete what is as ckpt wrote it. What of it is left. Without
    /// the lock no file is touched: one that is there now is of an `--auto` at work.
    fn take_away(&self, is_locked: bool) -> Result<Vec<PathBuf>, String> {
        let has_timer = is_locked && !matches!(read(&self.files[0])?, Unit::Absent);
        // `disable` wants the file; without it the timer can run all the same.
        let stop: &[&str] = if has_timer {
            &["disable", "--now", &self.unit]
        } else {
            &["stop", &self.unit]
        };
        let failed = systemd(stop).err();
        let failed = match self.is_on() {
            Ok(false) => failed.filter(|_| has_timer),
            Ok(true) => failed.or(Some("the timer still runs".to_string())),
            Err(why) => Some(why),
        };
        if let Some(why) = failed {
            return Err(why);
        }
        let mut left = Vec::new();
        if !is_locked {
            return Ok(left);
        }
        // waits: no, `ckpt protect` is refused on Windows.
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            let name = name.to_string_lossy();
            if !name.starts_with(&format!("{}.", self.name)) {
                continue;
            }
            // One of an `--auto` that was killed, too.
            let is_new = name.ends_with(TMP) && entry.file_type().is_ok_and(|t| t.is_file());
            if is_new || matches!(read(&path), Ok(Unit::Ours(_))) {
                // waits: no, as above.
                let gone = std::fs::remove_file(&path);
                gone.map_err(|err| format!("{}: {err}", path.display()))?;
            } else {
                left.push(path);
            }
        }
        let _ = systemd(&["daemon-reload"]);
        Ok(left)
    }

    fn failed(&self, why: &str, left: &str) -> CliError {
        let store = shell_quote(&self.store.to_string_lossy());
        let run = fenced(&format!("ckpt protect --run --store {store}"));
        refused(
            "protect/no-timer",
            format!(
                "that did not work: {why}. {left}. It needs a login session of your own account, \
                 with systemd in it. Where there is none, let something else repeat {run}"
            ),
        )
    }

    /// `Err`: it cannot be told.
    fn is_on(&self) -> Result<bool, String> {
        let said = systemd(&["show", "--property=LoadState,ActiveState", &self.unit])?;
        let is = |what: &str| said.lines().any(|line| line == what);
        if is("ActiveState=inactive") || is("ActiveState=failed") {
            return Ok(false);
        }
        let is_on = is("LoadState=loaded") && is("ActiveState=active");
        let said = said.trim().replace('\n', ", ");
        is_on
            .then_some(true)
            .ok_or(format!("systemd says of {}: {said}", self.unit))
    }
}

/// `--auto`, or else `off`, for the project in the folder `project`, which need not be
/// there for `off`.
pub(crate) fn switch(
    parsed: &ParsedArgs,
    project: &Path,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let timer = Timer::of(project);
    let timer = timer.ok_or_else(|| cannot_name("the home folder", "is not known"))?;
    let (is_on, of) = (parsed.flag_bool("auto"), project.display());
    let mut lines = Vec::new();
    let files = if is_on {
        for (file, text) in timer.files.iter().zip(timer.switch_on()?) {
            lines.push(format!("wrote {}", file.display()));
            lines.extend(text.lines().map(|line| format!("  {line}")));
        }
        lines.push(format!(
            "\nBy these systemd saves the worktrees of {of} every 2 minutes, while you are logged \
             in; after `loginctl enable-linger` always. `ckpt protect off` ends that and deletes \
             both files"
        ));
        timer.files.to_vec()
    } else {
        let left = timer
            .lock()
            .and_then(|lock| timer.take_away(lock.is_some()));
        let left = left.map_err(|why| timer.failed(&why, "Run this again to finish it"))?;
        lines.push(format!(
            "nothing saves the worktrees of {of} by itself. What was saved stays"
        ));
        let yours = |file: &PathBuf| format!("left, not as ckpt wrote it: {}", file.display());
        lines.extend(left.iter().map(yours));
        left
    };
    let path = |path: &PathBuf| JsonValue::from(path.to_string_lossy().as_ref());
    let doc = JsonObject::from([
        ("schema", JsonValue::Int(1)),
        ("store", path(&timer.store)),
        ("timer", JsonValue::Bool(is_on)),
        ("files", JsonValue::Array(files.iter().map(path).collect())),
    ]);
    emit(parsed, &JsonValue::Object(doc), &lines, stdout)?;
    Ok(0)
}

/// Whether the project in `project` is saved by itself (`None`: it cannot be told), and
/// that in words. `last`: `Done::last_run_at`. systemd is asked only when a
/// file of the timer is there.
pub(crate) fn by_itself(project: &Path, last: Option<&str>) -> (Option<bool>, String) {
    let is_there = |file: &PathBuf| !matches!(read(file), Ok(Unit::Absent));
    let timer = Timer::of(project).filter(|timer| timer.files.iter().any(is_there));
    let is_on = timer.as_ref().map_or(Ok(false), Timer::is_on);
    let Some(timer) = timer.filter(|_| is_on != Ok(false)) else {
        let auto = "`ckpt protect --auto` lets systemd do it every 2 minutes";
        return (Some(false), format!("NOTHING RUNS THIS BY ITSELF: {auto}"));
    };
    if let Err(why) = is_on {
        let said = format!("WHETHER THIS RUNS BY ITSELF CANNOT BE TOLD: {why}");
        return (None, said);
    }
    let now = now_ms();
    let ago = last.and_then(parse_iso_ms_utc).map(|at| now as i64 - at);
    if ago.is_some_and(|ago| (0..=RECENT).contains(&ago)) {
        let ago = age(last, now);
        return (
            Some(true),
            format!("runs by itself every 2 minutes, last {ago}"),
        );
    }
    let since = last.map_or("YET".to_string(), |last| format!("SINCE {last}"));
    let why = fenced(&format!(
        "journalctl --user -n 20 -u {}.service",
        timer.name
    ));
    let said = format!(
        "THE TIMER IS ON, BUT NO FULL RUN SAVED A WORKTREE {since}: {why} says why. For 2 \
         minutes after the computer slept, or the timer was switched on, that is normal"
    );
    (Some(false), said)
}

/// The timers whose store is not there: of a project that was moved or deleted, or on
/// a disk that is not attached.
pub(crate) fn strays() -> Vec<String> {
    let entries = units().and_then(|dir| std::fs::read_dir(dir).ok());
    let files = entries.into_iter().flatten().flatten();
    let files = files.filter(|file| file.file_name().to_string_lossy().starts_with(PREFIX));
    let store = |file: std::fs::DirEntry| match read(&file.path()) {
        Ok(Unit::Ours(text)) => Some(text.lines().nth(1)?.strip_prefix(STORE_LINE)?.to_string()),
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
