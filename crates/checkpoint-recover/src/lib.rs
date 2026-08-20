//! checkpoint-recover — independent recovery executable.
//!
//! Reconstructs checkpoint stores from first principles (format + rooted
//! filesystem authority only), deliberately independent of the engine
//! crates, so a defect in checkpoint-history/-cas/-integrity cannot also
//! break recovery. Gate 1 exit evidence per GOVERNING-DIRECTION.
#![forbid(unsafe_code)]
