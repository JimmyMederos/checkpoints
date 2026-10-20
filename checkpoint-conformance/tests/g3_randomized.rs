//! G3-CONF Lane B — RANDOMIZED DIFFERENTIAL (rust-campaign/G3-CONF-SPEC.md
//! §What G3-CONF must demonstrate, item 1).
//!
//! For every committed seed: a deterministic random op sequence runs through
//! BOTH engines on TWIN disposable stores (frozen node engine vs the Rust
//! `checkpoint-store` verbs). Every normalized receipt line and the FINAL
//! observation — records byte-for-byte BY ID, head states, journal rows,
//! rescue-head names, refusal codes — must match. Afterward both stores pass
//! the reachability proof: no reachable checkpoint lost.
//!
//! Refused ops are evidence: a typed refusal must carry the SAME code on
//! both engines.

#![forbid(unsafe_code)]

#[path = "g3_common.rs"]
mod g3;

use std::path::PathBuf;

use checkpoint_conformance::g3norm::{final_observation, reachability_proof};
use checkpoint_conformance::tempdir::TempDir;
use checkpoint_format::stringify_json;

use g3::{
    assert_streams_equal, generate_ops, plan_bytes, require_node, run_node_driver, run_rust_driver,
    OPS_PER_SEED, SEEDS,
};

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn g3_randomized_differential() {
    require_node();

    for seed in SEEDS {
        let scratch =
            TempDir::new(&format!("g3-randomized-{seed:#x}")).expect("scratch dir unavailable");
        let js_root = scratch.path().join("store-js");
        let rust_root = scratch.path().join("store-rs");

        let ops = generate_ops(*seed, OPS_PER_SEED);
        let base_ms: u64 = 1_787_000_000_000;

        let rust_plan = scratch.path().join("plan-rust.json");
        let js_plan = scratch.path().join("plan-js.json");
        std::fs::write(&rust_plan, plan_bytes(&rust_root, base_ms, 0, &ops)).unwrap();
        std::fs::write(&js_plan, plan_bytes(&js_root, base_ms, 0, &ops)).unwrap();

        let rust_stream = run_rust_driver(&rust_plan);
        let js_stream = run_node_driver(&js_plan);

        assert_streams_equal(&js_stream, &rust_stream);

        // The drivers' own FINAL lines, as emitted.
        let driver_final = |stream: &[checkpoint_format::JsonValue]| -> String {
            stringify_json(stream.last().expect("non-empty stream")).unwrap()
        };

        // Independent re-read of BOTH stores through the read-side nucleus:
        // what each driver reported must equal what an in-process reader
        // sees now.
        let rust_re =
            stringify_json(&final_observation(&rust_root).expect("rust store final observation"))
                .unwrap();
        let js_re =
            stringify_json(&final_observation(&js_root).expect("js store final observation"))
                .unwrap();
        assert_eq!(
            driver_final(&rust_stream),
            rust_re,
            "seed {seed:#x}: rust driver's final line vs independent re-read"
        );
        assert_eq!(
            driver_final(&js_stream),
            js_re,
            "seed {seed:#x}: js driver's final line vs independent re-read"
        );
        assert_eq!(
            rust_re, js_re,
            "seed {seed:#x}: independent re-read of the twin stores disagrees"
        );

        reachability_proof(&rust_root).unwrap_or_else(|e| panic!("seed {seed:#x} rust store: {e}"));
        reachability_proof(&js_root).unwrap_or_else(|e| panic!("seed {seed:#x} js store: {e}"));

        drop(PathBuf::from(&rust_plan));
    }
}
