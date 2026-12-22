#![cfg(test)]

mod describe_tests {
    use crate::announce::{
        assess_delete_set, render_announcement, Announcement, ManifestEntry, RefusalKind,
        WriteClass, DEFAULT_DELETE_THRESHOLDS,
    };
    use crate::describe::{
        apply_emptied_report, derive_emptied_directories, describe_delete_set, describe_write_set,
        inspect_intent, record_intent, AnnouncedTotals, RestoreInspection, RestoreIntent,
        RestorePhase,
    };
    use crate::LiveTreeAuthority;

    fn authority(root: &std::path::Path) -> LiveTreeAuthority {
        let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
        LiveTreeAuthority::from_rooted(rooted, root).unwrap()
    }

    /// A fresh path (not yet created); removed when the guard drops.
    fn temp(tag: &str) -> checkpoint_testdir::TestDir {
        let dir = std::env::temp_dir().join(format!("ckpt-desc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        checkpoint_testdir::TestDir::adopt(dir)
    }

    fn sha(bytes: &[u8]) -> String {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        sha2::Digest::update(&mut h, bytes);
        format!("{:x}", sha2::Digest::finalize(h))
    }

    #[test]
    fn delete_walker_types_every_non_ok_row_on_the_announcement() {
        let dir = temp("del");
        std::fs::create_dir_all(dir.join(".git/hooks")).unwrap();
        std::fs::write(dir.join("a.txt"), b"12345").unwrap();
        std::fs::write(dir.join("write-1-fedcba9876543210.tmp"), b"litter").unwrap();
        let auth = authority(&dir);
        let paths = vec![
            "a.txt".to_string(),
            "gone.txt".to_string(),
            ".git/hooks/x".to_string(),
            "write-1-fedcba9876543210.tmp".to_string(),
        ];
        let a = describe_delete_set(&auth, "/work", &paths, None, &[]);
        // Orphans ARE resolved targets (they get deleted) AND named as ours.
        assert_eq!(a.count(), 2);
        assert_eq!(a.total_bytes(), 5 + 6);
        // Typed rows, each in its OWN field — nothing hides in a generic
        // blocked vector the renderer cannot speak.
        assert_eq!(a.gone_deletes, vec!["gone.txt".to_string()]);
        assert_eq!(
            a.boundary_escaped_deletes[0].1, ".git",
            "boundary row names its boundary"
        );
        // Orphan staging filtered from RESOLVED targets, named as ours.
        assert_eq!(
            a.orphan_staging,
            vec!["write-1-fedcba9876543210.tmp".to_string()]
        );
        assert!(a.deletes.iter().any(|d| d.path.ends_with(".tmp")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_entry_parse_typed_and_strict() {
        use checkpoint_format::parse_json;
        // Link shape: NO hash, NO size.
        let v = parse_json(r#"{"path":"lnk","kind":"link","target":"../real"}"#).unwrap();
        match ManifestEntry::parse(&v).unwrap() {
            ManifestEntry::Link { path, target } => {
                assert_eq!((path.as_str(), target.as_str()), ("lnk", "../real"));
            }
            other => panic!("expected link, got {other:?}"),
        }
        // File shape carries hash/size/mode.
        let v = parse_json(
            r#"{"path":"f","kind":"file","size":3,"hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","mode":420}"#,
        )
        .unwrap();
        match ManifestEntry::parse(&v).unwrap() {
            ManifestEntry::File { size, mode, .. } => {
                assert_eq!((size, mode), (3, Some(420)));
            }
            other => panic!("expected file, got {other:?}"),
        }
        // INVALID ENTRIES REFUSE — they never vanish through Option.
        for bad in [
            r#"{"path":"u","kind":"socket"}"#,
            r#"{"path":"n","kind":"file","size":-5,"hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
            r#"{"path":"h","kind":"file","size":1,"hash":"XYZ"}"#,
            r#"{"path":"h","kind":"file","size":1,"hash":"0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
            r#"{"path":"l","kind":"link"}"#,
            r#"{"path":"l","kind":"file","hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
            // STRICT MODE: negative or oversized claims refuse, never wrap.
            r#"{"path":"m","kind":"file","size":1,"mode":-7,"hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
            r#"{"path":"m","kind":"file","size":1,"mode":100000,"hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#,
        ] {
            let v = parse_json(bad).unwrap();
            assert!(ManifestEntry::parse(&v).is_err(), "must refuse: {bad}");
        }
    }

    #[test]
    fn write_classifier_reports_link_overwrites_and_same_target_relinks() {
        let dir = temp("wr2");
        std::fs::create_dir_all(&dir).unwrap();
        let content = b"hello";
        let h = sha(content);
        std::fs::write(dir.join("exists.txt"), content).unwrap();
        std::fs::create_dir_all(dir.join("blocker")).unwrap();
        #[cfg(unix)]
        {
            // A destination LINK where the checkpoint records a FILE:
            // an overwrite of the link (bytes at risk = its lstat len),
            // NOT a relink.
            std::os::unix::fs::symlink("/etc/hostname", dir.join("over-link")).unwrap();
            std::os::unix::fs::symlink("../same", dir.join("same-link")).unwrap();
            std::os::unix::fs::symlink("../old", dir.join("diff-link")).unwrap();
        }
        let auth = authority(&dir);
        let entries = vec![
            ManifestEntry::File {
                path: "exists.txt".into(),
                digest: h.clone(),
                size: 5,
                mode: None,
            },
            ManifestEntry::File {
                path: "fresh.txt".into(),
                digest: "0".repeat(64),
                size: 1,
                mode: None,
            },
            ManifestEntry::File {
                path: "blocker".into(),
                digest: "0".repeat(64),
                size: 0,
                mode: None,
            },
            // MANIFEST link standing where a regular file exists: OVERWRITE.
            ManifestEntry::Link {
                path: "exists.txt".into(),
                target: "../real".into(),
            },
            #[cfg(unix)]
            ManifestEntry::File {
                path: "over-link".into(),
                digest: "0".repeat(64),
                size: 7,
                mode: None,
            },
            #[cfg(unix)]
            ManifestEntry::Link {
                path: "same-link".into(),
                target: "../same".into(),
            },
            #[cfg(unix)]
            ManifestEntry::Link {
                path: "diff-link".into(),
                target: "../new".into(),
            },
        ];
        let desc = describe_write_set(&auth, &entries, None, &[], &[], &[]).unwrap();
        assert_eq!(desc.creates, vec!["fresh.txt".to_string()]);
        assert_eq!(desc.verified_count, 1);
        assert_eq!(desc.blocked_writes.len(), 1);
        assert_eq!(desc.blocked_writes[0].path, "blocker");
        // Regular file overwritten by a manifest link: Overwrite (is_link: false).
        let file_to_link = desc
            .overwrites
            .iter()
            .find(|o| o.path == "exists.txt")
            .expect("regular file under manifest link is an OVERWRITE");
        assert!(!file_to_link.is_link);
        assert_eq!(file_to_link.bytes_at_risk, 5);
        assert_eq!(file_to_link.new_size, None);
        #[cfg(unix)]
        {
            // Only the same-target symlink is a harmless Relink.
            assert_eq!(desc.relinks, vec!["same-link".to_string()]);
            let classes: Vec<_> = desc
                .classified
                .iter()
                .map(|c| (&c.class, c.is_link))
                .collect();
            assert!(classes.contains(&(&WriteClass::Relink, true)));

            let link_overwrite = desc
                .overwrites
                .iter()
                .find(|o| o.path == "over-link")
                .expect("dest link under file entry is an OVERWRITE");
            assert!(link_overwrite.is_link);
            assert_eq!(link_overwrite.new_size, Some(7));
            assert!(
                link_overwrite.bytes_at_risk < 100,
                "link lstat len, not target bytes"
            );

            let diff_link = desc
                .overwrites
                .iter()
                .find(|o| o.path == "diff-link")
                .expect("dest link with different target is an OVERWRITE");
            assert!(diff_link.is_link);
            assert_eq!(diff_link.bytes_at_risk, "../old".len() as u64);
            assert_eq!(diff_link.new_size, None);
        }
        #[cfg(not(unix))]
        assert!(desc.relinks.is_empty());
        let divergent: Vec<_> = desc
            .classified
            .iter()
            .filter(|c| c.class == WriteClass::Divergent)
            .collect();
        assert_eq!(divergent.len(), if cfg!(unix) { 3 } else { 1 });
        assert!(desc.write_refused.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_refused_target_never_aborts_the_description() {
        // RE-REVIEW CORRECTION: errors used to abort the whole description
        // with `?`. Each target classifies INDEPENDENTLY; the failure keeps
        // its TYPED checkpoint error in a cannot-tell row while the other
        // entries are still described and verified beside it.
        #[cfg(unix)]
        {
            let dir = temp("abort");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("good.txt"), b"ok").unwrap();
            let outside =
                std::env::temp_dir().join(format!("ckpt-abort-out-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&outside);
            std::fs::create_dir_all(&outside).unwrap();
            let _outside_guard = checkpoint_testdir::TestDir::adopt(&outside);
            std::os::unix::fs::symlink(&outside, dir.join("swap")).unwrap();
            let auth = authority(&dir);
            let entries = vec![
                ManifestEntry::File {
                    path: "swap/deep.txt".into(),
                    digest: sha(b"x"),
                    size: 1,
                    mode: None,
                },
                ManifestEntry::File {
                    path: "good.txt".into(),
                    digest: sha(b"ok"),
                    size: 2,
                    mode: None,
                },
            ];
            let desc = describe_write_set(&auth, &entries, None, &[], &[], &[]).unwrap();
            assert_eq!(desc.creates.len(), 0);
            // good.txt verified BESIDE the refused one.
            assert_eq!(desc.verified_count, 1);
            assert_eq!(desc.write_refused.len(), 1);
            match &desc.write_refused[0].kind {
                RefusalKind::StructuralRefusal(err) => {
                    assert_eq!(err.code, "fs/type-mismatch");
                }
                other => panic!("expected structural refusal, got {other:?}"),
            }
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&outside);
        }
    }

    #[test]
    fn typed_intent_state_machine_and_byte_parity() {
        let dir = temp("intent");
        assert_eq!(inspect_intent(&dir).unwrap(), RestoreInspection::None);

        let intent = RestoreIntent {
            phase: RestorePhase::Rescued,
            root: "/work/tree".into(),
            root_id: "rootid-123456".into(),
            rescue_ref: "pre-main-0817".into(),
            rescue_head: None,
            announced: AnnouncedTotals {
                count: 2,
                total_bytes: 10,
                overwrite_count: 1,
                overwrite_bytes: 40,
            },
            confirmed_unusual: false,
            unusual_reasons: vec![],
            planned_deletes: vec!["a.txt".into(), "b.txt".into()],
            planned_writes: vec!["c.txt".into()],
            plan_digest: Some("0".repeat(64)),
            started_at: "2026-08-24T00:00:00Z".into(),
            finished_at: None,
            lineage: None,
        };
        record_intent(&dir, &intent).unwrap();

        // BYTE PARITY WITH THE FROZEN ORACLE: JSON.stringify(intent,null,2)+"\n".
        let expected = concat!(
            "{\n",
            "  \"record_type\": \"checkpoint-restore-intent\",\n",
            "  \"root\": \"/work/tree\",\n",
            "  \"root_id\": \"rootid-123456\",\n",
            "  \"rescue_ref\": \"pre-main-0817\",\n",
            "  \"rescue_head\": null,\n",
            "  \"phase\": \"rescued\",\n",
            "  \"announced\": {\n",
            "    \"count\": 2,\n",
            "    \"total_bytes\": 10,\n",
            "    \"overwrite_count\": 1,\n",
            "    \"overwrite_bytes\": 40\n",
            "  },\n",
            "  \"confirmed_unusual\": false,\n",
            "  \"unusual_reasons\": [],\n",
            "  \"planned_deletes\": [\n",
            "    \"a.txt\",\n",
            "    \"b.txt\"\n",
            "  ],\n",
            "  \"planned_writes\": [\n",
            "    \"c.txt\"\n",
            "  ],\n",
            "  \"plan_digest\": \"0000000000000000000000000000000000000000000000000000000000000000\",\n",
            "  \"started_at\": \"2026-08-24T00:00:00Z\"\n",
            "}\n",
        );
        let raw = std::fs::read(dir.join("restore-intent.json")).unwrap();
        assert_eq!(String::from_utf8_lossy(&raw), expected, "byte parity");

        // Readable non-complete = INCOMPLETE: blocks a fresh restore.
        match inspect_intent(&dir).unwrap() {
            RestoreInspection::Incomplete(i) => {
                assert_eq!(i.phase, RestorePhase::Rescued);
                assert_eq!(i.rescue_ref, "pre-main-0817");
                assert_eq!(i.announced.overwrite_bytes, 40);
                assert!(RestoreInspection::Incomplete(i.clone()).blocks_fresh_restore());
            }
            other => panic!("expected incomplete, got {other:?}"),
        }

        // Complete reads as Complete (finished_at appended last).
        std::fs::write(
            dir.join("restore-intent.json"),
            concat!(
                "{\n",
                "  \"record_type\": \"checkpoint-restore-intent\",\n",
                "  \"root\": \"/work/tree\",\n",
                "  \"root_id\": \"rootid-123456\",\n",
                "  \"rescue_ref\": \"pre-main-0817\",\n",
                "  \"rescue_head\": null,\n",
                "  \"phase\": \"complete\",\n",
                "  \"announced\": {\n",
                "    \"count\": 2,\n",
                "    \"total_bytes\": 10,\n",
                "    \"overwrite_count\": 1,\n",
                "    \"overwrite_bytes\": 40\n",
                "  },\n",
                "  \"confirmed_unusual\": false,\n",
                "  \"unusual_reasons\": [],\n",
                "  \"planned_deletes\": [\n",
                "    \"a.txt\",\n",
                "    \"b.txt\"\n",
                "  ],\n",
                "  \"planned_writes\": [\n",
                "    \"c.txt\"\n",
                "  ],\n",
                "  \"plan_digest\": \"0000000000000000000000000000000000000000000000000000000000000000\",\n",
                "  \"started_at\": \"2026-08-24T00:00:00Z\",\n",
                "  \"finished_at\": \"2026-08-24T01:00:00Z\"\n",
                "}\n",
            ),
        )
        .unwrap();
        match inspect_intent(&dir).unwrap() {
            RestoreInspection::Complete(i) => {
                assert_eq!(i.finished_at.as_deref(), Some("2026-08-24T01:00:00Z"));
                assert!(!RestoreInspection::Complete(i).blocks_fresh_restore());
            }
            other => panic!("expected complete, got {other:?}"),
        }

        // Malformed bytes are an EXPLICIT unreadable diagnosis.
        std::fs::write(dir.join("restore-intent.json"), br#"{"phase":"#).unwrap();
        assert!(matches!(
            inspect_intent(&dir).unwrap(),
            RestoreInspection::Unreadable { .. }
        ));

        // An unknown phase refuses to become an intent.
        std::fs::write(
            dir.join("restore-intent.json"),
            b"{\"record_type\":\"checkpoint-restore-intent\",\"phase\":\"halfway\"}",
        )
        .unwrap();
        assert!(matches!(
            inspect_intent(&dir).unwrap(),
            RestoreInspection::Unreadable { .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unmeasurable_delete_target_is_named_never_dropped() {
        // RE-REVIEW #3: a symlinked ANCESTOR is CannotTell through the
        // handle — the ceremony must NAME it, never silently drop it.
        #[cfg(unix)]
        {
            let dir = temp("cantell-del");
            std::fs::create_dir_all(&dir).unwrap();
            let outside =
                std::env::temp_dir().join(format!("ckpt-cantell-out-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&outside);
            std::fs::create_dir_all(&outside).unwrap();
            let _outside_guard = checkpoint_testdir::TestDir::adopt(&outside);
            std::os::unix::fs::symlink(&outside, dir.join("swap")).unwrap();
            let auth = authority(&dir);
            let a = describe_delete_set(
                &auth,
                "/work",
                &["swap/deep.txt".to_string(), "real.txt".to_string()],
                None,
                &[],
            );
            assert_eq!(a.cannot_tell_deletes.len(), 1);
            let (path, err) = &a.cannot_tell_deletes[0];
            assert_eq!(path, "swap/deep.txt");
            assert_eq!(err.code, "fs/type-mismatch");
            assert!(a.deletes.is_empty());
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&outside);
        }
    }

    #[test]
    fn write_description_enforces_boundaries_and_plan_known_rows() {
        let dir = temp("bounds");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/config"), b"x").unwrap();
        std::fs::write(dir.join("plain.txt"), b"y").unwrap();
        let auth = authority(&dir);
        let entries = vec![
            ManifestEntry::File {
                path: ".git/config".into(),
                digest: sha(b"x"),
                size: 1,
                mode: None,
            },
            ManifestEntry::File {
                path: "store-file".into(),
                digest: sha(b"y"),
                size: 1,
                mode: None,
            },
        ];
        // Plan-KNOWN inert row is carried through as a plan fact; the .git
        // entry hits the RUNTIME boundary check as a structural refusal.
        let desc = describe_write_set(&auth, &entries, None, &[], &[], &[]).unwrap();
        assert_eq!(desc.write_refused.len(), 1);
        match &desc.write_refused[0].kind {
            RefusalKind::Boundary { boundary, .. } => assert_eq!(boundary, ".git"),
            other => panic!("expected boundary refusal, got {other:?}"),
        }
        // The plain file beside it still classifies normally.
        assert_eq!(
            desc.relinks.len() + desc.verified_count + desc.overwrites.len() + desc.creates.len(),
            1
        );

        // PLAN rows: protected/inert are distinct facts, rendered separately.
        let protected = vec![("gone-prot.txt".to_string(), ".git".to_string())];
        let inert = vec![(
            "inert.txt".to_string(),
            "boundary now covers it".to_string(),
        )];
        let entries2 = vec![
            ManifestEntry::File {
                path: "inert.txt".into(),
                digest: sha(b"z"),
                size: 1,
                mode: None,
            },
            ManifestEntry::File {
                path: "plain2.txt".into(),
                digest: sha(b"w"),
                size: 1,
                mode: None,
            },
        ];
        let mut a = Announcement::default();
        let d2 = describe_write_set(&auth, &entries2, None, &[], &protected, &inert).unwrap();
        d2.apply_to(&mut a);
        assert_eq!(a.inert_by_boundary, inert);
        assert_eq!(a.protected_by_boundary, protected);
        // Inert entry was NOT classified as a write.
        assert!(!a.creates.iter().any(|p| p == "inert.txt"));
        assert!(!a.overwrites.iter().any(|o| o.path == "inert.txt"));
        // Renderer speaks both facts in their own voices.
        let lines =
            render_announcement(&a, &assess_delete_set(&a, None, DEFAULT_DELETE_THRESHOLDS));
        assert!(lines.iter().any(|l| l.contains(
            "-- skipped: protected boundary — gone-prot.txt will NOT be deleted (.git)"
        )));
        assert!(lines.iter().any(|l| l.contains(
            "-- skipped: protected boundary — inert.txt is in the checkpoint but will NOT be written"
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_intent_evidence_reads_unreadable_not_invented() {
        // RE-REVIEW #3: missing totals/arrays/booleans or phase-
        // inconsistent timestamps must NEVER become a valid intent with
        // invented safety facts.
        let base = |body: String| -> String { format!("{{\n{}\n}}\n", body) };
        let record_field = "\"record_type\": \"checkpoint-restore-intent\"";
        let full_ok = [
            record_field.to_string(),
            "\"root\": \"/w\"".into(),
            "\"root_id\": \"rid\"".into(),
            "\"rescue_ref\": \"r1\"".into(),
            "\"rescue_head\": null".into(),
            "\"phase\": \"deleting\"".into(),
            "\"announced\": {\"count\":1,\"total_bytes\":2,\"overwrite_count\":0,\"overwrite_bytes\":0}".into(),
            "\"confirmed_unusual\": true".into(),
            "\"unusual_reasons\": [\"count-over-threshold\"]".into(),
            "\"planned_deletes\": [\"a\"]".into(),
            "\"planned_writes\": []".into(),
            "\"started_at\": \"t\"".into(),
        ];
        let write = |body: &str| {
            let dir = temp("intent-dmg");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("restore-intent.json"), body.as_bytes()).unwrap();
            let out = inspect_intent(&dir).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            out
        };

        // The well-formed baseline reads INCOMPLETE and BLOCKS fresh restores.
        let ok_body = full_ok.join(",\n");
        match write(&base(ok_body.clone())) {
            RestoreInspection::Incomplete(_) => {}
            other => panic!("baseline should be incomplete, got {other:?}"),
        }

        // Absent announced totals -> Unreadable.
        let no_announced: Vec<String> = full_ok
            .iter()
            .filter(|l| !l.starts_with("\"announced\""))
            .cloned()
            .collect();
        assert!(matches!(
            write(&base(no_announced.join(",\n"))),
            RestoreInspection::Unreadable { .. }
        ));
        // Negative total -> Unreadable.
        let neg = base(format!(
            "{}, \"announced\": {{\"count\":-1,\"total_bytes\":2,\"overwrite_count\":0,\"overwrite_bytes\":0}}",
            ok_body.replace(",\"planned_writes\": []", "")
        ));
        assert!(matches!(write(&neg), RestoreInspection::Unreadable { .. }));
        // Non-string array member -> Unreadable.
        let bad_arr =
            base(ok_body.replace("\"planned_deletes\": [\"a\"]", "\"planned_deletes\": [3]"));
        assert!(matches!(
            write(&bad_arr),
            RestoreInspection::Unreadable { .. }
        ));
        // Missing confirmed_unusual -> Unreadable.
        let no_confirmed: Vec<String> = full_ok
            .iter()
            .filter(|l| !l.starts_with("\"confirmed_unusual\""))
            .cloned()
            .collect();
        assert!(matches!(
            write(&base(no_confirmed.join(",\n"))),
            RestoreInspection::Unreadable { .. }
        ));
        // Complete WITHOUT finished_at -> Unreadable.
        let complete_no_finish =
            base(ok_body.replace("\"phase\": \"deleting\"", "\"phase\": \"complete\""));
        assert!(matches!(
            write(&complete_no_finish),
            RestoreInspection::Unreadable { .. }
        ));
        // Non-complete WITH finished_at -> Unreadable.
        let with_finish = base(format!("{ok_body}, \"finished_at\": \"t2\""));
        assert!(matches!(
            write(&with_finish),
            RestoreInspection::Unreadable { .. }
        ));
        // AND: an UNREADABLE record blocks a fresh restore too: starting
        // fresh could overwrite the only recovery
        // evidence.
        assert!(RestoreInspection::Unreadable { reason: "x".into() }.blocks_fresh_restore());
    }

    #[test]
    fn parent_swap_between_metadata_and_hash_is_structural_not_content() {
        #[cfg(unix)]
        use crate::describe::measure_content;
        #[cfg(unix)]
        {
            let dir = temp("race");
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            let bytes = b"stable-bytes";
            std::fs::write(dir.join("sub/file.txt"), bytes).unwrap();
            let outside =
                std::env::temp_dir().join(format!("ckpt-race-out-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&outside);
            std::fs::create_dir_all(&outside).unwrap();
            let _outside_guard = checkpoint_testdir::TestDir::adopt(&outside);

            // Deterministic race: observe FIRST (metadata sees a regular
            // file), THEN swap the parent to a symlink, THEN measure.
            let rooted = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
            let meta = rooted.metadata("sub/file.txt").unwrap().unwrap();
            assert!(matches!(meta.kind, checkpoint_fs::backend::EntryKind::File));

            std::fs::remove_dir_all(dir.join("sub")).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("sub")).unwrap();

            match measure_content(&rooted, "sub/file.txt", &sha(bytes)) {
                Err(crate::describe::MeasurementFailure::Structural(err)) => {
                    assert_eq!(err.code, "fs/type-mismatch");
                }
                other => panic!("expected structural refusal after swap, got {other:?}"),
            }

            // Control: an unreadable REGULAR file stays CONTENT uncertainty.
            let dir2 = temp("race-content");
            std::fs::create_dir_all(&dir2).unwrap();
            std::fs::write(dir2.join("locked.bin"), b"secret").unwrap();
            let rooted2 = checkpoint_fs::PlatformRootedDir::open(&dir2).unwrap();
            let mut perms = std::fs::metadata(dir2.join("locked.bin"))
                .unwrap()
                .permissions();
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o000);
            std::fs::set_permissions(dir2.join("locked.bin"), perms).unwrap();
            match measure_content(&rooted2, "locked.bin", &sha(b"secret")) {
                Err(crate::describe::MeasurementFailure::Content(_)) => {}
                other => panic!("expected content uncertainty, got {other:?}"),
            }
            // restore permissions so cleanup works
            let mut perms = std::fs::metadata(dir2.join("locked.bin"))
                .unwrap()
                .permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(dir2.join("locked.bin"), perms).ok();

            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&dir2);
            let _ = std::fs::remove_dir_all(&outside);
        }
    }

    #[test]
    fn leaf_vanishing_between_metadata_and_hash_is_not_content() {
        use crate::describe::{measure_content, MeasurementFailure};
        // RE-REVIEW #5, deterministic: metadata sees a regular file, the
        // leaf is removed before hashing -> measure_content must NOT
        // return Content (no stale bytes-at-risk, no "will be written").
        // Vanished reclassifies as FreshCreate semantics.
        let dir = temp("race-vanish");
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = b"about-to-vanish";
        let digest = sha(bytes);
        std::fs::write(dir.join("leaf.bin"), bytes).unwrap();
        let rooted = checkpoint_fs::PlatformRootedDir::open(&dir).unwrap();
        // Step 1: observation sees a regular file.
        let meta = rooted.metadata("leaf.bin").unwrap().unwrap();
        assert!(matches!(meta.kind, checkpoint_fs::backend::EntryKind::File));
        // Step 2: the leaf disappears before hashing.
        std::fs::remove_file(dir.join("leaf.bin")).unwrap();
        // Step 3: measurement must speak the truth about what stands there.
        match measure_content(&rooted, "leaf.bin", &digest) {
            Err(MeasurementFailure::Vanished) => {}
            other => panic!("expected vanished, got {other:?}"),
        }
        // And the whole parent chain gone reads Vanished too.
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("d/x"), b"y").unwrap();
        std::fs::remove_dir_all(dir.join("d")).unwrap();
        assert!(matches!(
            measure_content(&rooted, "d/x", &sha(b"y")),
            Err(MeasurementFailure::Vanished)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inconsistent_intent_construction_never_reaches_disk() {
        // RE-REVIEW #4: the WRITE side validates too — Complete without
        // finished_at, or Rescued with one, is refused before any bytes
        // land.
        let dir = temp("intent-write");
        let base = RestoreIntent {
            phase: RestorePhase::Rescued,
            root: "/w".into(),
            root_id: "rid".into(),
            rescue_ref: "r1".into(),
            rescue_head: None,
            announced: AnnouncedTotals::default(),
            confirmed_unusual: false,
            unusual_reasons: vec![],
            planned_deletes: vec![],
            planned_writes: vec![],
            plan_digest: None,
            started_at: "t".into(),
            finished_at: None,
            lineage: None,
        };
        let mut complete_none = base.clone();
        complete_none.phase = RestorePhase::Complete;
        assert!(record_intent(&dir, &complete_none).is_err());
        assert!(!dir.join("restore-intent.json").exists());

        let mut rescued_some = base.clone();
        rescued_some.finished_at = Some("t2".into());
        assert!(record_intent(&dir, &rescued_some).is_err());
        assert!(!dir.join("restore-intent.json").exists());

        // Consistent states still record fine.
        record_intent(&dir, &base).unwrap();
        assert!(dir.join("restore-intent.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_utf8_intent_bytes_read_unreadable() {
        // RE-REVIEW #4: from_utf8_lossy could smuggle U+FFFD through
        // parsing and validation. Strict decoding makes it Unreadable.
        let dir = temp("intent-utf8");
        std::fs::create_dir_all(&dir).unwrap();
        let mut raw = br#"{"record_type":"checkpoint-restore-intent","root":"/work/""#.to_vec();
        raw.extend([0xFF, 0xFE]); // invalid UTF-8 inside the root string
        raw.extend(b"tree\",\"root_id\":\"rid\"}");
        std::fs::write(dir.join("restore-intent.json"), raw).unwrap();
        match inspect_intent(&dir).unwrap() {
            RestoreInspection::Unreadable { reason } => {
                assert!(reason.contains("UTF-8"), "{reason}");
            }
            other => panic!("expected unreadable, got {other:?}"),
        }
        assert!(inspect_intent(&dir).unwrap().blocks_fresh_restore());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn composition_transfers_every_measurement_into_the_announcement() {
        let dir = temp("compose");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("kept.txt"), b"same-bytes-here").unwrap();
        std::fs::create_dir_all(dir.join("husk")).unwrap();
        std::fs::write(dir.join("husk/doomed.txt"), b"x").unwrap();
        std::fs::write(dir.join("husk/also-gone.txt"), b"y").unwrap();
        let auth = authority(&dir);
        let mut announcement = describe_delete_set(
            &auth,
            "/work",
            &[
                "husk/doomed.txt".to_string(),
                "husk/also-gone.txt".to_string(),
            ],
            None,
            &[],
        );
        let entries = vec![ManifestEntry::File {
            path: "kept.txt".into(),
            digest: sha(b"same-bytes-here"),
            size: 15,
            mode: None,
        }];
        let wd = describe_write_set(&auth, &entries, None, &[], &[], &[]).unwrap();
        wd.apply_to(&mut announcement);
        let report =
            derive_emptied_directories(&auth, &announcement.delete_paths(), &entries).unwrap();
        apply_emptied_report(&report, &mut announcement);
        assert_eq!(announcement.verified_count, 1);
        assert_eq!(announcement.emptied_dirs, vec!["husk".to_string()]);
        let lines = render_announcement(
            &announcement,
            &assess_delete_set(&announcement, None, DEFAULT_DELETE_THRESHOLDS),
        );
        // The renderer can speak every field because composition moved them in.
        assert!(lines.iter().any(|l| l.contains("1 already match")));
        assert!(lines.iter().any(|l| l.contains("remove husk/")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
