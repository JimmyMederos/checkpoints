//! checkpoint-fs — rooted filesystem authority.
//!
//! Built against `rust-campaign/FS-THREAT-MODEL.md` (Gate 0d). Ordinary code
//! in this workspace is `#![forbid(unsafe_code)]`; any OS integration that
//! genuinely needs unsafe is isolated per the threat model's honesty rule.
#![forbid(unsafe_code)]
