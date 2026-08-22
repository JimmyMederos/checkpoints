//! The conformance matrix model and the deterministic `CONFORMANCE.md`
//! renderer.
//!
//! Rows are fixture × answer key actually present in that fixture's expected
//! doc (so all 14 fixtures appear), plus one `oracle` row per fixture for the
//! node recapture byte-compare. The Markdown is deterministic given the mode:
//! no timestamps, no absolute paths; fixtures and keys sort lexicographically;
//! the header records which mode produced the document. The committed copy is
//! expected to come from a CERTIFICATION run.

use crate::compare::Verdict;

/// Which mode produced the matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Plain `cargo test`: oracle legs recorded as not-run.
    Developer,
    /// `CKPT_CONFORMANCE=certify`: node recapture ran and byte-compared.
    Certification,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Developer => "developer",
            Mode::Certification => "certification",
        }
    }
}

/// The gate tier a row belongs to (Gate 1 exit-audit correction 6: a Gate 1
/// certificate carries ZERO blocked or failed gate-1-required rows; future
/// rows stay visible but are explicitly non-gating).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateTier {
    /// A Gate 1 requirement: blocked or failed rows of this tier fail the
    /// gate in BOTH modes.
    Gate1Required,
    /// Declared Gate 2 scope whose Rust capability HAS landed: gating exactly
    /// like [`GateTier::Gate1Required`] — blocked or failed rows of this tier
    /// fail the gate in BOTH modes (a landed capability that cannot reproduce
    /// its pinned answers is divergence, not future scope).
    Gate2Required,
    /// Declared Gate 2 scope with no landed capability yet: visible in the
    /// matrix, never gating.
    Gate2Future,
}

impl GateTier {
    pub fn label(self) -> &'static str {
        match self {
            GateTier::Gate1Required => "gate-1-required",
            GateTier::Gate2Required => "gate-2-required",
            GateTier::Gate2Future => "gate-2-future",
        }
    }

    /// True when blocked/failed rows of this tier fail the gate in both
    /// modes (the gate logic treats the required tiers identically).
    pub fn gates(self) -> bool {
        !matches!(self, GateTier::Gate2Future)
    }
}

/// The tier of one answer key. Only the diff VERB is declared Gate 2 scope
/// (`GOVERNING-DIRECTION.md` §"Gate 2": "diff and since-fork from the shared
/// planner"; its text-diff port is the `DEP_DIFF` dependency). Everything
/// else — including the already-answered fork-point queries, the oracle legs,
/// and every read-side verb — is a Gate 1 requirement. New future-scope keys
/// (e.g. the link/mode corpus rows) get mapped here as they land.
///
/// Gate 2 update: the diff verb and the writer journey HAVE landed
/// (`checkpoint-diff`, `checkpoint-store`), so their keys are now
/// [`GateTier::Gate2Required`] — gated exactly like Gate 1.
pub fn tier_of(key: &str) -> GateTier {
    if key.starts_with("diff_") || key.starts_with("writer_") {
        GateTier::Gate2Required
    } else {
        GateTier::Gate1Required
    }
}

/// One matrix row.
#[derive(Debug, Clone)]
pub struct Row {
    pub fixture: String,
    pub class: &'static str,
    pub key: String,
    pub tier: GateTier,
    pub verdict: Verdict,
}

/// The class rollup for one answer key ("as applicable" per the runner
/// contract; fork-point lives with diff, the fixture family it ships in).
pub fn class_of(key: &str) -> &'static str {
    match key {
        "records" => "ids",
        "heads" | "list_heads" => "heads",
        "reachability" => "reachability",
        "verify" | "verify_without_key" => "verify",
        "prove" | "prove_on_copy" | "prove_damaged_copy" | "prove_no_files_lane" => "prove",
        "graph" => "graph",
        "log" | "log_all" | "log_experiment" => "log",
        "journal_history" | "journal_history_all" | "journal_horizon" => "journal",
        _ if key.starts_with("diff_") || key.starts_with("fork_point_") => "diff",
        "show" | "show_first" => "show",
        "read_lane_future" => "lane",
        key if key.starts_with("writer_") => "writer",
        "recapture" => "oracle",
        _ => "other",
    }
}

/// Summary order for the rollup section.
const CLASS_ORDER: [&str; 14] = [
    "ids",
    "heads",
    "reachability",
    "verify",
    "prove",
    "graph",
    "log",
    "journal",
    "diff",
    "show",
    "lane",
    "writer",
    "oracle",
    "other",
];

/// The full matrix.
#[derive(Debug, Clone, Default)]
pub struct Matrix {
    pub rows: Vec<Row>,
}

impl Matrix {
    pub fn push(&mut self, fixture: &str, key: &str, verdict: Verdict) {
        self.rows.push(Row {
            fixture: fixture.to_string(),
            class: class_of(key),
            key: key.to_string(),
            tier: tier_of(key),
            verdict,
        });
    }

    /// Count rows with the given class whose verdict has the given word.
    fn count(&self, class: &str, word: &str) -> usize {
        self.rows
            .iter()
            .filter(|row| row.class == class && row.verdict.word() == word)
            .count()
    }

    /// Count rows with the given tier whose verdict has the given word.
    pub fn count_tier(&self, tier: GateTier, word: &str) -> usize {
        self.rows
            .iter()
            .filter(|row| row.tier == tier && row.verdict.word() == word)
            .count()
    }

