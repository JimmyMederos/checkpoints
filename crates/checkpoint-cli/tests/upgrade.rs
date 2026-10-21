//! `ckpt upgrade`: a 1.x store (loose objects only) to schema 2.0, and with
//! `--repack` its small loose objects into packs.
#![cfg(unix)]
#![allow(dead_code)]

#[path = "cli/upgrade_world.rs"]
mod upgrade_world;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;

use upgrade_world::{files_in, Legacy, SMALL};

fn json(out: &ws_sandbox::Out) -> checkpoint_format::JsonValue {
    checkpoint_format::parse_json(&out.stdout)
        .unwrap_or_else(|e| panic!("not json ({e:?}): {}{}", out.stdout, out.stderr))
}

fn field(value: &checkpoint_format::JsonValue, key: &str) -> checkpoint_format::JsonValue {
    value
        .as_object()
        .and_then(|o| o.get(key))
        .cloned()
        .unwrap_or_else(|| panic!("missing {key}"))
}

#[test]
fn the_fixture_really_is_a_loose_only_1x_store() {
    let w = Legacy::new("fixture");
    assert_eq!(w.schema(), "1.0");
    let (small, large) = w.loose();
    assert!(small.len() >= SMALL.len(), "{small:?}");
    assert_eq!(large.len(), 1);
    assert!(w.packs().is_empty());
    w.assert_valid("before");
}

