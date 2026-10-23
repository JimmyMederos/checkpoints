//! Dependency-free warm CLI comparison. See docs/PERFORMANCE.md.
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const USAGE: &str = "perf-harness <existing-parent> <baseline-bin> <candidate-bin> <baseline-build-label> <candidate-build-label> [even-rounds=8] [--smoke]";
const CASES: [Case; 3] = [
    Case {
        name: "1000smallfiles",
        count: 1000,
        size: 4096,
    },
    Case {
        name: "64mediumfiles",
        count: 64,
        size: 2 * 1024 * 1024,
    },
    Case {
        name: "1largefile",
        count: 1,
        size: 128 * 1024 * 1024,
    },
];

#[derive(Clone, Copy)]
struct Case {
    name: &'static str,
    count: usize,
    size: usize,
}

struct Options {
    parent: PathBuf,
    binaries: [PathBuf; 2],
    labels: [OsString; 2],
    rounds: usize,
    smoke: bool,
}

impl Options {
    fn parse(mut args: Vec<OsString>) -> Result<Self> {
        let smoke = args.last().is_some_and(|s| s == "--smoke");
        if smoke {
            args.pop();
        }
        if !(5..=6).contains(&args.len()) {
            return Err(USAGE.into());
        }
        let rounds: usize = if args.len() == 6 {
            args[5].to_str().ok_or("rounds must be UTF-8")?.parse()?
        } else {
            8
        };
        if !(2..=1000).contains(&rounds) || !rounds.is_multiple_of(2) {
            return Err("rounds must be even and between 2 and 1000".into());
        }
        let parent = fs::canonicalize(&args[0])?;
        plain_directory(&parent)?;
        let binaries = [fs::canonicalize(&args[1])?, fs::canonicalize(&args[2])?];
        for binary in &binaries {
            plain_file(binary)?;
        }
        Ok(Self {
            parent,
            binaries,
            labels: [args[3].clone(), args[4].clone()],
            rounds,
            smoke,
        })
    }
}

fn main() {
    if let Err(error) =
        Options::parse(std::env::args_os().skip(1).collect()).and_then(|o| execute(&o))
    {
        eprintln!("benchmark FAILED: {error}");
        std::process::exit(1);
    }
}

// Atomic exclusive creation, never adoption or clearing of an existing path.
// All artifacts are intentionally retained: there is no recursive cleanup path.
fn fresh_directory(parent: &Path) -> Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..100 {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = parent.join(format!(
            "ckpt-perf-{nanos}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let created;
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            created = fs::DirBuilder::new().mode(0o700).create(&path);
        }
        #[cfg(not(unix))]
        {
            created = fs::create_dir(&path);
        }
        match created {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err("could not exclusively create a run directory".into())
}

fn new_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn write_new(path: &Path, contents: &[u8]) -> io::Result<()> {
    new_file(path)?.write_all(contents)
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Includes junctions and other reparse points, not just symlinks.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn plain_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(format!("expected a regular non-link file: {}", path.display()).into());
    }
    Ok(())
}

fn plain_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || is_link(&metadata) {
        return Err(format!("expected a non-link directory: {}", path.display()).into());
    }
    Ok(())
}

fn filename(index: usize) -> String {
    format!("file-{index:04}.bin")
}

// Exactly the prior application's fixture bytes: A-fill, then index as u64 LE.
// There is no random seed; algorithm version 1 completely defines the corpus.
fn contents(index: usize, size: usize, edited: bool) -> Vec<u8> {
    let mut bytes = vec![b'A'; size];
    bytes[..8].copy_from_slice(&(index as u64).to_le_bytes());
    if edited && index == 0 {
        bytes[size - 1] = b'B';
    }
    bytes
}

fn fixture(root: &Path, case: Case) -> Result<()> {
    fs::create_dir(root)?;
    for index in 0..case.count {
        write_new(
            &root.join(filename(index)),
            &contents(index, case.size, false),
        )?;
    }
    Ok(())
}

fn check_fixture(root: &Path, case: Case, edited: bool) -> Result<()> {
    plain_directory(root)?;
    if fs::read_dir(root)?.count() != case.count {
        return Err(format!("unexpected entry count at {}", root.display()).into());
    }
    for index in 0..case.count {
        let path = root.join(filename(index));
        plain_file(&path)?;
        if fs::read(&path)? != contents(index, case.size, edited) {
            return Err(format!("wrong fixture/read-back bytes: {}", path.display()).into());
        }
    }
    Ok(())
}

