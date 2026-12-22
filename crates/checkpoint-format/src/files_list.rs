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

use std::borrow::Cow;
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
    /// Take the list out of a payload, whose other keys stay. Exactly one of
    /// the two keys must be there, and nothing that codec 1 reads. Its rows
    /// are whole and their paths rise.
    pub fn take_from(payload: &mut JsonObject) -> Result<List, CheckpointError> {
        if payload.contains_key("entries") {
            return Err(unknown_part("it has \"entries\", as only codec 1 has"));
        }
        let list = match (payload.remove(FILES), payload.remove(PARTS)) {
            (Some(JsonValue::Array(rows)), None) => List::Files(rows),
            (None, Some(JsonValue::Array(rows))) => {
                List::Parts(rows.into_iter().map(part_ref).collect::<Result<_, _>>()?)
            }
            (Some(_), Some(_)) => return Err(unknown_part("it has both \"files\" and \"parts\"")),
            (None, None) => return Err(unknown_part("it has neither \"files\" nor \"parts\"")),
            _ => return Err(unknown_part("its rows are not a list")),
        };
        let paths = match &list {
            List::Files(rows) => rows.iter().map(row_path).collect::<Result<Vec<_>, _>>()?,
            List::Parts(parts) if parts.is_empty() => return Err(bad_list("a part is empty")),
            List::Parts(parts) => parts.iter().map(|part| part.first.as_str()).collect(),
        };
        check_rising(&paths)?;
        Ok(list)
    }

    fn from_part(bytes: &[u8]) -> Result<List, CheckpointError> {
        let mut object = crate::parse_json_bytes(bytes)?
            .into_object()
            .ok_or_else(|| unknown_part("it is not an object"))?;
        let list = List::take_from(&mut object)?;
        if let Some(key) = object.keys().next() {
            return Err(unknown_part(format!("it has the key {key:?}")));
        }
        if list == List::Files(Vec::new()) {
            return Err(bad_list("a part is empty"));
        }
        Ok(list)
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
    let mut row = row.into_object().unwrap_or_default();
    let mut text = |key| match row.remove(key) {
        Some(JsonValue::Str(text)) => Ok(text),
        _ => Err(unknown_part(format!("a row of parts has no {key:?}"))),
    };
    let (first, hash) = (text("first")?, ContentHash::new(text("hash")?)?);
    if let Some(key) = row.keys().next() {
        return Err(unknown_part(format!("a row of parts has the key {key:?}")));
    }
    Ok(PartRef { first, hash })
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
    // One level at a time: (first path, row).
    let mut rows: Vec<(&str, Cow<JsonValue>)> = paths
        .into_iter()
        .zip(files.iter().map(Cow::Borrowed))
        .collect();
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
                let hash = store(&part_bytes(key, &rows[from..at])?)?;
                above.push((first, Cow::Owned(parts_row(first, &hash))));
                from = at;
            }
        }
        rows = above;
        key = PARTS;
        level += 1;
    }
    let rows = rows.into_iter().map(|(_, row)| row.into_owned());
    Ok((key, JsonValue::Array(rows.collect())))
}

fn parts_row(first: &str, hash: &ContentHash) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("first", JsonValue::from(first)),
        ("hash", JsonValue::from(hash.as_str())),
    ]))
}

/// The canonical bytes of `{key: rows}`.
fn part_bytes(key: &str, rows: &[(&str, Cow<JsonValue>)]) -> Result<Vec<u8>, CheckpointError> {
    let mut text = format!("{{\"{key}\":[");
    for (at, (_, row)) in rows.iter().enumerate() {
        if at > 0 {
            text.push(',');
        }
        text.push_str(&canonicalize(row)?);
    }
    text.push_str("]}");
    Ok(text.into_bytes())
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
    /// A part known from before, which is not read again. `broken` was told
    /// of it, or of something below it, if it is not `sound`.
    fn again(&mut self, _part: &PartRef, _covers: &Covers, _sound: bool) -> Result<(), E> {
        Ok(())
    }
    /// A part that cannot be read, is none, or does not belong in this place.
    /// `Err` ends the walk; `Ok` goes on behind it, and nothing of what it
    /// covers was told here.
    fn broken(&mut self, _part: &PartRef, covers: &Covers, error: E) -> Result<(), E>;
}

