//! Read isolation and a deliberately constrained interpreter for printed advice.
//! Never pass product output to a shell: even a historical regression must stay
//! inside the particular temporary world the test owns.

use super::actions::{Owner, git_works, kept};
use super::worlds::{Entry, World, run, snapshot};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Every owned-world path, type, permission bits, regular-file bytes and link
/// target. No symlink is followed and no timestamp (including atime) is read.
/// The sole exception is a regular historical stat cache table: reclaim's
/// checks retain cache bookkeeping by the documented contract (docs/CLI.md,
/// "Workspace status and historical stat hints"; docs/STORE-FORMAT.md, §2).
/// Its producer names it `stat-r2-` + 32 lowercase hex digits + `.bin`.
/// Directories, links, special files and all lock files remain visible.
pub fn read_state(w: &World) -> Result<BTreeMap<PathBuf, Entry>, String> {
    fn walk(path: &Path, cache: &Path, out: &mut BTreeMap<PathBuf, Entry>) -> std::io::Result<()> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let historical_table = path.parent() == Some(cache)
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.strip_prefix("stat-r2-")
                        .and_then(|name| name.strip_suffix(".bin"))
                        .is_some_and(|hash| {
                            hash.len() == 32
                                && hash
                                    .bytes()
                                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                        })
                });
        if meta.is_file() && historical_table {
            return Ok(());
        }
        let mode = meta.mode() & 0o7777;
        let value = if meta.file_type().is_symlink() {
            Entry::Symlink(fs::read_link(path)?)
        } else if meta.is_dir() {
            Entry::Directory(mode)
        } else if meta.is_file() {
            Entry::File(mode, fs::read(path)?)
        } else {
            Entry::Other(meta.mode())
        };
        out.insert(path.to_path_buf(), value);
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                walk(&entry?.path(), cache, out)?;
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(&w.base, &w.project.join(".checkpoints/cache"), &mut out).map_err(|e| e.to_string())?;
    Ok(out)
}

pub fn locks(w: &World) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(w.common.join("worktrees")) {
        for entry in entries.flatten() {
            let path = entry.path().join("locked");
            if let Ok(reason) = fs::read_to_string(&path) {
                if reason.trim().starts_with("ckpt ") {
                    out.push((path, reason.trim().to_owned()));
                }
            }
        }
    }
    out.sort();
    out
}

fn words(command: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut escape = false;
    let mut started = false;
    for c in command.chars() {
        if escape {
            word.push(c);
            escape = false;
            started = true;
            continue;
        }
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            } else {
                word.push(c);
            }
            continue;
        }
        if c == '\\' {
            escape = true;
            started = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if matches!(c, '$' | '`') {
                return Err("shell expansion in advice".into());
            } else {
                word.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                started = true;
            }
            '$' | '`' | ';' | '|' | '<' | '>' | '\n' | '\r' | '*' | '?' => {
                return Err("unsupported shell syntax in advice".into());
            }
            c if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            _ => {
                word.push(c);
                started = true;
            }
        }
    }
    if escape || quote.is_some() {
        return Err("unterminated quoting in advice".into());
    }
    if started {
        out.push(word);
    }
    Ok(out)
}

/// Both lexical traversal and symlink traversal must stay in this world.
fn owned(w: &World, value: &str) -> bool {
    let path = Path::new(value);
    if !path.is_absolute()
        || path.components().any(|c| matches!(c, Component::ParentDir))
        || !path.starts_with(&w.base)
    {
        return false;
    }
    let mut ancestor = path;
    loop {
        if fs::symlink_metadata(ancestor).is_ok_and(|m| m.file_type().is_symlink()) {
            // Refuse dangling symlinks too: canonicalize alone would fall
            // back to their parent and could allow a copy through the link.
            return fs::canonicalize(ancestor).is_ok_and(|p| p.starts_with(&w.base));
        }
        if let Ok(resolved) = fs::canonicalize(ancestor) {
            return resolved.starts_with(&w.base);
        }
        let Some(parent) = ancestor.parent() else {
            return false;
        };
        ancestor = parent;
    }
}

