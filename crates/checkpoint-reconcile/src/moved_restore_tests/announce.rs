#![cfg(test)]

mod announce_tests {

    use crate::announce::{
        assess_delete_set, is_orphan_staging, render_announcement, Announcement, BlockedWrite,
        CapturedPaths, DeleteRow, OverwriteRow, RootOverride, DEFAULT_DELETE_THRESHOLDS,
    };

    fn announcement(count: u64, bytes: u64) -> Announcement {
        Announcement {
            root: "/work".to_string(),
            deletes: (0..count)
                .map(|i| DeleteRow {
                    path: format!("f{i}.txt"),
                    resolved: std::path::PathBuf::from(format!("/work/f{i}.txt")),
                    size: if i == 0 { bytes } else { 0 },
                    is_link: false,
                })
                .collect(),
            ..Announcement::default()
        }
    }

    fn enumerated(paths: &[&str]) -> Option<CapturedPaths> {
        Some(CapturedPaths::Enumerated(
            paths.iter().map(|p| p.to_string()).collect(),
        ))
    }

    #[test]
    fn thresholds_escalate_and_blindness_is_not_reassurance() {
        let t = DEFAULT_DELETE_THRESHOLDS;
        let small = assess_delete_set(
            &announcement(2, 10),
            enumerated(&["f0.txt", "f1.txt"]).as_ref(),
            t,
        );
        assert!(!small.unusual && !small.cannot_tell);

        let big = assess_delete_set(&announcement(200, 10), enumerated(&["f0.txt"]).as_ref(), t);
        assert!(big.unusual && !big.cannot_tell);
        assert_eq!(big.reasons[0].0, "count-over-threshold");

        // THE LAW: cannot-tell escalates exactly like unusual.
        let blind = assess_delete_set(&announcement(2, 10), None, t);
        assert!(blind.unusual && blind.cannot_tell);
        assert_eq!(blind.reasons[0].0, "never-captured-unknowable");
    }

    #[test]
    fn never_captured_paths_are_named_and_escalate_only_in_another_root() {
        let mut a = announcement(2, 10);
        let known = enumerated(&["f0.txt"]);
        let assessment = assess_delete_set(&a, known.as_ref(), DEFAULT_DELETE_THRESHOLDS);
        assert!(!assessment.unusual && !assessment.cannot_tell);
        assert_eq!(assessment.never_captured, vec!["f1.txt".to_string()]);
        assert!(render_announcement(&a, &assessment)
            .iter()
            .any(|l| l.contains("1 of these are in no checkpoint yet; the rescue saves them")));

        a.root_override = Some(RootOverride {
            expected_root_id: "e".into(),
            actual_root_id: "a".into(),
        });
        let elsewhere = assess_delete_set(&a, known.as_ref(), DEFAULT_DELETE_THRESHOLDS);
        assert!(elsewhere.unusual);
        assert_eq!(elsewhere.reasons[0].0, "never-captured-elsewhere");
        let all = enumerated(&["f0.txt", "f1.txt"]);
        assert!(!assess_delete_set(&a, all.as_ref(), DEFAULT_DELETE_THRESHOLDS).unusual);
    }

    /// More than ten AND more than half of what is there. Files the restore
    /// keeps, replaces or only chmods are there too.
    #[test]
    fn a_large_share_of_the_tree_escalates() {
        let known: Vec<String> = (0..60).map(|i| format!("f{i}.txt")).collect();
        let known = Some(CapturedPaths::Enumerated(known.into_iter().collect()));
        let unusual = |deletes: u64, kept: usize| {
            let mut a = announcement(deletes, 1);
            a.verified_count = kept;
            assess_delete_set(&a, known.as_ref(), DEFAULT_DELETE_THRESHOLDS).unusual
        };
        assert!(!unusual(10, 0), "ten files are never a large share");
        assert!(unusual(11, 0));
        assert!(unusual(11, 10));
        assert!(!unusual(11, 11), "half is not more than half");
        assert!(!unusual(60, 500));
    }

