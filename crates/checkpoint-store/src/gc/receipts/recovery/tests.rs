use std::cell::RefCell;
use std::path::{Path, PathBuf};

use checkpoint_cas::pack::encode_pack;
use checkpoint_format::JsonValue;

use crate::publish::{test_flush_failure, with_test_flush_outcome, FlushOutcome};
use crate::{garbage_collect, init_store, GcRequest};

type Hook = Box<dyn Fn() + Send + Sync>;

thread_local! {
    static AFTER_PREFLIGHT: RefCell<Option<Hook>> = const { RefCell::new(None) };
    static PRE_PROMOTE: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

pub(super) fn run_after_preflight() {
    let hook = AFTER_PREFLIGHT.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

pub(super) fn take_pre_promote() -> Option<Hook> {
    PRE_PROMOTE.with(|cell| cell.borrow_mut().take())
}

struct HookGuard;
impl Drop for HookGuard {
    fn drop(&mut self) {
        AFTER_PREFLIGHT.with(|cell| *cell.borrow_mut() = None);
        PRE_PROMOTE.with(|cell| *cell.borrow_mut() = None);
    }
}

fn temp_store(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("ckpt-gc-rec-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    init_store(&dir, "proj", "root", || 1_787_000_000_000).unwrap();
    dir
}

fn strand_pack(root: &Path, run: &str, name: &str, bytes: &[u8]) -> PathBuf {
    let dir = root.join("gc").join(run);
    std::fs::create_dir_all(dir.join("removals")).unwrap();
    std::fs::write(
        dir.join("packs.jsonl"),
        format!(r#"{{"pack":"{name}","record_type":"checkpoint-gc-pack","run":"{run}"}}"#) + "\n",
    )
    .unwrap();
    let staged = dir.join("removals").join(format!("pack-{name}"));
    std::fs::write(&staged, bytes).unwrap();
    staged
}

fn run_gc(root: &Path) -> Result<crate::GcOutcome, checkpoint_format::CheckpointError> {
    garbage_collect(GcRequest {
        root: root.to_path_buf(),
        consented: true,
        project_id: None,
    })
}

#[test]
fn recovery_existing_pack_durability_and_racing_publish() {
    let _guard = HookGuard;
    let payload = b"recovered pack payload";
    // Use a recent timestamp inside the grace window so the fresh GC pass that
    // runs after pending recovery does not immediately sweep the recovered pack.
    let (pack_bytes, name) = encode_pack(&[(payload.as_slice(), 4_000_000_000_000)]);

    // 1. When an existing verified canonical pack cannot be flushed durably in
    //    place (`FlushOutcome::Unavailable`), recovery fails closed with
    //    `pack/existing-unverified` (reason "unsynced") and leaves the existing
    //    pack's inode and canonical name untouched.
    {
        let root = temp_store("flush-unavailable");
        let _staged = strand_pack(&root, "gc-rec-flush-unavail", &name, &pack_bytes);
        let canonical = root.join(format!("objects/pack/{name}.pack"));
        std::fs::create_dir_all(canonical.parent().unwrap()).unwrap();
        std::fs::write(&canonical, &pack_bytes).unwrap();
        let before_id = checkpoint_fs::file_id(&std::fs::File::open(&canonical).unwrap()).unwrap();

        let err = with_test_flush_outcome(FlushOutcome::Unavailable(test_flush_failure()), || {
            run_gc(&root)
        })
        .unwrap_err();
        assert_eq!(err.code, "pack/existing-unverified", "{err}");
        assert_eq!(
            err.detail.get("reason").and_then(JsonValue::as_str),
            Some("unsynced"),
            "{err}"
        );
        crate::publish::assert_unsynced_carries_cause(&err);
        let after_id = checkpoint_fs::file_id(&std::fs::File::open(&canonical).unwrap()).unwrap();
        assert_eq!(
            before_id, after_id,
            "unflushable canonical pack must stay untouched at its canonical name"
        );
        assert_eq!(std::fs::read(&canonical).unwrap(), pack_bytes);
        assert!(!root.join("gc/gc-rec-flush-unavail/done.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    // 2. A read-only canonical pack is verified and flushed durably in place,
    //    keeps its exact inode and read-only mode, and recovery closes cleanly.
    {
        let root = temp_store("readonly-in-place");
        let _staged = strand_pack(&root, "gc-rec-ro", &name, &pack_bytes);
        let canonical = root.join(format!("objects/pack/{name}.pack"));
        std::fs::create_dir_all(canonical.parent().unwrap()).unwrap();
        std::fs::write(&canonical, &pack_bytes).unwrap();
        let mut perms = std::fs::metadata(&canonical).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&canonical, perms).unwrap();
        let before_id = checkpoint_fs::file_id(&std::fs::File::open(&canonical).unwrap()).unwrap();

        run_gc(&root).expect("read-only verified canonical pack must flush in place");

        let after_id = checkpoint_fs::file_id(&std::fs::File::open(&canonical).unwrap()).unwrap();
        assert_eq!(before_id, after_id);
        assert!(std::fs::metadata(&canonical)
            .unwrap()
            .permissions()
            .readonly());
        assert!(root.join("gc/gc-rec-ro/done.json").is_file());
        let mut rw = std::fs::metadata(&canonical).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        rw.set_readonly(false);
        let _ = std::fs::set_permissions(&canonical, rw);
        std::fs::remove_dir_all(root).unwrap();
    }

    // 3. Racing publish when canonical is absent at preflight: recovery uses
    //    `promote_noreplace`, refuses `gc/cannot-assess`, and preserves the
    //    newly published pack untouched.
    {
        let root = temp_store("racing-publish");
        let _staged = strand_pack(&root, "gc-rec-race", &name, &pack_bytes);
        let canonical = root.join(format!("objects/pack/{name}.pack"));
        std::fs::create_dir_all(canonical.parent().unwrap()).unwrap();

        let racing_id_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let racing_id_write = std::sync::Arc::clone(&racing_id_slot);
        let canonical_for_promote = canonical.clone();
        let bytes_clone = pack_bytes.clone();
        PRE_PROMOTE.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                std::fs::write(&canonical_for_promote, &bytes_clone).unwrap();
                let id =
                    checkpoint_fs::file_id(&std::fs::File::open(&canonical_for_promote).unwrap())
                        .unwrap();
                *racing_id_write.lock().unwrap() = Some(id);
            }));
        });

        let err = run_gc(&root).unwrap_err();
        assert_eq!(err.code, "gc/cannot-assess", "{err}");
        let racing_id = racing_id_slot.lock().unwrap().expect("racer ran");
        let survivor_id =
            checkpoint_fs::file_id(&std::fs::File::open(&canonical).unwrap()).unwrap();
        assert_eq!(
            survivor_id, racing_id,
            "recovery promote_noreplace must keep the racing publisher's pack"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    // 4. Crash between rename_exchange and remove_file(marker): an attributable
    //    non-empty `marker.pack-<name>.*.tmp` whose content matches the pack
    //    alongside a 0-byte `pack-<name>` recovers cleanly.
    {
        let root = temp_store("post-exchange-marker");
        let staged = strand_pack(&root, "gc-rec-post-exchange", &name, b"");
        let swapped_old = staged
            .parent()
            .unwrap()
            .join(format!("marker.pack-{name}.1a2b-0123456789abcdef.tmp"));
        std::fs::write(&swapped_old, &pack_bytes).unwrap();
        run_gc(&root).expect(
            "post-exchange leftover attributable marker alongside 0-byte staged entry must recover",
        );
        assert!(root.join("gc/gc-rec-post-exchange/done.json").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn recovery_attributable_markers_and_edge_cases() {
    use checkpoint_format::sha256_hex;

    let write_blob_decisions = |root: &Path, run: &str, ids: &[(&str, usize)]| {
        let dir = root.join("gc").join(run);
        std::fs::create_dir_all(dir.join("removals")).unwrap();
        let mut lines = String::new();
        for (id, len) in ids {
            lines.push_str(&format!(
                r#"{{"record_type":"checkpoint-gc-decision","run":"{run}","kind":"blob","id":"{id}","bytes":{len},"verdict":"collectable"}}"#
            ));
            lines.push('\n');
        }
        std::fs::write(dir.join("decisions.jsonl"), lines).unwrap();
        dir
    };

    // 1a (Item 1 — first transition): Windows crash between move-aside and
    // marker install leaves `blob-<id>` absent and `marker.blob-<id>.*.tmp`
    // holding the verified blob. Recovery restores it cleanly (no wedge).
    {
        let root = temp_store("win-move-aside-first");
        let bytes = b"first stranded blob via attributable marker";
        let id = sha256_hex(bytes);
        let dir = write_blob_decisions(&root, "gc-win-first", &[(&id, bytes.len())]);
        std::fs::write(
            dir.join("removals")
                .join(format!("marker.blob-{id}.1a2b-0123456789abcdef.tmp")),
            bytes,
        )
        .unwrap();

        run_gc(&root).expect("recovery must restore attributable displaced marker");
        assert!(dir.join("done.json").is_file());
        let restored = root.join("objects").join(&id[..2]).join(&id);
        assert_eq!(
            std::fs::read(&restored).unwrap(),
            bytes,
            "first displaced blob must be restored to its canonical address"
        );
        assert!(
            !dir.join("swept.jsonl").exists(),
            "restored blob must not receive a false swept row"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    // 1b (Item 1 — second transition after an unrelated 0-byte transition):
    // `blob-<id1>` is 0-byte (finished), `blob-<id2>` is absent with its bytes
    // in `marker.blob-<id2>.*.tmp`. Recovery must reconcile `id1` as swept AND
    // restore `id2` (never skip `id2` because of unrelated `id1`).
    {
        let root = temp_store("win-move-aside-second");
        let b1 = b"earlier finished blob";
        let b2 = b"second displaced blob that must be restored";
        let id1 = sha256_hex(b1);
        let id2 = sha256_hex(b2);
        let dir = write_blob_decisions(
            &root,
            "gc-win-second",
            &[(&id1, b1.len()), (&id2, b2.len())],
        );
        std::fs::write(dir.join("removals").join(format!("blob-{id1}")), b"").unwrap();
        std::fs::write(
            dir.join("removals")
                .join(format!("marker.blob-{id2}.1a2b-0123456789abcdef.tmp")),
            b2,
        )
        .unwrap();

        run_gc(&root).expect("recovery must reconcile id1 and restore id2");
        assert!(dir.join("done.json").is_file());
        let swept = std::fs::read_to_string(dir.join("swept.jsonl")).unwrap();
        assert!(swept.contains(&id1), "id1 should be reconciled as swept");
        assert!(!swept.contains(&id2), "id2 must NOT be marked swept");
        let restored2 = root.join("objects").join(&id2[..2]).join(&id2);
        assert_eq!(
            std::fs::read(&restored2).unwrap(),
            b2,
            "id2 must be restored to its canonical path"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    // 1c (Item 1): an unattributable non-empty `marker-<pid>-<rand>.tmp` is
    // refused even when an unrelated 0-byte transition exists in the same run.
    {
        let root = temp_store("unattributable-nonempty");
        let b1 = b"finished blob";
        let id1 = sha256_hex(b1);
        let dir = write_blob_decisions(&root, "gc-unattrib", &[(&id1, b1.len())]);
        std::fs::write(dir.join("removals").join(format!("blob-{id1}")), b"").unwrap();
        std::fs::write(
            dir.join("removals")
                .join("marker-1a2b-0123456789abcdef.tmp"),
            b"unattributable payload",
        )
        .unwrap();

        let err = run_gc(&root).unwrap_err();
        assert_eq!(err.code, "gc/cannot-assess", "{err}");
        assert!(!dir.join("done.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    // 3(c) (Item 3c — removal crash between exchanges): a foreign substitute S
    // displaced into `marker.blob-<id>.*.tmp` alongside 0-byte `blob-<id>`
    // fails content-address verification, so recovery refuses and preserves S.
    {
        let root = temp_store("foreign-s-in-marker");
        let b1 = b"genuine old blob";
        let id1 = sha256_hex(b1);
        let dir = write_blob_decisions(&root, "gc-foreign-s", &[(&id1, b1.len())]);
        std::fs::write(dir.join("removals").join(format!("blob-{id1}")), b"").unwrap();
        let marker = dir
            .join("removals")
            .join(format!("marker.blob-{id1}.1a2b-0123456789abcdef.tmp"));
        let foreign_s = b"foreign substitute S - must NEVER be deleted";
        std::fs::write(&marker, foreign_s).unwrap();

        let err = run_gc(&root).unwrap_err();
        assert_eq!(err.code, "gc/cannot-assess", "{err}");
        assert!(!dir.join("done.json").exists());
        assert!(!dir.join("swept.jsonl").exists());
        assert_eq!(std::fs::read(&marker).unwrap(), foreign_s);
        std::fs::remove_dir_all(root).unwrap();
    }

    // Item 5: a body-damaged pack stranded in `marker.pack-<name>.*.tmp` (with
    // `pack-<name>` absent) flows into `salvage_pack` rather than wedging with
    // `gc/cannot-assess`, salvaging its intact entries as loose objects.
    {
        let root = temp_store("marker-damaged-pack-salvage");
        let good = b"intact blob inside damaged marker pack";
        let bad = b"corrupt blob inside damaged marker pack";
        let good_id = sha256_hex(good);
        let (mut pack_bytes, name) = encode_pack(&[
            (good.as_slice(), 4_000_000_000_000),
            (bad.as_slice(), 4_000_000_000_000),
        ]);
        // Corrupt only `bad`'s payload bytes while keeping header/index valid.
        let pos = pack_bytes
            .windows(bad.len())
            .position(|w| w == bad)
            .expect("locate bad payload in pack");
        pack_bytes[pos] ^= 0xff;

        let dir = root.join("gc/gc-marker-salvage");
        std::fs::create_dir_all(dir.join("removals")).unwrap();
        std::fs::write(
            dir.join("packs.jsonl"),
            format!(
                r#"{{"pack":"{name}","record_type":"checkpoint-gc-pack","run":"gc-marker-salvage"}}"#
            ) + "\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("removals")
                .join(format!("marker.pack-{name}.1a2b-0123456789abcdef.tmp")),
            &pack_bytes,
        )
        .unwrap();

        let outcome = run_gc(&root).expect("body-damaged pack marker must salvage, not wedge");
        assert!(dir.join("done.json").is_file());
        assert!(
            dir.join(format!("salvage-{name}.json")).is_file(),
            "salvage receipt must be written for damaged marker pack"
        );
        assert!(
            outcome.payload.get("pack_salvage").is_some(),
            "outcome must report pack_salvage"
        );
        let salvaged_good = root.join("objects").join(&good_id[..2]).join(&good_id);
        assert_eq!(
            std::fs::read(&salvaged_good).unwrap(),
            good,
            "intact entry in body-damaged marker pack must be salvaged as loose object"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    // Item 9b: a displaced 0-byte empty blob (`e3b0...`) with `blob-e3b0...`
    // absent (including Windows's two 0-byte markers: pre-swap marker +
    // moved-aside empty blob) is restored cleanly as `b""`.
    for marker_count in [1usize, 2usize] {
        let root = temp_store(&format!("empty-blob-{marker_count}"));
        let empty_id = sha256_hex(b"");
        let dir = write_blob_decisions(&root, "gc-empty-blob", &[(&empty_id, 0)]);
        for idx in 0..marker_count {
            std::fs::write(
                dir.join("removals").join(format!(
                    "marker.blob-{empty_id}.1a2b-0123456789abcd0{idx}.tmp"
                )),
                b"",
            )
            .unwrap();
        }

        run_gc(&root).expect("displaced empty blob marker must restore cleanly");
        assert!(dir.join("done.json").is_file());
        let restored = root.join("objects").join(&empty_id[..2]).join(&empty_id);
        assert_eq!(
            std::fs::read(&restored).unwrap(),
            b"",
            "displaced empty blob must be restored (marker_count={marker_count})"
        );
        assert!(
            !dir.join("swept.jsonl").exists(),
            "restored empty blob must not receive a false swept row"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
