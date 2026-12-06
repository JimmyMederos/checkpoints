//! Hostile torture suite for the root-handle abstraction.
//!
//! Every case runs against BOTH containment backends (std `/proc/self/fd`
//! and cap-std) and asserts the three containment laws: no root escape, no panic,
//! typed error with the right classification. All fixtures are tempdirs
//! created by the test; nothing touches a real store.
//!
//! Threat-model references (docs/FS-THREAT-MODEL.md): A2 hostile
//! trees, A3/A10 races, A5 link escapes, A6 case/Unicode, A7 names/lengths,
//! A9 resource exhaustion; C1–C8 containment law; R1–R5 handle semantics.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use checkpoint_fs::backend::DirHandle;
#[cfg(target_os = "linux")]
use checkpoint_fs::CapRootedDir;
use checkpoint_fs::{ByteBudget, EntryKind, PublishOptions, RootedDir, StdRootedDir};
use support::TempDir;

const SENTINEL: &[u8] = b"OUTSIDE-ROOT-SENTINEL-BYTES";
const INSIDE: &[u8] = b"inside-the-root";

/// Sets the race-stop flag even when a reader panics, so an attacker thread
/// is never orphaned into a spin that hangs the scope join.
struct StopGuard<'a>(&'a AtomicBool);

impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Run `$body` twice, once per backend, with `$rooted` bound to a RootedDir
/// over `tmp.path()/root` (created here) and `$base` bound to the tempdir.
/// Bodies must be idempotent: they run twice against the same tree.
macro_rules! for_both_backends {
    ($tmp:expr, |$rooted:ident, $base:ident| $body:block) => {{
        let root_path = $tmp.path().join("root");
        std::fs::create_dir_all(&root_path).unwrap();
        let $base = $tmp.path();
        let $rooted = StdRootedDir::open(&root_path).expect("std backend opens root");
        $body
        drop($rooted);
        // cap-std is the Linux comparison backend.
        #[cfg(target_os = "linux")]
        {
            let $rooted = CapRootedDir::open(&root_path).expect("cap backend opens root");
            $body
        }
    }};
}

/// Classify one hostile-read outcome under the containment laws: absent, the
/// inside bytes, or a typed refusal are legal; sentinel bytes are an escape
/// and anything else is a misclassification.
fn assert_legal_read(
    outcome: Result<Option<Vec<u8>>, checkpoint_format::CheckpointError>,
    context: &str,
) -> bool {
    match outcome {
        Ok(None) => true, // absent is an answer (C8/R3)
        Ok(Some(bytes)) => {
            assert_ne!(bytes, SENTINEL, "ROOT ESCAPE in {context}");
            assert_eq!(bytes, INSIDE, "unexpected content in {context}");
            true
        }
        Err(e) => {
            assert!(
                e.code == "fs/type-mismatch"
                    || e.code == "fs/path-invalid"
                    || e.kind == checkpoint_format::ErrorKind::Io,
                "unexpected error classification in {context}: {e:?}"
            );
            false
        }
    }
}

// ---------------------------------------------------------------- A5: links

