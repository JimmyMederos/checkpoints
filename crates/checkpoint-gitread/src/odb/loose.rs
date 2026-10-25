//! Admitted transient storage for whole-stream loose-object decoding.

use std::alloc::Layout;
use std::ops::Deref;
use std::rc::Rc;

use miniz_oxide::inflate::core::{decompress, inflate_flags::*, DecompressorOxide};
use miniz_oxide::inflate::TINFLStatus;

use super::{Kind, Object};
use crate::budget::{Budget, Limits, Reservation};
use crate::error::{ct, CannotTell, Reason, Result};

const WINDOW: usize = 128 << 10;

pub(super) struct LooseInflated {
    storage: Vec<u8>,
    memory: Reservation,
    used: usize,
}

impl Deref for LooseInflated {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.storage[..self.used]
    }
}

struct LooseState {
    storage: Vec<DecompressorOxide>,
    _memory: Reservation,
}

pub(super) struct LooseBody {
    storage: Vec<u8>,
    memory: Reservation,
}

fn request<T>(count: usize) -> Result<u64> {
    Layout::array::<T>(count)
        .ok()
        .and_then(|layout| u64::try_from(layout.size()).ok())
        .ok_or_else(|| {
            CannotTell::new(
                Reason::BudgetSize,
                "loose allocation size is not representable",
            )
        })
}

fn storage<T>(count: usize) -> Result<Vec<T>> {
    let mut out = Vec::new();
    out.try_reserve_exact(count)
        .map_err(|_| CannotTell::new(Reason::BudgetMemory, "allocate loose decoder storage"))?;
    Ok(out)
}

fn initialized(count: usize, memory: Reservation, budget: &Budget) -> Result<LooseInflated> {
    let mut out = LooseInflated {
        storage: storage(count)?,
        memory,
        used: 0,
    };
    while out.storage.len() < count {
        budget.tick()?;
        let next = out.storage.len().saturating_add(WINDOW).min(count);
        // Capacity for the complete request was admitted and allocated above.
        out.storage.resize(next, 0);
    }
    Ok(out)
}

fn grow(out: &mut LooseInflated, cap: usize, budget: &Budget) -> Result<()> {
    let next = out.storage.len().saturating_mul(2).min(cap);
    if next <= out.storage.len() {
        return ct(Reason::CorruptObject, "loose inflate cannot grow storage");
    }
    // Admit the entire replacement while the old allocation is still live.
    let memory = budget.reserve(request::<u8>(next)?)?;
    let mut replacement = initialized(next, memory, budget)?;
    for (source, target) in out.storage[..out.used]
        .chunks(WINDOW)
        .zip(replacement.storage.chunks_mut(WINDOW))
    {
        budget.tick()?;
        target[..source.len()].copy_from_slice(source);
    }
    replacement.used = out.used;
    let old = std::mem::replace(out, replacement);
    drop(old);
    Ok(())
}

pub(super) fn inflate_loose_owned(
    input: &[u8],
    cap: usize,
    what: &str,
    budget: &Budget,
) -> Result<LooseInflated> {
    budget.tick()?;
    let initial = input.len().saturating_mul(2).min(cap);
    let output_bytes = request::<u8>(initial)?;
    let state_bytes = request::<DecompressorOxide>(1)?;
    output_bytes.checked_add(state_bytes).ok_or_else(|| {
        CannotTell::new(Reason::BudgetSize, "loose decoder storage size overflow")
    })?;
    // Both requests must be admitted before either allocation is attempted.
    let output_memory = budget.reserve(output_bytes)?;
    let state_memory = budget.reserve(state_bytes)?;
    let mut out = initialized(initial, output_memory, budget)?;
    let mut state = LooseState {
        storage: storage(1)?,
        _memory: state_memory,
    };
    state.storage.push(DecompressorOxide::new());
    let mut consumed = 0usize;
    loop {
        budget.tick()?;
        let input_end = consumed.saturating_add(WINDOW).min(input.len());
        let output_end = out.used.saturating_add(WINDOW).min(out.storage.len());
        let mut flags = TINFL_FLAG_PARSE_ZLIB_HEADER | TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
        if input_end < input.len() {
            flags |= TINFL_FLAG_HAS_MORE_INPUT;
        }
        // Earlier output remains visible as the decoder's backreference history.
        let (status, read, wrote) = decompress(
            &mut state.storage[0],
            &input[consumed..input_end],
            &mut out.storage[..output_end],
            out.used,
            flags,
        );
        if read > input_end - consumed || wrote > output_end - out.used {
            return ct(
                Reason::CorruptObject,
                format!("{what}: invalid inflate positions"),
            );
        }
        consumed = consumed.checked_add(read).ok_or_else(|| {
            CannotTell::new(
                Reason::CorruptObject,
                "loose inflate input position overflow",
            )
        })?;
        out.used = out.used.checked_add(wrote).ok_or_else(|| {
            CannotTell::new(
                Reason::CorruptObject,
                "loose inflate output position overflow",
            )
        })?;
        match status {
            // Preserve first-stream semantics: trailing compressed bytes are ignored.
            TINFLStatus::Done => return Ok(out),
            TINFLStatus::HasMoreOutput if out.used == output_end => {
                if out.used < out.storage.len() {
                    // A temporary output window ended; expose more existing storage.
                    continue;
                }
                if out.storage.len() >= cap {
                    return ct(
                        Reason::InflateBomb,
                        format!("{what}: the stream expands past {cap} bytes"),
                    );
                }
                grow(&mut out, cap, budget)?;
            }
            TINFLStatus::NeedsMoreInput if (read != 0 || wrote != 0) && consumed < input.len() => {}
            _ => {
                return ct(
                    Reason::CorruptObject,
                    format!("{what}: inflate failed ({status:?})"),
                );
            }
        }
    }
}

pub(super) fn copy_loose_body(input: &[u8], budget: &Budget) -> Result<LooseBody> {
    budget.tick()?;
    let memory = budget.reserve(request::<u8>(input.len())?)?;
    let mut body = LooseBody {
        storage: storage(input.len())?,
        memory,
    };
    for chunk in input.chunks(WINDOW) {
        budget.tick()?;
        body.storage.extend_from_slice(chunk);
    }
    Ok(body)
}

pub(super) fn into_owned_object(body: LooseBody, kind: Kind) -> Object {
    let LooseBody { storage, memory } = body;
    Object {
        kind,
        data: Rc::new(crate::retained::Charged::new(storage, memory)),
    }
}

/// Only the ordinary-build hidden testing API may extract this decoder's Vec.
pub(crate) fn inflate_for_testing(input: &[u8], limit: usize, what: &str) -> Result<Vec<u8>> {
    let budget = Budget::new(&Limits::default());
    let LooseInflated {
        mut storage,
        memory,
        used,
    } = inflate_loose_owned(input, limit, what, &budget)?;
    storage.truncate(used);
    drop(memory);
    Ok(storage)
}

#[cfg(test)]
#[path = "../../tests/unit/loose_inflate.rs"]
mod tests;
