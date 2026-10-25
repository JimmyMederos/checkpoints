//! Finite, in-memory models of the proposed broker, not broker implementation.
//! No module calls the filesystem, a process, a socket, or production deletion.
//! See docs/BROKER-MODEL.md for assumptions and deliberately limited claims.
#![forbid(unsafe_code)]

#[path = "broker_model/common.rs"]
mod common;
#[path = "broker_model/leaf.rs"]
mod leaf;
#[path = "broker_model/pins.rs"]
mod pins;
#[path = "broker_model/scheduler.rs"]
mod scheduler;