fn edit_preserving_mtime(root: &Path, case: Case) -> Result<()> {
    let path = root.join(filename(0));
    plain_file(&path)?;
    let original = fs::metadata(&path)?.modified()?;
    let mut file = OpenOptions::new().write(true).open(&path)?;
    file.seek(SeekFrom::Start((case.size - 1) as u64))?;
    file.write_all(b"B")?;
    file.set_modified(original)?;
    if file.metadata()?.modified()? != original || file.metadata()?.len() != case.size as u64 {
        return Err(format!("could not preserve length/mtime: {}", path.display()).into());
    }
    Ok(())
}

struct Runner {
    logs: PathBuf,
    next: usize,
}

impl Runner {
    fn run(&mut self, command: &mut Command) -> Result<(Output, Duration, PathBuf)> {
        let prefix = self.logs.join(format!("{:04}", self.next));
        self.next += 1;
        write_new(
            &prefix.with_extension("command.txt"),
            format!("{command:?}\n").as_bytes(),
        )?;
        let start = Instant::now();
        let result = command.output();
        let elapsed = start.elapsed();
        match result {
            Ok(output) => {
                write_new(&prefix.with_extension("stdout"), &output.stdout)?;
                write_new(&prefix.with_extension("stderr"), &output.stderr)?;
                write_new(
                    &prefix.with_extension("status.txt"),
                    format!("{}\nelapsed_ns={}\n", output.status, elapsed.as_nanos()).as_bytes(),
                )?;
                Ok((output, elapsed, prefix))
            }
            Err(error) => {
                write_new(
                    &prefix.with_extension("status.txt"),
                    format!("spawn failed: {error}\n").as_bytes(),
                )?;
                Err(format!("spawn failed: {error}; command log {}", prefix.display()).into())
            }
        }
    }

    fn successful(&mut self, command: &mut Command) -> Result<(String, Duration, PathBuf)> {
        let (output, elapsed, prefix) = self.run(command)?;
        if !output.status.success() {
            return Err(
                format!("{}; diagnostic logs {}.*", output.status, prefix.display()).into(),
            );
        }
        let stdout = String::from_utf8(output.stdout)
            .map_err(|e| format!("non-UTF-8 stdout: {e}; logs {}.*", prefix.display()))?;
        Ok((stdout, elapsed, prefix))
    }
}

fn ckpt(binary: &Path, root: &Path, store: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(binary);
    command
        .current_dir(root)
        .args(args)
        .arg("--store")
        .arg(store)
        .arg("--root")
        .arg(root)
        .arg("--json");
    // Do not inherit crash/pause/budget hooks, ENV keys, or lock overrides.
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("CHECKPOINT_") || name.starts_with("CKPT_") {
            command.env_remove(key);
        }
    }
    command
}

// Narrow assertions against ckpt's stable pretty-JSON output, not a general
// JSON parser. Exact indentation distinguishes top-level from nested keys.
// Missing/duplicate/reformatted fields fail closed and retain the raw log.
fn scalar(stdout: &str, key: &str, indent: usize, expected: &str) -> Result<()> {
    let prefix = format!("{}\"{key}\": ", " ".repeat(indent));
    let values: Vec<_> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .map(|value| value.strip_suffix(',').unwrap_or(value))
        .collect();
    if values != [expected] {
        return Err(
            format!("expected unique {key}={expected} at indent {indent}, got {values:?}").into(),
        );
    }
    Ok(())
}

fn checked(
    runner: &mut Runner,
    command: &mut Command,
    checks: &[(&str, usize, &str)],
) -> Result<Duration> {
    let (stdout, elapsed, prefix) = runner.successful(command)?;
    for (key, indent, expected) in checks {
        scalar(&stdout, key, *indent, expected)
            .map_err(|e| format!("{e}; diagnostic logs {}.*", prefix.display()))?;
    }
    Ok(elapsed)
}

