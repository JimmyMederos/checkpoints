//! Line-oriented cleanup on a terminal. Numbering belongs to one snapshot.
//! Only the selection IDs cross the boundary into the normal apply path.

use super::*;
use crate::emit::bytes;
use checkpoint_workspace::activity::age;
use std::io::{self, BufRead};

mod table;
#[cfg(test)]
mod tests;

pub(super) fn run(
    parsed: &ParsedArgs,
    paths: &[String],
    mut opts: Options,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<i32, CliError> {
    let color = std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").is_ok_and(|term| !term.is_empty() && term != "dumb");
    let mut picks = parsed.flag("pick");
    loop {
        writeln!(out, "Scanning linked worktrees...")?;
        out.flush()?;
        let plan = scan(paths, opts, out)?.with_context(parsed)?;
        let mut screen = Screen::new(&plan, color);
        screen.output_only = opts.output_only || opts.archive_output;
        screen.archive_output = opts.archive_output;
        if let Some(ids) = picks.take() {
            screen.preselect(ids)?;
            writeln!(
                out,
                "{} marked for review. No changes made.",
                screen.selected.len()
            )?;
        }
        match screen.browse(paths, opts, input, out)? {
            Next::Quit => return Ok(if plan.incomplete() { 3 } else { 0 }),
            Next::Refresh => writeln!(out, "Refreshing. Selections cleared.")?,
            Next::Apply { ids, handoff } => {
                // The user can spend hours at the prompt. Rebuild the plan
                // after confirmation, just as a separate apply invocation does.
                drop(plan);
                opts.handoff = handoff;
                writeln!(out, "Rechecking the selection...")?;
                out.flush()?;
                let fresh = scan(paths, opts, out)?.with_context(parsed)?;
                return execute(parsed, out, &fresh, &ids, opts, Approval::Selection);
            }
        }
    }
}

fn scan(paths: &[String], opts: Options, out: &mut impl Write) -> Result<Plan, CliError> {
    let mut next = 0;
    Plan::scan_progress(paths, opts, false, |done, total| {
        if total > PAGE && (done >= next || done == total) {
            writeln!(out, "  Inspected {done} of {total} worktrees")?;
            out.flush()?;
            next = done + (total / 20).max(5);
        }
        Ok(())
    })
}

#[derive(Debug, PartialEq)]
enum Next {
    Quit,
    Refresh,
    Apply { ids: Vec<String>, handoff: bool },
}

/// An EOF, including a partial final line, is never an answer.
fn ask(input: &mut impl BufRead, out: &mut impl Write, prompt: &str) -> io::Result<Option<String>> {
    write!(out, "{prompt}")?;
    out.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(line.ends_with('\n').then(|| line.trim().to_owned()))
}

const PAGE: usize = 10;

struct Screen<'a> {
    plan: &'a Plan,
    order: Vec<usize>,
    sort: &'static str,
    hints: Vec<(u64, String)>,
    page: usize,
    selected: BTreeSet<usize>,
    color: bool,
    output_only: bool,
    archive_output: bool,
}

impl<'a> Screen<'a> {
    fn new(plan: &'a Plan, color: bool) -> Self {
        Self {
            plan,
            order: (0..plan.rows.len()).collect(),
            sort: "ready",
            hints: Vec::new(),
            page: 0,
            selected: BTreeSet::new(),
            color,
            output_only: false,
            archive_output: false,
        }
    }

    fn preselect(&mut self, ids: &str) -> Result<(), CliError> {
        let mut selected = BTreeSet::new();
        for id in ids.split(',') {
            if !selected.insert(selection_index(self.plan, id)?) {
                return Err(error("cli/usage", "--pick needs distinct IDs"));
            }
        }
        self.selected = selected;
        Ok(())
    }

    fn index(&self, token: &str) -> Option<usize> {
        let n = token.parse::<usize>().ok()?.checked_sub(1)?;
        (n < self.plan.rows.len()).then_some(n)
    }

