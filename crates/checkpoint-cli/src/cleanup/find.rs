//! Search saved names by default. A hit is a manifest claim, never verification
//! of the blob, authority over a live path, or an instruction to overwrite.
mod pick;
use super::*;
use crate::{action, projects};
use checkpoint_format::{ContentHash, RecordId};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::{
    lanes::{read_manifest_if_present, FILES_LANE},
    StoreReader,
};
use checkpoint_reconcile::{manifest::ManifestEntry, TreeManifest};
use pick::Source;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs;

const MAX_RECORDS: usize = 2048;
const MAX_FILES: usize = 2_000_000;

struct Search<'a> {
    query: &'a str,
    selection: pick::Selection<'a>,
    limit: usize,
    records: usize,
    files: usize,
    total: u64,
    issues: BTreeSet<String>,
    hits: BTreeMap<(Reverse<i64>, u64), JsonObject>,
}

fn usage() -> CliError {
    error(
        "cli/usage",
        "use ckpt find <filename or relative path> [--root DIR | --all] [--limit 1..200] [--pick ID [--against ID | --into NEW_DIR]]",
    )
}

fn valid(path: &str) -> bool {
    path.len() <= 4096
        && !path.contains('\0')
        && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

fn present(path: &Path) -> Result<bool, CliError> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        other => other.map(|_| true).map_err(Into::into),
    }
}

fn action_source(root: &str, action: &str, side: &str) -> JsonObject {
    JsonObject::from([
        ("source", "action".into()),
        ("root", root.into()),
        ("action_id", action.into()),
        ("side", side.into()),
    ])
}

fn describe(row: &mut JsonObject, file: &str, hash: &str, ts: Option<&str>) {
    row.set("path", file.into());
    row.set("hash", hash.into());
    row.set("saved_at", ts.map_or(Value::Null, Value::from));
}

// One explicit handoff question, scoped to a particular linked before save.
// Reopen under the vault lock, verify identity and use the same pick as find.
// The rules in today's checkout could differ, or the checkout may be gone.
pub(super) fn before_file(
    root: &str,
    action: &str,
    id: &str,
    file: &str,
) -> Result<JsonObject, CliError> {
    let unavailable = || error("agent/coverage", "could not verify the before save");
    let read = |reader: &StoreReader| -> Result<JsonObject, CliError> {
        let record = reader.records.read(&RecordId::new(id)?)?;
        let payload =
            read_manifest_if_present(&reader.blobs, &reader.registry, &record, FILES_LANE)?
                .ok_or_else(unavailable)?;
        let tree = TreeManifest::from_payload(&payload)?;
        let mut row = action_source(root, action, "before");
        row.set("checkpoint", id.into());
        // Only leaves have entries. Infer a directory from saved descendants
        // and stop at a saved link without following it into today's checkout.
        let below = |path: &str, parent: &str| {
            path.strip_prefix(parent)
                .is_some_and(|tail| tail.starts_with('/'))
        };
        let entry = tree.entries().iter().find(|e| {
            e.path() == file || matches!(e, ManifestEntry::Link { path, .. } if below(file, path))
        });
        let state = match entry {
            Some(ManifestEntry::File { hash, .. }) => {
                if reader.heads.exists(id)? {
                    return Err(unavailable());
                }
                let hash = hash.as_deref().ok_or_else(unavailable)?;
                let bytes = reader.blobs.read_bytes(&ContentHash::new(hash)?)?;
                let ts = record.value().get("ts").and_then(Value::as_str);
                describe(&mut row, file, hash, ts);
                let token = pick::id(&row)?;
                row.set("pick", token.into());
                row.set("bytes", view::number(bytes.len() as u64));
                "verified"
            }
            Some(ManifestEntry::Link { .. }) => "link",
            None if tree.entries().iter().any(|e| below(e.path(), file)) => "directory",
            None => {
                let rules =
                    checkpoint_capture::IgnoreSet::explicit(None, tree.ignore_patterns().to_vec());
                let boundary = checkpoint_capture::Boundary::new(Path::new(root));
                if checkpoint_capture::is_ignored(file, &rules)
                    || checkpoint_capture::walk::protected_boundary(&boundary, file).is_some()
                {
                    "excluded"
                } else {
                    "absent"
                }
            }
        };
        row.set("state", state.into());
        row.set("path", file.into());
        Ok(row)
    };
    let mut result = Err(unavailable());
    action::visit_saves(Path::new(root), |reader, key, side, checkpoint| {
        if key == action && side == "before" && checkpoint == id {
            result = read(reader);
            return false;
        }
        true
    })?;
    result
}

