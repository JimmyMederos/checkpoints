//! Real compiled-binary evidence for file-bearing CLI verbs.

#[path = "file_verbs/case_names.rs"]
mod case_names;
#[path = "file_verbs/ignore_terminators.rs"]
mod ignore_terminators;
#[path = "file_verbs/interrupted.rs"]
mod interrupted;
#[path = "file_verbs/last_look.rs"]
mod last_look;
#[path = "file_verbs/load.rs"]
mod load;
#[path = "file_verbs/load_edges.rs"]
mod load_edges;
#[path = "file_verbs/resolve.rs"]
mod resolve;
#[path = "file_verbs/restore_swaps.rs"]
mod restore_swaps;
#[path = "file_verbs/support.rs"]
mod support;
#[path = "file_verbs/take.rs"]
mod take;
#[path = "file_verbs/take_edges.rs"]
mod take_edges;
