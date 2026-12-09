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

    // 4. Crash between rename_exchange and remove_file(marker): a non-empty
    //    marker-*.tmp alongside a 0-byte expected transition recovers cleanly.
    {
        let root = temp_store("post-exchange-marker");
        let staged = strand_pack(&root, "gc-rec-post-exchange", &name, b"");
        let swapped_old = staged
            .parent()
            .unwrap()
            .join("marker-1a2b-0123456789abcdef.tmp");
        std::fs::write(&swapped_old, &pack_bytes).unwrap();
        run_gc(&root)
            .expect("post-exchange leftover marker alongside 0-byte staged entry must recover");
        assert!(root.join("gc/gc-rec-post-exchange/done.json").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }
}
