//! Parser fuzzing with an in-house, deterministic mutator (no dev-dependency).
//!
//! Three properties, over seeds taken from real repositories:
//!
//! 1. No input makes any parser panic, loop or allocate without bound.
//! 2. Index and config parsers never say `Ok` where git says no, and when
//!    both say `Ok` they agree on every entry (the oracle is git itself, run on
//!    the mutated bytes with the index checksum repaired).
//! 3. Mutating any byte of the object store (pack, pack index, loose object)
//!    never changes an answer: it is either a refusal or exactly the
//!    unmutated answer, because every object is verified against its id.
//!
//! `CKPT_GITREAD_FUZZ_ITERS` scales the iteration counts (default 400).
#![cfg(target_os = "linux")]

mod common;

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_gitread::{sha1, testing, ReachOpts, RefSet, ReflogScope, StatusOptions};
use common::*;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
    }

    fn next(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

fn iters() -> u64 {
    std::env::var("CKPT_GITREAD_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400)
}

/// One to three random edits of `seed`.
fn mutate(seed: &[u8], other: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut v = seed.to_vec();
    for _ in 0..=rng.below(3) {
        let n = v.len();
        match rng.below(8) {
            0 if n > 0 => {
                let i = rng.below(n);
                v[i] ^= 1 << rng.below(8);
            }
            1 if n > 0 => {
                let i = rng.below(n);
                v[i] = rng.next() as u8;
            }
            2 => v.truncate(rng.below(n + 1)),
            3 if n > 0 => {
                let a = rng.below(n);
                let b = (a + 1 + rng.below(16)).min(n);
                v.drain(a..b);
            }
            4 => {
                let at = rng.below(n + 1);
                let ins: Vec<u8> = (0..1 + rng.below(8)).map(|_| rng.next() as u8).collect();
                v.splice(at..at, ins);
            }
            5 if n > 1 => {
                let a = rng.below(n - 1);
                let b = (a + 1 + rng.below(24)).min(n);
                let chunk = v[a..b].to_vec();
                let at = rng.below(n);
                v.splice(at..at, chunk);
            }
            6 if n > 0 => {
                let a = rng.below(n);
                let b = (a + 1 + rng.below(12)).min(n);
                let fill = if rng.below(2) == 0 { 0x00 } else { 0xff };
                v[a..b].fill(fill);
            }
            7 if !other.is_empty() => {
                let a = rng.below(other.len());
                let b = (a + 1 + rng.below(32)).min(other.len());
                let at = rng.below(n + 1);
                v.splice(at..at, other[a..b].iter().copied());
            }
            _ => {}
        }
    }
    v
}

fn repair_checksum(mut v: Vec<u8>) -> Vec<u8> {
    if v.len() >= 20 {
        let n = v.len() - 20;
        let sum = sha1(&v[..n]).unwrap();
        v[n..].copy_from_slice(&sum);
    }
    v
}

fn fixture(scratch: &Scratch) -> PathBuf {
    let fx = scratch.path().join("fx");
    let out = Command::new("bash")
        .arg(scripts_dir().join("mkfixture.sh"))
        .arg(&fx)
        .output()
        .expect("mkfixture.sh");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    fx.join("main")
}

fn no_panic<T>(what: &str, seed: u64, f: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(_) => panic!("{what} panicked on fuzz seed {seed}"),
    }
}

fn index_lines(ix: &checkpoint_gitread::Index) -> Vec<String> {
    ix.entries
        .iter()
        .map(|e| {
            format!(
                "{:06o} {} {}\t{}",
                e.mode,
                e.oid,
                e.stage,
                String::from_utf8_lossy(&e.path)
            )
        })
        .collect()
}

#[test]
fn index_parser_agrees_with_git_and_never_panics() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let scratch = Scratch::new("fuzz-index");
    let repo = fixture(&scratch);
    let seed_index = std::fs::read(repo.join(".git/index")).unwrap();
    let wt_index = std::fs::read(
        repo.parent()
            .unwrap()
            .join("wt/.git")
            .parent()
            .unwrap()
            .join(".git"),
    )
    .ok();
    let _ = wt_index;
    // A second seed with different shape: version 4 and conflict-free.
    let v4 = scratch.path().join("v4");
    std::fs::create_dir_all(&v4).unwrap();
    assert!(git(&v4, &["init", "-q"]).is_some());
    for i in 0..30 {
        std::fs::create_dir_all(v4.join(format!("d{}", i % 4))).unwrap();
        std::fs::write(v4.join(format!("d{}/file{i}", i % 4)), format!("{i}")).unwrap();
    }
    assert!(git(&v4, &["add", "."]).is_some());
    assert!(git(&v4, &["update-index", "--index-version", "4"]).is_some());
    let seed_v4 = std::fs::read(v4.join(".git/index")).unwrap();
    let seeds = [seed_index, seed_v4];

    let oracle = scratch.path().join("oracle");
    std::fs::create_dir_all(&oracle).unwrap();
    assert!(git(&oracle, &["init", "-q"]).is_some());

    let (mut both_ok, mut ours_stricter, mut violations, mut git_calls) = (0, 0, Vec::new(), 0);
    let n = iters();
    for i in 0..n {
        let mut rng = Rng::new(i);
        let s = &seeds[rng.below(seeds.len())];
        let other = &seeds[rng.below(seeds.len())];
        let mutated = mutate(s, other, &mut rng);
        // Raw: a changed checksum must always be caught.
        let raw = no_panic("parse_index (raw)", i, || testing::parse_index(&mutated)).unwrap();
        if mutated != *s {
            if let Ok(ix) = &raw {
                // Accepted only if the mutation left it valid (checksum still matches).
                assert_eq!(
                    sha1(&mutated[..mutated.len() - 20]).unwrap()[..],
                    mutated[mutated.len() - 20..],
                    "seed {i}: accepted bytes whose checksum is wrong ({} entries)",
                    ix.entries.len()
                );
            }
        }
        // Repaired: the parser has to judge the content itself.
        let fixed = repair_checksum(mutated);
        let ours = no_panic("parse_index (repaired)", i, || testing::parse_index(&fixed)).unwrap();
        if i % 3 == 0 || ours.is_ok() {
            std::fs::write(oracle.join(".git/index"), &fixed).unwrap();
            git_calls += 1;
            let theirs = git(&oracle, &["ls-files", "-s", "-z"]);
            match (&ours, &theirs) {
                (Ok(ix), Some(t)) => {
                    both_ok += 1;
                    let mut want: Vec<String> = t
                        .split(|c| *c == 0)
                        .filter(|r| !r.is_empty())
                        .map(|r| String::from_utf8_lossy(r).into_owned())
                        .collect();
                    let mut have = index_lines(ix);
                    want.sort();
                    have.sort();
                    if want != have {
                        violations.push(format!("seed {i}: entries differ from git\n    ours {have:?}\n    git  {want:?}"));
                    }
                }
                (Ok(ix), None) => {
                    let err = git_cmd(&oracle)
                        .args(["ls-files", "-s", "-z"])
                        .output()
                        .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
                        .unwrap_or_default();
                    // Kept on purpose: written only for a violation, which
                    // fails the test, and named in its message for diagnosis.
                    std::fs::create_dir_all(std::env::temp_dir()).unwrap();
                    let dump = std::env::temp_dir().join(format!("gitread-violation-{i}.idx"));
                    let _ = std::fs::write(&dump, &fixed);
                    violations.push(format!(
                        "seed {i}: we accepted an index git rejects (input saved at {})",
                        dump.display()
                    ));
                    violations.push(format!("seed {i}: we accepted an index git rejects ({} entries; git says {err:?}); first entries {:?}", ix.entries.len(), index_lines(ix).iter().take(3).collect::<Vec<_>>()));
                }
                (Err(_), Some(_)) => ours_stricter += 1,
                (Err(_), None) => {}
            }
        }
    }
    println!("index fuzz: {n} mutations, {git_calls} compared with git, {both_ok} accepted by both, {ours_stricter} refused by us only");
    assert!(violations.is_empty(), "{}", violations.join("\n"));
    assert!(
        both_ok > 0,
        "the fuzzer never produced an index both accept: it proved nothing"
    );
}

