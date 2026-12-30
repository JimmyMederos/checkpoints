//! A compact page uses stable row numbers. Only details and review show
//! complete paths. No cursor movement or terminal mode changes.
use super::*;
use std::cmp::Reverse;

impl Screen<'_> {
    pub(super) fn sort_by(&mut self, order: &str) {
        let rows = &self.plan.rows;
        self.sort = match order {
            "space" => {
                self.order.sort_unstable_by_key(|&i| {
                    (
                        Reverse(rows[i].facts.as_ref().map(|f| f.allocated_bytes)),
                        i,
                    )
                });
                "space"
            }
            "merged" => {
                self.order
                    .sort_unstable_by_key(|&i| (!rows[i].merged_handoff(), i));
                "merged"
            }
            "idle" => {
                self.order
                    .sort_unstable_by_key(|&i| (Reverse(rows[i].idle), i));
                "idle"
            }
            _ => {
                self.order.sort_unstable();
                "ready"
            }
        };
    }

    fn style(&self, code: &str, label: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{label}\x1b[0m")
        } else {
            label.into()
        }
    }

    pub(super) fn show(&self, opts: Options, out: &mut impl Write) -> io::Result<()> {
        let mut total = view::Totals::default();
        let mut peak = 0;
        for row in &self.plan.rows {
            if let Some(f) = &row.facts {
                total.add(row, f);
                peak = peak.max(if self.archive_output {
                    row.archive_bytes()
                } else {
                    f.output_bytes
                });
            }
        }
        writeln!(
            out,
            "\n{}   {} measured   {} on disk   {} {}",
            self.style("1", "WORKTREE CLEANUP"),
            total.measured,
            bytes(total.allocated as f64),
            bytes(if self.archive_output {
                total.custom
            } else {
                total.output
            } as f64),
            if self.archive_output {
                "custom exclusions"
            } else {
                "detected output"
            }
        )?;
        let count = |verdict| {
            self.plan
                .rows
                .iter()
                .filter(|r| r.verdict() == verdict)
                .count()
        };
        writeln!(
            out,
            "{} released   {} need handoff   Minimum idle {}",
            count("candidate"),
            count("handoff_required"),
            age(opts.idle)
        )?;
        if !self.output_only && total.later > 0 {
            writeln!(
                out,
                "All selectable trees   {} to save   Up to {} after separate purge",
                bytes(total.rescue as f64),
                bytes(total.later as f64)
            )?;
        }
        let merged = self.plan.rows.iter().filter(|r| r.merged_handoff()).count();
        if merged > 0 {
            writeln!(
                out,
                "merged   Show {merged} clean handoffs in the main checkout's history first"
            )?;
            if self.sort == "merged" {
                writeln!(
                    out,
                    "s page   Mark only visible Merged rows for owner review"
                )?;
            }
        }
        if self.archive_output {
            writeln!(out, "ARCHIVE   {} eligible before compression. Verify gzip copies, then remove originals.", bytes(total.archive as f64))?;
        } else if self.output_only {
            writeln!(
                out,
                "OUTPUT ONLY   Keep each worktree. No rescue or quarantine."
            )?;
        }
        if !self.archive_output && total.custom != 0 {
            writeln!(
                out,
                "{} in custom exclusions kept. Try --archive-output for artifact review.",
                bytes(total.custom as f64)
            )?;
        }
        let suggested = self.plan.rows.iter().filter(|r| r.recommended()).count();
        if suggested > 0 {
            writeln!(
                out,
                "suggest marks {suggested} released with output and no work to review."
            )?;
        }
        if self.plan.rows.len() > PAGE {
            for (code, count) in self.plan.blockers().into_iter().take(3) {
                writeln!(out, "  {count:>4} blocked by {code}")?;
            }
        }
        if self.plan.incomplete() {
            writeln!(out, "Incomplete scan. Unknown trees cannot be selected.")?;
        }
        for (path, why) in &self.plan.unavailable {
            writeln!(out, "Unavailable {path:?}  {why:?}")?;
        }
        for repo in &self.plan.projects {
            for why in &repo.errors {
                writeln!(out, "Check {:?}  {why:?}", repo.project.dir)?;
            }
        }
        if self.order.is_empty() {
            writeln!(out, "No linked worktrees to show. Use h for saved history.")?;
        } else {
            let header = format!(
                "{:>4}     {:<20} {:>9} {:>9}        {:>5}  DECISION",
                "#", "PROJECT/WORKTREE", "ON DISK", "OUTPUT", "IDLE"
            );
            writeln!(out, "\n{}", self.style("1", &header))?;
            for &i in self.order.iter().skip(self.page * PAGE).take(PAGE) {
                let row = &self.plan.rows[i];
                let label = self.label(row);
                let (color, verdict) = decision(row);
                let mark = if self.selected.contains(&i) {
                    self.style("1;36", "[x]")
                } else if row.selection.is_some() {
                    "[ ]".into()
                } else {
                    " - ".into()
                };
                let (size, output, bar) = match &row.facts {
                    Some(f) => {
                        let output = if self.archive_output {
                            row.archive_bytes()
                        } else {
                            f.output_bytes
                        };
                        let n = (u128::from(output) * 6).div_ceil(u128::from(peak.max(1))) as usize;
                        (
                            bytes(f.allocated_bytes as f64),
                            bytes(output as f64),
                            format!("{}{}", "█".repeat(n), "·".repeat(6 - n)),
                        )
                    }
                    None => ("?".into(), "?".into(), "      ".into()),
                };
                let idle = row.idle.map_or_else(
                    || "?".to_string(),
                    |d| age(d).split_whitespace().next().unwrap_or("?").to_string(),
                );
                writeln!(
                    out,
                    "{:>4} {mark} {label:<20} {size:>9} {output:>9} {} {idle:>5}  {}",
                    i + 1,
                    self.style(color, &bar),
                    self.style(color, verdict)
                )?;
                if self.sort == "triage" {
                    writeln!(out, "         {}", self.hints[i].1)?;
                }
            }
            let pages = self.order.len().div_ceil(PAGE);
            let page = if pages > 1 {
                format!("   n/p page {}/{}", self.page + 1, pages)
            } else {
                String::new()
            };
            writeln!(
                out,
                "\nOrder [{}]  ready / triage / space / idle{page}   Row number for details",
                self.sort
            )?;
            if !opts.sudo_scan
                && self.plan.rows.iter().any(|r| {
                    r.reasons
                        .iter()
                        .any(|e| e.code == "stale/process-unreadable")
                })
            {
                writeln!(out,"Process check incomplete. See ckpt ws setup-holder-scan --help and --sudo-scan.")?;
            }
        }
        if !self.output_only && self.selected.is_empty() {
            writeln!(
                out,
                "batch  ·  mark clean, merged worktrees without exclusions for review"
            )?;
        }
        if !self.selected.is_empty() {
            self.selection_totals(out)?;
        }
        writeln!(
            out,
            "s 1,2 toggle  x clear  a review  b builds  h history  r rescan  Enter list  q quit"
        )
    }

    fn label(&self, row: &Row) -> String {
        let project = &self.plan.projects[row.project].project.dir;
        let root = project.file_name().unwrap_or_default().to_string_lossy();
        let tree = Path::new(&row.path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let name = crate::render::one_line(&format!("{root}/{tree}"));
        let count = name.chars().count();
        if count <= 20 {
            name
        } else {
            format!(
                "{}…{}",
                name.chars().take(8).collect::<String>(),
                name.chars().skip(count - 11).collect::<String>()
            )
        }
    }

    pub(super) fn selection_totals(&self, out: &mut impl Write) -> io::Result<()> {
        let mut totals = view::Totals::default();
        for &i in &self.selected {
            let row = &self.plan.rows[i];
            if let Some(f) = &row.facts {
                totals.add(row, f);
            }
        }
        if self.archive_output {
            return writeln!(
                out,
                "\n{} selected  ·  {} before compression  ·  keep worktrees",
                self.selected.len(),
                bytes(totals.archive as f64)
            );
        }
        if self.output_only {
            return writeln!(
                out,
                "\n{} selected  ·  {} output now  ·  keep worktrees",
                self.selected.len(),
                bytes(totals.output as f64)
            );
        }
        writeln!(
            out,
            "\n{}  ·  {} output now  ·  {} to save  ·  up to {} after purge",
            self.style("1;36", &format!("{} selected", self.selected.len())),
            bytes(totals.output as f64),
            bytes(totals.rescue as f64),
            bytes(totals.later as f64)
        )
    }
}

fn decision(row: &Row) -> (&'static str, &'static str) {
    let edits = row.assessment() == "review_work";
    match row.verdict() {
        "candidate" => ("32", if edits { "Ready + work" } else { "Ready" }),
        "handoff_required" if row.merged_handoff() => ("33", "Merged · handoff"),
        "handoff_required" => ("33", if edits { "Handoff + work" } else { "Handoff" }),
        "cannot_tell" => ("33", "Unknown"),
        "in_progress" => ("36", "History"),
        _ if row.held > 0 => ("2", "In use"),
        _ if row.facts.as_ref().is_some_and(|f| f.staged) => ("2", "Staged"),
        _ if row
            .facts
            .as_ref()
            .is_some_and(|f| f.unpushed.is_some_and(|n| n > 0)) =>
        {
            ("2", "Unpushed")
        }
        _ if row.assessment() == "active" => ("2", "Active"),
        _ => ("2", "Keep"),
    }
}