#[test]
fn upgrade_alone_bumps_the_schema_and_leaves_every_object_where_it_is() {
    let w = Legacy::new("schema-only");
    let (small_before, _) = w.loose();
    let out = w.ckpt(&["upgrade"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("schema 1.0 -> 2.0"), "{}", out.stdout);
    assert_eq!(w.schema(), "2.0");
    assert_eq!(
        w.loose().0,
        small_before,
        "nothing was moved without --repack"
    );
    assert!(w.packs().is_empty());
    w.assert_valid("after");
    // The upgraded store is an ordinary 2.0 store: it takes saves.
    fs::write(w.project().join("e.txt"), "echo\n").unwrap();
    assert_eq!(w.ckpt(&["save", "--files", "--root", "."]).code, 0);
    w.assert_valid("after a save");
    // Running it again has nothing to do.
    let again = w.ckpt(&["upgrade", "--json"]);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(field(&json(&again), "action").as_str(), Some("unchanged"));
}

#[test]
fn repack_moves_small_objects_into_packs_and_keeps_large_ones_loose() {
    let w = Legacy::new("repack");
    let (small_before, large_before) = w.loose();
    let out = w.ckpt(&["upgrade", "--repack", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let report = json(&out);
    assert_eq!(field(&report, "action").as_str(), Some("upgraded"));
    assert_eq!(
        field(&report, "repacked_objects").as_int(),
        Some(small_before.len() as i64)
    );
    assert_eq!(
        field(&report, "loose_removed").as_int(),
        Some(small_before.len() as i64)
    );
    assert_eq!(w.schema(), "2.0");
    let (small_after, large_after) = w.loose();
    assert!(small_after.is_empty(), "small loose left: {small_after:?}");
    assert_eq!(large_after, large_before, "the large object stays loose");
    assert_eq!(w.packs().len(), 1);
    assert!(
        files_in(&w.store().join("tmp")).is_empty(),
        "no staging left behind"
    );
    w.assert_valid("after repack");
    // And a second repack finds nothing.
    let again = w.ckpt(&["upgrade", "--repack", "--json"]);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(field(&json(&again), "action").as_str(), Some("unchanged"));
    assert_eq!(w.packs().len(), 1);
}

#[test]
fn a_dry_run_writes_nothing_and_takes_no_lock() {
    let w = Legacy::new("dry-run");
    let snapshot = |w: &Legacy| -> Vec<(std::path::PathBuf, Vec<u8>)> {
        files_in(&w.store())
            .into_iter()
            .map(|p| {
                let bytes = fs::read(&p).unwrap();
                (p, bytes)
            })
            .collect()
    };
    let before = snapshot(&w);
    let lock = w.store().join("lock.json");
    let out = w.ckpt(&["upgrade", "--repack", "--dry-run", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let report = json(&out);
    assert_eq!(field(&report, "action").as_str(), Some("dry-run"));
    assert_eq!(field(&report, "schema_rewritten").as_bool(), Some(true));
    assert!(field(&report, "small_loose_objects").as_int().unwrap() >= SMALL.len() as i64);
    assert_eq!(field(&report, "repacked_objects").as_int(), Some(0));
    assert_eq!(snapshot(&w), before, "a dry run changed the store");
    assert!(!lock.exists());
    let text = w.ckpt(&["upgrade", "--repack", "--dry-run"]);
    assert!(text.stdout.contains("dry run: nothing was written"));
    assert!(text.stdout.contains("would move"), "{}", text.stdout);
}

#[test]
fn a_loose_object_that_does_not_hash_to_its_name_is_left_alone_and_reported() {
    let w = Legacy::new("damaged");
    let (small, _) = w.loose();
    let victim = small[0].clone();
    let mut bytes = fs::read(&victim).unwrap();
    bytes[0] ^= 0x55;
    fs::write(&victim, &bytes).unwrap();
    let out = w.ckpt(&["upgrade", "--repack", "--json"]);
    assert_eq!(
        out.code, 1,
        "damage is not success: {}{}",
        out.stdout, out.stderr
    );
    let report = json(&out);
    assert_eq!(
        field(&report, "damaged").as_array().map(|rows| rows.len()),
        Some(1)
    );
    // The damaged file is exactly as it was; everything else moved.
    assert_eq!(fs::read(&victim).unwrap(), bytes);
    assert_eq!(w.loose().0, vec![victim]);
    assert_eq!(w.schema(), "2.0");
    assert_eq!(w.packs().len(), 1);
    // verify still tells the truth about it.
    assert_eq!(w.ckpt(&["verify"]).code, 1);
}

#[test]
fn a_busy_store_is_exit_4_and_nothing_is_touched() {
    let w = Legacy::new("busy");
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    fs::write(
        w.store().join("lock.json"),
        format!(
            "{{\"command\":\"checkpoint\",\"host\":\"{}\",\"pid\":{},\
             \"started_at\":\"2026-10-21T00:00:00.000Z\"}}",
            host.trim(),
            std::process::id()
        ),
    )
    .unwrap();
    let out = w.ckpt(&["upgrade", "--repack", "--lock-timeout", "0"]);
    assert_eq!(out.code, 4, "{}{}", out.stdout, out.stderr);
    assert_eq!(w.schema(), "1.0");
    assert!(w.packs().is_empty());
}

#[test]
fn the_upgraded_config_names_schema_2_0_and_keeps_its_integrity() {
    let w = Legacy::new("config");
    assert_eq!(w.ckpt(&["upgrade"]).code, 0);
    let text = fs::read_to_string(w.store().join("store.json")).unwrap();
    // Older binaries read exactly this field and refuse a major they do not
    // speak (store/unknown-schema-major); the stamp must verify.
    assert!(text.contains("\"schema_version\":\"2.0\""), "{text}");
    checkpoint_format::decode_config(&text, "store").expect("integrity verifies");
}

/// The line between loose and packed is exact: an object of PACK_OBJECT_LIMIT
/// - 1 bytes is packed, one of exactly PACK_OBJECT_LIMIT bytes stays loose.
#[test]
fn the_pack_limit_is_exact_for_the_repack() {
    let limit = checkpoint_cas::pack::PACK_OBJECT_LIMIT as usize;
    let w = Legacy::new("limit");
    let below = "s".repeat(limit - 1);
    let exact = "e".repeat(limit);
    ws_sandbox::write(&w.project(), "edge_below.bin", &below);
    ws_sandbox::write(&w.project(), "edge_exact.bin", &exact);
    assert_eq!(w.ckpt(&["save", "--files", "--root", "."]).code, 0);
    let loose_path = |body: &str| {
        let hash = checkpoint_format::sha256_hex(body.as_bytes());
        w.store().join("objects").join(&hash[..2]).join(&hash)
    };
    assert!(loose_path(&below).is_file() && loose_path(&exact).is_file());
    let out = w.ckpt(&["upgrade", "--repack"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        !loose_path(&below).exists(),
        "an object of LIMIT - 1 bytes is packed"
    );
    assert!(
        loose_path(&exact).is_file(),
        "an object of exactly LIMIT bytes stays loose"
    );
    w.assert_valid("after the repack");
}
