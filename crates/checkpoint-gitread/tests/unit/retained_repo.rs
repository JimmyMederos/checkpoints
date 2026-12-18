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
    assert!(
        baseline > 0,
        "config and location must be admitted during open"
    );
    for _ in 0..32 {
        let head = repo.head().unwrap();
        assert_eq!(head.branch.as_deref(), Some("main"));
        assert!(observer.live() > baseline);
        drop(head);
        assert_eq!(observer.live(), baseline);
        drop(repo.refs().unwrap());
        drop(repo.worktrees().unwrap());
        drop(repo.remotes().unwrap());
        drop(repo.branch_config("main").unwrap());
        drop(repo.upstream("main").unwrap());
        drop(repo.resolve_set(&crate::RefSet::AllRefs).unwrap());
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
fn results_and_config_outlive_repository_and_drop_on_another_thread() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<crate::Retained<Head>>();
    send_sync::<crate::Retained<crate::Index>>();
    send_sync::<crate::Retained<crate::Status>>();
    send_sync::<crate::Retained<crate::Reach>>();
    send_sync::<crate::Config>();
    let fixture = Fixture::new();
    let repo = fixture.open();
    let observer = repo.budget();
    let head = repo.head().unwrap();
    let config = repo.config().clone();
    drop(repo);
    assert!(observer.live() > 0);
    std::thread::spawn(move || {
        assert_eq!(head.branch.as_deref(), Some("main"));
        assert!(config.get("remote", Some("origin"), "url").is_some());
        drop((head, config));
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

#[test]
fn linked_duplicate_reflog_names_charge_only_unique_returned_storage() {
    let fixture = Fixture::new();
    let registry = fixture.0.join(".git/worktrees/linked");
    let linked = fixture.0.join("linked");
    std::fs::create_dir_all(&registry).unwrap();
    std::fs::create_dir_all(&linked).unwrap();
    let registry_text = registry.to_str().unwrap().replace('\\', "/");
    let linked_text = linked.to_str().unwrap().replace('\\', "/");
    std::fs::write(linked.join(".git"), format!("gitdir: {registry_text}\n")).unwrap();
    std::fs::write(registry.join("commondir"), "../..\n").unwrap();
    std::fs::write(registry.join("gitdir"), format!("{linked_text}/.git\n")).unwrap();
    std::fs::write(registry.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    for (base, names) in [
        (
            fixture.0.join(".git"),
            &["refs/heads/common", "refs/heads/duplicate"][..],
        ),
        (
            registry.clone(),
            &["HEAD", "refs/heads/current", "refs/heads/duplicate"][..],
        ),
    ] {
        for name in names {
            let path = base.join("logs").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
    }
    let tree = PlatformRootedDir::open(&linked).unwrap();
    let repo = GitRepo::open(&tree, Limits::default()).unwrap();
    let observer = repo.budget();
    let baseline = observer.live();
    let expected = [
        "HEAD",
        "refs/heads/common",
        "refs/heads/current",
        "refs/heads/duplicate",
    ];
    let result = repo.reflog_names().unwrap();
    assert_eq!(
        result.iter().map(String::as_str).collect::<Vec<_>>(),
        expected
    );
    let charge = expected.len() * std::mem::size_of::<String>()
        + expected.iter().map(|s| s.len()).sum::<usize>();
    assert_eq!(
        observer.live(),
        baseline + charge as u64,
        "duplicate source strings and scratch storage must not follow the result"
    );
    drop(result);
    assert_eq!(observer.live(), baseline);
}
