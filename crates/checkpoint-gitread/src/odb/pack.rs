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
pub(super) const SHA_TABLE: usize = FANOUT + 256 * 4;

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

    pub(super) fn find(&self, oid: &Oid) -> Result<Option<u64>> {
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
}