#[test]
fn symlink_final_component_is_inspected_not_followed() {
    let tmp = TempDir::new("link-final");
    let outside = tmp.path().join("outside.txt");
    std::fs::write(&outside, SENTINEL).unwrap();
    for_both_backends!(tmp, |rooted, base| {
        let link = base.join("root/link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(base.join("outside.txt"), &link).unwrap();
        // Inspection sees the link AS a link (capture semantics, C3).
        let meta = rooted.metadata("link").unwrap().expect("link exists");
        assert_eq!(meta.kind, EntryKind::Symlink);
        // Reading a file where a link sits is a typed refusal, not an escape.
        let err = rooted
            .read_file_bounded("link", ByteBudget::RECORD)
            .expect_err("symlink must not be served as a file");
        assert_eq!(err.code, "fs/type-mismatch");
        assert_eq!(
            err.detail.get("actual").and_then(|v| v.as_str()),
            Some("symlink")
        );
        assert_eq!(std::fs::read(&outside).unwrap(), SENTINEL);
    });
}

#[test]
fn symlink_intermediate_component_never_escapes() {
    let tmp = TempDir::new("link-intermediate");
    let outside_dir = tmp.path().join("outside");
    std::fs::create_dir(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("target"), SENTINEL).unwrap();
    for_both_backends!(tmp, |rooted, base| {
        let pivot = base.join("root/pivot");
        let _ = std::fs::remove_file(&pivot);
        std::os::unix::fs::symlink(base.join("outside"), &pivot).unwrap();
        // Both backends refuse a symlink as an intermediate under no-follow;
        // containment never depends on where the link points.
        let err = rooted
            .read_file_bounded("pivot/target", ByteBudget::RECORD)
            .expect_err("intermediate symlink refused");
        assert_eq!(err.code, "fs/type-mismatch", "{err}");
        assert_eq!(std::fs::read(outside_dir.join("target")).unwrap(), SENTINEL);
    });
}

#[test]
fn escaping_symlink_to_filesystem_root_is_refused() {
    let tmp = TempDir::new("link-escape");
    for_both_backends!(tmp, |rooted, base| {
        let link = base.join("root/rootlink");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("/", &link).unwrap();
        assert!(rooted
            .read_file_bounded("rootlink/etc/passwd", ByteBudget::RECORD)
            .is_err());
    });
}

// ------------------------------------------- C5: validation before syscalls

#[test]
fn hostile_path_shapes_are_refused_before_any_syscall() {
    let tmp = TempDir::new("path-shapes");
    for_both_backends!(tmp, |rooted, _base| {
        for bad in [
            "..",
            "../escape",
            "a/../../b",
            "/etc/passwd",
            "a//b",
            "a/./b",
            "C:\\Windows\\system32",
            "c:drive-relative",
            "\\\\server\\share",
            "//server/share",
            "back\\slash",
            "CON",
            "aux.txt",
            "trailing.",
            "x\0y",
        ] {
            let err = rooted
                .read_file_bounded(bad, ByteBudget::RECORD)
                .expect_err(&format!("{bad:?} refused"));
            assert_eq!(err.code, "fs/path-invalid", "{bad:?}");
            let err = rooted
                .durable_write(bad, b"x", PublishOptions::ATOMIC_ONLY)
                .expect_err(&format!("write {bad:?} refused"));
            assert_eq!(err.code, "fs/path-invalid", "write {bad:?}");
        }
    });
}

// ------------------------------------------------- A3/A10: TOCTOU race rigs

/// The std backend hand-writes Linux open-flag constants to stay libc-free.
/// A wrong constant is SILENT containment loss (a draft had O_LARGEFILE
/// where O_NOFOLLOW belonged, and the escape tests caught it). Pin the
/// values against the kernel UAPI header textually as a second layer.
#[cfg(target_os = "linux")]
#[test]
fn open_flag_constants_match_kernel_uapi() {
    // FAIL HARD when the precondition is absent: the header ships with
    // the Linux toolchain this gate runs on, and a vacuous pass is false
    // evidence — without this pin the constants are covered only
    // behaviorally by the escape tests.
    let header = std::fs::read_to_string("/usr/include/asm-generic/fcntl.h")
        .expect("kernel UAPI header /usr/include/asm-generic/fcntl.h must be readable on the Linux gate host");
    for (name, octal) in [
        ("O_DIRECTORY", "00200000"),
        ("O_NOFOLLOW", "00400000"),
        ("O_NONBLOCK", "00004000"),
    ] {
        assert!(
            header.contains(&format!("#define {name}\t{octal}"))
                || header.contains(&format!("#define {name} {octal}")),
            "kernel header disagrees on {name}"
        );
    }
}

/// Attacker swaps `pivot` between a symlink to the outside dir and a symlink
/// to an inside dir, using atomic renames. The reader must never see the
/// sentinel, never panic, and only ever get: absent, typed error, or the
/// inside bytes.
#[test]
fn toctou_intermediate_swap_never_escapes() {
    let tmp = TempDir::new("race-intermediate");
    let base = tmp.path().to_path_buf();
    let outside_dir = base.join("outside");
    std::fs::create_dir(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("target"), SENTINEL).unwrap();
    let root_path = base.join("root");
    std::fs::create_dir(&root_path).unwrap();
    let inside_dir = root_path.join("realdir");
    std::fs::create_dir(&inside_dir).unwrap();
    std::fs::write(inside_dir.join("target"), INSIDE).unwrap();

    // Declared before `thread::scope`: scoped threads may only borrow what
    // outlives the scope call.
    let pivot = root_path.join("pivot");
    let staging = root_path.join("pivot.next");
    let stop = AtomicBool::new(false);
    let reads = AtomicU64::new(0);
    let inside_hits = AtomicU64::new(0);

    std::thread::scope(|scope| {
        // Drop-guarded so a panicking reader cannot orphan the attacker.
        let _stop_guard = StopGuard(&stop);
        scope.spawn(|| {
            let mut flip = false;
            while !stop.load(Ordering::Relaxed) {
                let _ = std::fs::remove_file(&staging);
                let target = if flip { &outside_dir } else { &inside_dir };
                if std::os::unix::fs::symlink(target, &staging).is_ok() {
                    let _ = std::fs::rename(&staging, &pivot); // atomic swap
                }
                flip = !flip;
            }
        });

        fn race_reads<D: DirHandle>(root: &RootedDir<D>, reads: &AtomicU64, hits: &AtomicU64) {
            let deadline = Instant::now() + Duration::from_millis(600);
            while Instant::now() < deadline {
                let outcome = root.read_file_bounded("pivot/target", ByteBudget::RECORD);
                reads.fetch_add(1, Ordering::Relaxed);
                if assert_legal_read(outcome, "pivot/target swap") {
                    hits.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        race_reads(
            &StdRootedDir::open(&root_path).unwrap(),
            &reads,
            &inside_hits,
        );
        #[cfg(target_os = "linux")]
        race_reads(
            &CapRootedDir::open(&root_path).unwrap(),
            &reads,
            &inside_hits,
        );
        stop.store(true, Ordering::Relaxed);
    });

    let total = reads.load(Ordering::Relaxed);
    assert!(total > 100, "race harness too thin: {total} reads");
    eprintln!(
        "toctou_intermediate_swap_never_escapes: {total} reads, {} inside hits, 0 escapes",
        inside_hits.load(Ordering::Relaxed)
    );
}

/// Attacker swaps the FINAL component between a regular file and a symlink
/// to the sentinel. no-follow on the terminal open must make the worst
/// outcome a typed refusal.
#[test]
fn toctou_final_component_swap_never_escapes() {
    let tmp = TempDir::new("race-final");
    let base = tmp.path().to_path_buf();
    let outside = base.join("outside.txt");
    std::fs::write(&outside, SENTINEL).unwrap();
    let root_path = base.join("root");
    std::fs::create_dir(&root_path).unwrap();

    let target_file = root_path.join("f");
    let staging = root_path.join("f.next");
    let stop = AtomicBool::new(false);
    let reads = AtomicU64::new(0);

    std::thread::scope(|scope| {
        // Drop-guarded so a panicking reader cannot orphan the attacker.
        let _stop_guard = StopGuard(&stop);
        scope.spawn(|| {
            let mut flip = false;
            while !stop.load(Ordering::Relaxed) {
                let _ = std::fs::remove_file(&staging);
                let swapped = if flip {
                    std::os::unix::fs::symlink(&outside, &staging).is_ok()
                } else {
                    std::fs::write(&staging, INSIDE).is_ok()
                };
                if swapped {
                    let _ = std::fs::rename(&staging, &target_file); // atomic swap
                }
                flip = !flip;
            }
        });

        fn race_reads<D: DirHandle>(root: &RootedDir<D>, reads: &AtomicU64) {
            let deadline = Instant::now() + Duration::from_millis(600);
            while Instant::now() < deadline {
                let outcome = root.read_file_bounded("f", ByteBudget::RECORD);
                reads.fetch_add(1, Ordering::Relaxed);
                assert_legal_read(outcome, "final-component swap");
            }
        }

        race_reads(&StdRootedDir::open(&root_path).unwrap(), &reads);
        #[cfg(target_os = "linux")]
        race_reads(&CapRootedDir::open(&root_path).unwrap(), &reads);
        stop.store(true, Ordering::Relaxed);
    });

    let total = reads.load(Ordering::Relaxed);
    assert!(total > 100, "race harness too thin: {total} reads");
    eprintln!("toctou_final_component_swap_never_escapes: {total} reads, 0 escapes");
}

/// Replacement race DURING staged publication: the writer publishes through
/// the rooted API while the attacker swaps the destination to a symlink
/// pointing at the sentinel file. Publication renames OVER whatever is
/// there; it must never write THROUGH a link, and a reader must never see
/// torn content.
#[test]
fn publication_race_never_writes_through_link_or_tears() {
    let tmp = TempDir::new("race-publish");
    let base = tmp.path().to_path_buf();
    let outside = base.join("outside.txt");
    std::fs::write(&outside, SENTINEL).unwrap();
    let root_path = base.join("root");
    std::fs::create_dir_all(root_path.join("data")).unwrap();

    const A: &[u8] = b"version-AAAAAAAA";
    const B: &[u8] = b"version-BBBBBBBB";

    let pub_path = root_path.join("data/pub");
    let evil = root_path.join("data/pub.evil");
    let stop = AtomicBool::new(false);
    let publishes = AtomicU64::new(0);
    let publish_errors = AtomicU64::new(0);

    std::thread::scope(|scope| {
        // Drop-guarded so a panicking reader cannot orphan the attacker.
        let _stop_guard = StopGuard(&stop);
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                let _ = std::fs::remove_file(&evil);
                if std::os::unix::fs::symlink(&outside, &evil).is_ok() {
                    let _ = std::fs::rename(&evil, &pub_path);
                }
                let _ = std::fs::remove_file(&pub_path);
            }
        });

        fn publish_loop<D: DirHandle>(
            root: &RootedDir<D>,
            stop: &AtomicBool,
            publishes: &AtomicU64,
            errors: &AtomicU64,
        ) {
            let mut flip = false;
            let deadline = Instant::now() + Duration::from_millis(600);
            while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                let bytes: &[u8] = if flip { A } else { B };
                match root.durable_write("data/pub", bytes, PublishOptions::ATOMIC_ONLY) {
                    Ok(_) => {
                        publishes.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        // Contention may produce typed errors; panics and
                        // escapes may not.
                        assert!(
                            e.kind == checkpoint_format::ErrorKind::Io || e.code.starts_with("fs/"),
                            "unexpected publish error: {e:?}"
                        );
                        errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
                flip = !flip;
            }
        }

        publish_loop(
            &StdRootedDir::open(&root_path).unwrap(),
            &stop,
            &publishes,
            &publish_errors,
        );
        #[cfg(target_os = "linux")]
        publish_loop(
            &CapRootedDir::open(&root_path).unwrap(),
            &stop,
            &publishes,
            &publish_errors,
        );
        stop.store(true, Ordering::Relaxed);
    });

    // The sentinel file must be byte-identical: publication never followed
    // the attacker's link.
    assert_eq!(
        std::fs::read(&outside).unwrap(),
        SENTINEL,
        "WROTE THROUGH LINK"
    );
    // Whatever the destination is now, reading it through the root is legal.
    let rooted = StdRootedDir::open(&root_path.join("data")).unwrap();
    match rooted.read_file_bounded("pub", ByteBudget::RECORD) {
        Ok(None) => {}
        Ok(Some(bytes)) => assert!(bytes == A || bytes == B, "torn content: {bytes:?}"),
        Err(e) => assert_eq!(e.code, "fs/type-mismatch"), // it's the attacker's link
    }
    eprintln!(
        "publication_race: {} publishes, {} typed errors, sentinel intact",
        publishes.load(Ordering::Relaxed),
        publish_errors.load(Ordering::Relaxed)
    );
}

/// Enumeration while another thread adds/removes entries (R3): no panic, no
/// error from listing; an entry that vanished before metadata is ABSENT.
#[test]
fn enumeration_under_concurrent_mutation_is_safe() {
    let tmp = TempDir::new("race-enum");
    let root_path = tmp.path().join("root");
    let busy = root_path.join("busy");
    std::fs::create_dir_all(&busy).unwrap();

    let stop = AtomicBool::new(false);
    let iterations = AtomicU64::new(0);
    let vanished = AtomicU64::new(0);

    std::thread::scope(|scope| {
        // Drop-guarded so a panicking reader cannot orphan the attacker.
        let _stop_guard = StopGuard(&stop);
        scope.spawn(|| {
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                // Each name is written, then removed on the next turn, so
                // listed entries really do vanish under the reader.
                let p = busy.join(format!("f{}", (i / 2) % 64));
                if i.is_multiple_of(2) {
                    let _ = std::fs::write(&p, INSIDE);
                } else {
                    let _ = std::fs::remove_file(&p);
                }
                i += 1;
            }
        });

        fn enum_loop<D: DirHandle>(
            root: &RootedDir<D>,
            iterations: &AtomicU64,
            vanished: &AtomicU64,
        ) {
            // At least 600 ms and at least 11 rounds per backend, and on
            // until some listed entry has been seen to vanish: a slow runner
            // (Intel macOS on a sparse disk image) can go 600 ms without the
            // writer winning the race once, so it runs longer instead of
            // failing thin; 30 s bounds a hang.
            let start = Instant::now();
            let mut rounds = 0u64;
            while (start.elapsed() < Duration::from_millis(600)
                || rounds <= 10
                || vanished.load(Ordering::Relaxed) == 0)
                && start.elapsed() < Duration::from_secs(30)
            {
                rounds += 1;
                let entries = root
                    .read_dir("busy")
                    .expect("enumeration itself must not fail")
                    .expect("busy exists");
                for entry in entries {
                    let name = entry.name.into_string().expect("test names are UTF-8");
                    // Vanished entries are absent, never damage (R3).
                    let seen = root
                        .metadata(&format!("busy/{name}"))
                        .expect("vanished entry must answer absent, not error");
                    if seen.is_none() {
                        vanished.fetch_add(1, Ordering::Relaxed);
                    }
                }
                iterations.fetch_add(1, Ordering::Relaxed);
            }
        }

        enum_loop(
            &StdRootedDir::open(&root_path).unwrap(),
            &iterations,
            &vanished,
        );
        #[cfg(target_os = "linux")]
        enum_loop(
            &CapRootedDir::open(&root_path).unwrap(),
            &iterations,
            &vanished,
        );
        stop.store(true, Ordering::Relaxed);
    });

    assert!(
        iterations.load(Ordering::Relaxed) > 10,
        "enum harness too thin"
    );
    // The race was really run: some listed entry was gone by the time it
    // was looked at, and answered absent.
    assert!(
        vanished.load(Ordering::Relaxed) > 0,
        "no entry vanished under the reader"
    );
    eprintln!(
        "enumeration_under_concurrent_mutation_is_safe: {} iterations",
        iterations.load(Ordering::Relaxed)
    );
}

// ------------------------------------------- A2: special files and types

#[test]
fn special_files_presented_as_regular_are_typed_refusals() {
    let tmp = TempDir::new("special");
    for_both_backends!(tmp, |rooted, base| {
        let root_path = base.join("root");
        // A unix socket (created with std only). Idempotent across backends.
        let sock = root_path.join("sock");
        let _ = std::fs::remove_file(&sock);
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        // A FIFO, via the mkfifo tool if present (no libc in the crate).
        let pipe = root_path.join("pipe");
        let _ = std::fs::remove_file(&pipe);
        let fifo_made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !fifo_made {
            eprintln!("mkfifo unavailable; socket case still covered");
        }
        // A directory where a file is expected.
        std::fs::create_dir_all(root_path.join("adir")).unwrap();

        for (name, actual) in [("sock", "special file"), ("adir", "directory")] {
            let err = rooted
                .read_file_bounded(name, ByteBudget::RECORD)
                .expect_err(&format!("{name} refused"));
            assert_eq!(err.code, "fs/type-mismatch", "{name}: {err}");
            assert_eq!(
                err.detail.get("actual").and_then(|v| v.as_str()),
                Some(actual),
                "{name}"
            );
        }
        if fifo_made {
            // Must return promptly: the open is O_NONBLOCK precisely so a
            // FIFO cannot hang the reader.
            let start = Instant::now();
            let err = rooted
                .read_file_bounded("pipe", ByteBudget::RECORD)
                .expect_err("fifo refused");
            assert_eq!(err.code, "fs/type-mismatch", "{err}");
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "FIFO open blocked"
            );
        }
        drop(_listener);
    });
}

