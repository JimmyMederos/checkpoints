//! A bounded, ordered read-ahead pipeline.
//!
//! Capture reads and hashes files on worker threads while the calling
//! thread consumes finished files strictly in item order (so the manifest
//! and the pack are byte-identical to a serial run). Workers claim items in
//! order and run ahead of the consumer only while both bounds hold:
//!
//! * at most [`MAX_AHEAD_ITEMS`] items are claimed but not yet consumed;
//! * the estimated bytes of those items steer admission (an item larger
//!   than the whole budget still runs, alone).
//!
//! [`run_buffered`] additionally reserves actual buffer capacity before
//! allocation and retains it through consumption. Only the oldest item may
//! exceed the shared budget, by at most its configured per-file limit. This
//! progress allowance avoids deadlock when that file grows while younger
//! results already hold the budget. The estimate is never the memory law.
//!
//! The item the consumer waits for is always already claimed (claims are
//! in order and the consumer takes them in order), and a worker blocks only
//! on the consumer making progress, so the pipeline cannot deadlock.
//! The first error in item order wins, exactly as in a serial loop. Retiring
//! a failed item cancels further claims; already-claimed work may finish,
//! and the scope joins every worker.

mod buffered;
mod ordered;

pub(crate) use buffered::{run_buffered, BufferReservation};
#[cfg(test)]
pub use ordered::run_pipelined;

/// Items claimed but not yet consumed, at most.
pub const MAX_AHEAD_ITEMS: usize = 1024;
