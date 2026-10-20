//! G3-CONF Lane A — ALTERNATING ENGINES IN ONE STORE
//! (rust-campaign/G3-CONF-SPEC.md item 2).
//!
//! One disposable store; a fixed op list is split into segments that
//! alternate between the Rust driver and the frozen node driver, RUST FIRST
//! (so the JS engine must open and bootstrap-read a RUST-created store).
//! After EVERY handoff:
//!
//! - an in-process read-side observation of the single store is taken;
//! - it must equal the segment driver's own final line (the other engine's
//!   bytes are exactly what an independent reader sees);
//! - the reachability proof holds.
//!
//! And the whole interleaved run must be indistinguishable from a REFERENCE
//! run: the identical op list executed entirely by the node engine on a twin
//! store, segmented identically. Every segment's receipt stream — including
//! record ids minted across engine handoffs — matches the reference prefix.

#![forbid(unsafe_code)]

#[path = "g3_common.rs"]
mod g3;

use checkpoint_conformance::g3norm::{final_observation, reachability_proof};
use checkpoint_conformance::tempdir::TempDir;
use checkpoint_format::stringify_json;

use g3::{
    assert_streams_equal, generate_ops, plan_bytes, require_node, run_node_driver, run_rust_driver,
    OPS_PER_SEED,
};

const BASE_MS: u64 = 1_787_000_000_000;
/// Segments alternate rust/node/rust/... over OPS_PER_SEED ops.
const SEGMENT_LEN: usize = 4;

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn g3_alternating_engines_one_store() {
    require_node();

    let scratch = TempDir::new("g3-alternating").expect("scratch dir unavailable");
    let shared_root = scratch.path().join("store-shared");
    let reference_root = scratch.path().join("store-reference");

    let ops = generate_ops(*g3::SEEDS.first().unwrap(), OPS_PER_SEED);
    let segments: Vec<(usize, usize)> = (0..ops.len())
        .step_by(SEGMENT_LEN)
        .map(|start| (start, usize::min(start + SEGMENT_LEN, ops.len())))
        .collect();

    for (seg_index, (start, end)) in segments.iter().enumerate() {
        let slice = &ops[*start..*end];
        let shared_plan = scratch.path().join(format!("plan-shared-{seg_index}.json"));
        let ref_plan = scratch.path().join(format!("plan-ref-{seg_index}.json"));
        std::fs::write(
            &shared_plan,
            plan_bytes(&shared_root, BASE_MS, *start, slice),
        )
        .unwrap();
        std::fs::write(
            &ref_plan,
            plan_bytes(&reference_root, BASE_MS, *start, slice),
        )
        .unwrap();

        // The handoff alternation: even segments run on the RUST engine,
        // odd segments on the FROZEN NODE engine. The reference runs node
        // for every segment.
        let (shared_stream, ref_stream) = if seg_index % 2 == 0 {
            (run_rust_driver(&shared_plan), run_node_driver(&ref_plan))
        } else {
            (run_node_driver(&shared_plan), run_node_driver(&ref_plan))
        };

        assert_streams_equal(&ref_stream, &shared_stream);

        // THE HANDOFF PROOF: after this segment, an independent in-process
        // reader sees exactly what the segment driver reported — whichever
        // engine wrote last, the OTHER engine's earlier bytes were read
        // correctly by both.
        let observed = stringify_json(
            &final_observation(&shared_root).unwrap_or_else(|e| panic!("segment {seg_index}: {e}")),
        )
        .unwrap();
        let driver_final = stringify_json(shared_stream.last().expect("non-empty stream")).unwrap();
        assert_eq!(
            driver_final, observed,
            "segment {seg_index}: driver final line vs independent re-read"
        );
        reachability_proof(&shared_root).unwrap_or_else(|e| panic!("segment {seg_index}: {e}"));
    }

    // The reference store must agree with the interleaved one at the end.
    let shared_final = final_observation(&shared_root).expect("shared observation");
    let ref_final = final_observation(&reference_root).expect("reference observation");
    assert_eq!(
        stringify_json(&shared_final).unwrap(),
        stringify_json(&ref_final).unwrap(),
        "interleaved-engine store differs from the single-engine reference"
    );
}
