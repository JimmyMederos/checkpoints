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

    // 5. Production promote_pack durability & identity guards:
    //    (a) FlushOutcome::Unavailable fails closed with reason "unsynced" and
    //        leaves the existing pack's inode and bytes completely untouched at
    //        its canonical name (never moves or replaces it);
    //    (b) FlushOutcome::IdentityChanged refuses with reason "identity" and
    //        leaves the occupant untouched;
    //    (c) an inode swap during flush still runs the final identity check
    //        and reports reason "identity" rather than "unsynced";
    //    (d) a read-only existing pack is verified and flushed in place,
    //        keeping its exact inode and read-only permissions.
    let p5 = make_pack(b"unflushable existing pack");
    let dest5 = root.0.join(PACK_DIR).join(format!("{}.pack", p5.name));
    let source5 = root.0.join("tmp").join(p5.staged.staging_name());
    std::fs::copy(&source5, &dest5).unwrap();
    let before_id = checkpoint_fs::file_id(&std::fs::File::open(&dest5).unwrap()).unwrap();
    let before_bytes = std::fs::read(&dest5).unwrap();
    let err = with_test_flush_outcome(FlushOutcome::Unavailable(test_flush_failure()), || {
        publisher.promote_pack(
            p5.staged,
            &p5.name,
            &p5.required,
            PublishOptions::ATOMIC_ONLY,
        )
    })
    .unwrap_err();
    assert_eq!(err.code, "pack/existing-unverified", "{err}");
    assert_eq!(
        err.detail.get("reason").and_then(JsonValue::as_str),
        Some("unsynced"),
        "{err}"
    );
    assert_unsynced_carries_cause(&err);
    assert_eq!(
        checkpoint_fs::file_id(&std::fs::File::open(&dest5).unwrap()).unwrap(),
        before_id,
        "failed in-place flush must leave the existing pack inode untouched"
    );
    assert_eq!(std::fs::read(&dest5).unwrap(), before_bytes);

    // (b) FlushOutcome::IdentityChanged refuses without replacing.
    let p5b = make_pack(b"unflushable existing pack");
    let err = with_test_flush_outcome(FlushOutcome::IdentityChanged, || {
        publisher.promote_pack(
            p5b.staged,
            &p5b.name,
            &p5b.required,
            PublishOptions::ATOMIC_ONLY,
        )
    })
    .unwrap_err();
    assert_eq!(err.code, "pack/existing-unverified", "{err}");
    assert_eq!(
        err.detail.get("reason").and_then(JsonValue::as_str),
        Some("identity"),
        "{err}"
    );
    assert_eq!(
        checkpoint_fs::file_id(&std::fs::File::open(&dest5).unwrap()).unwrap(),
        before_id,
        "identity mismatch before flush must never replace the occupant"
    );

    // (c) Flush failure still re-checks identity and reports "identity".
    let rel5 = format!("{PACK_DIR}/{}.pack", p5.name);
    let err = verify::verify_existing_pack_with_flush(
        &publisher.root,
        &rel5,
        &p5.name,
        &p5.required,
        |_, _, _, _| {
            let tmp = dest5.with_extension("during-flush");
            std::fs::write(&tmp, &before_bytes).unwrap();
            std::fs::rename(&tmp, &dest5).unwrap();
            FlushOutcome::Unavailable(test_flush_failure())
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "pack/existing-unverified", "{err}");
    assert_eq!(
        err.detail.get("reason").and_then(JsonValue::as_str),
        Some("identity"),
        "{err}"
    );
    assert!(
        err.detail
            .get("recover")
            .and_then(JsonValue::as_str)
            .is_some_and(|hint| hint.contains("inspect or remove")),
        "a pack refused for what it is keeps the inspect-or-remove hint: {err}"
    );
    assert!(err.detail.get("os_code").is_none(), "{err}");

    // (d) Read-only existing pack is verified and flushed in place without
    // leaving its canonical name or losing its read-only permission.
    let p5d = make_pack(b"read-only existing pack");
    let dest5d = root.0.join(PACK_DIR).join(format!("{}.pack", p5d.name));
    let source5d = root.0.join("tmp").join(p5d.staged.staging_name());
    std::fs::copy(&source5d, &dest5d).unwrap();
    let mut perms = std::fs::metadata(&dest5d).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&dest5d, perms).unwrap();
    let ro_id = checkpoint_fs::file_id(&std::fs::File::open(&dest5d).unwrap()).unwrap();
    publisher
        .promote_pack(
            p5d.staged,
            &p5d.name,
            &p5d.required,
            PublishOptions::ATOMIC_ONLY,
        )
        .unwrap();
    assert_eq!(
        checkpoint_fs::file_id(&std::fs::File::open(&dest5d).unwrap()).unwrap(),
        ro_id,
        "read-only verified pack must be kept in place"
    );
    assert!(
        std::fs::metadata(&dest5d).unwrap().permissions().readonly(),
        "read-only attribute must be preserved after in-place flush"
    );
    let mut rw = std::fs::metadata(&dest5d).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    rw.set_readonly(false);
    let _ = std::fs::set_permissions(&dest5d, rw);
}

