//! Bounded packed-entry decoding and delta-chain reconstruction.

use super::pack::Pack;
#[cfg(test)]
use super::pack::{FANOUT, SHA_TABLE};
use super::{Kind, Object, Odb};
use crate::budget::Budget;
use crate::error::{ct, CannotTell, Reason, Result};
use crate::fsio::read_at;
#[cfg(test)]
use crate::fsio::Dir;
#[cfg(test)]
use crate::hash::hash_object;
use crate::hash::Oid;
use crate::retained::Charged;
#[cfg(test)]
use std::fs::File;
use std::rc::Rc;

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

impl Odb {
    fn entry_head(&self, p: &Pack, off: u64) -> Result<(EntryHead, EntryProbe)> {
        let mut probe = EntryProbe {
            bytes: [0; ENTRY_PROBE_BYTES],
            valid: 0,
            start: off,
        };
        let body_end = p.len.saturating_sub(20);
        if off < 12 || off >= body_end {
            return p.corrupt("object offset outside the pack");
        }
        let want = body_end.saturating_sub(off).min(ENTRY_PROBE_BYTES as u64) as usize;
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
        let data = off
            .checked_add(i as u64)
            .filter(|&d| d <= body_end)
            .ok_or_else(|| {
                CannotTell::new(
                    Reason::CorruptPack,
                    format!("{}: entry header past pack body", p.name),
                )
            })?;
        Ok((
            EntryHead {
                ty,
                size,
                data,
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

    pub(super) fn read_packed(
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
                    let Some(base_off) = off.checked_sub(h.ofs).filter(|&base| base >= 12) else {
                        return p.corrupt("an ofs-delta base outside the pack");
                    };
                    if h.ofs == 0 {
                        return p.corrupt("an ofs-delta base outside the pack");
                    }
                    let delta = self.payload_with_probe(p, &h, Some(&probe), budget)?;
                    chain.push((delta, (pi, off)))?;
                    off = base_off;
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
}

#[cfg(test)]
#[path = "../../tests/unit/pack_inflate.rs"]
mod pack_inflate_tests;

#[cfg(test)]
#[path = "../../tests/unit/pack_probe.rs"]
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
    let remaining = d.len() - i;
    let max_output = if base.is_empty() {
        remaining.saturating_sub(1)
    } else {
        remaining.saturating_mul(base.len().min(0x00ff_ffff))
    };
    if dst > max_output {
        return Err(bad("the result size does not match"));
    }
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
#[path = "../../tests/unit/delta_allocation.rs"]
mod delta_allocation_tests;
