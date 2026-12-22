//! The file list of a files lane, codec 2 (docs/STORE-FORMAT.md §13): one
//! list of rows, sorted by path, cut into parts.
//!
//! A part is an object of its own: `{"files":[row,...]}`, or, above those,
//! `{"parts":[{"first":<path>,"hash":<id>},...]}`. The few rows left at the
//! end sit in the manifest's payload under the same two keys. Where the cuts
//! are depends on the paths alone, so an edited file rewrites one part on
//! each level and nothing else, and one list has one id everywhere.
//!
//! This module knows the bytes and nothing about where they are kept: the
//! caller stores and fetches the objects ([`write_list`], [`ListWalk`]).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;

use crate::error::refusal;
use crate::{canonicalize, CheckpointError, ContentHash, JsonObject, JsonValue, Sha256};

/// The most rows a list may have: what a walk of the project may find.
pub const MAX_ROWS: usize = 4 * 1024 * 1024;
/// The most levels of parts below the payload. Every part but the last of its
/// level holds two rows or more, so [`MAX_ROWS`] rows are down to the
/// payload's [`TOP_ROWS`] after 19 levels: the writer cannot reach this.
pub const MAX_LEVELS: usize = 24;
/// A list of this many rows or fewer is not cut.
pub const TOP_ROWS: usize = 8;
/// A part is not cut before it has this many rows.
const MIN_PART: usize = 2;
/// A part is always cut at this many rows, so that no list has a part too
/// large to read. By chance alone it does not come to that.
const MAX_PART: usize = 256;
/// One path in so many begins a part.
const CUT_ONE_IN: u32 = 8;

const FILES: &str = "files";
const PARTS: &str = "parts";

/// The one order of paths in a list: by UTF-16 code unit.
pub fn path_order(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn unknown_part(why: impl fmt::Display) -> CheckpointError {
    refusal(
        "files/unknown-part",
        format!("not a part of a file list that codec 2 has: {why}"),
        JsonObject::new(),
    )
}

fn bad_list(why: impl fmt::Display) -> CheckpointError {
    refusal(
        "files/bad-list",
        format!("not a valid file list: {why}"),
        JsonObject::new(),
    )
}

/// A row above the files: a part, and the first path in or below it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartRef {
    pub first: String,
    pub hash: ContentHash,
}

/// What a part, or a manifest's payload, holds.
#[derive(Debug, Clone, PartialEq)]
pub enum List {
    Files(Vec<JsonValue>),
    Parts(Vec<PartRef>),
}

impl List {
    /// Take the list out of a payload. Exactly one of the two keys must be there.
    pub fn take_from(payload: &mut JsonObject) -> Result<List, CheckpointError> {
        match (payload.remove(FILES), payload.remove(PARTS)) {
            (Some(JsonValue::Array(rows)), None) => {
                rows.iter().try_for_each(|row| row_path(row).map(drop))?;
                Ok(List::Files(rows))
            }
            (None, Some(JsonValue::Array(rows))) => rows
                .into_iter()
                .map(part_ref)
                .collect::<Result<_, _>>()
                .map(List::Parts),
            (Some(_), Some(_)) => Err(unknown_part("it has both \"files\" and \"parts\"")),
            (None, None) => Err(unknown_part("it has neither \"files\" nor \"parts\"")),
            _ => Err(unknown_part("its rows are not a list")),
        }
    }

    fn from_part(bytes: &[u8]) -> Result<List, CheckpointError> {
        let mut object = crate::parse_json_bytes(bytes)?
            .into_object()
            .ok_or_else(|| unknown_part("it is not an object"))?;
        let list = List::take_from(&mut object)?;
        let extra = object.keys().next().map(str::to_string);
        match extra {
            Some(key) => Err(unknown_part(format!("it has the key {key:?}"))),
            None => Ok(list),
        }
    }
}

