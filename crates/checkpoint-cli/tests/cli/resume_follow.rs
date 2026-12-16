//! The resume matrix's R6 helpers, shared by `ws_new_matrix.rs` and
//! `ws_restore_matrix.rs`: every command ckpt prints, found and followed as
//! printed, and a bounded run of ckpt (R5: never hang).
#![allow(dead_code)]

use std::path::Path;
use std::process::Command;

use crate::matrix::{git_works, owner_kept, Git, Owner};

const SHELL_HEADS: &[&str] = if cfg!(windows) {
    &["Remove-Item", "Move-Item", "git"]
} else {
    &["rm", "rmdir", "mv", "git", "[", "cp"]
};

/// A shell that runs `command` as the owner who pastes it does.
fn shell(command: &str) -> Command {
    if cfg!(windows) {
        let ckpt = env!("CARGO_BIN_EXE_ckpt").replace('\'', "''");
        let command = match command.strip_prefix("ckpt ") {
            Some(rest) => format!("& '{ckpt}' {rest}"),
            None => command.to_string(),
        };
        let mut shell = Command::new("powershell");
        shell
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!("{command}; exit $LASTEXITCODE"));
        shell
    } else {
        let mut shell = Command::new("sh");
        shell.arg("-c").arg(command);
        shell
    }
}

/// The shell commands in backticks that name a path (`rm -- '/x'`,
/// `git -C '/p' …`), as printed. Mentions such as `git worktree add` name
/// none and are not commands to follow.
pub fn printed_commands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else {
            break;
        };
        let span = after[..close].trim();
        rest = &after[close + 1..];
        let head = span.split_whitespace().next().unwrap_or("");
        let names_a_path = span.contains(std::path::MAIN_SEPARATOR);
        if names_a_path && SHELL_HEADS.contains(&head) {
            out.push(span.to_string());
        }
    }
    out
}

/// GAP (review-scratch): the strings of every JSON `"commands": [...]`
/// array in `text`, which `printed_commands` (backticks only) never sees.
pub fn json_commands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("\"commands\"") {
        rest = &rest[at + 10..];
        let body = rest.trim_start().trim_start_matches(':').trim_start();
        if !body.starts_with('[') {
            continue;
        }
        let mut chars = body[1..].chars();
        let mut cur: Option<String> = None;
        while let Some(c) = chars.next() {
            if let Some(s) = cur.as_mut() {
                match c {
                    '\\' => match chars.next() {
                        Some('n') => s.push('\n'),
                        Some('t') => s.push('\t'),
                        Some(o) => s.push(o),
                        None => break,
                    },
                    '"' => out.push(cur.take().unwrap()),
                    o => s.push(o),
                }
            } else if c == ']' {
                break;
            } else if c == '"' {
                cur = Some(String::new());
            }
        }
    }
    out
}

/// GAP (review-scratch): the `ckpt ...` commands printed in backticks
/// that an owner would run as printed (no `<placeholder>`), minus the ones
/// whose point is to delete (`reclaim`).
pub fn printed_ckpt_commands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else {
            break;
        };
        let span = after[..close].trim();
        rest = &after[close + 1..];
        if span.starts_with("ckpt ws ")
            && !span.contains('<')
            && !span.contains(" reclaim ")
            && span.split_whitespace().count() >= 4
        {
            out.push(span.to_string());
        }
    }
    out
}

/// R6: follow each printed command as printed (the owner did), from the
/// project; return what broke.
pub fn follow(
    git: Git,
    proj: &Path,
    tree: &Path,
    owner: &Owner,
    said: &[String],
    cell: &str,
) -> Vec<String> {
    let mut commands: Vec<String> = said.iter().flat_map(|s| printed_commands(s)).collect();
    // GAP: commands ckpt prints in JSON `commands` arrays are followed too.
    commands.extend(said.iter().flat_map(|s| json_commands(s)));
    commands.sort();
    commands.dedup();
    if commands.is_empty() {
        return Vec::new();
    }
    let worked = git_works(git, tree);
    let head = worked.then(|| git(tree, &["rev-parse", "HEAD"]).1);
    let index = worked.then(|| git(tree, &["ls-files", "-s"]).1);
    for command in &commands {
        eprintln!("{cell}: following `{command}`");
        let _ = shell(command).current_dir(proj).output();
    }
    let mut broken = owner_kept(git, proj, owner, cell);
    for b in &mut broken {
        b.push_str(&format!(" (after following {commands:?})"));
    }
    if worked {
        if !git_works(git, tree) {
            broken.push(format!(
                "{cell}: R6 following {commands:?} broke git in {}",
                tree.display()
            ));
        } else if Some(git(tree, &["rev-parse", "HEAD"]).1) != head
            || Some(git(tree, &["ls-files", "-s"]).1) != index
        {
            broken.push(format!(
                "{cell}: R6 following {commands:?} changed HEAD or the index of {}",
                tree.display()
            ));
        }
    }
    broken
}

/// Run `command` (a prepared ckpt), killed and failed after `limit` (R5:
/// never hang).
pub fn bounded(mut command: Command, limit: std::time::Duration) -> (i32, String) {
    use std::io::Read;
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ckpt");
    let mut out_pipe = child.stdout.take().unwrap();
    let mut err_pipe = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut t = Vec::new();
        let _ = out_pipe.read_to_end(&mut t);
        t
    });
    let err = std::thread::spawn(move || {
        let mut t = Vec::new();
        let _ = err_pipe.read_to_end(&mut t);
        t
    });
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return (-9, format!("HUNG: killed after {limit:?}"));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.join().unwrap_or_default()),
        String::from_utf8_lossy(&err.join().unwrap_or_default())
    );
    (status.code().unwrap_or(-1), text)
}

/// GAP R6+: every `ckpt ...` command printed in backticks (no placeholder,
/// no reclaim), followed as printed: none is a usage error or hangs.
pub fn follow_ckpt(
    run: &dyn Fn(&[&str]) -> (i32, String),
    said: &[String],
    cell: &str,
) -> Vec<String> {
    let mut commands: Vec<String> = said.iter().flat_map(|s| printed_ckpt_commands(s)).collect();
    commands.sort();
    commands.dedup();
    let mut broken = Vec::new();
    for command in &commands {
        let (code, out) = if cfg!(windows) {
            bounded(shell(command), std::time::Duration::from_secs(60))
        } else {
            let words: Vec<&str> = command.split_whitespace().skip(1).collect();
            run(&words)
        };
        eprintln!("{cell}: following `{command}`: {code}");
        if code == -9 {
            broken.push(format!("{cell}: R6+ following `{command}` hung"));
        } else if out.contains("[cli/") {
            broken.push(format!(
                "{cell}: R6+ the printed `{command}` is not a command ckpt takes: {}",
                out.lines().next().unwrap_or("")
            ));
        }
    }
    broken
}
