use std::cell::RefCell;
use std::path::{Path, PathBuf};

use checkpoint_cas::pack::encode_pack;
use checkpoint_format::JsonValue;

use crate::publish::{with_test_flush_outcome, FlushOutcome};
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
fn recovery_needs_replace_replaces_verified_and_preserves_racing_publish() {
    let _guard = HookGuard;
    let payload = b"recovered pack payload";
    // Use a recent timestamp inside the grace window so the fresh GC pass that
    // runs after pending recovery does not immediately sweep the recovered pack.
    let (pack_bytes, name) = encode_pack(&[(payload.as_slice(), 4_000_000_000_000)]);

    // 1. Production recovery driven through NeedsReplace atomically replaces
    //    the verified unflushable canonical pack with the synced stranded copy.
    {
        let root = temp_store("replace-ok");
        let _staged = strand_pack(&root, "gc-rec-replace-ok", &name, &pack_bytes);
        let canonical = root.join(format!("objects/pack/{name}.pack"));
        std::fs::create_dir_all(canonical.parent().unwrap()).unwrap();
        std::fs::write(&canonical, &pack_bytes).unwrap();
        let before_id = checkpoint_fs::file_id(&std::fs::File::open(&canonical).unwrap()).unwrap();

        with_test_flush_outcome(FlushOutcome::Unavailable, || run_gc(&root)).unwrap();

        let after_id = checkpoint_fs::file_id(&std::fs::File::open(&canonical).unwrap()).unwrap();
        assert_ne!(
            before_id, after_id,
            "NeedsReplace must install the synced recovery inode"
        );
        assert_eq!(std::fs::read(&canonical).unwrap(), pack_bytes);
        assert!(root.join("gc/gc-rec-replace-ok/done.json").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    // 2. Racing publish right before promote_replace_verified: a brand-new
    //    pack inode takes the canonical name; recovery refuses and the newly
    //    published inode survives untouched.
    {
        let root = temp_store("replace-race");
        let _staged = strand_pack(&root, "gc-rec-replace-race", &name, &pack_bytes);
        let canonical = root.join(format!("objects/pack/{name}.pack"));
        std::fs::create_dir_all(canonical.parent().unwrap()).unwrap();
        std::fs::write(&canonical, &pack_bytes).unwrap();

        let racing_id_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let racing_id_write = std::sync::Arc::clone(&racing_id_slot);
        let canonical_clone = canonical.clone();
        let bytes_clone = pack_bytes.clone();
        PRE_PROMOTE.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                let tmp = canonical_clone.with_extension("racer");
                std::fs::write(&tmp, &bytes_clone).unwrap();
                let id = checkpoint_fs::file_id(&std::fs::File::open(&tmp).unwrap()).unwrap();
                std::fs::rename(&tmp, &canonical_clone).unwrap();
                *racing_id_write.lock().unwrap() = Some(id);
            }));
        });

        let err = with_test_flush_outcome(FlushOutcome::Unavailable, || run_gc(&root)).unwrap_err();
        assert_eq!(err.code, "pack/existing-unverified", "{err}");
        assert_eq!(
            err.detail.get("reason").and_then(JsonValue::as_str),
            Some("identity"),
            "{err}"
        );
        let racing_id = racing_id_slot.lock().unwrap().expect("racer ran");
        let survivor_id =
            checkpoint_fs::file_id(&std::fs::File::open(&canonical).unwrap()).unwrap();
        assert_eq!(
            survivor_id, racing_id,
            "newly published pack must survive when conditional replace sees an identity change"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    // 3. Destination present (NeedsReplace) at check 1, removed before check 2,
    //    then a racing publisher fills the vacancy before promote: recovery
    //    must NOT carry replace forward from check 1; it uses promote_noreplace,
    //    refuses, and preserves the newly published pack.
    {
        let root = temp_store("absent-at-check2");
        let _staged = strand_pack(&root, "gc-rec-absent-check2", &name, &pack_bytes);
        let canonical = root.join(format!("objects/pack/{name}.pack"));
        std::fs::create_dir_all(canonical.parent().unwrap()).unwrap();
        std::fs::write(&canonical, &pack_bytes).unwrap();

        let canonical_for_preflight = canonical.clone();
        AFTER_PREFLIGHT.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(&canonical_for_preflight).unwrap();
            }));
        });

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

        let err = with_test_flush_outcome(FlushOutcome::Unavailable, || run_gc(&root)).unwrap_err();
        assert_eq!(err.code, "gc/cannot-assess", "{err}");
        let racing_id = racing_id_slot.lock().unwrap().expect("racer ran");
        let survivor_id =
            checkpoint_fs::file_id(&std::fs::File::open(&canonical).unwrap()).unwrap();
        assert_eq!(
            survivor_id, racing_id,
            "absent destination at check 2 must use no-replace and keep the racing publisher's pack"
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
fn recovery_attributable_markers_and_replacing_packs() {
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

    // 2 (Item 2 — Windows replacing pack healing inside `objects/pack/`):
    let payload = b"committed pack payload";
    let (pack_bytes, name) = encode_pack(&[(payload.as_slice(), 4_000_000_000_000)]);
    let replacing_name = format!("{name}.replacing-1a2b-0123456789abcdef.pack");

    // 2(i): canonical absent, replacing pack present -> healed back to canonical.
    {
        let root = temp_store("heal-replacing-restore");
        let pack_dir = root.join("objects/pack");
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::write(pack_dir.join(&replacing_name), &pack_bytes).unwrap();

        run_gc(&root).expect("heal_replacing_packs must restore absent canonical pack");
        assert!(!pack_dir.join(&replacing_name).exists());
        assert_eq!(
            std::fs::read(pack_dir.join(format!("{name}.pack"))).unwrap(),
            pack_bytes
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    // 2(ii): both canonical (valid) and replacing pack present -> replacing cleaned.
    {
        let root = temp_store("heal-replacing-clean");
        let pack_dir = root.join("objects/pack");
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::write(pack_dir.join(format!("{name}.pack")), &pack_bytes).unwrap();
        std::fs::write(pack_dir.join(&replacing_name), &pack_bytes).unwrap();

        run_gc(&root).expect("heal_replacing_packs must clean redundant replacing pack");
        assert!(!pack_dir.join(&replacing_name).exists());
        assert_eq!(
            std::fs::read(pack_dir.join(format!("{name}.pack"))).unwrap(),
            pack_bytes
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    // 2(iii): canonical corrupt, replacing pack present -> refuses and preserves replacing pack.
    {
        let root = temp_store("heal-replacing-corrupt");
        let pack_dir = root.join("objects/pack");
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::write(pack_dir.join(format!("{name}.pack")), b"truncated").unwrap();
        std::fs::write(pack_dir.join(&replacing_name), &pack_bytes).unwrap();

        let err = run_gc(&root).unwrap_err();
        assert_eq!(err.code, "pack/existing-unverified", "{err}");
        assert_eq!(
            std::fs::read(pack_dir.join(&replacing_name)).unwrap(),
            pack_bytes,
            "replacing pack must stay intact when canonical fails verification"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