impl Search<'_> {
    fn issue(&mut self, name: &str) {
        self.issues.insert(name.into());
    }

    fn matches(&self, path: &str) -> bool {
        path == self.query || path.rsplit('/').next() == Some(self.query)
    }

    fn hit(
        &mut self,
        mut row: JsonObject,
        file: &str,
        hash: &str,
        ts: Option<&str>,
        args: &[&str],
        source: Source<'_>,
    ) -> Result<(), CliError> {
        let date = ts.and_then(checkpoint_format::parse_iso_ms_utc);
        describe(&mut row, file, hash, ts);
        if self.selection.requested() {
            self.selection.consider(row, source)?;
            return Ok(());
        }
        row.set(
            "recovery_argv",
            Value::Array(args.iter().map(|s| Value::from(*s)).collect()),
        );
        self.total += 1;
        self.hits
            .insert((Reverse(date.unwrap_or(i64::MIN)), self.total), row);
        if self.hits.len() > self.limit {
            self.hits.pop_last();
        }
        Ok(())
    }

    fn record(
        &mut self,
        reader: &StoreReader,
        id: &str,
        info: &JsonObject,
        args: &[&str],
    ) -> Result<(), CliError> {
        self.records += 1;
        let key = RecordId::new(id)?;
        let record = reader.records.read(&key)?;
        let Some(payload) =
            read_manifest_if_present(&reader.blobs, &reader.registry, &record, FILES_LANE)?
        else {
            return Ok(());
        };
        let tree = TreeManifest::from_payload(&payload)?;
        let ts = record.value().get("ts").and_then(Value::as_str);
        for entry in tree.entries() {
            if self.files >= MAX_FILES {
                self.issue("file_limit");
                break;
            }
            self.files += 1;
            let ManifestEntry::File { path, hash, .. } = entry else {
                continue;
            };
            if !self.matches(path) {
                continue;
            }
            let Some(hash) = hash.as_deref().filter(|h| ContentHash::new(*h).is_ok()) else {
                self.issue("file_hash");
                continue;
            };
            if !valid(path) || reader.heads.exists(id)? {
                self.issue("unsafe_path_or_ambiguous_ref");
                continue;
            }
            let mut row = info.clone();
            row.set("checkpoint", id.into());
            self.hit(row, path, hash, ts, args, Source::Save(reader))?;
        }
        Ok(())
    }

    fn budget(&mut self) -> bool {
        if self.records >= MAX_RECORDS || self.files >= MAX_FILES {
            self.issue("history_limit");
            return false;
        }
        true
    }

    fn actions(&mut self, root: &Path) {
        let Some(path) = root.to_str() else {
            self.issue("action_path");
            return;
        };
        let dest = root.with_file_name("ckpt-recovered");
        let target = dest.to_str().unwrap_or("./ckpt-recovered");
        let result = action::visit_saves(root, |reader, action, side, id| {
            if !self.budget() {
                return false;
            }
            let info = action_source(path, action, side);
            let args = [
                "ckpt", "action", "recover", action, side, "--root", path, "--into", target,
            ];
            if self.record(reader, id, &info, &args).is_err() {
                self.issue("action_record");
            }
            true
        });
        if result.is_err() {
            self.issue("action_history");
        }
    }

    fn store(&mut self, root: &Path) -> Result<(), CliError> {
        let path = root.join(DEFAULT_STORE_DIR);
        if !present(&path)? {
            return Ok(());
        }
        let held = PlatformRootedDir::open(root)?.open_child_root(DEFAULT_STORE_DIR)?;
        checkpoint_store::upgrade::read_config(&path, &held)?;
        let reader = StoreReader::from_authority(&path, &held)?;
        let mut rescue = BTreeMap::new();
        match Registry::open(&path).list() {
            Ok(listing) => {
                if !listing.damaged.is_empty() {
                    self.issue("workspace_history");
                }
                for r in listing.records {
                    if let Some(q) = &r.reclaim {
                        for id in q.rescue_checkpoints.iter().chain(&q.rescue_checkpoint) {
                            rescue.insert(
                                id.clone(),
                                (
                                    r.workspace_id.clone(),
                                    r.path.clone(),
                                    registry::split_rescue(&r).is_some(),
                                ),
                            );
                        }
                    }
                }
            }
            Err(_) => self.issue("workspace_history"),
        }
        let store = path.to_str().ok_or_else(usage)?;
        let dest = root.with_file_name("ckpt-recovered");
        for id in reader.records.list_ids()? {
            if !self.budget() {
                break;
            }
            let mut info = JsonObject::from([
                ("source", "checkpoint".into()),
                ("root", root.to_str().ok_or_else(usage)?.into()),
            ]);
            if let Some((ws, original, split)) = rescue.get(&id) {
                info.set("source", "rescue".into());
                info.set("worktree", original.as_str().into());
                info.set("workspace_id", ws.as_str().into());
                info.set("split_rescue", (*split).into());
            }
            let args = [
                "ckpt",
                "materialize",
                &id,
                dest.to_str().ok_or_else(usage)?,
                "--exact-id",
                "--store",
                store,
            ];
            if self.record(&reader, &id, &info, &args).is_err() {
                self.issue("checkpoint_record");
            }
        }
        held.assert_path_binding(&path)?;
        Ok(())
    }

    fn archives(&mut self, project: &Project) -> Result<(), CliError> {
        let folder = archive::directory(project).ok_or_else(usage)?;
        if !present(&folder)? {
            return Ok(());
        }
        recover::visit(&folder, |path, receipt| {
            let Ok(receipt) = receipt else {
                self.issue("archive_receipt");
                return Ok(());
            };
            for entry in receipt.files {
                if !self.budget() {
                    break;
                }
                self.files += 1;
                if self.matches(&entry.source) {
                    let archive = path.to_str().ok_or_else(usage)?;
                    let row = JsonObject::from([
                        ("source", "archive".into()),
                        ("archive", archive.into()),
                        ("worktree", receipt.worktree.as_str().into()),
                    ]);
                    let args = ["ckpt", "cleanup", "recover", archive, "./ckpt-recovered"];
                    self.hit(
                        row,
                        &entry.source,
                        &entry.hash,
                        None,
                        &args,
                        Source::Archive(path, &entry),
                    )?;
                }
            }
            Ok(())
        })
    }

    fn project(&mut self, p: &Project) {
        if self.store(&p.dir).is_err() {
            self.issue("project_store");
        }
        if self.archives(p).is_err() {
            self.issue("archives");
        }
    }

    fn output(self, p: &ParsedArgs, out: &mut impl Write) -> Result<i32, CliError> {
        if self.selection.requested() {
            return self.selection.output(p, out, self.issues);
        }
        let incomplete = !self.issues.is_empty();
        let mut lines = vec![format!(
            "{} saved matches for {:?}  ·  showing {}  ·  copies unchecked",
            self.total,
            self.query,
            self.hits.len()
        )];
        if incomplete {
            lines.push(format!("INCOMPLETE  ·  {:?}", self.issues));
        }
        let mut hits = Vec::new();
        for mut row in self.hits.into_values() {
            let get = |k| report::field(&row, k);
            lines.push(format!(
                "{}  ·  {:?}  ·  {:?}  ·  {}",
                get("source"),
                get("saved_at"),
                get("path"),
                &get("hash")[..12]
            ));
            if row.get("split_rescue") == Some(&true.into()) {
                lines.push(
                    "  One part of a split rescue. Inspect all parts with ckpt ws list.".into(),
                );
            }
            if let Some(Value::Array(argv)) = row.remove("recovery_argv") {
                pick::commands(p, &mut row, &mut lines, self.query)?;
                row.set("verification", "not_checked".into());
                view::command(
                    &mut row,
                    &mut lines,
                    "recovery_argv",
                    &argv.iter().filter_map(Value::as_str).collect::<Vec<_>>(),
                );
            }
            hits.push(row.into());
        }
        if !hits.is_empty() {
            lines.push("Use --pick to preview one file. Add --against ID to compare or --into NEW_DIR to copy it. Other recovery commands copy the whole save.".into());
        }
        let doc = JsonObject::from([
            ("schema", 1.into()),
            ("query", self.query.into()),
            ("matches", Value::Array(hits)),
            ("total", view::number(self.total)),
            ("records_read", view::number(self.records as u64)),
            ("entries_read", view::number(self.files as u64)),
            ("incomplete", incomplete.into()),
            (
                "issues",
                Value::Array(self.issues.into_iter().map(Value::from).collect()),
            ),
        ]);
        emit(p, &doc.into(), &lines, out)?;
        Ok(if incomplete { 3 } else { 0 })
    }
}