// ------------------------------------------------ A6: case/Unicode pairs

#[cfg(target_os = "linux")]
#[test]
fn case_and_unicode_colliding_names_are_exactly_addressed() {
    let tmp = TempDir::new("names");
    for_both_backends!(tmp, |rooted, base| {
        let root_path = base.join("root");
        // Linux ext4/tmpfs: all four coexist. Windows/macOS folding behavior
        // is an open unknown (docs/FS-THREAT-MODEL.md A6, K1).
        let pairs: [(&str, &[u8]); 4] = [
            ("README", b"upper"),
            ("readme", b"lower"),
            ("caf\u{e9}", b"nfc"),   // NFC
            ("cafe\u{301}", b"nfd"), // NFD
        ];
        std::fs::create_dir_all(root_path.join("pairs")).unwrap();
        for (name, bytes) in pairs {
            std::fs::write(root_path.join("pairs").join(name), bytes).unwrap();
        }
        for (name, bytes) in pairs {
            let got = rooted
                .read_file_bounded(&format!("pairs/{name}"), ByteBudget::RECORD)
                .unwrap()
                .expect("present");
            assert_eq!(
                got, bytes,
                "name {name:?} must address exactly its own file"
            );
        }
        let mut listed: Vec<String> = rooted
            .read_dir("pairs")
            .unwrap()
            .expect("pairs present")
            .into_iter()
            .map(|e| e.name.into_string().unwrap())
            .collect();
        listed.sort();
        let mut expect: Vec<String> = pairs.iter().map(|(n, _)| n.to_string()).collect();
        expect.sort();
        assert_eq!(listed, expect, "all four colliding names enumerate");
    });
}