    /// Render `CONFORMANCE.md`. Deterministic given `mode`.
    pub fn render(&self, mode: Mode) -> String {
        let mut out = String::new();
        out.push_str("# Conformance matrix — checkpoint-conformance\n\n");
        out.push_str("Generated by the Rust conformance gate (`tests/conformance.rs`).\n\n");
        match mode {
            Mode::Developer => {
                out.push_str(
                    "- Mode: **developer** — pure-Rust answers only; the node recapture oracle \
                     leg was NOT run (recorded `not-run`, never green).\n",
                );
                out.push_str(
                    "- Diagnostic only: a developer-mode run never publishes `CONFORMANCE.md` \
                     (only a green certification run does).\n",
                );
                out.push_str("- Re-run: `cargo test -p checkpoint-conformance`\n");
            }
            Mode::Certification => {
                out.push_str(
                    "- Mode: **certification** — pure-Rust answers plus the node recapture \
                     oracle byte-compared against the committed expected docs.\n",
                );
                out.push_str(
                    "- Regenerate: `CKPT_CONFORMANCE=certify cargo test -p checkpoint-conformance`\n",
                );
            }
        }
        out.push_str(
            "- Fixture bytes were hash-gated against `fixture-hashes.txt` before and after the run.\n",
        );
        out.push_str(
            "- Tiers: `gate-1-required` and `gate-2-required` rows gate the certificate — ZERO \
             blocked or failed are allowed among them, in either mode; `gate-2-future` rows are \
             declared Gate 2 scope with no landed capability yet (visible, non-gating).\n",
        );
        out.push_str(
            "- Verdicts: `green` reproduced and matching; `blocked` not reproducible in pure Rust \
             yet (never green); `failed` mismatch; `not-run` \
             oracle leg not executed in this mode.\n\n",
        );

        out.push_str("| Fixture | Class | Answer | Tier | Verdict | Evidence |\n");
        out.push_str("|---|---|---|---|---|---|\n");
        let mut rows: Vec<&Row> = self.rows.iter().collect();
        rows.sort_by(|a, b| a.fixture.cmp(&b.fixture).then(a.key.cmp(&b.key)));
        for row in rows {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} |\n",
                row.fixture,
                row.class,
                row.key,
                row.tier.label(),
                row.verdict.word(),
                escape_cell(row.verdict.evidence())
            ));
        }

        out.push_str("\n## Summary\n\n");
        for class in CLASS_ORDER {
            let total = self.rows.iter().filter(|row| row.class == class).count();
            if total == 0 {
                continue;
            }
            out.push_str(&format!(
                "- {class}: {} green / {} blocked / {} failed / {} not-run\n",
                self.count(class, "green"),
                self.count(class, "blocked"),
                self.count(class, "failed"),
                self.count(class, "not-run"),
            ));
        }
        out.push_str(&format!(
            "\n**TOTAL: {} rows — {} green / {} blocked / {} failed / {} not-run**\n",
            self.rows.len(),
            self.rows
                .iter()
                .filter(|r| r.verdict.word() == "green")
                .count(),
            self.rows
                .iter()
                .filter(|r| r.verdict.word() == "blocked")
                .count(),
            self.rows
                .iter()
                .filter(|r| r.verdict.word() == "failed")
                .count(),
            self.rows
                .iter()
                .filter(|r| r.verdict.word() == "not-run")
                .count(),
        ));
        for tier in [
            GateTier::Gate1Required,
            GateTier::Gate2Required,
            GateTier::Gate2Future,
        ] {
            let suffix = match tier {
                GateTier::Gate1Required | GateTier::Gate2Required => {
                    " (GATING: zero blocked/failed allowed)"
                }
                GateTier::Gate2Future => " (visible, non-gating)",
            };
            out.push_str(&format!(
                "\n**{}: {} rows — {} green / {} blocked / {} failed / {} not-run{}**\n",
                tier.label(),
                self.rows.iter().filter(|r| r.tier == tier).count(),
                self.count_tier(tier, "green"),
                self.count_tier(tier, "blocked"),
                self.count_tier(tier, "failed"),
                self.count_tier(tier, "not-run"),
                suffix,
            ));
        }

        out.push_str("\n## Blocked rows and what unblocks them\n\n");
        let mut dependencies: Vec<&str> = Vec::new();
        for row in &self.rows {
            if let Verdict::Blocked { dependency, .. } = &row.verdict {
                if !dependencies.contains(&dependency.as_str()) {
                    dependencies.push(dependency);
                }
            }
        }
        if dependencies.is_empty() {
            out.push_str("None — every answer key is reproduced.\n");
        } else {
            for dependency in dependencies {
                let blocked: Vec<&Row> = self
                    .rows
                    .iter()
                    .filter(|row| {
                        matches!(&row.verdict, Verdict::Blocked { dependency: d, .. } if d == dependency)
                    })
                    .collect();
                let rows: Vec<String> = blocked
                    .iter()
                    .map(|row| format!("{}::{}", row.fixture, row.key))
                    .collect();
                let mut tiers: Vec<&str> = Vec::new();
                for row in &blocked {
                    if !tiers.contains(&row.tier.label()) {
                        tiers.push(row.tier.label());
                    }
                }
                out.push_str(&format!(
                    "- **{dependency}** ({}) — {} row(s): {}\n",
                    tiers.join(", "),
                    rows.len(),
                    rows.join(", ")
                ));
            }
            out.push_str(
                "\nBlocked rows are evidence of unlanded Rust capability, not of divergence. A \
                 blocked GATING row (gate-1-required or gate-2-required) FAILS the gate in either \
                 mode; gate-2-future rows are visible but non-gating. Certification additionally \
                 requires the node oracle leg to be green.\n",
            );
        }
        out
    }
}

/// Keep one table cell on one line and pipe-safe.
fn escape_cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}
