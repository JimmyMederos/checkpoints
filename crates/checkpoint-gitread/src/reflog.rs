//! Reflogs: `logs/HEAD` and `logs/refs/**`.

use checkpoint_fs::backend::EntryKind;

use crate::budget::Budget;
use crate::error::{ct, CannotTell, Reason, Result};
use crate::fsio::Dir;
use crate::hash::Oid;
use crate::refs::valid_refname;
use crate::retained::{Buffer, Retained};

/// One reflog line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflogEntry {
    pub old: Oid,
    pub new: Oid,
    /// The identity (`Name <email>`).
    pub who: String,
    /// Seconds since the epoch.
    pub time: i64,
    /// The timezone as written (`+0200`).
    pub tz: String,
    pub message: String,
}

fn bad(name: &str, line: usize, why: &str) -> CannotTell {
    CannotTell::new(
        Reason::BadReflog,
        format!("reflog {name}, line {line}: {why}"),
    )
}

/// Parse a reflog file, oldest entry first (file order).
pub(crate) fn parse_reflog(
    name: &str,
    bytes: &[u8],
    budget: &Budget,
) -> Result<Retained<Vec<ReflogEntry>>> {
    let mut output = budget.output();
    let mut out = Buffer::new(budget);
    let mut rest = bytes;
    let mut n = 0usize;
    while !rest.is_empty() {
        n += 1;
        if n.is_multiple_of(4096) {
            budget.tick()?;
        }
        let (line, tail) = match rest.iter().position(|b| *b == b'\n') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, &rest[rest.len()..]),
        };
        rest = tail;
        if line.len() < 83 || line[40] != b' ' || line[81] != b' ' {
            return Err(bad(name, n, "too short or misplaced separators"));
        }
        let old = Oid::from_hex(&line[..40]).ok_or_else(|| bad(name, n, "bad old id"))?;
        let new = Oid::from_hex(&line[41..81]).ok_or_else(|| bad(name, n, "bad new id"))?;
        let after = &line[82..];
        let (ident, msg) = match after.iter().position(|b| *b == b'\t') {
            Some(i) => (&after[..i], &after[i + 1..]),
            None => (after, &after[after.len()..]),
        };
        let gt = ident
            .iter()
            .rposition(|b| *b == b'>')
            .ok_or_else(|| bad(name, n, "no email"))?;
        let tail = std::str::from_utf8(&ident[gt + 1..]).map_err(|_| bad(name, n, "timestamp"))?;
        let mut it = tail.trim_start_matches(' ').splitn(2, ' ');
        let time: i64 = it
            .next()
            .and_then(|t| t.parse().ok())
            .ok_or_else(|| bad(name, n, "bad timestamp"))?;
        let tz = it.next().unwrap_or("");
        let tzb = tz.as_bytes();
        if tzb.len() != 5
            || !matches!(tzb[0], b'+' | b'-')
            || !tzb[1..].iter().all(u8::is_ascii_digit)
        {
            return Err(bad(name, n, "bad timezone"));
        }
        if out.len() as u64 >= budget.limits.max_commits {
            return ct(Reason::BudgetCount, format!("reflog {name} is too long"));
        }
        out.push(ReflogEntry {
            old,
            new,
            who: output.lossy(&ident[..=gt])?,
            time,
            tz: output.string(tz)?,
            message: output.lossy(msg)?,
        })?;
    }
    let out = output.absorb(out.finish());
    Ok(output.finish(out))
}

/// Read `logs/<name>` under `dir`. `None` = no reflog.
pub(crate) fn read_reflog(
    dir: &Dir,
    name: &str,
    budget: &Budget,
) -> Result<Option<Retained<Vec<ReflogEntry>>>> {
    let path = budget.text(&["logs/", name])?;
    let Some(b) = dir.read(&path, 1 << 30, budget)? else {
        return Ok(None);
    };
    parse_reflog(name, &b, budget).map(Some)
}

/// The names (`refs/heads/x`) that have a reflog under `dir/logs/refs`.
pub(crate) fn reflog_names(dir: &Dir, budget: &Budget) -> Result<Retained<Vec<String>>> {
    let mut output = budget.output();
    let mut out = Buffer::new(budget);
    let Some(logs) = dir.sub_path("logs/refs")? else {
        return Ok(output.finish(Vec::<String>::new()));
    };
    let mut stack = Buffer::new(budget);
    stack.push((budget.text(&["refs/"])?, logs))?;
    while let Some((pre, d)) = stack.pop() {
        budget.tick()?;
        for e in d.list_here(budget.limits.max_refs, &pre)? {
            let Some(n) = e.name.to_str() else {
                return ct(Reason::BadReflog, "a non-UTF-8 reflog name");
            };
            if n.ends_with(".lock") {
                continue;
            }
            let full = budget.text(&[&pre, n])?;
            match e.kind {
                EntryKind::Dir => {
                    if let Some(sub) = d.sub(n)? {
                        stack.push((budget.text(&[&full, "/"])?, sub))?;
                    }
                }
                EntryKind::File => {
                    if !valid_refname(&full) {
                        return ct(
                            Reason::BadReflog,
                            format!("a reflog for the bad ref name {full:?}"),
                        );
                    }
                    if out.len() as u64 >= budget.limits.max_refs {
                        return ct(Reason::BudgetCount, "too many reflogs");
                    }
                    out.push(output.absorb(full))?;
                }
                _ => {
                    return ct(
                        Reason::BadReflog,
                        format!("{full} is a symlink or special file"),
                    )
                }
            }
        }
    }
    out.as_mut_slice().sort_unstable();
    let out = output.absorb(out.finish());
    Ok(output.finish(out))
}

#[cfg(test)]
#[path = "../tests/unit/reflog_memory.rs"]
mod tests;
