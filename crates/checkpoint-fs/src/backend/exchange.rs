//! Shared Linux/macOS implementation of [`DirHandle::replace_verified`] using
//! atomic `renameat2(RENAME_EXCHANGE)` / `renameatx_np(RENAME_SWAP)`.

use std::ffi::OsStr;
use std::io;

use super::{file_id, DirHandle, FileId, ReplaceVerified};

#[cfg(test)]
type ExchangeHook = Box<dyn FnOnce()>;

#[cfg(test)]
thread_local! {
    static TEST_BEFORE_FIRST_EXCHANGE: std::cell::RefCell<Option<ExchangeHook>> =
        const { std::cell::RefCell::new(None) };
    static TEST_AFTER_FIRST_EXCHANGE: std::cell::RefCell<Option<ExchangeHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_before_first_exchange<T>(
    hook: impl FnOnce() + 'static,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset(Option<ExchangeHook>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_BEFORE_FIRST_EXCHANGE.with(|cell| *cell.borrow_mut() = self.0.take());
        }
    }
    let prev = TEST_BEFORE_FIRST_EXCHANGE.with(|cell| cell.borrow_mut().replace(Box::new(hook)));
    let _guard = Reset(prev);
    run()
}

#[cfg(test)]
pub(crate) fn with_test_after_first_exchange<T>(
    hook: impl FnOnce() + 'static,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset(Option<ExchangeHook>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_AFTER_FIRST_EXCHANGE.with(|cell| *cell.borrow_mut() = self.0.take());
        }
    }
    let prev = TEST_AFTER_FIRST_EXCHANGE.with(|cell| cell.borrow_mut().replace(Box::new(hook)));
    let _guard = Reset(prev);
    run()
}

