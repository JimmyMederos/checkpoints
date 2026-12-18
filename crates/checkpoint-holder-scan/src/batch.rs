//! Bounded process parallelism; each process still uses the whole judge.

use crate::{judge_process, Judgement};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Judge every process, returning one answer per input in the same order.
///
/// At most four threads (the caller included) scan independent processes.
/// Each delegates to [`judge_process`] without skipping any thread, file
/// descriptor, mapping or unreadable result. Small batches stay serial.
/// Failure to create a worker leaves fewer workers; the caller drains the
/// same queue. A worker panic propagates before any answers are returned,
/// never standing in for a clear process.
pub fn judge_processes(proc_dirs: &[PathBuf], tree: &[u8]) -> Vec<Judgement> {
    const WORKERS: usize = 4;
    if proc_dirs.len() <= WORKERS {
        return proc_dirs
            .iter()
            .map(|dir| judge_process(dir, tree))
            .collect();
    }
    let next = AtomicUsize::new(0);
    let scan = || {
        let mut answers = Vec::new();
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(dir) = proc_dirs.get(index) else {
                break;
            };
            answers.push((index, judge_process(dir, tree)));
        }
        answers
    };
    let mut indexed = std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 1..WORKERS {
            match std::thread::Builder::new()
                .name("ckpt-holder".to_string())
                .spawn_scoped(scope, scan)
            {
                Ok(worker) => workers.push(worker),
                Err(_) => break,
            }
        }
        let mut answers = scan();
        for worker in workers {
            answers.extend(
                worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            );
        }
        answers
    });
    indexed.sort_unstable_by_key(|(index, _)| *index);
    assert_eq!(
        indexed.len(),
        proc_dirs.len(),
        "every process must be judged"
    );
    indexed
        .into_iter()
        .enumerate()
        .map(|(expected, (index, answer))| {
            assert_eq!(index, expected, "process answers must stay in input order");
            answer
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn mixed_answers_match_the_whole_serial_judge_in_input_order() {
        let root = std::env::temp_dir().join(format!(
            "ckpt-holder-batch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let _guard = checkpoint_testdir::TestDir::adopt(&root);
        let tree = b"/owned-fixture-tree";
        let make = |name: &str| {
            let proc = root.join(name);
            let task = proc.join("task/1");
            std::fs::create_dir_all(task.join("fd")).unwrap();
            symlink("/outside", task.join("cwd")).unwrap();
            symlink("/", task.join("root")).unwrap();
            std::fs::write(task.join("maps"), "1-2 r--p 0 00:00 0 /outside\n").unwrap();
            proc
        };
        let clear = make("clear");
        let fd = make("fd");
        symlink("/owned-fixture-tree/file", fd.join("task/1/fd/7")).unwrap();
        let unreadable = make("unreadable");
        std::fs::remove_dir(unreadable.join("task/1/fd")).unwrap();
        std::fs::write(unreadable.join("task/1/fd"), "not a directory").unwrap();
        let mapped = make("mapped");
        std::fs::write(
            mapped.join("task/1/maps"),
            "1-2 r--p 0 00:00 0 /owned-fixture-tree/map\n",
        )
        .unwrap();
        let cwd = make("cwd");
        std::fs::remove_file(cwd.join("task/1/cwd")).unwrap();
        symlink("/owned-fixture-tree", cwd.join("task/1/cwd")).unwrap();
        let gone = root.join("gone");
        let dirs = vec![
            clear.clone(),
            fd,
            gone.clone(),
            unreadable,
            mapped,
            cwd,
            clear,
            gone,
        ];
        let serial: Vec<_> = dirs.iter().map(|dir| judge_process(dir, tree)).collect();
        assert_eq!(serial[0], Judgement::Clear);
        assert!(matches!(serial[1], Judgement::Holds { how: "fd", .. }));
        assert_eq!(serial[2], Judgement::Gone);
        assert_eq!(serial[3], Judgement::Unreadable);
        assert!(matches!(serial[4], Judgement::Holds { how: "map", .. }));
        assert!(matches!(serial[5], Judgement::Holds { how: "cwd", .. }));
        assert_eq!(judge_processes(&dirs, tree), serial);
        assert_eq!(judge_processes(&dirs[..4], tree), serial[..4]);
        assert!(judge_processes(&[], tree).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