    #[test]
    fn unmeasurable_deletes_make_the_assessment_refuse() {
        // RE-REVIEW #4: cannot_tell_deletes is LOAD-BEARING. Enumerated
        // captured set, ZERO measured deletes — the unmeasurable target
        // alone must yield cannot_tell with a typed reason, so the
        // execution door refuses instead of the line being ceremonial.
        let mut a = Announcement {
            root: "/work".to_string(),
            ..Announcement::default()
        };
        a.cannot_tell_deletes.push((
            "swap/deep.txt".to_string(),
            checkpoint_format::error::refusal(
                "fs/type-mismatch",
                "ancestor is a symlink",
                checkpoint_format::JsonObject::new(),
            ),
        ));
        let assessment = assess_delete_set(
            &a,
            enumerated(&["f0.txt"]).as_ref(),
            DEFAULT_DELETE_THRESHOLDS,
        );
        assert!(assessment.cannot_tell && assessment.unusual);
        assert_eq!(assessment.reasons[0].0, "delete-cannot-tell");
    }

    #[test]
    fn orphan_matcher_is_the_exact_shape_in_any_segment() {
        // The generated shape: write-<hex>-<16 lowercase hex>.tmp
        assert!(is_orphan_staging("write-deadbeef-0123456789abcdef.tmp"));
        assert!(is_orphan_staging(
            "sub/dir/write-cafe1234-abcdef0123456789.tmp"
        ));
        // NOT a substring test: a user's own files are their own.
        assert!(!is_orphan_staging("write-notes.tmp"));
        assert!(!is_orphan_staging("write-1-short.tmp"));
        assert!(!is_orphan_staging("notes/write-x.tmp"));
        assert!(!is_orphan_staging("write-abc-0123456789ABCDEF.tmp"));
        assert!(!is_orphan_staging("write-abc-0123456789abcdef.txt"));
    }

    #[test]
    fn orphan_staging_excluded_from_escalation_and_alone_not_unusual() {
        // Genuine litter: named, but NEVER a reason on its own — naming our
        // own leftovers must not make the next restore louder (oracle law).
        let mut a = announcement(2, 10);
        a.deletes.push(DeleteRow {
            path: "write-1234-abcd0123456789ef.tmp".to_string(),
            resolved: std::path::PathBuf::from("/work/write-1234-abcd0123456789ef.tmp"),
            size: 999,
            is_link: false,
        });
        let assessment = assess_delete_set(
            &a,
            enumerated(&["f0.txt", "f1.txt"]).as_ref(),
            DEFAULT_DELETE_THRESHOLDS,
        );
        assert!(!assessment.unusual, "litter alone must not be unusual");
        assert_eq!(assessment.never_captured, Vec::<String>::new());

        // A USER file that merely resembles litter is named.
        let mut b = announcement(2, 10);
        b.deletes.push(DeleteRow {
            path: "write-notes.tmp".to_string(),
            resolved: std::path::PathBuf::from("/work/write-notes.tmp"),
            size: 999,
            is_link: false,
        });
        let assessment_b = assess_delete_set(
            &b,
            enumerated(&["f0.txt", "f1.txt"]).as_ref(),
            DEFAULT_DELETE_THRESHOLDS,
        );
        assert_eq!(
            assessment_b.never_captured,
            vec!["write-notes.tmp".to_string()]
        );
    }

    #[test]
    fn top_paths_rank_by_bytes_desc_then_path() {
        let mut a = announcement(3, 1);
        a.deletes[0].size = 100;
        a.deletes[1].size = 300;
        a.deletes[2].size = 200;
        let lines = render_announcement(
            &a,
            &assess_delete_set(
                &a,
                enumerated(&["f0.txt", "f1.txt", "f2.txt"]).as_ref(),
                DEFAULT_DELETE_THRESHOLDS,
            ),
        );
        // bytes DESC then path: f1(300), f2(200), f0(100)
        assert!(lines[1].contains("f1.txt (300 bytes"));
        assert!(lines[2].contains("f2.txt (200 bytes"));
        assert!(lines[3].contains("f0.txt (100 bytes"));
    }

    #[test]
    fn empty_delete_set_does_not_escalate_blindness() {
        let a = assess_delete_set(&announcement(0, 0), None, DEFAULT_DELETE_THRESHOLDS);
        assert!(!a.unusual && !a.cannot_tell);
    }

