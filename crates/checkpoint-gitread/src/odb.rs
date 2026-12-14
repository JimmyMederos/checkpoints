//! The object database: loose objects, packs (index v2, ofs and ref deltas).
//! This module is the removal boundary of the `miniz_oxide` dependency.
//!
//! Returned objects are hashed and compared with the requested id to detect
//! ordinary corruption. Hashing refuses supported SHA-1 collision attack
//! conditions; it does not restore general collision resistance (H105) or make
//! repository reads an atomic snapshot. Pack files are NOT hashed whole; their
//! trailer is compared with the pack index. Requested returned objects are
//! verified individually, including cache returns; packed intermediate bases
//! and deltas are not each independently hashed here.

use crate::retained::Charged;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::budget::Budget;
use crate::error::{ct, CannotTell, Reason, Result};
use crate::fsio::Dir;
use crate::hash::{hash_object, Oid};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Commit => "commit",
            Kind::Tree => "tree",
            Kind::Blob => "blob",
            Kind::Tag => "tag",
        }
    }

    fn parse(s: &[u8]) -> Option<Kind> {
        Some(match s {
            b"commit" => Kind::Commit,
            b"tree" => Kind::Tree,
            b"blob" => Kind::Blob,
            b"tag" => Kind::Tag,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Object {
    pub kind: Kind,
    pub data: Rc<Charged<Vec<u8>>>,
}

mod loose;
mod pack;
mod packed;
pub(crate) use loose::inflate_for_testing;
use loose::{copy_loose_body, inflate_loose_owned, into_owned_object};
#[cfg(test)]
use pack::pack_path;
use pack::{Pack, MAX_PACKS};
pub(crate) use packed::apply_delta;

fn loose_input_cap(max_object: u64) -> Result<u64> {
    max_object
        .checked_add(max_object / 64)
        .and_then(|n| n.checked_add(4096))
        .ok_or_else(|| {
            CannotTell::new(Reason::BudgetSize, "loose input limit is not representable")
        })
}

fn loose_output_limit(max_object: u64) -> Result<usize> {
    max_object
        .checked_add(64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| {
            CannotTell::new(
                Reason::BudgetSize,
                "loose output limit is not representable",
            )
        })
}

type CachedObjects =
    HashMap<(usize, u64), (Kind, Rc<Charged<Vec<u8>>>, crate::budget::Reservation)>;

struct Cache {
    map: CachedObjects,
    bytes: usize,
}

const CACHE_CAP: usize = 48 << 20;
const CACHE_ITEM_MAX: usize = 4 << 20;
fn loose_path(oid: &Oid) -> [u8; 41] {
    let hex = oid.hex_bytes();
    let mut path = [0; 41];
    path[..2].copy_from_slice(&hex[..2]);
    path[2] = b'/';
    path[3..].copy_from_slice(&hex[2..]);
    path
}

pub(crate) struct Odb {
    objects: Dir,
    packs: RefCell<Option<Rc<Charged<Vec<Pack>>>>>,
    cache: RefCell<Cache>,
    /// The object stores `objects/info/alternates` names, nested ones
    /// included, in git's search order (empty unless the repository was
    /// opened to follow them). Each has no alternates of its own.
    alternates: Vec<Odb>,
}

/// The deepest `info/alternates` git reads (the repository's own is depth
/// 0; git's `link_alt_odb_entries` gives up past 5).
const MAX_ALTERNATE_DEPTH: usize = 5;
/// The most alternate object stores followed in all.
const MAX_ALTERNATES: usize = 64;

/// The entries of an `info/alternates` file as git's `parse_alternates`
/// reads them: split on `\n` only, an empty entry or one starting with `#`
/// skipped, nothing trimmed (a `\r` or a space is part of the path, and a
/// line of spaces is a relative path to git).
fn alternate_entries(bytes: &[u8]) -> Vec<&[u8]> {
    bytes
        .split(|c| *c == b'\n')
        .filter(|entry| !entry.is_empty() && entry[0] != b'#')
        .collect()
}

/// The path of an entry the reader follows: an absolute path, as `git clone
/// --shared` and `--reference` write it. Anything git would read
/// differently, or that names a path git would resolve against the store
/// (relative, which includes a line of spaces), or quoted, or holding a
/// `\r`, a NUL or bytes that are not UTF-8, is refused: git reads it.
fn followed_entry(entry: &[u8]) -> Result<&str> {
    let refuse = |why: &str| {
        ct(
            Reason::Alternates,
            format!("objects/info/alternates names an entry {why}; git reads it"),
        )
    };
    if entry.contains(&b'\r') || entry.contains(&0) {
        return refuse("holding a carriage return or a NUL");
    }
    let Ok(text) = std::str::from_utf8(entry) else {
        return refuse("that is not UTF-8");
    };
    if text.starts_with('"') {
        return refuse("that is quoted");
    }
    if !std::path::Path::new(text).is_absolute() {
        return refuse(&format!("{text:?}, which is not an absolute path"));
    }
    Ok(text)
}

impl Odb {
    pub fn new(objects: Dir) -> Odb {
        Odb {
            objects,
            packs: RefCell::new(None),
            cache: RefCell::new(Cache {
                map: HashMap::new(),
                bytes: 0,
            }),
            alternates: Vec::new(),
        }
    }

    /// Refuse `objects/info/http-alternates` that names anything, and
    /// promisor packs here or in any alternate. `objects/info/alternates`
    /// is refused too unless `follow_alternates`; then every store it names
    /// (an absolute path, as `git clone --shared` and `--reference` write
    /// it; nested alternates followed as deep as git follows them) is
    /// opened and searched after this one. Objects read from an alternate
    /// are verified against their ids like any other.
    pub fn check_shape(&mut self, follow_alternates: bool, budget: &Budget) -> Result<()> {
        let mut seen = vec![self.objects.identity()?];
        let mut found = Vec::new();
        Self::shape_of(
            &self.objects,
            follow_alternates,
            0,
            &mut seen,
            &mut found,
            budget,
        )?;
        self.alternates = found;
        Ok(())
    }

    fn shape_of(
        objects: &Dir,
        follow_alternates: bool,
        depth: usize,
        seen: &mut Vec<checkpoint_fs::HandleIdentity>,
        found: &mut Vec<Odb>,
        budget: &Budget,
    ) -> Result<()> {
        // Never followed (git reads it only for dumb-HTTP fetches): refused
        // before anything it would sit beside is opened.
        if let Some(b) = objects.read("info/http-alternates", 1 << 20, budget)? {
            let useful = b
                .split(|c| *c == b'\n')
                .any(|l| !l.iter().all(u8::is_ascii_whitespace) && l.first() != Some(&b'#'));
            if useful {
                return ct(
                    Reason::Alternates,
                    "objects/info/http-alternates names another object store",
                );
            }
        }
        if let Some(b) = objects.read("info/alternates", 1 << 20, budget)? {
            let entries = alternate_entries(&b);
            if !entries.is_empty() {
                if !follow_alternates {
                    return ct(
                        Reason::Alternates,
                        "objects/info/alternates names another object store",
                    );
                }
                if depth > MAX_ALTERNATE_DEPTH {
                    return ct(
                        Reason::Alternates,
                        "alternate object stores are nested deeper than git follows them",
                    );
                }
            }
            for entry in entries {
                let dir = Dir::open_root(std::path::Path::new(followed_entry(entry)?))?;
                let id = dir.identity()?;
                if seen.contains(&id) {
                    continue;
                }
                seen.push(id);
                if found.len() >= MAX_ALTERNATES {
                    return ct(Reason::Alternates, "too many alternate object stores");
                }
                // This store first, then the ones it borrows from.
                found.push(Odb::new(dir.reopen()?));
                Self::shape_of(&dir, true, depth + 1, seen, found, budget)?;
            }
        }
        if let Some(entries) = objects.list("pack", MAX_PACKS as u64 * 8)? {
            if entries
                .iter()
                .any(|e| e.name.as_encoded_bytes().ends_with(b".promisor"))
            {
                return ct(Reason::PartialClone, "objects/pack holds a .promisor file");
            }
        }
        Ok(())
    }

    /// Whether the object exists (no hashing, no inflating).
    pub fn has(&self, oid: &Oid, budget: &Budget) -> Result<bool> {
        if self.has_here(oid, budget)? {
            return Ok(true);
        }
        for alternate in &self.alternates {
            if alternate.has_here(oid, budget)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn has_here(&self, oid: &Oid, budget: &Budget) -> Result<bool> {
        for p in self.packs(budget)?.iter() {
            if p.find(oid)?.is_some() {
                return Ok(true);
            }
        }
        let path = loose_path(oid);
        Ok(matches!(
            self.objects.meta(std::str::from_utf8(&path).expect("loose path is ASCII"))?,
            Some(m) if m.kind == checkpoint_fs::EntryKind::File
        ))
    }

    /// The object from this store alone (packs, then loose), unverified.
    fn read_here(&self, oid: &Oid, budget: &Budget) -> Result<Option<Object>> {
        let packs = self.packs(budget)?;
        match self.locate(&packs, oid)? {
            Some((pi, off)) => self.read_packed(&packs, pi, off, budget).map(Some),
            None => self.read_loose(oid, budget),
        }
    }

    /// Read, inflate, resolve deltas and verify the hash.
    pub fn read(&self, oid: &Oid, budget: &Budget) -> Result<Object> {
        budget.tick()?;
        let mut obj = self.read_here(oid, budget)?;
        for alternate in &self.alternates {
            if obj.is_some() {
                break;
            }
            obj = alternate.read_here(oid, budget)?;
        }
        let Some(obj) = obj else {
            return ct(
                Reason::MissingObject,
                format!("object {oid} does not exist"),
            );
        };
        let got = hash_object(obj.kind.name(), &obj.data)?;
        if got != *oid {
            return ct(
                Reason::CorruptObject,
                format!("object {oid} hashes to {got}"),
            );
        }
        Ok(obj)
    }

    fn locate(&self, packs: &[Pack], oid: &Oid) -> Result<Option<(usize, u64)>> {
        for (i, p) in packs.iter().enumerate() {
            if let Some(off) = p.find(oid)? {
                return Ok(Some((i, off)));
            }
        }
        Ok(None)
    }

    fn read_loose(&self, oid: &Oid, budget: &Budget) -> Result<Option<Object>> {
        let path = loose_path(oid);
        let cap = loose_input_cap(budget.limits.max_object)?;
        let Some(raw) = self.objects.read(
            std::str::from_utf8(&path).expect("loose path is ASCII"),
            cap,
            budget,
        )?
        else {
            return Ok(None);
        };
        let limit = loose_output_limit(budget.limits.max_object)?;
        let data = inflate_loose_owned(&raw, limit, &format!("loose object {oid}"), budget)?;
        let bad = |why: &str| CannotTell::new(Reason::CorruptObject, format!("loose {oid}: {why}"));
        let nul = data
            .iter()
            .take(40)
            .position(|b| *b == 0)
            .ok_or_else(|| bad("no header"))?;
        let (k, len) = {
            let head = &data[..nul];
            let sp = head
                .iter()
                .position(|b| *b == b' ')
                .ok_or_else(|| bad("header"))?;
            (&head[..sp], &head[sp + 1..])
        };
        let kind = Kind::parse(k).ok_or_else(|| bad("unknown object type"))?;
        if len.is_empty() || len.len() > 12 || !len.iter().all(u8::is_ascii_digit) {
            return Err(bad("header length"));
        }
        let want: usize = std::str::from_utf8(len)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| bad("header length"))?;
        if want != data.len() - nul - 1 {
            return Err(bad("the header length does not match the content"));
        }
        if want as u64 > budget.limits.max_object {
            return ct(Reason::BudgetSize, format!("object {oid} is {want} bytes"));
        }
        let body = copy_loose_body(&data[nul + 1..], budget)?;
        Ok(Some(into_owned_object(body, kind)))
    }

    fn remember(
        &self,
        pi: usize,
        off: u64,
        kind: Kind,
        d: &Rc<Charged<Vec<u8>>>,
        budget: &Budget,
    ) -> Result<()> {
        if d.len() > CACHE_ITEM_MAX {
            return Ok(());
        }
        let mut c = self.cache.borrow_mut();
        if c.bytes + d.len() > CACHE_CAP {
            c.map.clear();
            c.bytes = 0;
        }
        if let Some((old_kind, old_data, _entry)) = c.map.get_mut(&(pi, off)) {
            *old_kind = kind;
            *old_data = Rc::clone(d);
            c.bytes += d.len();
            return Ok(());
        }
        // Hash-table control bytes/buckets are implementation metadata; the
        // logical key/value payload is admitted once per retained entry.
        let entry = budget
            .reserve(std::mem::size_of::<((usize, u64), Kind, Rc<Charged<Vec<u8>>>)>() as u64)?;
        c.map
            .try_reserve(1)
            .map_err(|_| CannotTell::new(Reason::BudgetMemory, "allocate object cache entry"))?;
        c.map.insert((pi, off), (kind, Rc::clone(d), entry));
        c.bytes += d.len();
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/cache_memory.rs"]
mod cache_memory_tests;

#[cfg(test)]
mod tests {
    use super::inflate_for_testing as inflate;
    use super::*;
    use crate::budget::Limits;
    use miniz_oxide::deflate::compress_to_vec_zlib;

    #[test]
    fn inflate_round_trip() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i % 7) as u8).collect();
        let z = compress_to_vec_zlib(&data, 6);
        assert_eq!(inflate(&z, 5000, "t").unwrap(), data);
    }

    #[test]
    fn loose_limits_preserve_small_caps_and_refuse_unrepresentable_values() {
        for (object, input, output) in [(0, 4096, 64), (64, 4161, 128), (1024, 5136, 1088)] {
            assert_eq!(loose_input_cap(object).unwrap(), input);
            assert_eq!(loose_output_limit(object).unwrap(), output);
        }
        for object in [u64::MAX, u64::MAX - 63] {
            let input = std::panic::catch_unwind(|| loose_input_cap(object));
            assert!(input.is_ok(), "input cap arithmetic must not panic");
            assert_eq!(input.unwrap().unwrap_err().reason, Reason::BudgetSize);
            let output = std::panic::catch_unwind(|| loose_output_limit(object));
            assert!(output.is_ok(), "output cap arithmetic must not panic");
            assert_eq!(output.unwrap().unwrap_err().reason, Reason::BudgetSize);
        }
        // This limit is a cap, not an allocation request. No heap allocation or
        // Layout limit is imposed merely for representing it.
        assert_eq!(
            loose_output_limit(usize::MAX as u64 - 64).unwrap(),
            usize::MAX
        );
        #[cfg(target_pointer_width = "32")]
        assert_eq!(
            loose_output_limit(u64::from(u32::MAX) + 1)
                .unwrap_err()
                .reason,
            Reason::BudgetSize
        );
    }

    #[test]
    fn inflate_bomb_is_refused_without_materialising() {
        // 64 MiB of zeros compresses to ~64 KiB.
        let data = vec![0u8; 64 << 20];
        let z = compress_to_vec_zlib(&data, 9);
        assert!(z.len() < 200_000);
        let e = inflate(&z, 1 << 20, "bomb").unwrap_err();
        assert_eq!(e.reason, Reason::InflateBomb);
        // The same stream under a sufficient limit is fine.
        assert_eq!(inflate(&z, 64 << 20, "ok").unwrap().len(), 64 << 20);
    }

    #[test]
    fn inflate_rejects_truncation_and_bit_flips() {
        let data = b"hello hello hello hello hello hello".to_vec();
        let z = compress_to_vec_zlib(&data, 6);
        assert_eq!(
            inflate(&z[..z.len() - 3], 100, "t").unwrap_err().reason,
            Reason::CorruptObject
        );
        let mut bad = z.clone();
        let n = bad.len();
        bad[n - 1] ^= 1; // adler32
        assert!(inflate(&bad, 100, "t").is_err());
        assert!(inflate(b"", 100, "t").is_err());
        assert!(inflate(&[0x78, 0x9c], 100, "t").is_err());
    }

    fn b() -> Budget {
        Budget::new(&Limits::default())
    }

    #[test]
    fn delta_copy_and_insert() {
        let base = b"0123456789";
        // src=10, dst=7: copy off=2 len=4 ("2345"), insert "xyz".
        let d = [10u8, 7, 0x80 | 0x01 | 0x10, 2, 4, 3, b'x', b'y', b'z'];
        assert_eq!(apply_delta(base, &d, &b()).unwrap(), b"2345xyz");
    }

    #[test]
    fn delta_refusals() {
        let base = b"0123456789";
        let bud = b();
        // wrong base size
        assert!(apply_delta(base, &[9, 1, 1, b'x'], &bud).is_err());
        // copy out of range
        assert!(apply_delta(base, &[10, 4, 0x80 | 0x01 | 0x10, 8, 4], &bud).is_err());
        // opcode 0
        assert!(apply_delta(base, &[10, 1, 0], &bud).is_err());
        // result shorter than declared
        assert!(apply_delta(base, &[10, 5, 1, b'x'], &bud).is_err());
        // result longer than declared
        assert!(apply_delta(base, &[10, 1, 2, b'x', b'y'], &bud).is_err());
        // truncated insert
        assert!(apply_delta(base, &[10, 3, 3, b'x'], &bud).is_err());
        // size varint that never ends
        assert!(apply_delta(base, &[0xff; 20], &bud).is_err());
        // a declared result over the object cap
        let small = Budget::new(&Limits {
            max_object: 8,
            ..Limits::default()
        });
        assert_eq!(
            apply_delta(base, &[10, 100, 1, b'x'], &small)
                .unwrap_err()
                .reason,
            Reason::BudgetSize
        );
    }
}