fn sha256(runner: &mut Runner, path: &Path) -> Result<String> {
    #[cfg(windows)]
    let mut command = {
        let mut c = Command::new("certutil.exe");
        c.arg("-hashfile").arg(path).arg("SHA256");
        c
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut c = Command::new("sha256sum");
        c.arg("--").arg(path);
        c
    };
    let (output, _, prefix) = runner.run(&mut command)?;
    if !output.status.success() {
        return Err(format!("{}; diagnostic logs {}.*", output.status, prefix.display()).into());
    }
    // Only the digest is ASCII. certutil's surrounding localized output and
    // binary path need not be UTF-8 on Windows.
    let hashes: Vec<_> = output
        .stdout
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            line.split(|b| b.is_ascii_whitespace())
                .find(|word| !word.is_empty())
        })
        .filter(|word| word.len() == 64 && word.iter().all(u8::is_ascii_hexdigit))
        .collect();
    if hashes.len() != 1 {
        return Err(format!("expected one SHA-256 in logs {}.*", prefix.display()).into());
    }
    Ok(std::str::from_utf8(hashes[0])?.to_ascii_lowercase())
}

#[derive(Clone)]
struct Sample {
    case: &'static str,
    verb: &'static str,
    binary: usize,
    round: usize,
    seconds: f64,
}

fn stats(mut values: Vec<f64>) -> (f64, f64, f64) {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    let median = if n.is_multiple_of(2) {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    } else {
        values[n / 2]
    };
    (values[0], median, values[n - 1])
}

fn summaries(run: &Path, samples: &[Sample], rounds: usize) -> Result<()> {
    let mut keys = BTreeSet::new();
    for sample in samples {
        if !CASES.iter().any(|case| case.name == sample.case)
            || !["save", "diff"].contains(&sample.verb)
            || sample.binary >= 2
            || sample.round >= rounds
            || !sample.seconds.is_finite()
            || sample.seconds <= 0.0
            || !keys.insert((sample.case, sample.verb, sample.binary, sample.round))
        {
            return Err("invalid, duplicate or out-of-range sample key/duration".into());
        }
    }
    if samples.len() != CASES.len() * 2 * 2 * rounds {
        return Err("incomplete samples: refusing a complete summary".into());
    }
    let mut summary = new_file(&run.join("summary.tsv"))?;
    let mut pairs = new_file(&run.join("pairs.tsv"))?;
    writeln!(summary, "case\tverb\tbinary\tn\tmin_ms\tmedian_ms\tmax_ms")?;
    writeln!(
        pairs,
        "case\tverb\tround\tbaseline_ms\tcandidate_ms\tcandidate_over_baseline"
    )?;
    for case in CASES {
        for verb in ["save", "diff"] {
            for binary in 0..2 {
                let values: Vec<_> = samples
                    .iter()
                    .filter(|s| s.case == case.name && s.verb == verb && s.binary == binary)
                    .map(|s| s.seconds * 1000.0)
                    .collect();
                if values.len() != rounds {
                    return Err("incomplete samples: refusing a complete summary".into());
                }
                let (min, median, max) = stats(values);
                writeln!(
                    summary,
                    "{}\t{verb}\t{binary}\t{rounds}\t{min:.6}\t{median:.6}\t{max:.6}",
                    case.name
                )?;
            }
            for round in 0..rounds {
                let time = |binary| {
                    samples
                        .iter()
                        .find(|s| {
                            s.case == case.name
                                && s.verb == verb
                                && s.round == round
                                && s.binary == binary
                        })
                        .unwrap()
                        .seconds
                };
                writeln!(
                    pairs,
                    "{}\t{verb}\t{round}\t{:.6}\t{:.6}\t{:.6}",
                    case.name,
                    time(0) * 1000.0,
                    time(1) * 1000.0,
                    time(1) / time(0)
                )?;
            }
        }
    }
    Ok(())
}

fn execute(options: &Options) -> Result<PathBuf> {
    let run = fresh_directory(&options.parent)?;
    eprintln!("retained run directory: {}", run.display());
    let result = benchmark(options, &run);
    match result {
        Ok(()) => {
            write_new(
                &run.join("SUCCESS"),
                b"All command, content, sample-count and final binary fingerprint checks passed.\n",
            )?;
            println!("results: {}", run.join("summary.tsv").display());
            Ok(run)
        }
        Err(error) => {
            // Preserve the original error even if the diagnostic write fails.
            let _ = write_new(&run.join("FAILED.txt"), format!("{error}\n").as_bytes());
            Err(format!("{error}; retained run {}", run.display()).into())
        }
    }
}

