//! Pack index lookup and verified descriptor discovery.

use super::Odb;
use crate::budget::Budget;
use crate::error::{ct, CannotTell, Reason, Result};
use crate::fsio::read_at;
use crate::hash::{sha1, Oid};
use crate::retained::Charged;
use std::fs::File;
use std::rc::Rc;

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

pub(super) const FANOUT: usize = 8;
const FANOUT_LEN: usize = 256 * 4;
pub(super) const SHA_TABLE: usize = FANOUT + FANOUT_LEN;
const TRAILER_LEN: usize = 40;

struct IdxTables<'a> {
    fanout: &'a [u8],
    names: &'a [u8],
    #[cfg(test)]
    crcs: &'a [u8],
    offsets: &'a [u8],
    large_offsets: &'a [u8],
    pack_checksum: &'a [u8],
    idx_checksum: &'a [u8],
}

impl<'a> IdxTables<'a> {
    fn parse(idx: &'a [u8], n: usize) -> Option<Self> {
        let fanout = idx.get(FANOUT..SHA_TABLE)?;
        let names_len = n.checked_mul(20)?;
        let names_end = SHA_TABLE.checked_add(names_len)?;
        let crcs_len = n.checked_mul(4)?;
        let crcs_end = names_end.checked_add(crcs_len)?;
        let offsets_len = n.checked_mul(4)?;
        let offsets_end = crcs_end.checked_add(offsets_len)?;
        let trailer_start = idx.len().checked_sub(TRAILER_LEN)?;
        if trailer_start < offsets_end {
            return None;
        }
        let large_len = trailer_start - offsets_end;
        if !large_len.is_multiple_of(8) {
            return None;
        }
        let pack_checksum_end = trailer_start.checked_add(20)?;
        let idx_checksum = idx.get(pack_checksum_end..idx.len())?;
        if idx_checksum.len() != 20 {
            return None;
        }
        let crcs = idx.get(names_end..crcs_end)?;
        #[cfg(not(test))]
        let _ = crcs;
        Some(Self {
            fanout,
            names: idx.get(SHA_TABLE..names_end)?,
            #[cfg(test)]
            crcs,
            offsets: idx.get(crcs_end..offsets_end)?,
            large_offsets: idx.get(offsets_end..trailer_start)?,
            pack_checksum: idx.get(trailer_start..pack_checksum_end)?,
            idx_checksum,
        })
    }

    fn fanout(&self, i: usize) -> Option<usize> {
        let at = i.checked_mul(4)?;
        usize::try_from(be32(self.fanout, at)?).ok()
    }

    fn name(&self, i: usize) -> Option<&'a [u8]> {
        let at = i.checked_mul(20)?;
        let end = at.checked_add(20)?;
        self.names.get(at..end)
    }

    #[cfg(test)]
    fn crc(&self, i: usize) -> Option<u32> {
        be32(self.crcs, i.checked_mul(4)?)
    }

    fn offset32(&self, i: usize) -> Option<u32> {
        be32(self.offsets, i.checked_mul(4)?)
    }

    fn large_offset(&self, i: usize) -> Option<u64> {
        be64(self.large_offsets, i.checked_mul(8)?)
    }
}

pub(super) struct Pack {
    pub(super) name: Charged<String>,
    pub(super) idx: Charged<Vec<u8>>,
    pub(super) n: usize,
    pub(super) file: File,
    pub(super) len: u64,
}

impl Pack {
    pub(super) fn corrupt<T>(&self, why: &str) -> Result<T> {
        ct(Reason::CorruptPack, format!("{}: {why}", self.name))
    }