#[test]
fn pack_writer_rolls_over_by_entry_count() {
    use crate::publish::tests::TempRoot;

    let root = TempRoot::new();
    let publisher = Publisher::open(&root.0).unwrap();
    let mut writer = PackWriter::with_limits(&publisher, u64::MAX, 4);
    let mut state = PackDirState::default();
    let mut packs = Vec::new();
    let mut hashes = Vec::new();
    for i in 0u32..10 {
        let payload = format!("b{i:02}");
        let raw = Sha256::digest(payload.as_bytes());
        hashes.push((raw, payload.into_bytes()));
        if let Some(finished) = writer.append(&raw, &hashes.last().unwrap().1, 1).unwrap() {
            assert_eq!(finished.required.len(), 4);
            let name = publisher
                .finalize_pack(finished, &mut state, false)
                .unwrap();
            packs.push(name);
        }
    }
    let last = writer.finish().unwrap().expect("final trailing pack");
    assert_eq!(last.required.len(), 2);
    let last_name = publisher.finalize_pack(last, &mut state, false).unwrap();
    packs.push(last_name);
    publisher.sync_pack_dirs(&state).unwrap();

    assert_eq!(
        packs.len(),
        3,
        "10 blobs at max_entries=4 must roll into 3 packs"
    );
    let reader = publisher.blob_reader().unwrap();
    let set = reader.refresh_pack_set().unwrap();
    assert_eq!(set.packs().len(), 3);
    for pack in set.packs() {
        pack.verify_body().unwrap();
    }
    for (raw, expected) in &hashes {
        let hash = ContentHash::new(hex_from_raw(raw)).unwrap();
        assert_eq!(reader.read_bytes(&hash).unwrap(), *expected);
    }
}

#[test]
fn plan_merge_packs_skips_entry_full_packs_and_caps_total_entries() {
    let m = 1024 * 1024;
    // 20 entry-full packs of tiny blobs (~24.5 MiB each, 262,144 entries each):
    // merging them would produce the exact same number of packs, so plan_merge_packs
    // must select nothing.
    let entry_full: Vec<(usize, u64, usize)> =
        (0..20).map(|i| (i, 25 * m, PACK_MAX_ENTRIES)).collect();
    assert_eq!(
        plan_merge_packs(&entry_full, PACK_TARGET_BYTES, PACK_MAX_ENTRIES),
        None,
        "entry-full packs must not be selected for no-progress merges"
    );

    // Two packs at 60% of PACK_MAX_ENTRIES each (~15 MiB) would exceed
    // PACK_MAX_ENTRIES combined: must not be merged together.
    let over_half = [
        (0usize, 15 * m, PACK_MAX_ENTRIES * 6 / 10),
        (1, 15 * m, PACK_MAX_ENTRIES * 6 / 10),
    ];
    assert_eq!(
        plan_merge_packs(&over_half, PACK_TARGET_BYTES, PACK_MAX_ENTRIES),
        None
    );

    // 20 entry-full packs plus 3 small packs: only the 3 small packs are chosen.
    let mut mixed = entry_full;
    mixed.push((20, 100 * 1024, 1_000));
    mixed.push((21, 100 * 1024, 1_000));
    mixed.push((22, 100 * 1024, 1_000));
    let mut chosen =
        plan_merge_packs(&mixed, PACK_TARGET_BYTES, PACK_MAX_ENTRIES).expect("small packs merge");
    chosen.sort_unstable();
    assert_eq!(chosen, vec![20, 21, 22]);
}
