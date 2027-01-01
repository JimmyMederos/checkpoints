//! Count private receipts during the allocation walk. Never inspect payloads,
//! resolve receipt paths, take an action lock or disclose a task or filename.
use super::*;
use crate::action;

pub(super) const RECEIPT_BUDGET: u64 = 64 << 20;

#[derive(Clone, Copy, Default)]
struct Scope {
    entries: u64,
    readable: u64,
    items: u64,
    peak: u64,
    skipped: u64,
}

impl Scope {
    fn unreadable(self) -> u64 {
        self.entries - self.readable - self.skipped
    }

    fn line(self, label: &str, size: u64) -> String {
        format!(
            "  {label}  ·  {}  ·  {} readable of {} entries  ·  {} unreadable  ·  {} unchecked",
            bytes(size as f64),
            self.readable,
            self.entries,
            self.unreadable(),
            self.skipped
        )
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Totals {
    archives: Scope,
    actions: Scope,
    receipt_bytes: u64,
    largest_receipt: u64,
    near_limit: u64,
}

pub(super) struct Observer<'a> {
    totals: &'a mut Totals,
    archives: bool,
    remaining: &'a mut u64,
}

fn near(n: u64, limit: u64) -> bool {
    n >= limit - limit / 10
}

impl Observer<'_> {
    fn scope(&mut self) -> &mut Scope {
        if self.archives {
            &mut self.totals.archives
        } else {
            &mut self.totals.actions
        }
    }

    // The bounded history listings count every direct entry, including
    // loose files, symlinks and interrupted directories without a receipt.
    pub(super) fn entries(&mut self, count: u64) {
        let scope = self.scope();
        scope.entries += count;
        scope.peak = scope.peak.max(count);
    }

    pub(super) fn receipt(&mut self, dir: &mut PlatformRootedDir, key: &str) {
        if !dir.owner_and_mode().is_ok_and(|(uid, mode)| {
            Some(uid) == checkpoint_fs::account::effective_uid() && mode & 0o077 == 0
        }) {
            return;
        }
        dir.refuse_mount_crossing();
        let file = if self.archives {
            "manifest.json"
        } else {
            action::RECEIPT_FILE
        };
        let Ok(Some(meta)) = dir.metadata(file) else {
            return;
        };
        if meta.kind != checkpoint_fs::EntryKind::File {
            return;
        }
        let size = meta.len;
        if !self.archives {
            let totals = &mut self.totals;
            totals.receipt_bytes = totals.receipt_bytes.saturating_add(size);
            totals.largest_receipt = totals.largest_receipt.max(size);
            totals.near_limit += u64::from(near(size, action::RECEIPT_LIMIT.bytes));
            if size > action::RECEIPT_LIMIT.bytes {
                return;
            }
        } else if size > ByteBudget::STORE_CONFIG.bytes {
            return;
        }
        let Some(left) = self.remaining.checked_sub(size) else {
            self.scope().skipped += 1;
            return;
        };
        *self.remaining = left;
        let count = if self.archives {
            recover::bounded_manifest(dir, size).map(|m| m.files.len() as u64)
        } else {
            action::receipt_count(dir, key, size)
        };
        if let Ok(n) = count {
            let scope = self.scope();
            scope.readable += 1;
            scope.items += n;
        }
    }
}

impl Totals {
    pub(super) fn observer<'a>(
        &'a mut self,
        category: &str,
        remaining: &'a mut u64,
    ) -> Option<Observer<'a>> {
        let archives = match category {
            "archives" => true,
            "action_history" => false,
            _ => return None,
        };
        Some(Observer {
            totals: self,
            archives,
            remaining,
        })
    }

    pub(super) fn render(
        self,
        volumes: &BTreeMap<u64, Volume>,
        issues: &mut BTreeSet<&'static str>,
        lines: &mut Vec<String>,
    ) -> Value {
        let allocated = |category| {
            volumes
                .values()
                .filter_map(|v| v.categories.get(category))
                .copied()
                .sum::<u64>()
        };
        let archives = self.archives;
        let actions = self.actions;
        let archive_bytes = allocated("archives");
        let action_bytes = allocated("action_history");
        let archive_limit = recover::ARCHIVES.bytes;
        let history_limit = action::HISTORIES.bytes;
        let receipt_limit = action::RECEIPT_LIMIT.bytes;
        let mut summary = |scope: Scope, category, size, limit, issue, limit_issue| {
            if scope.unreadable() > 0 {
                issues.insert(issue);
            }
            if scope.skipped > 0 {
                issues.insert("retention_budget");
            }
            if scope.peak > limit {
                issues.insert(limit_issue);
            }
            let incomplete =
                issues.contains(category) || scope.readable != scope.entries || scope.peak > limit;
            JsonObject::from([
                ("allocated_bytes", number(size)),
                ("entries", number(scope.entries)),
                ("unreadable_entries", number(scope.unreadable())),
                ("unchecked_entries", number(scope.skipped)),
                ("incomplete", incomplete.into()),
            ])
        };
        lines
            .push("Retained history  ·  no automatic expiry  ·  already counted on devices".into());
        lines.push(archives.line("Archives in registered projects", archive_bytes));
        let mut archive = summary(
            archives,
            "archives",
            archive_bytes,
            archive_limit,
            "archive_receipts",
            "archive_history_limit",
        );
        let archive_near = near(archives.peak, archive_limit);
        lines.push(format!(
            "    {} files listed  ·  busiest project uses {} of {archive_limit} history entries{}",
            archives.items,
            archives.peak,
            if archive_near {
                "  ·  near or above listing limit"
            } else {
                ""
            }
        ));
        archive.set("scope", "registered_projects".into());
        archive.set("readable_manifests", number(archives.readable));
        archive.set("files", number(archives.items));
        archive.set("max_project_entries", number(archives.peak));
        archive.set("project_entry_limit", number(archive_limit));
        archive.set("near_limit", archive_near.into());

        lines.push(actions.line("Action history across this account", action_bytes));
        let mut action = summary(
            actions,
            "action_history",
            action_bytes,
            history_limit,
            "action_receipts",
            "action_history_limit",
        );
        let histories_near = near(actions.entries, history_limit);
        lines.push(format!(
            "    {} actions  ·  {} of {history_limit} search entries  ·  largest receipt {} of {}",
            actions.items,
            actions.entries,
            bytes(self.largest_receipt as f64),
            bytes(receipt_limit as f64)
        ));
        if histories_near {
            lines.push(
                "    Account action history is near or above the search listing limit.".into(),
            );
        }
        if self.near_limit > 0 {
            lines.push(format!(
                "    {} action receipts at or above 90% of the write limit. New captures may fail.",
                self.near_limit
            ));
        }
        if archives.unreadable() > 0 || actions.unreadable() > 0 {
            lines.push("    Preserve incomplete history. Inspect with ckpt cleanup history or ckpt action history --root DIR.".into());
        }
        action.set("scope", "account".into());
        action.set("readable_receipts", number(actions.readable));
        action.set("actions", number(actions.items));
        action.set("search_entry_limit", number(history_limit));
        action.set("near_search_limit", histories_near.into());
        action.set("receipt_bytes", number(self.receipt_bytes));
        action.set("largest_receipt_bytes", number(self.largest_receipt));
        action.set("receipt_limit_bytes", number(receipt_limit));
        action.set("receipts_near_limit", number(self.near_limit));
        JsonObject::from([
            ("automatic_expiry", false.into()),
            ("archives", archive.into()),
            ("action_history", action.into()),
        ])
        .into()
    }
}