/// What was read of a part: true in every list that has it.
#[derive(Clone)]
struct Seen {
    first: String,
    /// The last path that is known to be in it: at the end that of its last
    /// file, before that of its own last row.
    last: String,
    rows: usize,
    levels: usize,
    /// Everything below it was told, and all of it is sound.
    whole: bool,
}

impl Seen {
    fn of(list: &List) -> Seen {
        let (ends, files) = match list {
            List::Files(rows) => {
                let ends = [rows.first(), rows.last()];
                (
                    ends.map(|row| row.and_then(|row| row_path(row).ok())),
                    Some(rows.len()),
                )
            }
            List::Parts(parts) => {
                let ends = [parts.first(), parts.last()];
                (ends.map(|part| part.map(|part| part.first.as_str())), None)
            }
        };
        let [first, last] = ends.map(|path| path.unwrap_or_default().to_string());
        Seen {
            first,
            last,
            rows: files.unwrap_or(0),
            levels: 0,
            whole: files.is_some(),
        }
    }

    /// Why the part cannot be where a list has it, on `level`. That says
    /// nothing about the part, which another list may have in its place.
    fn misplaced(&self, part: &PartRef, covers: &Covers, level: usize) -> Option<String> {
        let ends_before = |until: &String| path_order(&self.last, until) == Ordering::Less;
        if self.first != part.first {
            let (found, said) = (&self.first, &part.first);
            Some(format!("a part begins with {found:?}, not with {said:?}"))
        } else if !covers.until.as_ref().is_none_or(ends_before) {
            Some(format!("{:?} is in the wrong part", self.last))
        } else if level + self.levels > MAX_LEVELS {
            Some(format!("more than {MAX_LEVELS} levels of parts"))
        } else {
            None
        }
    }
}

/// Why a part was not told to its end.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Flaw {
    /// It, or something below it, is broken: so it is in every list.
    Itself,
    /// Something is not in its place, which another list can have right.
    Place,
}

/// The parts that a walk was in, so that each is read once, also over many
/// lists. `None`: broken in itself, and the visitor went on behind it.
#[derive(Default)]
pub struct KnownParts(HashMap<ContentHash, Option<Seen>>);

/// Reads lists, and refuses any that [`write_list`] could not have made but
/// for the place of its cuts. A part is held to its place, and the list to its
/// length, before anything of it is told or entered. So the paths that are
/// told rise over the whole list, also behind a broken part, and no part is
/// entered twice in one list.
pub struct ListWalk<'a, F> {
    fetch: F,
    known: &'a mut KnownParts,
    /// The rows that the list has so far.
    rows: usize,
    max_rows: usize,
}

impl<'a, F> ListWalk<'a, F> {
    /// `fetch` returns bytes that were checked against their id. The walk
    /// does not go again into the parts in `known`.
    pub fn new(fetch: F, known: &'a mut KnownParts) -> Self {
        ListWalk {
            fetch,
            known,
            rows: 0,
            max_rows: MAX_ROWS,
        }
    }

    pub fn walk<E, R>(&mut self, list: List, visit: &mut dyn ListVisit<E>) -> Result<(), E>
    where
        F: FnMut(&ContentHash) -> Result<Vec<u8>, R>,
        E: From<CheckpointError> + From<R>,
    {
        self.rows = 0;
        self.tell(list, None, 0, visit).map(drop)
    }

    fn count(&mut self, rows: usize) -> Result<(), CheckpointError> {
        self.rows = self.rows.saturating_add(rows);
        if self.rows > self.max_rows {
            return Err(bad_list(format!("more than {} rows", self.max_rows)));
        }
        Ok(())
    }