#[test]
fn config_parser_agrees_with_git_and_never_panics() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let scratch = Scratch::new("fuzz-config");
    let seed_a = b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n[remote \"origin\"]\n\turl = https://example.invalid/x.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n[branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/main\n[alias]\n\tco = \"checkout \\\"x\\\"\" ; c\n\tflag\n".to_vec();
    let seed_b =
        b"[a.B]\nk = v # c\n[Sec \"Sub\\\\x\"]\n  K = \"q  r\"\nm = one \\\ntwo\n".to_vec();
    let seeds = [seed_a, seed_b];
    let f = scratch.path().join("cfg");
    let (mut both_ok, mut violations) = (0, Vec::new());
    let n = iters() * 2;
    for i in 0..n {
        let mut rng = Rng::new(10_000 + i);
        let s = &seeds[rng.below(seeds.len())];
        let other = &seeds[rng.below(seeds.len())];
        let m = mutate(s, other, &mut rng);
        let ours = no_panic("parse_config", i, || testing::parse_config(&m)).unwrap();
        std::fs::write(&f, &m).unwrap();
        let theirs = git(
            scratch.path(),
            &["config", "--file", f.to_str().unwrap(), "--list", "--null"],
        );
        match (&ours, &theirs) {
            (Ok(es), Some(t)) => {
                both_ok += 1;
                let want: Vec<(String, Option<String>)> = t
                    .split(|c| *c == 0)
                    .filter(|r| !r.is_empty())
                    .map(|r| {
                        let r = String::from_utf8_lossy(r).into_owned();
                        match r.split_once('\n') {
                            Some((k, v)) => (k.to_string(), Some(v.to_string())),
                            None => (r, None),
                        }
                    })
                    .collect();
                let have: Vec<(String, Option<String>)> = es
                    .iter()
                    .map(|e| (e.full_key().to_string(), e.value.clone()))
                    .collect();
                if want != have {
                    violations.push(format!("seed {i}: entries differ\n    ours {have:?}\n    git  {want:?}\n    input {:?}", String::from_utf8_lossy(&m)));
                }
            }
            (Ok(_), None) => {
                // git can refuse something we read as plain data; only a
                // refusal of ours counts as safe, so report it.
                violations.push(format!(
                    "seed {i}: we accepted a config git rejects: {:?}",
                    String::from_utf8_lossy(&m)
                ));
            }
            _ => {}
        }
    }
    println!("config fuzz: {n} mutations, {both_ok} accepted by both");
    assert!(violations.is_empty(), "{}", violations.join("\n"));
    assert!(both_ok > 20);
}