/// The path of a file row, once the row is one that codec 2 has.
fn row_path(row: &JsonValue) -> Result<&str, CheckpointError> {
    let text = |key| {
        row.as_object()
            .and_then(|row| row.get(key))
            .and_then(JsonValue::as_str)
    };
    let path = text("path").ok_or_else(|| unknown_part("a row has no path"))?;
    let whole = match text("kind") {
        Some("file") => text("hash").is_some_and(|hash| ContentHash::new(hash).is_ok()),
        Some("link") => text("target").is_some(),
        _ => return Err(unknown_part(format!("{path:?} is no file and no link"))),
    };
    if !whole {
        return Err(unknown_part(format!(
            "the row of {path:?} does not say what it holds"
        )));
    }
    Ok(path)
}

fn part_ref(row: JsonValue) -> Result<PartRef, CheckpointError> {
    let mut text = row.into_object().unwrap_or_default();
    let mut text = |key| match text.remove(key) {
        Some(JsonValue::Str(text)) => Ok(text),
        _ => Err(unknown_part(format!("a row of parts has no {key:?}"))),
    };
    Ok(PartRef {
        first: text("first")?,
        hash: ContentHash::new(text("hash")?)?,
    })
}

/// Whether the hash of `path` puts a cut before it on `level`.
fn hash_cuts(path: &str, level: usize) -> bool {
    let digest = Sha256::digest(path.as_bytes());
    let at = level % 8 * 4;
    let word = [digest[at], digest[at + 1], digest[at + 2], digest[at + 3]];
    u32::from_le_bytes(word).is_multiple_of(CUT_ONE_IN)
}

/// Cut `files` into parts and give each to `store`, which returns its id;
/// lower parts come before the ones that name them. Returns the key and the
/// rows for the payload.
pub fn write_list(
    files: &[JsonValue],
    store: &mut dyn FnMut(&[u8]) -> Result<ContentHash, CheckpointError>,
) -> Result<(&'static str, JsonValue), CheckpointError> {
    write_list_cut_by(files, &hash_cuts, store)
}

fn write_list_cut_by(
    files: &[JsonValue],
    cuts: &dyn Fn(&str, usize) -> bool,
    store: &mut dyn FnMut(&[u8]) -> Result<ContentHash, CheckpointError>,
) -> Result<(&'static str, JsonValue), CheckpointError> {
    if files.len() > MAX_ROWS {
        return Err(bad_list(format!(
            "{} rows, and it may have {MAX_ROWS}",
            files.len()
        )));
    }
    let paths = files.iter().map(row_path).collect::<Result<Vec<_>, _>>()?;
    check_rising(&paths)?;
    if files.len() <= TOP_ROWS {
        return Ok((FILES, JsonValue::Array(files.to_vec())));
    }
    // One level at a time: (first path, the row's canonical text).
    let mut rows = Vec::with_capacity(files.len());
    for (path, row) in paths.into_iter().zip(files) {
        rows.push((path, canonicalize(row)?));
    }
    let mut key = FILES;
    let mut level = 0;
    while rows.len() > TOP_ROWS {
        let mut above = Vec::new();
        let mut from = 0;
        for at in 1..=rows.len() {
            let held = at - from;
            let cut = at == rows.len()
                || held >= MAX_PART
                || (held >= MIN_PART && cuts(rows[at].0, level));
            if cut {
                let first = rows[from].0;
                let hash = store(&part_bytes(key, &rows[from..at]))?;
                above.push((first, canonicalize(&parts_row(first, &hash))?));
                from = at;
            }
        }
        rows = above;
        key = PARTS;
        level += 1;
    }
    let rows = rows.iter().map(|(_, row)| crate::parse_json(row));
    Ok((key, JsonValue::Array(rows.collect::<Result<_, _>>()?)))
}

fn parts_row(first: &str, hash: &ContentHash) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("first", JsonValue::from(first)),
        ("hash", JsonValue::from(hash.as_str())),
    ]))
}

/// The canonical bytes of `{key: rows}`.
fn part_bytes(key: &str, rows: &[(&str, String)]) -> Vec<u8> {
    let mut text = format!("{{\"{key}\":[");
    for (at, (_, row)) in rows.iter().enumerate() {
        if at > 0 {
            text.push(',');
        }
        text.push_str(row);
    }
    text.push_str("]}");
    text.into_bytes()
}