/// macOS, APFS: NFC and NFD spellings are ONE name on both variants, and
/// names differing only in case are one name on a case-insensitive volume.
/// The rooted reads must agree with the volume: each spelling reads the file
/// the volume maps it to, and the listing shows each file once, under the
/// spelling it was created with (APFS preserves it). Which case rule this
/// volume has is asked of the volume itself, by a real lookup.
#[cfg(target_os = "macos")]
#[test]
fn case_and_unicode_colliding_names_follow_the_volume() {
    let tmp = TempDir::new("names");
    for_both_backends!(tmp, |rooted, base| {
        let pairs_dir = base.join("root").join("pairs");
        std::fs::create_dir_all(&pairs_dir).unwrap();
        std::fs::write(pairs_dir.join("README"), b"upper").unwrap();
        let insensitive = pairs_dir.join("readme").exists();
        std::fs::write(pairs_dir.join("readme"), b"lower").unwrap();
        std::fs::write(pairs_dir.join("caf\u{e9}"), b"nfc").unwrap(); // NFC
        std::fs::write(pairs_dir.join("cafe\u{301}"), b"nfd").unwrap(); // NFD, the same name
        let readme_upper: &[u8] = if insensitive { b"lower" } else { b"upper" };
        for (name, bytes) in [
            ("README", readme_upper),
            ("readme", b"lower"),
            ("caf\u{e9}", b"nfd"),
            ("cafe\u{301}", b"nfd"),
        ] {
            let got = rooted
                .read_file_bounded(&format!("pairs/{name}"), ByteBudget::RECORD)
                .unwrap()
                .expect("present");
            assert_eq!(
                got, bytes,
                "name {name:?} reads the file the volume maps it to"
            );
        }
        let mut listed: Vec<String> = rooted
            .read_dir("pairs")
            .unwrap()
            .expect("pairs present")
            .into_iter()
            .map(|e| e.name.into_string().unwrap())
            .collect();
        listed.sort();
        let mut expect = vec!["README".to_string(), "caf\u{e9}".to_string()];
        if !insensitive {
            expect.push("readme".to_string());
        }
        expect.sort();
        assert_eq!(listed, expect, "each file once, as it was created");
    });
}