#[test]
fn small_parsers_never_panic_and_hold_their_invariants() {
    // reflog, ref contents, tree, commit, delta, inflate.
    let reflog = format!(
        "{} {} A U Thor <a@b.c> 1700000000 +0200\tcommit: x\n{} {} A U Thor <a@b.c> 1700000100 -0700\tcommit: y\n",
        "0".repeat(40),
        "a".repeat(40),
        "a".repeat(40),
        "b".repeat(40)
    )
    .into_bytes();
    let refc = format!("{}\n", "ab".repeat(20)).into_bytes();
    let symref = b"ref: refs/heads/main\n".to_vec();
    let mut tree = Vec::new();
    for (m, n, f) in [
        ("100644", "a-b", 1u8),
        ("100644", "a.c", 2),
        ("40000", "a", 3),
        ("100755", "a0", 4),
    ] {
        tree.extend(format!("{m} {n}\0").bytes());
        tree.extend([f; 20]);
    }
    let commit = format!(
        "tree {}\nparent {}\nauthor a <a@b> 1 +0000\n\nmsg\n",
        "1".repeat(40),
        "2".repeat(40)
    )
    .into_bytes();
    let delta = {
        let mut d = vec![10u8, 7, 0x80 | 0x01 | 0x10, 2, 4, 3];
        d.extend(b"xyz");
        d
    };
    let z = common::packgen::zlib(&(0..400u32).map(|i| (i % 13) as u8).collect::<Vec<u8>>());
    let base = b"0123456789".to_vec();

    let n = iters() * 3;
    for i in 0..n {
        let mut rng = Rng::new(50_000 + i);
        let o = [&reflog, &refc, &tree, &commit, &delta, &z];
        let pick = |rng: &mut Rng| o[rng.below(o.len())].as_slice();
        let (a, b) = (pick(&mut rng), pick(&mut rng));

        let m = mutate(&reflog, b, &mut rng);
        if let Some(Ok(es)) = no_panic("parse_reflog", i, || testing::parse_reflog(&m)) {
            for e in es.iter() {
                assert!(e.tz.len() == 5);
            }
        }
        let m = mutate(&refc, b, &mut rng);
        let _ = no_panic("parse_ref_content", i, || testing::parse_ref_content(&m));
        let m = mutate(&symref, b, &mut rng);
        let _ = no_panic("parse_ref_content (symref)", i, || {
            testing::parse_ref_content(&m)
        });
        let m = mutate(&tree, a, &mut rng);
        if let Some(Ok(k)) = no_panic("parse_tree", i, || testing::parse_tree(&m)) {
            assert!(k <= m.len() / 24 + 1);
        }
        let m = mutate(&commit, a, &mut rng);
        if let Some(Ok((_, parents))) = no_panic("parse_commit", i, || testing::parse_commit(&m)) {
            assert!(parents <= m.len() / 48 + 1);
            assert!(m.starts_with(b"tree "));
        }
        let m = mutate(&delta, a, &mut rng);
        if let Some(Ok(out)) = no_panic("apply_delta", i, || testing::apply_delta(&base, &m)) {
            // The declared result size is the first varint after the base size.
            assert!(out.len() < (1 << 28));
        }
        let m = mutate(&z, a, &mut rng);
        if let Some(Ok(out)) = no_panic("inflate", i, || testing::inflate(&m, 1 << 16)) {
            assert!(out.len() <= 1 << 16);
        }
    }
}

