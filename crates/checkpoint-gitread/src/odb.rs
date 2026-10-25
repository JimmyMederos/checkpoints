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
use std::fs::File;
use std::rc::Rc;

use crate::budget::Budget;
use crate::error::{ct, CannotTell, Reason, Result};
use crate::fsio::{read_at, Dir};
use crate::hash::{hash_object, sha1, Oid};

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
pub(crate) use loose::inflate_for_testing;
use loose::{copy_loose_body, inflate_loose_owned, into_owned_object};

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

/// Decode a packed payload into fixed, already admitted storage. The caller
/// owns the output and decoder workspace; this helper never allocates either.
fn inflate_pack_fixed(
    input: &[u8],
    output: &mut [u8],
    state: &mut miniz_oxide::inflate::core::DecompressorOxide,
    what: &str,
    budget: &Budget,
) -> Result<usize> {
    use miniz_oxide::inflate::core::{decompress, inflate_flags::*};
    use miniz_oxide::inflate::TINFLStatus;

    const WINDOW: usize = 128 << 10;
    let (mut consumed, mut produced) = (0usize, 0usize);
    loop {
        budget.tick()?;
        let input_end = consumed.saturating_add(WINDOW).min(input.len());
        let output_end = produced.saturating_add(WINDOW).min(output.len());
        let mut flags = TINFL_FLAG_PARSE_ZLIB_HEADER | TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
        if input_end < input.len() {
            flags |= TINFL_FLAG_HAS_MORE_INPUT;
        }
        // Keep all earlier output visible: the decoder uses it as history.
        let (status, read, wrote) = decompress(
            state,
            &input[consumed..input_end],
            &mut output[..output_end],
            produced,
            flags,
        );
        if read > input_end - consumed || wrote > output_end - produced {
            return ct(
                Reason::CorruptObject,
                format!("{what}: invalid inflate positions"),
            );
        }
        consumed = consumed.checked_add(read).ok_or_else(|| {
            CannotTell::new(
                Reason::CorruptObject,
                "pack inflate input position overflow",
            )
        })?;
        produced = produced.checked_add(wrote).ok_or_else(|| {
            CannotTell::new(
                Reason::CorruptObject,
                "pack inflate output position overflow",
            )
        })?;
        match status {
            TINFLStatus::Done => return Ok(produced),
            TINFLStatus::HasMoreOutput if produced == output.len() => {
                return ct(
                    Reason::InflateBomb,
                    format!("{what}: the stream expands past {} bytes", output.len()),
                );
            }
            TINFLStatus::HasMoreOutput | TINFLStatus::NeedsMoreInput
                if (read != 0 || wrote != 0)
                    && (consumed < input.len() || produced < output.len()) => {}
            _ => {
                return ct(
                    Reason::CorruptObject,
                    format!("{what}: inflate failed ({status:?})"),
                );
            }
        }
    }
}

fn pack_sizes(size: u64, available: u64) -> Result<(usize, usize, u64)> {
    let bad_size = || {
        CannotTell::new(
            Reason::BudgetSize,
            "pack allocation size is not representable",
        )
    };
    let output = usize::try_from(size).map_err(|_| bad_size())?;
    std::alloc::Layout::array::<u8>(output).map_err(|_| bad_size())?;
    // Preserve the existing compressed window, with checked cap arithmetic.
    let input = size
        .checked_add(size / 512)
        .and_then(|n| n.checked_add(64))
        .ok_or_else(bad_size)?
        .min(available);
    let input = usize::try_from(input).map_err(|_| bad_size())?;
    std::alloc::Layout::array::<u8>(input).map_err(|_| bad_size())?;
    let workspace = std::alloc::Layout::array::<miniz_oxide::inflate::core::DecompressorOxide>(1)
        .map_err(|_| bad_size())?
        .size();
    let total = u64::try_from(input)
        .ok()
        .and_then(|n| n.checked_add(size))
        .and_then(|n| n.checked_add(u64::try_from(workspace).ok()?))
        .ok_or_else(bad_size)?;
    Ok((input, output, total))
}