    pub(super) fn find(&self, oid: &Oid) -> Result<Option<u64>> {
        let Some(tables) = IdxTables::parse(&self.idx, self.n) else {
            return self.corrupt("index table out of range");
        };
        let first = usize::from(oid.0[0]);
        let lo0 = if first == 0 {
            0
        } else {
            let Some(v) = tables.fanout(first - 1) else {
                return self.corrupt("fan-out table out of range");
            };
            v
        };
        let Some(hi0) = tables.fanout(first) else {
            return self.corrupt("fan-out table out of range");
        };
        if lo0 > hi0 || hi0 > self.n {
            return self.corrupt("fan-out table is not monotonic");
        }
        let (mut lo, mut hi) = (lo0, hi0);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let Some(sha) = tables.name(mid) else {
                return self.corrupt("index table out of range");
            };
            match sha.cmp(&oid.0[..]) {
                std::cmp::Ordering::Equal => {
                    let Some(o) = tables.offset32(mid) else {
                        return self.corrupt("offset table out of range");
                    };
                    let off = if o & 0x8000_0000 == 0 {
                        u64::from(o)
                    } else {
                        let i = usize::try_from(o & 0x7fff_ffff).ok();
                        match i.and_then(|slot| tables.large_offset(slot)) {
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

pub(super) const MAX_PACKS: usize = 4096;

pub(super) fn pack_path(parts: &[&str], budget: &Budget) -> Result<Charged<String>> {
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

impl Odb {
    pub(super) fn packs(&self, budget: &Budget) -> Result<Rc<Charged<Vec<Pack>>>> {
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
        if idx.len() < SHA_TABLE + TRAILER_LEN
            || idx.get(..4) != Some(&[0xff, b't', b'O', b'c'][..])
            || idx.get(4..8) != Some(&[0, 0, 0, 2][..])
        {
            return Err(bad("not a version 2 pack index"));
        }
        let n = be32(&idx, FANOUT + 255 * 4)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| bad("truncated"))?;
        let tables =
            IdxTables::parse(&idx, n).ok_or_else(|| bad("size does not fit its object count"))?;
        let mut prev = 0usize;
        for i in 0..256 {
            let f = tables.fanout(i).ok_or_else(|| bad("truncated"))?;
            if f < prev || f > n {
                return Err(bad("fan-out table is not monotonic"));
            }
            prev = f;
        }
        let body_end = idx.len().checked_sub(20).ok_or_else(|| bad("truncated"))?;
        let body = idx.get(..body_end).ok_or_else(|| bad("truncated"))?;
        if sha1(body)?[..] != *tables.idx_checksum {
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
        if be32(&head, 8) != u32::try_from(n).ok() {
            return Err(bad("the pack and its index disagree on the object count"));
        }
        if tail[..] != *tables.pack_checksum {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_idx(n: usize, large: usize) -> Vec<u8> {
        let mut idx = vec![0u8; SHA_TABLE + n * 28 + large * 8 + TRAILER_LEN];
        idx[..4].copy_from_slice(&[0xff, b't', b'O', b'c']);
        idx[4..8].copy_from_slice(&[0, 0, 0, 2]);
        for i in 0..256 {
            let at = FANOUT + i * 4;
            idx[at..at + 4].copy_from_slice(&(n as u32).to_be_bytes());
        }
        idx
    }

    #[test]
    fn idx_tables_reject_truncation_misalignment_and_overflow() {
        let valid = raw_idx(2, 1);
        let tables = IdxTables::parse(&valid, 2).unwrap();
        assert_eq!(tables.fanout.len(), FANOUT_LEN);
        assert_eq!(tables.names.len(), 40);
        assert_eq!(tables.crcs.len(), 8);
        assert_eq!(tables.offsets.len(), 8);
        assert_eq!(tables.large_offsets.len(), 8);
        assert_eq!(tables.pack_checksum.len(), 20);
        assert_eq!(tables.idx_checksum.len(), 20);

        // Exact boundaries for every table accessor, plus overflow indices.
        assert_eq!(tables.fanout(255), Some(2));
        assert_eq!(tables.fanout(256), None);
        assert_eq!(tables.fanout(usize::MAX), None);
        assert!(tables.name(1).is_some());
        assert_eq!(tables.name(2), None);
        assert_eq!(tables.name(usize::MAX), None);
        assert!(tables.crc(1).is_some());
        assert_eq!(tables.crc(2), None);
        assert_eq!(tables.crc(usize::MAX), None);
        assert!(tables.offset32(1).is_some());
        assert_eq!(tables.offset32(2), None);
        assert_eq!(tables.offset32(usize::MAX), None);
        assert!(tables.large_offset(0).is_some());
        assert_eq!(tables.large_offset(1), None);
        assert_eq!(tables.large_offset(usize::MAX), None);

        // Truncated trailer or fixed tables.
        assert!(IdxTables::parse(&valid[..valid.len() - 1], 2).is_none());
        assert!(IdxTables::parse(&valid[..SHA_TABLE + 2 * 28 + TRAILER_LEN - 1], 2).is_none());
        assert!(IdxTables::parse(&valid[..SHA_TABLE + TRAILER_LEN - 1], 0).is_none());
        // Misaligned large-offset table (not a multiple of 8 bytes).
        let mut misaligned = valid.clone();
        misaligned.push(0);
        assert!(IdxTables::parse(&misaligned, 2).is_none());
        // Overflowing object count.
        assert!(IdxTables::parse(&valid, usize::MAX).is_none());
        assert!(IdxTables::parse(&valid, usize::MAX / 20 + 1).is_none());
    }

    #[test]
    fn pack_find_rejects_corrupt_table_bounds_and_non_monotonic_fanout() {
        let budget = Budget::new(&crate::Limits::default());
        let file = File::open(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
            .unwrap();
        let make_pack = |idx: Vec<u8>, n: usize| Pack {
            name: Charged::new("test.idx".to_string(), budget.reserve(0).unwrap()),
            idx: Charged::new(idx, budget.reserve(0).unwrap()),
            n,
            file: file.try_clone().unwrap(),
            len: 64,
        };
        let oid = Oid([1u8; 20]);

        // Truncated idx missing trailer.
        let p = make_pack(vec![0u8; SHA_TABLE + 28], 1);
        assert_eq!(p.find(&oid).unwrap_err().reason, Reason::CorruptPack);

        // Non-monotonic fanout (fan[0] > fan[1]).
        let mut idx = raw_idx(1, 0);
        idx[FANOUT..FANOUT + 4].copy_from_slice(&1u32.to_be_bytes());
        idx[FANOUT + 4..FANOUT + 8].copy_from_slice(&0u32.to_be_bytes());
        let p = make_pack(idx, 1);
        let err = p.find(&oid).unwrap_err();
        assert_eq!(err.reason, Reason::CorruptPack);
        assert!(
            err.detail.ends_with(": fan-out table is not monotonic"),
            "{err}"
        );

        // Fanout exceeding n.
        let mut idx = raw_idx(1, 0);
        idx[FANOUT + 4..FANOUT + 8].copy_from_slice(&2u32.to_be_bytes());
        let p = make_pack(idx, 1);
        let err = p.find(&oid).unwrap_err();
        assert_eq!(err.reason, Reason::CorruptPack);
        assert!(
            err.detail.ends_with(": fan-out table is not monotonic"),
            "{err}"
        );
    }
}