fn all_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            all_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// Everything an answer depends on the object store for, as one string.
fn answers(repo: &Path) -> String {
    let r = match open_repo(repo) {
        Ok(r) => r,
        Err(e) => return format!("OPEN-REFUSED {}", e.reason.code()),
    };
    let head = r.head().ok().and_then(|h| h.oid);
    let mut parts = Vec::new();
    let o = ReachOpts { max_ids: 1000 };
    parts.push(format!(
        "{:?}",
        r.status(StatusOptions { untracked: false })
    ));
    parts.push(format!("{:?}", r.staged_divergent()));
    parts.push(format!(
        "{:?}",
        r.reach(&[RefSet::Head], &[RefSet::Remotes], o)
    ));
    parts.push(format!(
        "{:?}",
        r.reach(
            &[RefSet::Heads, RefSet::Tags, RefSet::Head],
            &[RefSet::Remotes],
            o
        )
    ));
    parts.push(format!("{:?}", r.reflog_only(ReflogScope::Current, o)));
    if let Some(h) = head {
        parts.push(format!("{:?}", r.commit_exists(&h)));
    }
    parts.join("\n")
}

#[test]
fn object_store_mutations_never_change_an_answer() {
    if !have_git() {
        println!("SKIPPED (git is not installed)");
        return;
    }
    let scratch = Scratch::new("fuzz-odb");
    let repo = fixture(&scratch);
    let baseline = answers(&repo);
    assert!(
        !baseline.contains("REFUSED") && !baseline.contains("Err("),
        "the pristine fixture must answer everything:\n{baseline}"
    );
    let mut files = Vec::new();
    all_files(&repo.join(".git/objects"), &mut files);
    files.retain(|p| !p.to_string_lossy().contains("/info/"));
    files.sort();
    assert!(files.len() > 3);
    let originals: Vec<Vec<u8>> = files.iter().map(|p| std::fs::read(p).unwrap()).collect();
    let (mut refused, mut same) = (0u64, 0u64);
    let n = iters();
    for i in 0..n {
        let mut rng = Rng::new(90_000 + i);
        let k = rng.below(files.len());
        let other = &originals[rng.below(files.len())];
        let m = mutate(&originals[k], other, &mut rng);
        if m == originals[k] {
            continue;
        }
        // Objects and packs are written read-only by git.
        let perm = std::fs::metadata(&files[k]).unwrap().permissions();
        let mut w = perm.clone();
        std::os::unix::fs::PermissionsExt::set_mode(&mut w, 0o644);
        std::fs::set_permissions(&files[k], w).unwrap();
        std::fs::write(&files[k], &m).unwrap();
        let got = no_panic("answers over a mutated object store", i, || answers(&repo)).unwrap();
        std::fs::write(&files[k], &originals[k]).unwrap();
        std::fs::set_permissions(&files[k], perm).unwrap();
        if got == baseline {
            same += 1;
        } else {
            // Every differing answer must contain a refusal and no wrong data.
            let wrong = got
                .lines()
                .zip(baseline.lines())
                .any(|(g, b)| g != b && !g.contains("Err("));
            assert!(!wrong, "seed {i}: file {} mutated, and an answer CHANGED without a refusal:\n--- got\n{got}\n--- baseline\n{baseline}", files[k].display());
            refused += 1;
        }
    }
    println!("object-store fuzz: {n} mutations, {same} left every answer identical, {refused} produced refusals, none a wrong answer");
    assert!(
        refused > 0,
        "no mutation was ever noticed: the fuzzer proved nothing"
    );
}