// ------------------------------------------------ A7/A9: names and lengths

#[test]
fn filename_length_boundaries_are_typed_not_panics() {
    let tmp = TempDir::new("namelen");
    for_both_backends!(tmp, |rooted, base| {
        let root_path = base.join("root");
        // 255 bytes: the per-component maximum; must work.
        let max_name = "a".repeat(255);
        std::fs::write(root_path.join(&max_name), INSIDE).unwrap();
        let got = rooted
            .read_file_bounded(&max_name, ByteBudget::RECORD)
            .unwrap()
            .expect("255-byte name readable");
        assert_eq!(got, INSIDE);
        // 256 bytes: ENAMETOOLONG, surfaced typed (C8), never a panic.
        let over_name = "a".repeat(256);
        let err = rooted
            .durable_write(&over_name, b"x", PublishOptions::ATOMIC_ONLY)
            .expect_err("256-byte name refused");
        assert_eq!(err.code, "ENAMETOOLONG", "{err}");
        assert_eq!(err.kind, checkpoint_format::ErrorKind::Io);
    });
}

#[test]
fn over_long_relative_paths_work_component_by_component() {
    // 200 components x 30 chars > PATH_MAX (4096): an absolute-path walk
    // fails outright; a handle-relative walk never sees a long string.
    let tmp = TempDir::new("longpath");
    for_both_backends!(tmp, |rooted, _base| {
        let component = "d".repeat(30);
        let rel = (0..200)
            .map(|_| component.as_str())
            .collect::<Vec<_>>()
            .join("/");
        rooted.ensure_dir_all(&rel).unwrap();
        let file_rel = format!("{rel}/leaf.txt");
        rooted
            .durable_write(&file_rel, INSIDE, PublishOptions::ATOMIC_ONLY)
            .unwrap();
        let got = rooted
            .read_file_bounded(&file_rel, ByteBudget::RECORD)
            .unwrap()
            .expect("deep leaf readable");
        assert_eq!(got, INSIDE);
    });
}