    /// Tell a list that is in its place, and all below it.
    fn tell<E, R>(
        &mut self,
        list: List,
        until: Option<&str>,
        level: usize,
        visit: &mut dyn ListVisit<E>,
    ) -> Result<Result<Seen, Flaw>, E>
    where
        F: FnMut(&ContentHash) -> Result<Vec<u8>, R>,
        E: From<CheckpointError> + From<R>,
    {
        let seen = Seen::of(&list);
        let parts = match list {
            List::Files(rows) => {
                self.count(rows.len())?;
                visit.files(rows)?;
                return Ok(Ok(seen));
            }
            List::Parts(parts) => parts,
        };
        let mut all = Ok(Seen {
            whole: true,
            ..seen
        });
        for (at, part) in parts.iter().enumerate() {
            let next = parts.get(at + 1).map(|next| next.first.as_str());
            let covers = Covers {
                first: part.first.clone(),
                until: next.or(until).map(str::to_string),
            };
            all = match (all, self.part(part, &covers, level + 1, visit)?) {
                (Ok(all), Ok(read)) => Ok(Seen {
                    last: read.last,
                    rows: all.rows + read.rows,
                    levels: all.levels.max(read.levels + 1),
                    ..all
                }),
                (Err(all), Err(flaw)) => Err(all.max(flaw)),
                (Err(flaw), _) | (_, Err(flaw)) => Err(flaw),
            };
        }
        Ok(all)
    }

    fn part<E, R>(
        &mut self,
        part: &PartRef,
        covers: &Covers,
        level: usize,
        visit: &mut dyn ListVisit<E>,
    ) -> Result<Result<Seen, Flaw>, E>
    where
        F: FnMut(&ContentHash) -> Result<Vec<u8>, R>,
        E: From<CheckpointError> + From<R>,
    {
        match self.known.0.get(&part.hash) {
            Some(None) => {
                visit.again(part, covers, false)?;
                return Ok(Err(Flaw::Itself));
            }
            Some(Some(seen)) => {
                if let Some(why) = seen.misplaced(part, covers, level) {
                    visit.broken(part, covers, bad_list(why).into())?;
                    return Ok(Err(Flaw::Place));
                }
                if seen.whole {
                    let seen = seen.clone();
                    self.count(seen.rows)?;
                    visit.again(part, covers, true)?;
                    return Ok(Ok(seen));
                }
            }
            None => {}
        }
        visit.enter(part, covers)?;
        let found = self.enter(part, covers, level, visit)?;
        visit.leave(part)?;
        // Not kept if the walk ends at it: the next one has to say it again.
        match &found {
            Ok(seen) => self.known.0.insert(part.hash.clone(), Some(seen.clone())),
            Err(Flaw::Itself) => self.known.0.insert(part.hash.clone(), None),
            Err(Flaw::Place) => None,
        };
        Ok(found)
    }

    fn enter<E, R>(
        &mut self,
        part: &PartRef,
        covers: &Covers,
        level: usize,
        visit: &mut dyn ListVisit<E>,
    ) -> Result<Result<Seen, Flaw>, E>
    where
        F: FnMut(&ContentHash) -> Result<Vec<u8>, R>,
        E: From<CheckpointError> + From<R>,
    {
        let bytes = (self.fetch)(&part.hash).map_err(E::from);
        let list = match bytes.and_then(|bytes| Ok(List::from_part(&bytes)?)) {
            Ok(list) => list,
            Err(error) => {
                visit.broken(part, covers, error)?;
                return Ok(Err(Flaw::Itself));
            }
        };
        let seen = Seen::of(&list);
        let misplaced = seen.misplaced(part, covers, level);
        // Enough to know it by, should it be named in a wrong place again.
        let opened = Seen {
            whole: false,
            ..seen
        };
        self.known.0.insert(part.hash.clone(), Some(opened));
        if let Some(why) = misplaced {
            visit.broken(part, covers, bad_list(why).into())?;
            return Ok(Err(Flaw::Place));
        }
        self.tell(list, covers.until.as_deref(), level, visit)
    }
}

#[cfg(test)]
#[path = "files_list/tests.rs"]
mod tests;