    #[test]
    fn rendering_combines_overwrites_and_shouts_assessment() {
        let mut a = announcement(12, 5);
        a.deletes[0].is_link = true;
        a.overwrites.push(OverwriteRow {
            path: "kept.txt".to_string(),
            bytes_at_risk: 40,
            new_size: Some(9),
            is_link: false,
        });
        let assessment = assess_delete_set(
            &a,
            Some(&CapturedPaths::CannotTell {
                reason: "store unreadable".into(),
            }),
            DEFAULT_DELETE_THRESHOLDS,
        );
        let lines = render_announcement(&a, &assessment);
        assert!(lines[0].starts_with("This restore will DESTROY 13 file(s), 45 bytes"));
        assert!(lines.iter().any(|l| l.starts_with("  DELETE 12")));
        assert!(lines.iter().any(|l| l.starts_with(
            "  OVERWRITE 1 file(s), 40 bytes — in the checkpoint, and CHANGED SINCE."
        )));
        assert!(lines
            .iter()
            .any(|l| l.contains("a link — the link only, never its target")));
        assert!(lines.iter().any(|l| l.contains("...and 2 more")));
        assert!(lines.iter().any(|l| l.starts_with("!! CANNOT TELL")));
        assert!(lines
            .iter()
            .any(|l| l.starts_with("!! UNUSUAL: cannot determine whether any of these 12")));
        // THE NON-DESTRUCTIVE REMAINDER renders too.
        assert!(lines
            .iter()
            .any(|l| l.starts_with("Restoring 0 new file(s)")));
    }

    #[test]
    fn delete_only_headline_stays_delete_only() {
        let a = announcement(3, 7);
        let lines = render_announcement(
            &a,
            &assess_delete_set(
                &a,
                enumerated(&["f0.txt", "f1.txt", "f2.txt"]).as_ref(),
                DEFAULT_DELETE_THRESHOLDS,
            ),
        );
        assert!(lines[0].starts_with("This restore will DELETE 3 file(s), 7 bytes"));
        assert!(!lines.iter().any(|l| l.contains("!! ")));
    }

    #[test]
    fn every_safety_field_renders_never_silent() {
        let mut a = announcement(1, 3);
        a.relinks.push("link.txt".to_string());
        a.emptied_dirs.push("husk".to_string());
        a.kept_dirs.push(("keptdir".to_string(), 2));
        a.gone_deletes.push("vanished.txt".to_string());
        a.escaped_deletes
            .push(("out.txt".into(), "/elsewhere/out.txt".into()));
        a.boundary_escaped_deletes.push((
            "inb.txt".into(),
            ".git".into(),
            "/work/.git/inb.txt".into(),
        ));
        a.directory_collisions.push("nowdir.txt".to_string());
        a.orphan_staging
            .push("write-beef-0123456789abcdef.tmp".to_string());
        a.blocked_writes.push(BlockedWrite {
            path: "collide.txt".into(),
            resolved: "/work/collide.txt".into(),
        });
        a.write_refused.push(crate::announce::RefusedWrite {
            path: "protected.txt".into(),
            kind: crate::announce::RefusalKind::Boundary {
                boundary: ".git".into(),
                resolved: "/work/.git/protected.txt".into(),
            },
        });
        a.root_override = Some(RootOverride {
            expected_root_id: "0123456789abcdef0123456789abcdef".into(),
            actual_root_id: "fedcba9876543210fedcba9876543210".into(),
        });
        let assessment = assess_delete_set(
            &a,
            enumerated(&["f0.txt"]).as_ref(),
            DEFAULT_DELETE_THRESHOLDS,
        );
        let lines = render_announcement(&a, &assessment);
        for needle in [
            "Restoring 0 new file(s), 1 link(s)",
            "  remove husk/",
            "  keep keptdir/ — 2 entries not part of this checkpoint remain",
            "-- vanished.txt is already gone",
            "!! out.txt now resolves OUTSIDE the root",
            "!! inb.txt now resolves INSIDE a protected boundary (.git:",
            "!! nowdir.txt is now a DIRECTORY",
            "-- write-beef-0123456789abcdef.tmp is a leftover",
            "is a DIRECTORY where the checkpoint records a file",
            "!! protected.txt now resolves INSIDE a protected boundary (.git)",
            "!! DIFFERENT ROOT: this checkpoint was captured for another directory (0123456789ab",
        ] {
            assert!(
                lines.iter().any(|l| l.contains(needle)),
                "never silent — missing {needle:?} in {lines:?}"
            );
        }
    }
}
