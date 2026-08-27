//! G4 restore torture probes, partitioned by conformance responsibility.

#![allow(dead_code, unused_imports)]

#[path = "g4_conf/case_collision.rs"]
mod case_collision;
#[path = "g4_conf/ceremony_library.rs"]
mod ceremony_library;
#[path = "g4_conf/ceremony_process.rs"]
mod ceremony_process;
#[path = "common/mod.rs"]
mod common;
#[path = "g4_conf/ignore_drift.rs"]
mod ignore_drift;
#[path = "g4_conf/link_escape.rs"]
mod link_escape;
#[path = "g4_conf/platform.rs"]
mod platform;
#[path = "g4_conf/rescue.rs"]
mod rescue;
#[path = "g4_conf/root_boundary.rs"]
mod root_boundary;
#[path = "g4_conf/support.rs"]
mod support;
#[path = "g4_conf/wrong_root.rs"]
mod wrong_root;

pub fn main() {
    ceremony_process::runner_main();
}
