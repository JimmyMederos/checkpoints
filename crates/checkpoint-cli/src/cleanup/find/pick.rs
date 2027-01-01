//! Re-run discovery to select by source, saved path and digest, never by
//! a mutable row number. Only open content for the requested matches, with
//! the original reader (and the action vault lock) still held.
use super::*;
use crate::diff_verb::{escape_content, push_hunks};
use checkpoint_diff::text_diff::{classify_content, diff_file_content};
use checkpoint_format::hash_canonical;
use checkpoint_fs::ntfs::{path_within, real_path};
use report::field;
use std::path::PathBuf;

pub(super) enum Source<'a> {
    Save(&'a StoreReader),
    Archive(&'a Path, &'a recover::Entry),
}

// The underlying verified readers cap an individual file (256 MiB CAS,
// 192 MiB archive). Never keep two large files or split them into lines.
const TEXT_LIMIT: usize = 256 << 10;

struct Version {
    row: JsonObject,
    source: PathBuf,
    size: usize,
    bytes: Option<Vec<u8>>,
}

pub(super) struct Selection<'a> {
    copy: bool,
    pick: Option<&'a str>,
    against: Option<&'a str>,
    found: BTreeMap<String, Result<Version, CliError>>,
}

// The metadata includes the original project or archive, checkpoint, action
// side or workspace where applicable. No command, display rank or limit.
pub(super) fn id(row: &JsonObject) -> Result<String, CliError> {
    Ok(hash_canonical(&Value::Object(row.clone()))?)
}

pub(super) fn commands(
    p: &ParsedArgs,
    row: &mut JsonObject,
    lines: &mut Vec<String>,
    query: &str,
) -> Result<(), CliError> {
    let key = id(row)?;
    let mut args = vec!["ckpt", "find", query];
    if p.flag_bool("all") {
        args.push("--all");
    } else if let Some(root) = p.flag("root") {
        args.extend(["--root", root]);
    }
    args.extend(["--pick", &key]);
    row.set("pick", key.as_str().into());
    view::command(row, lines, "preview_argv", &args);
    Ok(())
}

impl<'a> Selection<'a> {
    pub(super) fn parse(p: &'a ParsedArgs) -> Result<Self, CliError> {
        let pick = p.flag("pick");
        let against = p.flag("against");
        let dest = p.flag("into");
        if (pick.is_none() && (against.is_some() || dest.is_some()))
            || (against.is_some() && dest.is_some())
            || dest == Some("")
            || [pick, against]
                .into_iter()
                .flatten()
                .any(|s| ContentHash::new(s).is_err())
        {
            return Err(usage());
        }
        Ok(Self {
            copy: dest.is_some(),
            pick,
            against,
            found: BTreeMap::new(),
        })
    }

    pub(super) fn requested(&self) -> bool {
        self.pick.is_some()
    }

    pub(super) fn consider(&mut self, row: JsonObject, source: Source<'_>) -> Result<(), CliError> {
        let key = id(&row)?;
        if self.pick != Some(&key) && self.against != Some(&key) {
            return Ok(());
        }
        let read = || -> Result<Version, CliError> {
            let (source, bytes) = match source {
                Source::Save(reader) => {
                    let hash = ContentHash::new(field(&row, "hash"))?;
                    (reader.paths.root.clone(), reader.blobs.read_bytes(&hash)?)
                }
                Source::Archive(dir, entry) => (dir.to_owned(), recover::one(dir, entry)?),
            };
            let size = bytes.len();
            Ok(Version {
                row,
                source,
                size,
                bytes: (self.copy || size <= TEXT_LIMIT).then_some(bytes),
            })
        };
        let item = if self.found.contains_key(&key) {
            Err(error(
                "find/ambiguous",
                "more than one match for this selection",
            ))
        } else {
            read()
        };
        self.found.insert(key, item);
        Ok(())
    }