pub(crate) fn run(p: &ParsedArgs, out: &mut impl Write) -> Result<i32, CliError> {
    let [query] = p.positional.as_slice() else {
        return Err(usage());
    };
    let all = p.flag_bool("all");
    let limit = p
        .flag("limit")
        .unwrap_or("25")
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=200).contains(n))
        .ok_or_else(usage)?;
    if !valid(query)
        || !p.rest.is_empty()
        || all && p.flag("root").is_some()
        || p.flags.iter().any(|(k, _)| {
            !matches!(
                k.as_str(),
                "all" | "root" | "limit" | "json" | "pick" | "against" | "into"
            )
        })
    {
        return Err(usage());
    }
    let mut search = Search {
        selection: pick::Selection::parse(p)?,
        query,
        limit,
        records: 0,
        files: 0,
        total: 0,
        issues: BTreeSet::new(),
        hits: BTreeMap::new(),
    };
    if all {
        match action::saved_roots() {
            Ok((paths, invalid)) => {
                if invalid {
                    search.issue("action_receipt");
                }
                for root in paths {
                    search.actions(&root);
                }
            }
            Err(_) => search.issue("action_catalog"),
        }
        match projects::registered_roots() {
            Ok(parents) => {
                for (_, item) in parents {
                    match item {
                        Ok(project) => search.project(&project),
                        Err(_) => search.issue("registered_project"),
                    }
                }
            }
            Err(_) => search.issue("project_catalog"),
        }
    } else {
        let root = action::root_path(p, true)?;
        search.actions(&root);
        let project = projects::roots(&[root.to_str().ok_or_else(usage)?.into()])?
            .pop()
            .and_then(|(_, r)| r.ok());
        if project
            .as_ref()
            .is_none_or(|r| !checkpoint_fs::ntfs::same_path(&r.dir, &root))
            && search.store(&root).is_err()
        {
            search.issue("project_store");
        }
        if let Some(project) = project {
            search.project(&project);
        }
    }
    search.output(p, out)
}