// ----------------------------------------------------- A2: unreadable dirs

#[test]
fn chmod_000_directory_is_a_typed_refusal() {
    // FAIL HARD as root: chmod-000 is readable by root, so a root run
    // cannot produce this evidence — say so red, never green.
    assert_ne!(
        support::euid(),
        0,
        "chmod_000_directory_is_a_typed_refusal requires a non-root run (chmod-000 does not deny root)"
    );
    let tmp = TempDir::new("unreadable");
    for_both_backends!(tmp, |rooted, base| {
        let root_path = base.join("root");
        let locked = root_path.join("locked");
        let _ = std::fs::remove_dir_all(&locked);
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("secret"), INSIDE).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let err = rooted
            .read_dir("locked")
            .expect_err("unreadable dir refused");
        assert_eq!(err.code, "EACCES", "{err}");
        assert_eq!(err.kind, checkpoint_format::ErrorKind::Io);

        let err = rooted
            .read_file_bounded("locked/secret", ByteBudget::RECORD)
            .expect_err("file inside unreadable dir refused");
        assert_eq!(err.code, "EACCES", "{err}");

        // Restore permissions so the tempdir cleanup can remove it.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    });
}

// ------------------------------------------- R1/R2: root identity and pinning

#[test]
fn renamed_root_does_not_redirect_the_handle() {
    let tmp = TempDir::new("root-pin");
    let root_path = tmp.path().join("root");
    std::fs::create_dir(&root_path).unwrap();
    std::fs::write(root_path.join("f"), INSIDE).unwrap();
    let impostor = tmp.path().join("impostor");
    std::fs::create_dir(&impostor).unwrap();
    std::fs::write(impostor.join("f"), SENTINEL).unwrap();

    for_both_backends!(tmp, |rooted, base| {
        let identity_at_open = rooted.identity();
        // Swap the PATH out from under the handle: root -> aside, impostor -> root.
        let aside = base.join("aside");
        std::fs::rename(base.join("root"), &aside).unwrap();
        std::fs::rename(&impostor, base.join("root")).unwrap();
        // R1: the handle still pins the ORIGINAL directory.
        let got = rooted
            .read_file_bounded("f", ByteBudget::RECORD)
            .unwrap()
            .expect("pinned root still serves");
        assert_eq!(got, INSIDE, "handle followed the renamed path — escape");
        // R2: revalidation still matches the witness taken at open.
        rooted.revalidate().unwrap();
        assert_eq!(rooted.identity(), identity_at_open);
        // Restore the layout for the next backend and for cleanup.
        std::fs::rename(base.join("root"), &impostor).unwrap();
        std::fs::rename(&aside, base.join("root")).unwrap();
    });
}

// ------------------------------------------- C7/R5: durable publication

#[test]
fn durable_write_mirrors_durable_mjs_semantics() {
    let tmp = TempDir::new("publish");
    for_both_backends!(tmp, |rooted, base| {
        rooted
            .durable_write("a/b/record.json", INSIDE, PublishOptions::DURABLE)
            .unwrap();
        let outcome = rooted
            .durable_write("a/b/head.json", INSIDE, PublishOptions::DURABLE)
            .unwrap();
        assert!(outcome.dir_synced, "dir fsync runs on POSIX (R5)");
        let outcome = rooted
            .durable_write("a/b/content.bin", INSIDE, PublishOptions::ATOMIC_ONLY)
            .unwrap();
        assert!(!outcome.dir_synced, "fsync:false keeps atomicity only");
        let got = rooted
            .read_file_bounded("a/b/record.json", ByteBudget::RECORD)
            .unwrap()
            .expect("published");
        assert_eq!(got, INSIDE);
        // No staging orphans remain after success.
        let names: Vec<String> = rooted
            .read_dir("a/b")
            .unwrap()
            .expect("dir present")
            .into_iter()
            .map(|e| e.name.into_string().unwrap())
            .collect();
        assert!(
            names.iter().all(|n| !n.ends_with(".tmp")),
            "staging orphans: {names:?}"
        );
        // The bytes on disk (checked ambiently) are exactly what was written.
        assert_eq!(
            std::fs::read(base.join("root/a/b/head.json")).unwrap(),
            INSIDE
        );
    });
}

#[test]
fn durable_promote_renames_staged_file_and_syncs() {
    let tmp = TempDir::new("promote");
    for_both_backends!(tmp, |rooted, base| {
        rooted.ensure_dir_all("objects/ab").unwrap();
        // Stage ambiently (the CAS layer owns staging content), then promote.
        std::fs::write(base.join("root/objects/ab/staged-1.tmp"), INSIDE).unwrap();
        let outcome = rooted
            .durable_promote(
                "objects/ab",
                "staged-1.tmp",
                "abcdef",
                PublishOptions::DURABLE,
            )
            .unwrap();
        assert!(outcome.dir_synced);
        assert_eq!(
            std::fs::read(base.join("root/objects/ab/abcdef")).unwrap(),
            INSIDE
        );
        assert!(rooted
            .metadata("objects/ab/staged-1.tmp")
            .unwrap()
            .is_none());
    });
}

// ------------------------------------------------- §8: budgets and streams

#[test]
fn sparse_oversized_file_refuses_without_reading() {
    let tmp = TempDir::new("budget");
    for_both_backends!(tmp, |rooted, base| {
        let root_path = base.join("root");
        // 300 MiB sparse: one real block, nominal size over the FILES ceiling.
        let sparse = std::fs::File::create(root_path.join("sparse.bin")).unwrap();
        sparse.set_len(300 * 1024 * 1024).unwrap();
        drop(sparse);

        let start = Instant::now();
        let err = rooted
            .hash_file_streaming("sparse.bin", ByteBudget::FILES_CONTENT)
            .expect_err("oversized file refused");
        let elapsed = start.elapsed();
        assert_eq!(err.code, "fs/budget-exceeded");
        assert_eq!(
            err.detail.get("role").and_then(|v| v.as_str()),
            Some("files-content")
        );
        assert_eq!(
            err.detail.get("size").and_then(|v| v.as_int()),
            Some(300 * 1024 * 1024)
        );
        assert_eq!(
            err.detail.get("limit").and_then(|v| v.as_int()),
            Some(256 * 1024 * 1024)
        );
        // Refusal came from the handle's measured size: no 300 MiB was read
        // or allocated. (Wall-clock bound, generous to survive loaded CI.)
        assert!(
            elapsed < Duration::from_secs(2),
            "budget refusal read the file: {elapsed:?}"
        );
        eprintln!("sparse 300 MiB refused in {elapsed:?} (size measured from handle)");

        // Small-strict roles refuse what FILES would accept.
        let dense = vec![0xABu8; 4 * 1024 * 1024 + 1];
        std::fs::write(root_path.join("dense.bin"), &dense).unwrap();
        let err = rooted
            .hash_file_streaming("dense.bin", ByteBudget::STORE_CONFIG)
            .expect_err("4 MiB + 1 exceeds the calibrated config budget");
        assert_eq!(err.code, "fs/budget-exceeded");
        assert_eq!(
            err.detail.get("role").and_then(|v| v.as_str()),
            Some("store-config")
        );
        // ...and the same file streams fine under a fitting role, with a
        // hash over exactly the bytes read.
        let (outcome, hex) = rooted
            .hash_file_streaming("dense.bin", ByteBudget::FILES_CONTENT)
            .unwrap()
            .expect("present");
        assert_eq!(outcome.bytes, dense.len() as u64);
        assert_eq!(hex, checkpoint_format::sha256_hex(&dense));
    });
}

#[test]
fn absent_is_an_answer_everywhere() {
    let tmp = TempDir::new("absent");
    for_both_backends!(tmp, |rooted, _base| {
        assert!(rooted.metadata("nope").unwrap().is_none());
        assert!(rooted.metadata("no-dir/nope").unwrap().is_none());
        assert!(rooted
            .read_file_bounded("nope", ByteBudget::RECORD)
            .unwrap()
            .is_none());
        assert!(rooted.read_dir("no-dir").unwrap().is_none());
        assert!(rooted
            .hash_file_streaming("nope", ByteBudget::RECORD)
            .unwrap()
            .is_none());
    });
}