    fn browse(
        &mut self,
        paths: &[String],
        opts: Options,
        input: &mut impl BufRead,
        out: &mut impl Write,
    ) -> Result<Next, CliError> {
        self.show(opts, out)?;
        loop {
            let Some(line) = ask(input, out, "cleanup > ")? else {
                return Ok(Next::Quit);
            };
            match line.as_str() {
                "q" | "quit" => return Ok(Next::Quit),
                "r" => return Ok(Next::Refresh),
                "b" => {
                    writeln!(out, "Scanning registered external builds (review only)...")?;
                    out.flush()?;
                    let section = builds::live(opts)?;
                    let mut lines = Vec::new();
                    builds::dashboard(&section, &mut lines, true);
                    for line in lines {
                        writeln!(out, "{line}")?;
                    }
                    writeln!(out, "Press Enter for the worktree list.")?;
                    continue;
                }
                cmd if cmd == "h" || cmd.starts_with("h ") => {
                    let mut history = Plan::scan(paths, opts, true)?;
                    if let Some(query) = cmd.strip_prefix("h ") {
                        history.filter_history(query);
                    }
                    for line in view::report(&history, opts, true).1 {
                        writeln!(out, "{line}")?;
                    }
                    writeln!(out, "\nPress Enter for the list.")?;
                    continue;
                }
                "n" if (self.page + 1) * PAGE < self.order.len() => self.page += 1,
                "p" if self.page > 0 => self.page -= 1,
                "n" | "p" => {
                    writeln!(out, "No more pages in that direction.")?;
                    continue;
                }
                "triage" => {
                    if self.hints.is_empty() {
                        self.hints = review::order(self.plan, opts);
                    }
                    if self.hints.len() == self.order.len() {
                        self.order.sort_by_key(|&i| self.hints[i].0);
                        self.sort = "triage";
                        self.page = 0;
                    }
                }
                "space" | "idle" | "ready" | "merged" => {
                    self.sort_by(&line);
                    self.page = 0;
                }
                "s page" if self.sort == "merged" => {
                    self.selected.extend(
                        self.order
                            .iter()
                            .copied()
                            .skip(self.page * PAGE)
                            .take(PAGE)
                            .filter(|&i| self.plan.rows[i].merged_handoff()),
                    );
                }
                "batch" if !self.output_only => {
                    if !self.selected.is_empty() {
                        writeln!(out, "Clear your selection with x before using batch.")?;
                        continue;
                    }
                    self.selected = batch::indices(self.plan).collect();
                    if self.selected.is_empty() {
                        writeln!(out, "No clean, merged trees without exclusions to review.")?;
                        continue;
                    }
                    self.order.sort_by_key(|i| !self.selected.contains(i));
                    self.sort = "batch";
                    self.page = 0;
                    writeln!(out, "Marked {} clean, merged trees without exclusions. Review every path with a.", self.selected.len())?;
                }
                "suggest" => {
                    if !self.selected.is_empty() {
                        writeln!(out, "Clear your selection with x before using suggestions.")?;
                        continue;
                    }
                    self.selected = self
                        .order
                        .iter()
                        .copied()
                        .filter(|&i| self.plan.rows[i].recommended())
                        .collect();
                    if self.selected.is_empty() {
                        writeln!(
                            out,
                            "No released trees with measured output and no work to review."
                        )?;
                        continue;
                    }
                    self.order.sort_by_key(|i| !self.selected.contains(i));
                    self.sort = "suggest";
                    self.page = 0;
                }
                "x" => self.selected.clear(),
                "a" => {
                    if self.selected.is_empty() {
                        writeln!(out, "Select rows first with s followed by their numbers.")?;
                        continue;
                    }
                    if let Some(next) = self.review(input, out)? {
                        return Ok(next);
                    }
                    writeln!(out, "Cancelled. Nothing changed.")?;
                }
                "" | "list" | "?" => {}
                _ => {
                    if let Some(numbers) = line.strip_prefix("s ") {
                        if let Err(why) = self.toggle(numbers) {
                            writeln!(out, "{why} Selection unchanged.")?;
                            continue;
                        }
                    } else if let Some(index) = self.index(&line) {
                        self.details(index, out)?;
                        writeln!(out, "\nPress Enter for the list.")?;
                        continue;
                    } else {
                        writeln!(
                            out,
                            "Enter a row number to inspect it, ? for the list or q to quit."
                        )?;
                        continue;
                    }
                }
            }
            self.show(opts, out)?;
        }
    }

