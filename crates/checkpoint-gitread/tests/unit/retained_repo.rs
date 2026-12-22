use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::var_os("CKPT_GITREAD_SCRATCH")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let path = root.join(format!(
            "gitread-retained-{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(path.join(".git/objects")).unwrap();
        std::fs::write(path.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(path.join(".git/config"), "[core]\nrepositoryformatversion = 0\nbare = false\n[remote \"origin\"]\nurl = https://example.invalid/repo\nfetch = +refs/heads/*:refs/remotes/origin/*\n[branch \"main\"]\nremote = origin\nmerge = refs/heads/main\n").unwrap();
        Self(path)
    }
    fn open(&self) -> GitRepo {
        let root = PlatformRootedDir::open(&self.0).unwrap();
        GitRepo::open(
            &root,
            Limits {
                memory: 16 << 10,
                ..Limits::default()
            },
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        checkpoint_testdir::remove_tree(&self.0).unwrap();
    }
}

#[test]
fn repeated_public_outputs_release_to_repository_baseline() {
    let fixture = Fixture::new();
    let repo = fixture.open();
    let observer = repo.budget();
    let baseline = observer.live();
    assert!(baseline > 0, "the location must be admitted during open");
    for _ in 0..32 {
        let head = repo.head().unwrap();
        assert_eq!(head.branch.as_deref(), Some("main"));
        assert!(observer.live() > baseline);
        drop(head);
        assert_eq!(observer.live(), baseline);
        assert_eq!(repo.resolve_commit("HEAD").unwrap(), None);
        assert_eq!(
            observer.live(),
            baseline,
            "temporary admissions cannot leak into another result"
        );
    }
    drop(repo);
    assert_eq!(observer.live(), 0);
}

#[test]
fn retained_results_share_headroom_and_only_last_alias_releases_it() {
    let fixture = Fixture::new();
    let repo = fixture.open();
    let observer = repo.budget();
    let baseline = observer.live();
    let filler = observer
        .reserve(repo.limits.memory - baseline - 256)
        .unwrap();
    let mut answers = Vec::new();
    loop {
        let before = observer.live();
        match repo.head() {
            Ok(answer) => {
                assert_eq!(answer.symref.as_deref(), Some("refs/heads/main"));
                answers.push(answer);
                assert!(
                    answers.len() < 64,
                    "retention must eventually exhaust finite headroom"
                );
            }
            Err(error) => {
                assert_eq!(error.reason, Reason::BudgetMemory);
                assert_eq!(
                    observer.live(),
                    before,
                    "failed calls must release their temporary payload"
                );
                break;
            }
        }
    }
    assert!(answers.len() > 1);
    let last = answers.pop().unwrap();
    let alias = last.clone();
    let full = observer.live();
    drop(last);
    assert_eq!(observer.live(), full);
    assert_eq!(repo.head().unwrap_err().reason, Reason::BudgetMemory);
    assert_eq!(alias.branch.as_deref(), Some("main"));
    drop(alias);
    let replacement = repo.head().unwrap();
    assert_eq!(replacement.branch.as_deref(), Some("main"));
    drop(replacement);
    drop(answers);
    drop(filler);
    assert_eq!(observer.live(), baseline);
}

#[test]
fn results_outlive_the_repository_and_drop_on_another_thread() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<crate::Retained<Head>>();
    let fixture = Fixture::new();
    let repo = fixture.open();
    let observer = repo.budget();
    let head = repo.head().unwrap();
    drop(repo);
    assert!(observer.live() > 0);
    std::thread::spawn(move || {
        assert_eq!(head.branch.as_deref(), Some("main"));
        drop(head);
    })
    .join()
    .unwrap();
    assert_eq!(observer.live(), 0);
}

#[test]
fn separate_repository_accounts_do_not_share_pressure() {
    let fixture = Fixture::new();
    let first = fixture.open();
    let second = fixture.open();
    let observer = first.budget();
    let pressure = observer
        .reserve(first.limits.memory - observer.live())
        .unwrap();
    assert_eq!(first.head().unwrap_err().reason, Reason::BudgetMemory);
    assert_eq!(second.head().unwrap().branch.as_deref(), Some("main"));
    drop(pressure);
    assert!(first.head().is_ok());
}