fn check_rising(paths: &[&str]) -> Result<(), CheckpointError> {
    match paths
        .windows(2)
        .find(|pair| path_order(pair[0], pair[1]) != Ordering::Less)
    {
        Some(pair) => Err(bad_list(format!(
            "{:?} does not come after {:?}",
            pair[1], pair[0]
        ))),
        None => Ok(()),
    }
}

/// The paths a part answers for: from `first` up to the next part's first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Covers {
    pub first: String,
    pub until: Option<String>,
}

impl fmt::Display for Covers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the files from {:?}", self.first)?;
        match &self.until {
            Some(until) => write!(f, " up to, not including, {until:?}"),
            None => f.write_str(" to the end of the list"),
        }
    }
}

impl Covers {
    /// `error`, met while reading `part`, with the files it is about. The
    /// code and the detail stay, so that it is judged as it was.
    pub fn name(&self, part: &PartRef, mut error: CheckpointError) -> CheckpointError {
        error.message = format!(
            "the part of the file list that has {self} cannot be used: {}",
            error.message
        );
        error
            .detail
            .set("part", JsonValue::from(part.hash.as_str()));
        error
            .detail
            .set("covers", JsonValue::from(self.to_string()));
        error
    }
}

/// What a [`ListWalk`] tells its caller, in the order of the list.
pub trait ListVisit<E> {
    /// The rows of one part, or of the payload.
    fn files(&mut self, rows: Vec<JsonValue>) -> Result<(), E>;
    /// A part is about to be read.
    fn enter(&mut self, _part: &PartRef, _covers: &Covers) -> Result<(), E> {
        Ok(())
    }
    /// Everything below the part was told.
    fn leave(&mut self, _part: &PartRef) -> Result<(), E> {
        Ok(())
    }
    /// A part that this walk was in before; it is not read again.
    fn again(&mut self, _part: &PartRef) -> Result<(), E> {
        Ok(())
    }
    /// A part that cannot be read, or is none. `Err` ends the walk; `Ok` goes
    /// on behind it, and what it covers has NOT been told.
    fn broken(&mut self, _part: &PartRef, covers: &Covers, error: E) -> Result<(), E>;
}

/// What is known of a part once it was read.
#[derive(Clone)]
struct Read {
    first: String,
    last: String,
    rows: usize,
    levels: usize,
}

/// The parts that a walk over many lists was in, so that what the lists share
/// is read once. `None`: something in it was broken.
#[derive(Default)]
pub struct KnownParts(HashMap<ContentHash, Option<Read>>);

/// Reads lists, and refuses any that [`write_list`] could not have made but
/// for the place of its cuts. Paths rise over the whole list, so no part can
/// be in it twice and the work is bounded by the bytes that are there.
pub struct ListWalk<'a, F> {
    fetch: F,
    known: Option<&'a mut KnownParts>,
}

impl<'a, F> ListWalk<'a, F> {
    /// A walk that reads every part of every list. `fetch` returns bytes that
    /// were checked against their id.
    pub fn new(fetch: F) -> Self {
        ListWalk { fetch, known: None }
    }

    /// A walk that does not go again into the parts in `known`.
    pub fn over_many(fetch: F, known: &'a mut KnownParts) -> Self {
        ListWalk {
            fetch,
            known: Some(known),
        }
    }

    pub fn walk<E, R>(&mut self, list: List, visit: &mut dyn ListVisit<E>) -> Result<(), E>
    where
        F: FnMut(&ContentHash) -> Result<Vec<u8>, R>,
        E: From<CheckpointError> + From<R>,
    {
        check_shape(&list, None)?;
        let below = self.below(list, None, 0, visit)?;
        if below.is_some_and(|read| read.rows > MAX_ROWS) {
            return Err(bad_list(format!("more than {MAX_ROWS} rows")).into());
        }
        Ok(())
    }

