//! G3-CONF CONF-DRIVER-RUST: executes a plan (rust-campaign/G3-CONF-SPEC.md)
//! against one disposable store through the `checkpoint-store` Gate 3 verb
//! APIs, emitting the same normalized JSON lines as
//! `gen/drive-engine.mjs` (the node half).
//!
//! Determinism law: injected clock = plan.now_epoch_ms + executed_op*1000;
//! producer stamped as the JS openStore default so record ids match
//! byte-for-byte. A refused op is EVIDENCE (`ok:false, code`), never a
//! driver failure.
//!
//! Usage: rust-verb <plan.json>

use std::cell::Cell;
use std::process::ExitCode;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_store::iso_ms_utc;
use checkpoint_store::{
    checkpoint, delete_head, fork, init_store_legacy_loose, overwrite_head, redo, undo,
    CheckpointArgs, ForkArgs, OverwriteArgs, Publisher,
};

fn fail(message: &str) -> ! {
    eprintln!("rust-verb: {message}");
    std::process::exit(2);
}

fn main() -> ExitCode {
    let Some(plan_path) = std::env::args().nth(1) else {
        fail("usage: rust-verb <plan.json>");
    };
    let bytes = match std::fs::read(&plan_path) {
        Ok(bytes) => bytes,
        Err(err) => fail(&format!("unreadable plan {plan_path}: {err}")),
    };
    let plan_text = String::from_utf8(bytes.clone()).unwrap_or_else(|_| fail("plan not UTF-8"));
    let plan = match checkpoint_conformance::g3norm::G3Plan::parse(&plan_text) {
        Ok(plan) => plan,
        Err(err) => fail(&format!("bad plan: {err}")),
    };

    let root = std::path::PathBuf::from(
        plan_root(&bytes).unwrap_or_else(|err| fail(&format!("bad plan root: {err}"))),
    );

    // ACKNOWLEDGE READINESS FIRST (before any store access): the harness
    // holds release until EVERY racer has checked in, so all racers are at
    // the line when the barrier appears.
    if let Some(ready) = &plan.ready {
        std::fs::write(std::path::Path::new(ready), b"ready")
            .unwrap_or_else(|e| fail(&format!("cannot write ready marker {ready}: {e}")));
    }
    // Contention rounds hold racers at the line until the harness creates
    // the barrier file; then everyone races the SAME witnessed pre-state.
    if let Some(barrier) = &plan.barrier {
        let path = std::path::Path::new(barrier);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !path.exists() {
            if std::time::Instant::now() > deadline {
                fail(&format!("barrier {barrier} never appeared"));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    // Bootstrap only when the store does not exist yet; otherwise open.
    if !root.join("store.json").exists() {
        let tick = Cell::new(plan.now_epoch_ms);
        init_store_legacy_loose(&root, "proj", "root", || tick.get()).unwrap_or_else(|e| {
            fail(&format!("init_store refused: {}", e.code));
        });
    }
    let publisher =
        Publisher::open(&root).unwrap_or_else(|e| fail(&format!("open refused: {}", e.code)));

    // THE SHARED CLOCK: advances exactly once per EXECUTED op, mirroring the
    // node driver's tick law. Send+Sync+Clone for VerbClock via atomics.
    use std::sync::atomic::{AtomicU64, Ordering};
    static TICK: AtomicU64 = AtomicU64::new(0);
    let now = || TICK.load(Ordering::SeqCst);
    TICK.store(plan.now_epoch_ms, Ordering::SeqCst);

    let heads_r = HeadStoreReader::new(root.join("heads"), root.join("current-head.json"));
    let resolve_target = |reference: &str| -> Result<String, String> {
        // `head:<name>` resolves through the head file; anything else is a
        // record id or short serial resolved by the records reader inside
        // each verb — but overwrite/fork need the id up front on this side,
        // so resolve here and pass ids only.
        if let Some(name) = reference.strip_prefix("head:") {
            let head = heads_r
                .read(name)
                .map_err(|e| format!("head/missing ({})", e.code_string()))?;
            return head
                .as_object()
                .and_then(|o| o.get("checkpoint_id"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
                .ok_or_else(|| "head file without checkpoint_id".to_string());
        }
        Ok(reference.to_string())
    };

    for (i, op) in plan.ops.iter().enumerate() {
        TICK.store(plan.tick_ms(i), Ordering::SeqCst);
        let ts = iso_ms(plan.tick_ms(i));
        let line = match op {
            checkpoint_conformance::g3norm::G3Op::Checkpoint { head, promote } => {
                let mut args = CheckpointArgs::new(
                    vec![(
                        "files".to_string(),
                        checkpoint_conformance::g3norm::G3Plan::lane_payload(i),
                    )],
                    &ts,
                );
                args.producer_app = "checkpoint-engine";
                args.producer_version = "0.1.0";
                args.head = head.as_deref();
                args.promote = *promote;
                match checkpoint(&publisher, "proj", "root", now, &args) {
                    Ok(receipt) => {
                        let mut fields = JsonObject::new();
                        fields.set(
                            "head",
                            receipt.head.get("name").cloned().unwrap_or(JsonValue::Null),
                        );
                        fields.set(
                            "checkpoint_id",
                            receipt
                                .head
                                .get("checkpoint_id")
                                .cloned()
                                .unwrap_or(JsonValue::Null),
                        );
                        fields.set(
                            "rescue_head",
                            receipt
                                .rescue_head
                                .as_deref()
                                .map(JsonValue::from)
                                .unwrap_or(JsonValue::Null),
                        );
                        checkpoint_conformance::g3norm::op_ok(i, fields)
                    }
                    Err(err) => checkpoint_conformance::g3norm::op_refused(i, err.code),
                }
            }
            checkpoint_conformance::g3norm::G3Op::Fork { target, name } => {
                match resolve_target(target) {
                    Ok(at_record) => {
                        let args = ForkArgs {
                            at_record: &at_record,
                            new_name: name.as_deref(),
                            set_current: false,
                            rescue: false,
                            confirm: true,
                        };
                        match fork(&publisher, now, &args) {
                            Ok(receipt) => {
                                let mut fields = JsonObject::new();
                                fields.set(
                                    "head",
                                    receipt.head.get("name").cloned().unwrap_or(JsonValue::Null),
                                );
                                fields.set(
                                    "checkpoint_id",
                                    receipt
                                        .head
                                        .get("checkpoint_id")
                                        .cloned()
                                        .unwrap_or(JsonValue::Null),
                                );
                                checkpoint_conformance::g3norm::op_ok(i, fields)
                            }
                            Err(err) => checkpoint_conformance::g3norm::op_refused(i, err.code),
                        }
                    }
                    Err(_) => checkpoint_conformance::g3norm::op_refused(i, "head/missing"),
                }
            }
            checkpoint_conformance::g3norm::G3Op::DeleteHead { name } => {
                match delete_head(&publisher, now, name, false) {
                    Ok(receipt) => {
                        let mut fields = JsonObject::new();
                        fields.set(
                            "deleted",
                            receipt
                                .deleted
                                .get("name")
                                .cloned()
                                .unwrap_or(JsonValue::from(name.as_str())),
                        );
                        checkpoint_conformance::g3norm::op_ok(i, fields)
                    }
                    Err(err) => checkpoint_conformance::g3norm::op_refused(i, err.code),
                }
            }
            checkpoint_conformance::g3norm::G3Op::Overwrite { name, target } => {
                match resolve_target(target) {
                    Ok(at_record) => {
                        let args = OverwriteArgs::new(name, &at_record, true);
                        match overwrite_head(&publisher, now, &args) {
                            Ok(receipt) => {
                                let mut fields = JsonObject::new();
                                fields.set(
                                    "head",
                                    receipt.head.get("name").cloned().unwrap_or(JsonValue::Null),
                                );
                                fields.set(
                                    "checkpoint_id",
                                    receipt
                                        .head
                                        .get("checkpoint_id")
                                        .cloned()
                                        .unwrap_or(JsonValue::Null),
                                );
                                fields.set(
                                    "previous_checkpoint_id",
                                    JsonValue::from(receipt.previous_checkpoint_id.as_str()),
                                );
                                fields.set(
                                    "rescue_head",
                                    receipt
                                        .rescue_head
                                        .get("name")
                                        .cloned()
                                        .unwrap_or(JsonValue::Null),
                                );
                                checkpoint_conformance::g3norm::op_ok(i, fields)
                            }
                            Err(err) => checkpoint_conformance::g3norm::op_refused(i, err.code),
                        }
                    }
                    Err(_) => checkpoint_conformance::g3norm::op_refused(i, "head/missing"),
                }
            }
            checkpoint_conformance::g3norm::G3Op::Undo => match undo(&publisher, now, false) {
                Ok(receipt) => {
                    let mut fields = JsonObject::new();
                    fields.set("target_seq", JsonValue::Int(receipt.target_seq));
                    fields.set(
                        "current",
                        match &receipt.receipt.current {
                            Some(current) => JsonValue::from(current.as_str()),
                            None => JsonValue::Null,
                        },
                    );
                    checkpoint_conformance::g3norm::op_ok(i, fields)
                }
                Err(err) => checkpoint_conformance::g3norm::op_refused(i, err.code),
            },
            checkpoint_conformance::g3norm::G3Op::Redo => match redo(&publisher, now) {
                Ok(receipt) => {
                    let mut fields = JsonObject::new();
                    fields.set("target_seq", JsonValue::Int(receipt.target_seq));
                    fields.set(
                        "current",
                        match &receipt.receipt.current {
                            Some(current) => JsonValue::from(current.as_str()),
                            None => JsonValue::Null,
                        },
                    );
                    checkpoint_conformance::g3norm::op_ok(i, fields)
                }
                Err(err) => checkpoint_conformance::g3norm::op_refused(i, err.code),
            },
        };
        println!(
            "{}",
            checkpoint_format::stringify_json(&line)
                .unwrap_or_else(|_| fail("unserializable op line"))
        );
    }

    match checkpoint_conformance::g3norm::final_observation(&root) {
        Ok(final_line) => println!(
            "{}",
            checkpoint_format::stringify_json(&final_line)
                .unwrap_or_else(|_| fail("unserializable final line"))
        ),
        Err(err) => fail(&format!("final observation failed: {err}")),
    }

    ExitCode::SUCCESS
}

fn plan_root(bytes: &[u8]) -> Result<String, String> {
    let value = checkpoint_format::parse_json(&String::from_utf8_lossy(bytes))
        .map_err(|e| e.to_string())?;
    value
        .as_object()
        .and_then(|o| o.get("root"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .ok_or_else(|| "plan.root missing".to_string())
}

fn iso_ms(epoch_ms: u64) -> String {
    iso_ms_utc(epoch_ms as i64)
}