    pub(super) fn output(
        mut self,
        p: &ParsedArgs,
        out: &mut impl Write,
        issues: BTreeSet<String>,
    ) -> Result<i32, CliError> {
        let key = self.pick.ok_or_else(usage)?;
        let mut take = |id: &str| {
            self.found.remove(id).unwrap_or_else(|| {
                Err(error(
                    "find/unavailable",
                    "could not find the selected version. Repeat the search and check for incomplete sources",
                ))
            })
        };
        let version = take(key)?;
        let path = field(&version.row, "path");
        let mut lines = vec![format!(
            "Verified {path:?}  ·  {} bytes  ·  {}",
            version.size,
            field(&version.row, "hash")
        )];
        if !issues.is_empty() {
            lines.push(format!("Search incomplete  ·  {issues:?}"));
        }
        let mut doc = version.row.clone();
        doc.set("schema", 1.into());
        doc.set("pick", key.into());
        doc.set("verification", "verified".into());
        doc.set("bytes", view::number(version.size as u64));
        doc.set("search_incomplete", (!issues.is_empty()).into());
        doc.set(
            "issues",
            Value::Array(issues.into_iter().map(Value::from).collect()),
        );
        if let Some(dest) = p.flag("into") {
            version.copy(dest)?;
            doc.set("action", "recover_file".into());
            doc.set("destination", dest.into());
            lines.push(format!("Recovered one file under {dest:?}."));
        } else if let Some(other) = self.against {
            let second;
            let right = if other == key {
                &version
            } else {
                second = take(other)?;
                &second
            };
            doc.set("action", "compare".into());
            doc.set("against", other.into());
            version.compare(right, &mut doc, &mut lines);
        } else {
            doc.set("action", "preview".into());
            version.preview(&mut doc, &mut lines);
        }
        emit(p, &doc.into(), &lines, out)?;
        Ok(0)
    }
}

// Publication requires an existing, symlink-free parent. Account storage
// can have a different physical spelling, even before its last directory
// has been created under a symlinked XDG_STATE_HOME.
fn in_account_history(out: &Path) -> Result<bool, CliError> {
    let Some(state) = projects::state_dir() else {
        return Ok(false);
    };
    if path_within(out, &checkpoint_fs::lexical_resolve(&state)) {
        return Ok(true);
    }
    match real_path(&state) {
        Ok(real) => Ok(path_within(out, &real)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let (parent, name) = state.parent().zip(state.file_name()).ok_or(e)?;
            match real_path(parent) {
                Ok(real) => Ok(path_within(out, &real.join(name))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

impl Version {
    fn copy(&self, dest: &str) -> Result<(), CliError> {
        let out = std::path::absolute(dest)?;
        if ["root", "worktree"]
            .iter()
            .filter_map(|k| self.row.get(k)?.as_str())
            .any(|s| path_within(&out, Path::new(s)))
            || in_account_history(&out)?
        {
            return Err(error(
                "find/destination",
                "choose a new directory outside the saved project and account history",
            ));
        }
        recover::place_one(
            &self.source,
            &out,
            field(&self.row, "path"),
            self.bytes.as_deref().ok_or_else(usage)?,
            field(&self.row, "hash"),
        )
    }

    fn preview(&self, doc: &mut JsonObject, lines: &mut Vec<String>) {
        const LIMIT: usize = 8192;
        let mut text = Value::Null;
        let state = if self.bytes.is_none() {
            "too-large"
        } else if let Some(content) = self.bytes.as_deref().and_then(|b| classify_content(b).text) {
            let mut end = content.len().min(LIMIT);
            while !content.is_char_boundary(end) {
                end -= 1;
            }
            lines.extend(
                content[..end]
                    .split('\n')
                    .map(|line| format!("  | {}", escape_content(line))),
            );
            text = Value::from(&content[..end]);
            if end == content.len() {
                "complete"
            } else {
                "truncated"
            }
        } else {
            "binary"
        };
        doc.set("text", text);
        doc.set("preview_state", state.into());
        lines.push(format!(
            "Preview {state}. Add --into NEW_DIR to copy just this file."
        ));
    }

    fn compare(&self, other: &Self, doc: &mut JsonObject, lines: &mut Vec<String>) {
        let equal = field(&self.row, "hash") == field(&other.row, "hash");
        let change = if equal { "identical" } else { "different" };
        lines.push(format!(
            "Compared with {:?}  ·  {} bytes  ·  {}  ·  {change}",
            field(&other.row, "path"),
            other.size,
            field(&other.row, "hash"),
        ));
        doc.set("against_match", other.row.clone().into());
        doc.set("against_bytes", view::number(other.size as u64));
        doc.set("equal", equal.into());
        let (Some(left), Some(right)) = (&self.bytes, &other.bytes) else {
            doc.set("hunks_state", "too-large".into());
            doc.set("hunks", Value::Array(Vec::new()));
            lines.push("Too large for a line diff.".into());
            return;
        };
        let diff = diff_file_content(left, right, 3, 200);
        lines.push(format!("Line diff {}", diff.state));
        if let Some((before, after)) = diff.final_newline {
            if before != after {
                lines.push(format!("Final newline changed from {before} to {after}"));
            }
            doc.set(
                "final_newline",
                Value::Array(vec![before.into(), after.into()]),
            );
        }
        doc.set("hunks_state", diff.state.into());
        doc.set("hunks", Value::Array(diff.hunks));
        doc.set(
            "more_changes",
            diff.more_changes
                .map_or(Value::Null, |n| view::number(n as u64)),
        );
        push_hunks(&Value::Object(doc.clone()), "", lines);
    }
}