/// Only used after payload has admitted all three storage requests together.
fn pack_storage<T>(count: usize) -> Result<Vec<T>> {
    let mut storage = Vec::new();
    storage
        .try_reserve_exact(count)
        .map_err(|_| CannotTell::new(Reason::BudgetMemory, "allocate pack decoder storage"))?;
    Ok(storage)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        b.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

const FANOUT: usize = 8;
const SHA_TABLE: usize = FANOUT + 256 * 4;

struct Pack {
    name: Charged<String>,
    idx: Charged<Vec<u8>>,
    n: usize,
    file: File,
    len: u64,
}

impl Pack {
    fn corrupt<T>(&self, why: &str) -> Result<T> {
        ct(Reason::CorruptPack, format!("{}: {why}", self.name))
    }

    fn fan(&self, i: usize) -> usize {
        be32(&self.idx, FANOUT + i * 4).unwrap_or(0) as usize
    }

    fn crc_table(&self) -> usize {
        SHA_TABLE + self.n * 20
    }

    fn off_table(&self) -> usize {
        self.crc_table() + self.n * 4
    }

    fn big_table(&self) -> usize {
        self.off_table() + self.n * 4
    }

    fn find(&self, oid: &Oid) -> Result<Option<u64>> {
        let first = oid.0[0] as usize;
        let lo0 = if first == 0 { 0 } else { self.fan(first - 1) };
        let (mut lo, mut hi) = (lo0, self.fan(first));
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let at = SHA_TABLE + mid * 20;
            let Some(sha) = self.idx.get(at..at + 20) else {
                return self.corrupt("index table out of range");
            };
            match sha.cmp(&oid.0[..]) {
                std::cmp::Ordering::Equal => {
                    let Some(o) = be32(&self.idx, self.off_table() + mid * 4) else {
                        return self.corrupt("offset table out of range");
                    };
                    let off = if o & 0x8000_0000 == 0 {
                        u64::from(o)
                    } else {
                        let i = (o & 0x7fff_ffff) as usize;
                        match be64(&self.idx, self.big_table() + i * 8) {
                            Some(v) => v,
                            None => return self.corrupt("large offset out of range"),
                        }
                    };
                    if off < 12 || off >= self.len.saturating_sub(20) {
                        return self.corrupt("object offset outside the pack");
                    }
                    return Ok(Some(off));
                }
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        Ok(None)
    }
}

/// A parsed pack entry header.
struct EntryHead {
    ty: u8,
    size: u64,
    /// Offset of the zlib stream.
    data: u64,
    /// For ofs-delta: distance back. For ref-delta: the base id.
    ofs: u64,
    base: Option<Oid>,
}

const ENTRY_PROBE_BYTES: usize = 1024;

/// One entry's bounded local read. Only successfully read bytes are valid;
/// no bytes or mutable storage survive into another entry or returned object.
struct EntryProbe {
    bytes: [u8; ENTRY_PROBE_BYTES],
    valid: usize,
    start: u64,
}

impl EntryProbe {
    fn payload_input(&self, data: u64, want: usize) -> Option<&[u8]> {
        let begin = usize::try_from(data.checked_sub(self.start)?).ok()?;
        let end = begin.checked_add(want)?;
        self.bytes.get(..self.valid)?.get(begin..end)
    }
}

type CachedObjects =
    HashMap<(usize, u64), (Kind, Rc<Charged<Vec<u8>>>, crate::budget::Reservation)>;

struct Cache {
    map: CachedObjects,
    bytes: usize,
}

const CACHE_CAP: usize = 48 << 20;
const CACHE_ITEM_MAX: usize = 4 << 20;
const MAX_PACKS: usize = 4096;

fn pack_path(parts: &[&str], budget: &Budget) -> Result<Charged<String>> {
    let length = parts.iter().try_fold(0usize, |total, part| {
        total
            .checked_add(part.len())
            .ok_or_else(|| CannotTell::new(Reason::BudgetSize, "pack pathname length overflow"))
    })?;
    let memory = budget.reserve(u64::try_from(length).map_err(|_| {
        CannotTell::new(
            Reason::BudgetSize,
            "pack pathname length is not representable",
        )
    })?)?;
    let mut text = String::new();
    text.try_reserve_exact(length)
        .map_err(|_| CannotTell::new(Reason::BudgetMemory, "allocate pack pathname"))?;
    for part in parts {
        text.push_str(part);
    }
    Ok(Charged::new(text, memory))
}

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
        }
    }

    /// Refuse `objects/info/alternates` (and its http cousin) that name
    /// anything; refuse promisor packs.
    pub fn check_shape(&self, budget: &Budget) -> Result<()> {
        for f in ["info/alternates", "info/http-alternates"] {
            if let Some(b) = self.objects.read(f, 1 << 20, budget)? {
                let useful = b
                    .split(|c| *c == b'\n')
                    .any(|l| !l.iter().all(u8::is_ascii_whitespace) && l.first() != Some(&b'#'));
                if useful {
                    return ct(
                        Reason::Alternates,
                        format!("objects/{f} names another object store"),
                    );
                }
            }
        }
        if let Some(entries) = self.objects.list("pack", MAX_PACKS as u64 * 8)? {
            if entries
                .iter()
                .any(|e| e.name.to_str().is_some_and(|n| n.ends_with(".promisor")))
            {
                return ct(Reason::PartialClone, "objects/pack holds a .promisor file");
            }
        }
        Ok(())
    }

    fn packs(&self, budget: &Budget) -> Result<Rc<Charged<Vec<Pack>>>> {
        if let Some(p) = &*self.packs.borrow() {
            return Ok(Rc::clone(p));
        }
        let memory;
        let mut packs = Vec::new();
        if let Some(entries) = self.objects.list("pack", MAX_PACKS as u64 * 8)? {
            // Borrow backend-owned names rather than copying every name. The
            // reader's view vector is separately admitted before allocation.
            let mut names_memory = budget.output();
            let mut names = names_memory.vec(entries.len())?;
            for e in &entries {
                let Some(name) = e.name.to_str() else {
                    return ct(Reason::Layout, "a non-UTF-8 name in objects/pack");
                };
                names.push(name);
            }
            names.sort_unstable();
            if names.iter().any(|n| n.ends_with(".promisor")) {
                return ct(Reason::PartialClone, "objects/pack holds a .promisor file");
            }
            let count = names.iter().filter(|n| n.ends_with(".idx")).count();
            let bytes = std::alloc::Layout::array::<Pack>(count)
                .map_err(|_| {
                    CannotTell::new(
                        Reason::BudgetSize,
                        "pack descriptor layout is not representable",
                    )
                })?
                .size() as u64;
            memory = budget.reserve(bytes)?;
            packs
                .try_reserve_exact(count)
                .map_err(|_| CannotTell::new(Reason::BudgetMemory, "allocate pack descriptors"))?;
            for name in names.iter().filter(|n| n.ends_with(".idx")) {
                budget.tick()?;
                if packs.len() >= MAX_PACKS {
                    return ct(Reason::BudgetCount, "too many packs");
                }
                packs.push(self.open_pack(name, budget)?);
            }
        } else {
            memory = budget.reserve(0)?;
        }
        let rc = Rc::new(Charged::new(packs, memory));
        *self.packs.borrow_mut() = Some(Rc::clone(&rc));
        Ok(rc)
    }

    fn open_pack(&self, idx_name: &str, budget: &Budget) -> Result<Pack> {
        let rel = pack_path(&["pack/", idx_name], budget)?;
        let bad = |why: &str| -> CannotTell {
            CannotTell::new(Reason::CorruptPack, format!("{idx_name}: {why}"))
        };
        let Some(idx) = self
            .objects
            .read(&rel, budget.limits.max_pack_idx, budget)?
        else {
            return Err(bad("vanished"));
        };
        if idx.len() < SHA_TABLE + 40
            || idx[..4] != [0xff, b't', b'O', b'c']
            || idx[4..8] != [0, 0, 0, 2]
        {
            return Err(bad("not a version 2 pack index"));
        }
        let n = be32(&idx, FANOUT + 255 * 4).ok_or_else(|| bad("truncated"))? as usize;
        let mut prev = 0usize;
        for i in 0..256 {
            let f = be32(&idx, FANOUT + i * 4).ok_or_else(|| bad("truncated"))? as usize;
            if f < prev || f > n {
                return Err(bad("fan-out table is not monotonic"));
            }
            prev = f;
        }
        let fixed = n
            .checked_mul(28)
            .and_then(|x| x.checked_add(SHA_TABLE + 40))
            .ok_or_else(|| bad("object count"))?;
        if idx.len() < fixed || (idx.len() - fixed) % 8 != 0 {
            return Err(bad("size does not fit its object count"));
        }
        let (body, trailer) = idx.split_at(idx.len() - 20);
        if sha1(body)?[..] != *trailer {
            return Err(CannotTell::new(
                Reason::PackChecksum,
                format!("{idx_name}: the index checksum does not match its content"),
            ));
        }
        let pack_rel = pack_path(
            &["pack/", idx_name.trim_end_matches(".idx"), ".pack"],
            budget,
        )?;
        let Some((file, len)) = self.objects.open_file(&pack_rel)? else {
            return Err(bad("its .pack file is missing"));
        };
        let mut head = [0u8; 12];
        let mut tail = [0u8; 20];
        let ok = len >= 32
            && read_at(&file, &mut head, 0).ok() == Some(12)
            && read_at(&file, &mut tail, len - 20).ok() == Some(20);
        if !ok {
            return Err(bad("the .pack file is truncated"));
        }
        if &head[..4] != b"PACK" || !matches!(be32(&head, 4), Some(2 | 3)) {
            return Err(bad("not a version 2 or 3 pack"));
        }
        if be32(&head, 8) != Some(n as u32) {
            return Err(bad("the pack and its index disagree on the object count"));
        }
        if tail[..] != idx[idx.len() - 40..idx.len() - 20] {
            return Err(CannotTell::new(
                Reason::PackChecksum,
                format!(
                    "{idx_name}: the pack trailer does not match the checksum its index records"
                ),
            ));
        }
        let name_memory = budget.reserve(idx_name.len() as u64)?;
        let mut name = String::new();
        name.try_reserve_exact(idx_name.len())
            .map_err(|_| CannotTell::new(Reason::BudgetMemory, "allocate pack name"))?;
        name.push_str(idx_name);
        Ok(Pack {
            name: Charged::new(name, name_memory),
            idx: idx.into_pack_index(),
            n,
            file,
            len,
        })
    }

    /// Whether the object exists (no hashing, no inflating).
    pub fn has(&self, oid: &Oid, budget: &Budget) -> Result<bool> {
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

    /// Read, inflate, resolve deltas and verify the hash.
    pub fn read(&self, oid: &Oid, budget: &Budget) -> Result<Object> {
        budget.tick()?;
        let packs = self.packs(budget)?;
        let obj = match self.locate(&packs, oid)? {
            Some((pi, off)) => self.read_packed(&packs, pi, off, budget)?,
            None => match self.read_loose(oid, budget)? {
                Some(o) => o,
                None => {
                    return ct(
                        Reason::MissingObject,
                        format!("object {oid} does not exist"),
                    )
                }
            },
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

    fn entry_head(&self, p: &Pack, off: u64) -> Result<(EntryHead, EntryProbe)> {
        let mut probe = EntryProbe {
            bytes: [0; ENTRY_PROBE_BYTES],
            valid: 0,
            start: off,
        };
        let want = p.len.saturating_sub(off).min(ENTRY_PROBE_BYTES as u64) as usize;
        probe.valid = read_at(&p.file, &mut probe.bytes[..want], off)
            .map_err(|e| crate::error::io_err(&e, "read pack"))?;
        // Keep the original header parser's 64-byte extent. The remaining
        // bytes may serve only the separately bounded zlib input request.
        let buf = &probe.bytes[..probe.valid.min(64)];
        let mut i = 0usize;
        let next = |i: &mut usize| -> Result<u8> {
            let c = *buf.get(*i).ok_or_else(|| {
                CannotTell::new(
                    Reason::CorruptPack,
                    format!("{}: truncated entry header", p.name),
                )
            })?;
            *i += 1;
            Ok(c)
        };
        let c = next(&mut i)?;
        let ty = (c >> 4) & 7;
        let mut size = u64::from(c & 15);
        let mut shift = 4u32;
        let mut c = c;
        while c & 0x80 != 0 {
            c = next(&mut i)?;
            if shift > 56 {
                return p.corrupt("entry size overflows");
            }
            size |= u64::from(c & 0x7f) << shift;
            shift += 7;
        }
        let (mut ofs, mut base) = (0u64, None);
        match ty {
            6 => {
                let mut c = next(&mut i)?;
                ofs = u64::from(c & 0x7f);
                while c & 0x80 != 0 {
                    c = next(&mut i)?;
                    ofs = ofs
                        .checked_add(1)
                        .and_then(|v| v.checked_mul(128))
                        .map(|v| v | u64::from(c & 0x7f))
                        .ok_or_else(|| {
                            CannotTell::new(Reason::CorruptPack, "ofs-delta distance overflows")
                        })?;
                }
            }
            7 => {
                let Some(b) = buf.get(i..i + 20) else {
                    return p.corrupt("truncated ref-delta header");
                };
                base = <[u8; 20]>::try_from(b).ok().map(Oid);
                i += 20;
            }
            1..=4 => {}
            _ => return p.corrupt("unknown entry type"),
        }
        Ok((
            EntryHead {
                ty,
                size,
                data: off + i as u64,
                ofs,
                base,
            },
            probe,
        ))
    }

    /// The zlib payload of an entry, inflated to exactly `size` bytes.
    fn payload_with_probe(
        &self,
        p: &Pack,
        h: &EntryHead,
        probe: Option<&EntryProbe>,
        budget: &Budget,
    ) -> Result<Charged<Vec<u8>>> {
        budget.tick()?;
        if h.size > budget.limits.max_object {
            return ct(
                Reason::BudgetSize,
                format!("{}: an entry of {} bytes", p.name, h.size),
            );
        }
        let available = p.len.saturating_sub(20).saturating_sub(h.data);
        let (want, size, total) = pack_sizes(h.size, available)?;
        // Output admission moves with the returned storage; the workspace
        // admission only covers locals and drops after those locals.
        let output_memory = budget.reserve(size as u64)?;
        let _memory = budget.reserve(total - size as u64)?;
        // Keep the old conservative input admission on both paths. A probe
        // hit needs no second input allocation; output and workspace are fresh.
        let from_probe = probe.and_then(|p| p.payload_input(h.data, want));
        let mut fallback = if from_probe.is_none() {
            let mut buf = pack_storage(want)?;
            buf.resize(want, 0u8);
            Some(buf)
        } else {
            None
        };
        let mut out = pack_storage(size)?;
        out.resize(size, 0u8);
        let mut state = pack_storage(1)?;
        state.push(miniz_oxide::inflate::core::DecompressorOxide::new());
        let input = if let Some(input) = from_probe {
            input
        } else {
            // Read the complete original request on a miss. Do not decode a
            // partial probe, append stale tail bytes or retry partial inflation.
            let buf = fallback.as_mut().expect("input allocated for probe miss");
            let got =
                read_at(&p.file, buf, h.data).map_err(|e| crate::error::io_err(&e, "read pack"))?;
            buf.truncate(got);
            buf.as_slice()
        };
        let produced = inflate_pack_fixed(
            input,
            &mut out,
            &mut state[0],
            &format!("{} entry", p.name),
            budget,
        )?;
        if produced != size {
            return ct(
                Reason::CorruptPack,
                format!(
                    "{}: entry inflates to {} bytes, header says {size}",
                    p.name, produced
                ),
            );
        }
        Ok(Charged::new(out, output_memory))
    }

    #[cfg(test)]
    fn payload(&self, p: &Pack, h: &EntryHead, budget: &Budget) -> Result<Charged<Vec<u8>>> {
        self.payload_with_probe(p, h, None, budget)
    }

    fn read_packed(
        &self,
        packs: &[Pack],
        start_pack: usize,
        start_off: u64,
        budget: &Budget,
    ) -> Result<Object> {
        let max_depth = budget.limits.max_delta_depth as usize;
        // Deltas to apply, outermost (the requested object) first, and where
        // each one lives so intermediate results can be memoised.
        let mut chain = crate::retained::Buffer::new(budget);
        let (mut pi, mut off) = (start_pack, start_off);
        let (kind, mut data): (Kind, Rc<Charged<Vec<u8>>>) = loop {
            budget.tick()?;
            if let Some((k, d, _entry)) = self.cache.borrow().map.get(&(pi, off)) {
                break (*k, Rc::clone(d));
            }
            if chain.len() >= max_depth {
                return ct(
                    Reason::DeltaTooDeep,
                    format!("a delta chain longer than {max_depth}"),
                );
            }
            let p = &packs[pi];
            let (h, probe) = self.entry_head(p, off)?;
            match h.ty {
                1..=4 => {
                    let kind = match h.ty {
                        1 => Kind::Commit,
                        2 => Kind::Tree,
                        3 => Kind::Blob,
                        _ => Kind::Tag,
                    };
                    let d = Rc::new(self.payload_with_probe(p, &h, Some(&probe), budget)?);
                    self.remember(pi, off, kind, &d, budget)?;
                    break (kind, d);
                }
                6 => {
                    if h.ofs == 0 || h.ofs > off {
                        return p.corrupt("an ofs-delta base outside the pack");
                    }
                    let delta = self.payload_with_probe(p, &h, Some(&probe), budget)?;
                    chain.push((delta, (pi, off)))?;
                    off -= h.ofs;
                }
                _ => {
                    let delta = self.payload_with_probe(p, &h, Some(&probe), budget)?;
                    let Some(base) = h.base else {
                        return p.corrupt("a ref-delta without a base id");
                    };
                    chain.push((delta, (pi, off)))?;
                    match self.locate(packs, &base)? {
                        Some((p2, o2)) => {
                            if chain.iter().any(|(_, at)| *at == (p2, o2)) {
                                return ct(Reason::Cycle, "a ref-delta chain that loops");
                            }
                            pi = p2;
                            off = o2;
                        }
                        _ => match self.read_loose(&base, budget)? {
                            Some(o) => break (o.kind, o.data),
                            None => {
                                return ct(
                                    Reason::MissingObject,
                                    format!("the delta base {base} does not exist"),
                                )
                            }
                        },
                    }
                }
            }
        };
        while let Some((delta, at)) = chain.pop() {
            budget.tick()?;
            data = Rc::new(apply_delta(&data, &delta, budget)?);
            self.remember(at.0, at.1, kind, &data, budget)?;
        }
        Ok(Object { kind, data })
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
#[path = "../tests/unit/pack_inflate.rs"]
mod pack_inflate_tests;

#[cfg(test)]
#[path = "../tests/unit/pack_probe.rs"]
mod pack_probe_tests;

/// Apply a git delta to `base`. Every offset and length is checked.
pub(crate) fn apply_delta(base: &[u8], d: &[u8], budget: &Budget) -> Result<Charged<Vec<u8>>> {
    budget.tick()?;
    let bad = |why: &str| CannotTell::new(Reason::CorruptPack, format!("delta: {why}"));
    let mut i = 0usize;
    let var = |i: &mut usize| -> Result<u64> {
        let (mut v, mut s) = (0u64, 0u32);
        loop {
            let c = *d.get(*i).ok_or_else(|| bad("truncated header"))?;
            *i += 1;
            if s > 56 {
                return Err(bad("size overflows"));
            }
            v |= u64::from(c & 0x7f) << s;
            s += 7;
            if c & 0x80 == 0 {
                return Ok(v);
            }
        }
    };
    let src = var(&mut i)?;
    let dst = var(&mut i)?;
    if src != base.len() as u64 {
        return Err(bad("the base size does not match"));
    }
    if dst > budget.limits.max_object {
        return ct(Reason::BudgetSize, format!("a delta result of {dst} bytes"));
    }
    let dst = usize::try_from(dst)
        .ok()
        .filter(|n| std::alloc::Layout::array::<u8>(*n).is_ok())
        .ok_or_else(|| {
            CannotTell::new(
                Reason::BudgetSize,
                "delta result layout is not representable",
            )
        })?;
    let memory = budget.reserve(dst as u64)?;
    let mut out = Vec::new();
    out.try_reserve_exact(dst)
        .map_err(|_| CannotTell::new(Reason::BudgetMemory, "allocate delta result"))?;
    let mut operations = 0usize;
    while i < d.len() {
        if operations.is_multiple_of(1024) {
            budget.tick()?;
        }
        operations += 1;
        let op = d[i];
        i += 1;
        if op & 0x80 != 0 {
            let (mut off, mut len) = (0usize, 0usize);
            for b in 0..4 {
                if op & (1 << b) != 0 {
                    off |= (*d.get(i).ok_or_else(|| bad("truncated copy"))? as usize) << (8 * b);
                    i += 1;
                }
            }
            for b in 0..3 {
                if op & (0x10 << b) != 0 {
                    len |= (*d.get(i).ok_or_else(|| bad("truncated copy"))? as usize) << (8 * b);
                    i += 1;
                }
            }
            if len == 0 {
                len = 0x10000;
            }
            let end = off.checked_add(len).ok_or_else(|| bad("copy overflows"))?;
            extend_delta(
                &mut out,
                base.get(off..end).ok_or_else(|| bad("copy out of range"))?,
                dst,
            )?;
        } else if op != 0 {
            let end = i
                .checked_add(op as usize)
                .ok_or_else(|| bad("insert overflows"))?;
            extend_delta(
                &mut out,
                d.get(i..end).ok_or_else(|| bad("insert out of range"))?,
                dst,
            )?;
            i = end;
        } else {
            return Err(bad("opcode 0"));
        }
    }
    if out.len() != dst {
        return Err(bad("the result size does not match"));
    }
    Ok(Charged::new(out, memory))
}

/// Check before copying: an invalid instruction must never grow the vector
/// beyond the output payload admitted at the start of this delta operation.
fn extend_delta(out: &mut Vec<u8>, bytes: &[u8], declared: usize) -> Result<()> {
    if out
        .len()
        .checked_add(bytes.len())
        .is_none_or(|end| end > declared)
    {
        return ct(
            Reason::CorruptPack,
            "delta: the result is longer than declared",
        );
    }
    out.extend_from_slice(bytes);
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/delta_allocation.rs"]
mod delta_allocation_tests;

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