    /// The rows of a list that passed [`check_shape`], and all below them.
    /// `None` when some part below was broken.
    fn below<E, R>(
        &mut self,
        list: List,
        until: Option<&str>,
        level: usize,
        visit: &mut dyn ListVisit<E>,
    ) -> Result<Option<Read>, E>
    where
        F: FnMut(&ContentHash) -> Result<Vec<u8>, R>,
        E: From<CheckpointError> + From<R>,
    {
        let parts = match list {
            List::Files(rows) => {
                let path =
                    |row: Option<&JsonValue>| row.map_or(Ok(""), row_path).map(str::to_string);
                let read = Read {
                    first: path(rows.first())?,
                    last: path(rows.last())?,
                    rows: rows.len(),
                    levels: 0,
                };
                visit.files(rows)?;
                return Ok(Some(read));
            }
            List::Parts(parts) => parts,
        };
        let mut all = Some(Read {
            first: parts[0].first.clone(),
            last: String::new(),
            rows: 0,
            levels: 0,
        });
        for (at, part) in parts.iter().enumerate() {
            let covers = Covers {
                first: part.first.clone(),
                until: parts
                    .get(at + 1)
                    .map(|next| next.first.as_str())
                    .or(until)
                    .map(str::to_string),
            };
            let read = self.part(part, &covers, level + 1, visit)?;
            all = all.zip(read).map(|(all, read)| Read {
                first: all.first,
                last: read.last,
                rows: all.rows.saturating_add(read.rows),
                levels: all.levels.max(read.levels + 1),
            });
        }
        Ok(all)
    }

    fn part<E, R>(
        &mut self,
        part: &PartRef,
        covers: &Covers,
        level: usize,
        visit: &mut dyn ListVisit<E>,
    ) -> Result<Option<Read>, E>
    where
        F: FnMut(&ContentHash) -> Result<Vec<u8>, R>,
        E: From<CheckpointError> + From<R>,
    {
        let known = self
            .known
            .as_ref()
            .and_then(|known| known.0.get(&part.hash));
        let read = match known.cloned() {
            Some(read) => {
                visit.again(part)?;
                read
            }
            None => {
                visit.enter(part, covers)?;
                let read = match self.open::<E, R>(part, level) {
                    Ok(list) => self.below(list, covers.until.as_deref(), level, visit)?,
                    Err(error) => {
                        visit.broken(part, covers, error)?;
                        None
                    }
                };
                visit.leave(part)?;
                if let Some(known) = &mut self.known {
                    known.0.insert(part.hash.clone(), read.clone());
                }
                read
            }
        };
        let Some(read) = read else {
            return Ok(None);
        };
        // Its place in this list, which a part known from another one can miss.
        let ends_before = |until: &String| path_order(&read.last, until) == Ordering::Less;
        let why = if read.first != part.first {
            format!(
                "a part begins with {:?}, not with {:?}",
                read.first, part.first
            )
        } else if !covers.until.as_ref().is_none_or(ends_before) {
            format!("{:?} is in the wrong part", read.last)
        } else if level + read.levels > MAX_LEVELS {
            format!("more than {MAX_LEVELS} levels of parts")
        } else {
            return Ok(Some(read));
        };
        visit.broken(part, covers, bad_list(why).into())?;
        Ok(None)
    }

    fn open<E, R>(&mut self, part: &PartRef, level: usize) -> Result<List, E>
    where
        F: FnMut(&ContentHash) -> Result<Vec<u8>, R>,
        E: From<CheckpointError> + From<R>,
    {
        if level > MAX_LEVELS {
            return Err(bad_list(format!("more than {MAX_LEVELS} levels of parts")).into());
        }
        let list = List::from_part(&(self.fetch)(&part.hash)?)?;
        check_shape(&list, Some(&part.first))?;
        Ok(list)
    }
}

/// Paths that rise, and, in a part, a first row that is what its `first` says.
fn check_shape(list: &List, first: Option<&str>) -> Result<(), CheckpointError> {
    let paths = match list {
        List::Files(rows) => rows.iter().map(row_path).collect::<Result<Vec<_>, _>>()?,
        List::Parts(parts) => parts.iter().map(|part| part.first.as_str()).collect(),
    };
    check_rising(&paths)?;
    match (first, paths.first(), list) {
        (Some(_), None, _) | (None, None, List::Parts(_)) => Err(bad_list("a part is empty")),
        (Some(first), Some(found), _) if first != *found => Err(bad_list(format!(
            "a part begins with {found:?}, not with {first:?}"
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "files_list/tests.rs"]
mod tests;
