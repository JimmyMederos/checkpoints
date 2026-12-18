use super::*;
use crate::budget::Limits;
use std::io::{self, Cursor, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn budget(memory: u64) -> Budget {
    Budget::new(&Limits {
        memory,
        ..Limits::default()
    })
}

struct Fixture(PathBuf);

impl Fixture {
    fn new(content: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-gitread-buffer-{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = File::options()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.write_all(content).unwrap();
        Self(path)
    }

    fn open(&self) -> File {
        File::open(&self.0).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).unwrap();
    }
}

#[test]
fn empty_file_needs_no_headroom_even_at_zero_cap() {
    let fixture = Fixture::new(b"");
    let b = budget(0);
    let bytes = read_all(fixture.open(), 0, 0, "empty", &b).unwrap();
    assert!(bytes.is_empty());
    assert_eq!(bytes.storage.len(), 0);
    assert_eq!(b.live(), 0);
    assert_eq!(
        read_from(Cursor::new(b"x"), 0, 0, "grew", &b)
            .unwrap_err()
            .reason,
        Reason::BudgetSize
    );
    assert_eq!(b.live(), 0);
}

#[test]
fn exact_file_cap_keeps_its_charge_through_return_and_move() {
    let fixture = Fixture::new(b"abcd");
    let b = budget(4);
    let bytes = read_all(fixture.open(), 4, 4, "exact", &b).unwrap();
    assert_eq!(&*bytes, b"abcd");
    assert_eq!(bytes.storage.len(), 4);
    assert_eq!(b.live(), 4);
    let moved = Some(bytes);
    assert_eq!(b.reserve(1).unwrap_err().reason, Reason::BudgetMemory);
    drop(moved);
    assert_eq!(b.live(), 0);
    assert!(b.reserve(4).is_ok());
}

#[test]
fn initial_allocation_is_admitted_before_any_read() {
    struct NoRead;
    impl Read for NoRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("input must not be read before initial admission");
        }
    }
    let b = budget(0);
    assert_eq!(
        read_from(NoRead, 1, 1, "refuse", &b).unwrap_err().reason,
        Reason::BudgetMemory
    );
    assert_eq!(b.live(), 0);
    assert_eq!(
        read_from(NoRead, 2, 1, "over cap", &b).unwrap_err().reason,
        Reason::BudgetSize
    );
    assert_eq!(b.live(), 0);
}

#[test]
fn growth_keeps_old_and_new_storage_charged_until_replacement() {
    struct Observe<'a> {
        input: Cursor<&'a [u8]>,
        budget: &'a Budget,
    }
    impl Read for Observe<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let pos = self.input.position();
            assert_eq!(self.budget.live(), if pos <= 1 { 1 } else { 2 });
            self.input.read(out)
        }
    }
    let b = budget(3);
    let bytes = read_from(
        Observe {
            input: Cursor::new(b"ab"),
            budget: &b,
        },
        1,
        2,
        "grow",
        &b,
    )
    .unwrap();
    assert_eq!(&*bytes, b"ab");
    assert_eq!(bytes.storage.len(), 2);
    assert_eq!(b.live(), 2);
    drop(bytes);
    assert_eq!(b.live(), 0);

    // Two bytes of final storage fit, but replacing the still-live one-byte
    // buffer needs three. Refusal must preserve neither allocation charge.
    let b = budget(2);
    assert_eq!(
        read_from(Cursor::new(b"ab"), 1, 2, "grow", &b)
            .unwrap_err()
            .reason,
        Reason::BudgetMemory
    );
    assert_eq!(b.live(), 0);
}

#[test]
fn real_file_growth_is_bounded_and_shrinkage_retains_capacity_charge() {
    let fixture = Fixture::new(b"a");
    let file = fixture.open();
    let len = file.metadata().unwrap().len();
    assert_eq!(len, 1);
    File::options()
        .append(true)
        .open(&fixture.0)
        .unwrap()
        .write_all(b"bcdef")
        .unwrap();
    assert_eq!(file.metadata().unwrap().len(), 6);
    let b = budget(12);
    let bytes = read_all(file, len, 6, "grew", &b).unwrap();
    assert_eq!(&*bytes, b"abcdef");
    assert_eq!(bytes.storage.len(), 6);
    assert_eq!(b.live(), 6);
    drop(bytes);
    assert_eq!(b.live(), 0);

    let fixture = Fixture::new(b"abcdef");
    let file = fixture.open();
    let len = file.metadata().unwrap().len();
    assert_eq!(len, 6);
    File::options()
        .write(true)
        .open(&fixture.0)
        .unwrap()
        .set_len(2)
        .unwrap();
    assert_eq!(file.metadata().unwrap().len(), 2);
    let bytes = read_all(file, len, 6, "shrank", &b).unwrap();
    assert_eq!(&*bytes, b"ab");
    assert_eq!(bytes.storage.len(), 6);
    assert_eq!(b.live(), 6, "charge capacity, not the shortened content");
    drop(bytes);
    assert_eq!(b.live(), 0);
}