#[cfg(test)]
fn run_test_before_first_exchange() {
    let hook = TEST_BEFORE_FIRST_EXCHANGE.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn run_test_after_first_exchange() {
    let hook = TEST_AFTER_FIRST_EXCHANGE.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

/// Atomically exchange `(source, from)` with `(dest_dir, to)`, verify the
/// displaced entry now at `(source, from)` matches `expected_id`, and unlink
/// `(source, from)` only on match; otherwise exchange back immediately and
/// confirm `(source, from)` holds our own `source_id` before allowing the
/// caller to clean it up.
pub(crate) fn unix_replace_verified<D, F>(
    source: &D,
    from: &OsStr,
    dest_dir: &D,
    to: &OsStr,
    expected_id: FileId,
    source_id: FileId,
    exchange: F,
) -> io::Result<ReplaceVerified>
where
    D: DirHandle,
    F: Fn(&D, &OsStr, &D, &OsStr) -> io::Result<()>,
{
    #[cfg(test)]
    run_test_before_first_exchange();
    match exchange(source, from, dest_dir, to) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if source.symlink_metadata(from).is_ok() {
                return Ok(ReplaceVerified::TargetAbsent);
            }
            return Err(e);
        }
        Err(e) => return Err(e),
    }
    #[cfg(test)]
    run_test_after_first_exchange();
    let matched = match source.open_file(from) {
        Ok(swapped) => {
            let ok = swapped.metadata().is_ok_and(|m| m.is_file())
                && file_id(&swapped).ok() == Some(expected_id);
            drop(swapped);
            ok
        }
        Err(_) => false,
    };
    if matched {
        source.remove_file(from)?;
        Ok(ReplaceVerified::Replaced)
    } else {
        if exchange(dest_dir, to, source, from).is_err() {
            // Rollback failed (e.g. `to` vanished between the two exchanges):
            // the displaced substitute is still at `(source, from)` — never
            // unlink it.
            return Ok(ReplaceVerified::IdentityChangedSourceUncertain);
        }
        // Confirm `(source, from)` once again holds our own `source_id` and
        // not a second substitute S2 that arrived at `to` between exchanges.
        let own_back = match source.open_file(from) {
            Ok(back) => {
                let ok = back.metadata().is_ok_and(|m| m.is_file())
                    && file_id(&back).ok() == Some(source_id);
                drop(back);
                ok
            }
            Err(_) => false,
        };
        if own_back {
            Ok(ReplaceVerified::IdentityChanged)
        } else {
            Ok(ReplaceVerified::IdentityChangedSourceUncertain)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PlatformRootedDir, PublishOptions};
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("ckpt-exchange-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn unix_replace_verified_preserves_foreign_files_when_rollback_fails_or_changes() {
        // 3(a) Removal finish end-to-end: S1 replaces the staged file right
        // before Exchange 1; after Exchange 1 moves S1 into marker.victim.*.tmp,
        // the staged path vanishes so rollback fails. `finish_staged_removal`
        // must refuse `fs/file-identity-changed` and NEVER unlink the marker
        // holding S1.
        {
            let root = temp_dir("rem-3a");
            std::fs::create_dir_all(root.join("gc/run/removals")).unwrap();
            std::fs::write(root.join("victim"), b"original victim").unwrap();
            let authority = PlatformRootedDir::open(&root).unwrap();
            let witness = authority.witness_regular_file("victim").unwrap().unwrap();
            let staged = authority
                .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
                .unwrap()
                .unwrap();

            let staged_path = root.join("gc/run/removals/victim");
            let s1_bytes = b"foreign-S1-rem-3a";
            let staged_before = staged_path.clone();
            let staged_after = staged_path.clone();
            let err = with_test_before_first_exchange(
                move || {
                    let tmp = staged_before.with_extension("s1");
                    std::fs::write(&tmp, s1_bytes).unwrap();
                    std::fs::rename(&tmp, &staged_before).unwrap();
                },
                || {
                    with_test_after_first_exchange(
                        move || {
                            std::fs::remove_file(&staged_after).unwrap();
                        },
                        || authority.finish_staged_removal(&staged),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(err.code, "fs/file-identity-changed", "{err}");
            let markers: Vec<_> = std::fs::read_dir(root.join("gc/run/removals"))
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with("marker.victim.") && n.ends_with(".tmp"))
                })
                .collect();
            assert_eq!(markers.len(), 1, "expected displaced marker holding S1");
            assert_eq!(
                std::fs::read(markers[0].path()).unwrap(),
                s1_bytes,
                "3(a): finish_staged_removal must preserve S1 when rollback fails"
            );
            drop(staged);
            let _ = std::fs::remove_dir_all(&root);
        }

        // 3(b) Removal finish end-to-end: S1 replaces the staged file right
        // before Exchange 1; after Exchange 1 moves S1 into marker.victim.*.tmp,
        // S2 arrives at the staged path. Rollback restores S1 and moves S2 into
        // marker.victim.*.tmp; `finish_staged_removal` must keep BOTH S1 and S2.
        {
            let root = temp_dir("rem-3b");
            std::fs::create_dir_all(root.join("gc/run/removals")).unwrap();
            std::fs::write(root.join("victim"), b"original victim").unwrap();
            let authority = PlatformRootedDir::open(&root).unwrap();
            let witness = authority.witness_regular_file("victim").unwrap().unwrap();
            let staged = authority
                .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
                .unwrap()
                .unwrap();

            let staged_path = root.join("gc/run/removals/victim");
            let s1_bytes = b"foreign-S1-rem-3b";
            let s2_bytes = b"foreign-S2-rem-3b";
            let staged_before = staged_path.clone();
            let staged_after = staged_path.clone();
            let err = with_test_before_first_exchange(
                move || {
                    let tmp = staged_before.with_extension("s1");
                    std::fs::write(&tmp, s1_bytes).unwrap();
                    std::fs::rename(&tmp, &staged_before).unwrap();
                },
                || {
                    with_test_after_first_exchange(
                        move || {
                            let tmp = staged_after.with_extension("s2");
                            std::fs::write(&tmp, s2_bytes).unwrap();
                            std::fs::rename(&tmp, &staged_after).unwrap();
                        },
                        || authority.finish_staged_removal(&staged),
                    )
                },
            )
            .unwrap_err();
            assert_eq!(err.code, "fs/file-identity-changed", "{err}");
            assert_eq!(
                std::fs::read(&staged_path).unwrap(),
                s1_bytes,
                "3(b): S1 must be restored at staged path"
            );
            let markers: Vec<_> = std::fs::read_dir(root.join("gc/run/removals"))
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with("marker.victim.") && n.ends_with(".tmp"))
                })
                .collect();
            assert_eq!(markers.len(), 1, "expected marker holding S2 to survive");
            assert_eq!(
                std::fs::read(markers[0].path()).unwrap(),
                s2_bytes,
                "3(b): finish_staged_removal must preserve S2 after changed rollback"
            );
            drop(staged);
            let _ = std::fs::remove_dir_all(&root);
        }

        // 3(a) Promote path: S1 is substituted at destination via on_pre_promote;
        // after Exchange 1 moves S1 into tmp/swap.*.keep, destination is removed
        // so rollback fails. Neither promote_replace_verified nor Drop/discard
        // may unlink tmp/swap.*.keep — S1 must survive intact!
        {
            let root = temp_dir("prom-3a");
            std::fs::create_dir_all(root.join("objects/pack")).unwrap();
            let dest = root.join("objects/pack/target.pack");
            std::fs::write(&dest, b"verified-old-pack").unwrap();
            let expected_id = file_id(&std::fs::File::open(&dest).unwrap()).unwrap();

            let authority = PlatformRootedDir::open(&root).unwrap();
            let staged = authority
                .stage_publication(
                    "tmp",
                    "pack",
                    b"new-staged-pack",
                    PublishOptions::ATOMIC_ONLY,
                )
                .unwrap();

            let dest_for_pre = dest.clone();
            let s1_bytes = b"foreign-S1-only-copy";
            let swap_to_s1 = move || {
                let tmp = dest_for_pre.with_extension("s1");
                std::fs::write(&tmp, s1_bytes).unwrap();
                std::fs::rename(&tmp, &dest_for_pre).unwrap();
            };
            let dest_for_hook = dest.clone();
            let (err, returned) = with_test_after_first_exchange(
                move || {
                    // Remove destination between Exchange 1 and rollback so
                    // rollback fails with ENOENT while S1 is in tmp/swap.*.keep.
                    std::fs::remove_file(&dest_for_hook).unwrap();
                },
                || {
                    staged
                        .promote_replace_verified(
                            "objects/pack",
                            "target.pack",
                            expected_id,
                            PublishOptions {
                                on_pre_promote: Some(&swap_to_s1),
                                ..PublishOptions::ATOMIC_ONLY
                            },
                        )
                        .unwrap_err()
                },
            );
            assert_eq!(err.code, "fs/file-identity-changed", "{err}");
            let kept_name = returned.staging_name().to_string();
            assert!(
                kept_name.starts_with("swap.") && kept_name.ends_with(".keep"),
                "swap file must use non-sweepable name, got {kept_name}"
            );
            // Explicitly call discard() (and drop): must NEVER unlink S1!
            returned.discard();
            let kept_path = root.join("tmp").join(&kept_name);
            assert_eq!(
                std::fs::read(&kept_path).unwrap(),
                s1_bytes,
                "3(a): S1 must survive untouched when rollback exchange fails"
            );
            let _ = std::fs::remove_dir_all(&root);
        }

        // 3(b) Promote path: S1 is at destination; after Exchange 1 moves S1
        // into tmp/swap.*.keep, S2 arrives at destination. Rollback puts S1
        // back at destination and moves S2 into tmp/swap.*.keep. BOTH S1 and
        // S2 must survive intact even after discard()/Drop!
        {
            let root = temp_dir("prom-3b");
            std::fs::create_dir_all(root.join("objects/pack")).unwrap();
            let dest = root.join("objects/pack/target.pack");
            std::fs::write(&dest, b"verified-old-pack").unwrap();
            let expected_id = file_id(&std::fs::File::open(&dest).unwrap()).unwrap();

            let authority = PlatformRootedDir::open(&root).unwrap();
            let staged = authority
                .stage_publication(
                    "tmp",
                    "pack",
                    b"new-staged-pack",
                    PublishOptions::ATOMIC_ONLY,
                )
                .unwrap();

            let dest_for_pre = dest.clone();
            let s1_bytes = b"foreign-S1-only-copy";
            let s2_bytes = b"foreign-S2-only-copy";
            let swap_to_s1 = move || {
                let tmp = dest_for_pre.with_extension("s1");
                std::fs::write(&tmp, s1_bytes).unwrap();
                std::fs::rename(&tmp, &dest_for_pre).unwrap();
            };
            let dest_for_hook = dest.clone();
            let (err, returned) = with_test_after_first_exchange(
                move || {
                    // Plant S2 at destination between Exchange 1 and rollback.
                    let tmp = dest_for_hook.with_extension("s2");
                    std::fs::write(&tmp, s2_bytes).unwrap();
                    std::fs::rename(&tmp, &dest_for_hook).unwrap();
                },
                || {
                    staged
                        .promote_replace_verified(
                            "objects/pack",
                            "target.pack",
                            expected_id,
                            PublishOptions {
                                on_pre_promote: Some(&swap_to_s1),
                                ..PublishOptions::ATOMIC_ONLY
                            },
                        )
                        .unwrap_err()
                },
            );
            assert_eq!(err.code, "fs/file-identity-changed", "{err}");
            let kept_name = returned.staging_name().to_string();
            returned.discard();
            assert_eq!(
                std::fs::read(&dest).unwrap(),
                s1_bytes,
                "3(b): S1 must be restored intact at destination"
            );
            assert_eq!(
                std::fs::read(root.join("tmp").join(&kept_name)).unwrap(),
                s2_bytes,
                "3(b): S2 must survive untouched at swap path and never be unlinked"
            );
            let _ = std::fs::remove_dir_all(&root);
        }

        // 3(a) & 3(b) directly on `StdDir::replace_verified` (the exact path
        // `finish_staged_removal` uses): confirm IdentityChangedSourceUncertain
        // is returned and neither S1 nor S2 is unlinked.
        {
            use crate::backend::std_impl::StdDir;
            let root = temp_dir("dir-3ab");
            let dir = StdDir::open_root(&root).unwrap();
            std::fs::write(root.join("expected"), b"expected").unwrap();
            let expected_id =
                file_id(&std::fs::File::open(root.join("expected")).unwrap()).unwrap();

            // 3(a)
            std::fs::write(root.join("staged"), b"S1-bytes").unwrap();
            std::fs::write(root.join("marker"), b"").unwrap();
            let marker_id = file_id(&std::fs::File::open(root.join("marker")).unwrap()).unwrap();
            let staged_path = root.join("staged");
            let verdict = with_test_after_first_exchange(
                move || {
                    std::fs::remove_file(&staged_path).unwrap();
                },
                || {
                    dir.replace_verified(
                        OsStr::new("marker"),
                        &dir,
                        OsStr::new("staged"),
                        expected_id,
                        marker_id,
                    )
                },
            )
            .unwrap();
            assert_eq!(verdict, ReplaceVerified::IdentityChangedSourceUncertain);
            assert_eq!(std::fs::read(root.join("marker")).unwrap(), b"S1-bytes");

            // 3(b)
            std::fs::write(root.join("staged2"), b"S1-bytes").unwrap();
            std::fs::write(root.join("marker2"), b"").unwrap();
            let marker2_id = file_id(&std::fs::File::open(root.join("marker2")).unwrap()).unwrap();
            let staged2_path = root.join("staged2");
            let verdict = with_test_after_first_exchange(
                move || {
                    let tmp = staged2_path.with_extension("s2");
                    std::fs::write(&tmp, b"S2-bytes").unwrap();
                    std::fs::rename(&tmp, &staged2_path).unwrap();
                },
                || {
                    dir.replace_verified(
                        OsStr::new("marker2"),
                        &dir,
                        OsStr::new("staged2"),
                        expected_id,
                        marker2_id,
                    )
                },
            )
            .unwrap();
            assert_eq!(verdict, ReplaceVerified::IdentityChangedSourceUncertain);
            assert_eq!(std::fs::read(root.join("staged2")).unwrap(), b"S1-bytes");
            assert_eq!(std::fs::read(root.join("marker2")).unwrap(), b"S2-bytes");
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