    /// Check a whole input line before changing even one check mark.
    fn toggle(&mut self, text: &str) -> Result<(), String> {
        let mut changes = BTreeSet::new();
        for token in text
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
        {
            let Some(i) = self.index(token) else {
                return Err("Unknown row number.".into());
            };
            let row = &self.plan.rows[i];
            if row.selection.is_none() {
                return Err(format!(
                    "Row {} is blocked. Enter {} for details.",
                    i + 1,
                    i + 1
                ));
            }
            if !changes.insert(i) {
                return Err(format!("Row {} was listed twice.", i + 1));
            }
        }
        if changes.is_empty() {
            return Err("Choose one or more row numbers.".into());
        }
        for i in changes {
            if !self.selected.remove(&i) {
                self.selected.insert(i);
            }
        }
        Ok(())
    }

    fn details(&self, index: usize, out: &mut impl Write) -> io::Result<()> {
        let row = &self.plan.rows[index];
        let repo = &self.plan.projects[row.project];
        writeln!(
            out,
            "\n#{}  Project {:?}  ·  {}",
            index + 1,
            repo.project.dir,
            row.ownership
        )?;
        let mut lines = Vec::new();
        view::details(row, &mut lines, self.output_only);
        for line in lines {
            writeln!(out, "{}", line.trim_start_matches('\n'))?;
        }
        if let Some(record) = &row.record {
            writeln!(
                out,
                "    Workspace {}  ·  {}",
                record.workspace_id, record.state
            )?;
        }
        if let Some(f) = &row.facts {
            for (kind, path) in &f.changes.paths {
                writeln!(out, "    {kind}  {path:?}")?;
            }
            if f.changes.partial {
                writeln!(
                    out,
                    "    Additional local changes may be missing from this list."
                )?;
            }
        }
        for why in &row.reasons {
            if why.code == "cleanup/handoff-required" && row.selection.is_some() {
                continue;
            }
            writeln!(out, "    [{}] {}", why.code, why.message.escape_debug())?;
        }
        if self.archive_output && row.selection.is_some() {
            if let Some(base) = archive::directory(&repo.project) {
                writeln!(out, "    Private archive  ·  {base:?}")?;
            }
        }
        if !self.output_only && !repo.store_exists && row.selection.is_some() {
            writeln!(
                out,
                "    First use also creates a private store and saves the main project."
            )?;
        }
        Ok(())
    }

    fn review(&self, input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Option<Next>> {
        writeln!(out, "\nREVIEW  ·  {} selected", self.selected.len())?;
        let mut ids = Vec::new();
        let mut owners = Vec::new();
        for &i in &self.selected {
            let row = &self.plan.rows[i];
            let Some(id) = &row.selection else {
                return Ok(None);
            };
            ids.push(id.clone());
            if row.handoff() {
                owners.push((i + 1).to_string());
            }
            self.details(i, out)?;
        }
        self.selection_totals(out)?;
        if self.archive_output {
            writeln!(out, "Stop all writers first. Verify private gzip copies, then remove only the listed executables. Worktrees stay in place.")?;
        } else {
            if self.output_only {
                writeln!(
                    out,
                    "Stop all writers first. Worktrees stay in place. No rescue or quarantine."
                )?;
            } else {
                writeln!(
                    out,
                    "Stop all writers first. Quarantine saves and verifies the included files."
                )?;
            }
            writeln!(
                out,
                "Excluded output is DELETED IMMEDIATELY without a rescue."
            )?;
        }
        if !self.output_only {
            writeln!(
                out,
                "The rest stays in quarantine for at least 24h, until a separate purge."
            )?;
        }
        let handoff = !owners.is_empty();
        if handoff {
            writeln!(
                out,
                "Owner handoff required for {} {}.",
                if owners.len() == 1 { "row" } else { "rows" },
                owners.join(", ")
            )?;
            match ask(
                input,
                out,
                "Type handoff if you control these trees and all work has stopped > ",
            )? {
                Some(answer) if answer == "handoff" => {}
                Some(_) => return Ok(None),
                None => return Ok(Some(Next::Quit)),
            }
        }
        Ok(
            match ask(
                input,
                out,
                if self.archive_output {
                    "Type yes to archive the listed files and remove originals or press Enter to cancel > "
                } else if self.output_only {
                    "Type yes to delete the listed output in place or press Enter to cancel > "
                } else {
                    "Type yes to quarantine these exact trees or press Enter to cancel > "
                },
            )? {
                Some(answer) if answer == "yes" => Some(Next::Apply { ids, handoff }),
                Some(_) => None,
                None => Some(Next::Quit),
            },
        )
    }
}