#[test]
fn growth_past_cap_refuses_without_allocating_a_probe_byte() {
    let fixture = Fixture::new(b"abcde");
    let b = budget(4);
    assert_eq!(
        read_all(fixture.open(), 4, 4, "grew", &b)
            .unwrap_err()
            .reason,
        Reason::BudgetSize
    );
    assert_eq!(b.live(), 0);
}

#[test]
fn read_errors_release_initial_and_replacement_charges() {
    struct FailAfter {
        remaining: usize,
    }
    impl Read for FailAfter {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::other("injected read failure"));
            }
            let n = self.remaining.min(out.len());
            out[..n].fill(b'x');
            self.remaining -= n;
            Ok(n)
        }
    }
    for remaining in [0, 3] {
        let b = budget(6);
        let e = read_from(FailAfter { remaining }, 1, 8, "error", &b).unwrap_err();
        assert_eq!(e.reason, Reason::Io);
        assert_eq!(b.live(), 0);
    }
}

#[test]
fn interrupted_reads_retry_and_check_time_again() {
    struct InterruptOnce(bool);
    impl Read for InterruptOnce {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            if self.0 {
                self.0 = false;
                Err(io::ErrorKind::Interrupted.into())
            } else {
                Ok(0)
            }
        }
    }
    let b = budget(0);
    assert!(read_from(InterruptOnce(true), 0, 0, "interrupt", &b).is_ok());
    assert_eq!(b.live(), 0);
    let b = Budget::new(&Limits {
        time: std::time::Duration::ZERO,
        ..Limits::default()
    });
    assert_eq!(
        read_from(Cursor::new(b""), 0, 0, "timeout", &b)
            .unwrap_err()
            .reason,
        Reason::BudgetTime
    );
    assert_eq!(b.live(), 0);
}

#[test]
fn extreme_caps_do_not_add_or_narrow_before_refusal() {
    let b = budget(1);
    let bytes = read_from(Cursor::new(b"x"), 1, u64::MAX, "max cap", &b).unwrap();
    assert_eq!(&*bytes, b"x");
    drop(bytes);
    assert_eq!(b.live(), 0);
    for size in [u64::MAX, (isize::MAX as u64) + 1] {
        assert_eq!(
            read_from(Cursor::new(b""), size, u64::MAX, "unrepresentable", &b)
                .unwrap_err()
                .reason,
            Reason::BudgetSize
        );
        assert_eq!(b.live(), 0);
    }
}

#[test]
fn pack_index_transfer_preserves_charge_until_storage_drops() {
    let b = budget(6);
    let bytes = read_from(Cursor::new(b"ab"), 6, 6, "pack index", &b).unwrap();
    assert_eq!(b.live(), 6);
    let persistent = bytes.into_pack_index();
    assert_eq!(persistent, b"ab");
    assert_eq!(
        b.live(),
        6,
        "transfer must neither release nor double charge"
    );
    drop(persistent);
    assert_eq!(b.live(), 0, "last owner releases the pack-index storage");
    assert!(b.reserve(6).is_ok());
}

#[test]
fn unwinding_a_consumer_releases_returned_storage() {
    let b = budget(4);
    let unwind = std::panic::catch_unwind(|| {
        let bytes = read_from(Cursor::new(b"abcd"), 4, 4, "unwind", &b).unwrap();
        assert_eq!(b.live(), 4);
        assert_eq!(&*bytes, b"abcd");
        panic!("consumer unwound");
    });
    assert!(unwind.is_err());
    assert_eq!(b.live(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn already_open_queries_still_refuse_zero_time_budgets() {
    use crate::{GitRepo, ReachOpts, RefSet, StatusOptions};

    struct TestRepo(PathBuf);
    impl Drop for TestRepo {
        fn drop(&mut self) {
            checkpoint_testdir::remove_tree(&self.0).unwrap();
        }
    }

    std::fs::create_dir_all(std::env::temp_dir()).unwrap();
    let path = std::env::temp_dir().join(format!(
        "ckpt-gitread-open-budget-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&path).unwrap();
    let fixture = TestRepo(path);
    std::fs::create_dir_all(fixture.0.join(".git/objects")).unwrap();
    std::fs::write(fixture.0.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
    let tree = PlatformRootedDir::open(&fixture.0).unwrap();
    let mut repo = GitRepo::open(&tree, Limits::default()).unwrap();
    repo.limits.time = std::time::Duration::ZERO;
    assert_eq!(
        repo.reach(&[RefSet::Head], &[], ReachOpts::default())
            .unwrap_err()
            .reason,
        Reason::BudgetTime
    );
    assert_eq!(
        repo.status(StatusOptions::default()).unwrap_err().reason,
        Reason::BudgetTime
    );
}
