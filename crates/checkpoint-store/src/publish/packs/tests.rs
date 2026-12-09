use super::*;

#[cfg(target_os = "macos")]
mod macos;

#[test]
fn plan_merges_the_two_smallest_then_geometric_peers() {
    let m = 1024 * 1024;
    let sizes: Vec<(usize, u64)> = vec![(0, m), (1, m), (2, 40 * m), (3, m), (4, 2 * m)];
    let group = plan_merge(&sizes).unwrap();
    // 1+1+1+2 = 5 MiB; 40 MiB > 2 * 5 MiB so the big one stays out.
    assert_eq!(group.len(), 4);
    assert!(!group.contains(&2));
}

#[test]
fn plan_never_exceeds_the_target_and_needs_two() {
    assert_eq!(plan_merge(&[(0, 10)]), None);
    assert_eq!(plan_merge(&[]), None);
    let big = PACK_TARGET_BYTES / 2 + 1;
    assert_eq!(plan_merge(&[(0, big), (1, big)]), None);
    let ok = PACK_TARGET_BYTES / 2;
    assert_eq!(plan_merge(&[(0, ok), (1, ok)]).map(|g| g.len()), Some(2));
}

#[test]
fn plan_skips_peers_that_are_too_large_to_be_geometric() {
    let sizes = [(0usize, 1u64), (1, 1), (2, 1000)];
    assert_eq!(plan_merge(&sizes).unwrap().len(), 2);
}

#[test]
fn promote_pack_verifies_existing_and_racing_entries() {
    use crate::publish::tests::TempRoot;
    use checkpoint_fs::PublishOptions;

    let root = TempRoot::new();
    let publisher = Publisher::open(&root.0).unwrap();
    let make_pack = |payload: &[u8]| {
        let mut writer = PackWriter::new(&publisher, u64::MAX);
        writer.append(&Sha256::digest(payload), payload, 1).unwrap();
        let pack = writer.finish().unwrap().unwrap();
        pack.staged.sync_file().unwrap();
        pack
    };

    // 1. Racing collision with truncated bytes refuses instead of reusing.
    let p1 = make_pack(b"race truncated");
    let dest1 = root.0.join(PACK_DIR).join(format!("{}.pack", p1.name));
    let race_truncated = || {
        std::fs::write(&dest1, b"CKPTPACK\x01\x00").unwrap();
    };
    let err = publisher
        .promote_pack(
            p1.staged,
            &p1.name,
            &p1.required,
            PublishOptions {
                on_pre_promote: Some(&race_truncated),
                ..PublishOptions::ATOMIC_ONLY
            },
        )
        .unwrap_err();
    assert_eq!(err.code, "pack/existing-unverified", "{err}");
    assert_eq!(
        err.detail.get("reason").and_then(JsonValue::as_str),
        Some("invalid-pack"),
        "{err}"
    );

    // 2. Racing collision with a valid pack succeeds.
    std::fs::remove_file(&dest1).unwrap();
    let p2 = make_pack(b"race truncated");
    let source = root.0.join("tmp").join(p2.staged.staging_name());
    let race_valid = || {
        std::fs::copy(&source, &dest1).unwrap();
    };
    publisher
        .promote_pack(
            p2.staged,
            &p2.name,
            &p2.required,
            PublishOptions {
                on_pre_promote: Some(&race_valid),
                ..PublishOptions::ATOMIC_ONLY
            },
        )
        .unwrap();
    assert!(dest1.is_file());

    // 3. Existing valid pack missing a required object refuses.
    let p3 = make_pack(b"race truncated");
    let mut extra_required = p3.required.clone();
    extra_required.push(Sha256::digest(b"not in this pack"));
    let err = publisher
        .promote_pack(
            p3.staged,
            &p3.name,
            &extra_required,
            PublishOptions::ATOMIC_ONLY,
        )
        .unwrap_err();
    assert_eq!(err.code, "pack/existing-unverified", "{err}");
    assert_eq!(
        err.detail.get("reason").and_then(JsonValue::as_str),
        Some("missing-object"),
        "{err}"
    );

    // 4. Post-rename verification failure refuses on every platform (not swallowed as collision).
    let p4 = make_pack(b"post rename verify");
    let dest4 = root.0.join(PACK_DIR).join(format!("{}.pack", p4.name));
    let interfere = |point: &str| {
        if point == "save:promoted" {
            std::fs::rename(&dest4, dest4.with_extension("moved")).unwrap();
            std::fs::write(&dest4, b"impostor").unwrap();
        }
    };
    let err = publisher
        .promote_pack(
            p4.staged,
            &p4.name,
            &p4.required,
            PublishOptions {
                on_boundary: Some(&interfere),
                ..PublishOptions::ATOMIC_ONLY
            },
        )
        .unwrap_err();
    assert_eq!(err.code, "fs/promote-unverified", "{err}");

    // 5. When an existing valid pack cannot be flushed in place, verification
    //    requests atomic replacement so the synced staging copy wins.
    let p5 = make_pack(b"unflushable existing pack");
    let dest5 = root.0.join(PACK_DIR).join(format!("{}.pack", p5.name));
    let rel5 = format!("{PACK_DIR}/{}.pack", p5.name);
    let source5 = root.0.join("tmp").join(p5.staged.staging_name());
    std::fs::copy(&source5, &dest5).unwrap();
    let before_id = checkpoint_fs::file_id(&std::fs::File::open(&dest5).unwrap()).unwrap();
    let verdict = verify::verify_existing_pack_with_flush(
        &publisher.root,
        &rel5,
        &p5.name,
        &p5.required,
        |_, _, _, _| false,
    )
    .unwrap();
    assert_eq!(verdict, ExistingPackSync::NeedsReplace);
    p5.staged
        .promote(
            PACK_DIR,
            &format!("{}.pack", p5.name),
            PublishOptions::ATOMIC_ONLY,
        )
        .unwrap();
    let after_id = checkpoint_fs::file_id(&std::fs::File::open(&dest5).unwrap()).unwrap();
    assert_ne!(
        before_id, after_id,
        "atomic replacement must install the synced staging inode"
    );
}