fn benchmark(options: &Options, run: &Path) -> Result<()> {
    let logs = run.join("logs");
    fs::create_dir(&logs)?;
    let mut runner = Runner { logs, next: 0 };
    let mut metadata = new_file(&run.join("metadata.txt"))?;
    writeln!(metadata, "format=1\nstart_unix_ns={}\nos={}\narch={}\nlogical_cpus={}\nparent={:?}\nrun={run:?}\nrounds={}\nsmoke={}\nfixture_algorithm=1: A-fill, u64 LE file index in first eight bytes; no random seed\nedit=file-0000.bin last byte A->B, same length and restored mtime\ncache=warm; no cache eviction; sequential paired alternating order\nstore=separate per binary, same source root\ntiming=child spawn through output collection; log I/O and checks excluded\ncleanup=none; all artifacts retained\nlabels=operator-supplied, not verified build provenance\ncompiler=host rustc below; not proof of compiler used for either binary\nenvironment=CHECKPOINT_* and CKPT_* removed from child; other variables inherited", SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(), std::env::consts::OS, std::env::consts::ARCH, std::thread::available_parallelism()?.get(), options.parent, options.rounds, options.smoke)?;
    for index in 0..2 {
        writeln!(
            metadata,
            "binary_{index}_path={:?}\nbinary_{index}_build_label={:?}\nbinary_{index}_bytes={}",
            options.binaries[index],
            options.labels[index],
            fs::metadata(&options.binaries[index])?.len()
        )?;
    }
    let before = [
        sha256(&mut runner, &options.binaries[0])?,
        sha256(&mut runner, &options.binaries[1])?,
    ];
    for (index, hash) in before.iter().enumerate() {
        writeln!(metadata, "binary_{index}_sha256_before={hash}")?;
    }
    let harness = std::env::current_exe()?;
    writeln!(
        metadata,
        "harness_path={harness:?}\nharness_sha256={}",
        sha256(&mut runner, &harness)?
    )?;
    let mut probes = vec![("host_compiler", Command::new("rustc"))];
    probes[0].1.arg("-Vv");
    #[cfg(target_os = "linux")]
    {
        let mut uname = Command::new("uname");
        uname.arg("-a");
        let mut disk = Command::new("df");
        disk.arg("-T").arg(run);
        probes.extend([
            ("kernel", uname),
            ("cpu", Command::new("lscpu")),
            ("filesystem", disk),
        ]);
    }
    #[cfg(windows)]
    {
        let mut host = Command::new("powershell.exe");
        host.args(["-NoProfile", "-NonInteractive", "-Command", "Get-CimInstance Win32_OperatingSystem | Select-Object CSName,Caption,Version,BuildNumber | Format-List; Get-CimInstance Win32_Processor | Select-Object Name,NumberOfCores,NumberOfLogicalProcessors | Format-List; Get-Volume | Select-Object DriveLetter,FileSystem,Size,SizeRemaining | Format-Table -AutoSize"]);
        probes.push(("host", host));
    }
    for (label, mut command) in probes {
        // Host probes are diagnostic: preserve failure without inventing data.
        match runner.run(&mut command) {
            Ok((output, _, path)) => writeln!(
                metadata,
                "probe_{label}={}; logs {}.*",
                output.status,
                path.display()
            )?,
            Err(error) => writeln!(metadata, "probe_{label}=unavailable: {error}")?,
        }
    }
    #[cfg(target_os = "linux")]
    write_new(&run.join("loadavg-before.txt"), &fs::read("/proc/loadavg")?)?;
    let mut raw = new_file(&run.join("samples.tsv"))?;
    writeln!(
        raw,
        "case\tverb\tbinary\tround\tposition\telapsed_ns\tcommand_log"
    )?;
    let mut samples = Vec::new();
    for mut case in CASES {
        if options.smoke {
            case.count = case.count.min(4);
            case.size = 64;
        }
        writeln!(
            metadata,
            "case={} count={} bytes_per_file={} total_bytes={}",
            case.name,
            case.count,
            case.size,
            case.count * case.size
        )?;
        metadata.flush()?;
        let directory = run.join(case.name);
        fs::create_dir(&directory)?;
        let root = directory.join("source");
        fixture(&root, case)?;
        let stores = [
            directory.join("baseline-store"),
            directory.join("candidate-store"),
        ];
        for (index, store) in stores.iter().enumerate() {
            runner.successful(&mut ckpt(
                &options.binaries[index],
                &root,
                store,
                &["init", "--project", "perf"],
            ))?;
            checked(
                &mut runner,
                &mut ckpt(&options.binaries[index], &root, store, &["save"]),
                &[("unchanged", 2, "false")],
            )?;
            // Explicit unmeasured warm-up for each verb and binary.
            checked(
                &mut runner,
                &mut ckpt(&options.binaries[index], &root, store, &["save"]),
                &[("unchanged", 2, "true")],
            )?;
            checked(
                &mut runner,
                &mut ckpt(&options.binaries[index], &root, store, &["diff"]),
                &[("files_differing", 4, "0")],
            )?;
        }
        check_fixture(&root, case, false)?;
        for round in 0..options.rounds {
            for position in 0..2 {
                let index = (round + position) % 2;
                for verb in ["save", "diff"] {
                    let (stdout, elapsed, log) = runner.successful(&mut ckpt(
                        &options.binaries[index],
                        &root,
                        &stores[index],
                        &[verb],
                    ))?;
                    let check = if verb == "save" {
                        scalar(&stdout, "unchanged", 2, "true")
                    } else {
                        scalar(&stdout, "files_differing", 4, "0")
                    };
                    check.map_err(|e| format!("{e}; diagnostic logs {}.*", log.display()))?;
                    writeln!(
                        raw,
                        "{}\t{verb}\t{index}\t{round}\t{position}\t{}\t{}",
                        case.name,
                        elapsed.as_nanos(),
                        log.strip_prefix(run)?.display()
                    )?;
                    raw.flush()?;
                    samples.push(Sample {
                        case: case.name,
                        verb,
                        binary: index,
                        round,
                        seconds: elapsed.as_secs_f64(),
                    });
                }
            }
        }
        check_fixture(&root, case, false)?;
        edit_preserving_mtime(&root, case)?;
        for (index, store) in stores.iter().enumerate() {
            let binary = &options.binaries[index];
            checked(
                &mut runner,
                &mut ckpt(binary, &root, store, &["diff"]),
                &[("files_differing", 4, "1")],
            )?;
            checked(
                &mut runner,
                &mut ckpt(binary, &root, store, &["save"]),
                &[("unchanged", 2, "false")],
            )?;
            checked(
                &mut runner,
                &mut ckpt(binary, &root, store, &["diff"]),
                &[("files_differing", 4, "0")],
            )?;
            let into = directory.join(format!("readback-{index}"));
            // A pre-existing output is never passed to a materializer.
            fs::create_dir(&into)?;
            plain_directory(&into)?;
            let mut command = ckpt(binary, &root, store, &["prove", "--no-tree", "--keep"]);
            command.arg("--into").arg(&into);
            checked(&mut runner, &mut command, &[("state", 2, "\"proved\"")])?;
            check_fixture(&into, case, true)?;
        }
        check_fixture(&root, case, true)?;
    }
    for (index, expected_hash) in before.iter().enumerate() {
        let after = sha256(&mut runner, &options.binaries[index])?;
        writeln!(metadata, "binary_{index}_sha256_after={after}")?;
        if *expected_hash != after {
            return Err(format!("binary {index} changed during benchmark").into());
        }
    }
    #[cfg(target_os = "linux")]
    write_new(&run.join("loadavg-after.txt"), &fs::read("/proc/loadavg")?)?;
    summaries(run, &samples, options.rounds)?;
    Ok(())
}

#[cfg(test)]
pub fn smoke(binary: &Path, parent: &Path) -> Result<PathBuf> {
    execute(&Options {
        parent: parent.to_path_buf(),
        binaries: [binary.to_path_buf(), binary.to_path_buf()],
        labels: ["test baseline".into(), "test candidate".into()],
        rounds: 2,
        smoke: true,
    })
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