fn execute(w: &World, line: &str) -> Result<(), String> {
    let words = words(line)?;
    // Validate the whole command BEFORE executing even its first component.
    for token in &words {
        let refname = token.starts_with("refs/")
            && !token.contains("..")
            && !token.contains('@')
            && !token.contains('\\');
        if token.contains('/') && !refname && !owned(w, token) {
            return Err(format!("advice names path outside owned world: {token}"));
        }
        if token.contains('&') && token != "&&" {
            return Err("unsupported shell control operator".into());
        }
    }
    let segments: Vec<_> = words.split(|s| s == "&&").collect();
    for segment in &segments {
        let Some(program) = segment.first().map(String::as_str) else {
            return Err("empty advice command".into());
        };
        match program {
            "rm" | "rmdir" => {
                let mut paths = 0;
                for arg in &segment[1..] {
                    if arg.starts_with('-') {
                        if !matches!(arg.as_str(), "--" | "-f" | "-r" | "-rf" | "-fr") {
                            return Err("unsupported removal option".into());
                        }
                    } else if owned(w, arg) {
                        paths += 1;
                    } else {
                        return Err("relative advice removal path".into());
                    }
                }
                if paths == 0 {
                    return Err("advice removal has no path".into());
                }
            }
            "mv" | "cp" => {
                if segment.len() != 3 || !segment[1..].iter().all(|s| owned(w, s)) {
                    return Err("unsupported advice move/copy".into());
                }
            }
            "[" => {
                if segment.len() != 5
                    || segment[1] != "!"
                    || segment[2] != "-e"
                    || !owned(w, &segment[3])
                    || segment[4] != "]"
                {
                    return Err("unsupported advice guard".into());
                }
            }
            "git" => {
                if segment.len() < 5 || segment[1] != "-C" || !owned(w, &segment[2]) {
                    return Err("advice git must name an owned -C directory".into());
                }
                let args = &segment[3..];
                if !matches!(
                    args[0].as_str(),
                    "worktree" | "update-ref" | "read-tree" | "switch" | "reset"
                ) {
                    return Err("unsupported git advice verb".into());
                }
                if args
                    .iter()
                    .any(|a| a == "--exec" || a.starts_with("--upload-pack"))
                {
                    return Err("external command in git advice".into());
                }
            }
            _ => return Err(format!("unsupported advice program: {program}")),
        }
    }
    for segment in segments {
        if segment[0] == "[" {
            if Path::new(&segment[3]).exists() {
                break;
            }
            continue;
        }
        let mut command = Command::new(&segment[0]);
        command.args(&segment[1..]).current_dir(&w.project);
        w.sanitize(&mut command);
        let out = run(command);
        if out.code != 0 {
            break;
        } // `&&` short circuits, just as printed.
    }
    Ok(())
}

pub fn advice(w: &World, owner: &Owner, said: &[String]) -> Vec<String> {
    let mut commands = Vec::new();
    for text in said {
        for (n, span) in text.split('`').enumerate() {
            if n % 2 == 1
                && span.contains('/')
                && matches!(
                    span.split_whitespace().next(),
                    Some("rm" | "rmdir" | "mv" | "cp" | "git" | "[")
                )
            {
                commands.push(span.trim().to_owned());
            }
        }
    }
    let mut broken = Vec::new();
    for command in commands {
        let worked = git_works(w);
        let head = worked.then(|| w.git(&w.target, &["rev-parse", "HEAD"]).text);
        let index = worked.then(|| w.git(&w.target, &["ls-files", "--stage"]).text);
        let tree = w.target.is_dir().then(|| snapshot(&w.target));
        let files = owner
            .files
            .iter()
            .map(|(p, _)| (p.clone(), fs::read(p).ok()))
            .collect::<Vec<_>>();
        if let Err(err) = execute(w, &command) {
            broken.push(format!(
                "R6 refused unsafe/unrecognized printed advice `{command}`: {err}"
            ));
            continue;
        }
        broken.extend(
            kept(w, owner)
                .into_iter()
                .map(|b| format!("R6 after `{command}`: {b}")),
        );
        if files.iter().any(|(p, bytes)| &fs::read(p).ok() != bytes) {
            broken.push(format!(
                "R6 printed advice changed owner's files: `{command}`"
            ));
        }
        if tree.is_some() && Some(snapshot(&w.target)) != tree {
            broken.push(format!(
                "R6 printed advice changed existing target contents: `{command}`"
            ));
        }
        if worked
            && (!git_works(w)
                || Some(w.git(&w.target, &["rev-parse", "HEAD"]).text) != head
                || Some(w.git(&w.target, &["ls-files", "--stage"]).text) != index)
        {
            broken.push(format!(
                "R6 printed advice changed working git HEAD/index: `{command}`"
            ));
        }
    }
    broken
}
