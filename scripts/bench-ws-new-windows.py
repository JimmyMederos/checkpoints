#!/usr/bin/env python3
"""A ready agent workspace on Windows: `ckpt ws new` against `git worktree add`.

    python scripts/bench-ws-new-windows.py <git repo> --bin <ckpt.exe>
        --dir <directory on the volume to measure> [--runs 7] [--rev HEAD]
        [--label <text>]

The Windows counterpart of scripts/bench-ws-new.sh, with the same protocol
where Windows allows it. It makes a private clone of the repository on the
volume under test (so every variant works on the same objects), then times
`runs` rounds (after one untimed warm-up round) of each variant, each into a
new directory on that volume. "ready" is the time until `git status
--porcelain` has answered in the new tree:

    git           git worktree add -b <branch> <dir> <rev>; git status
    git-parallel  the same with `-c checkout.workers=0` (one checkout worker
                  per logical CPU): what a parallel file writer reaches
    ckpt          ckpt ws new <name> --path <dir> --rev <rev> --json; git status
    copy-robocopy robocopy of the commit's files, extracted once (untimed); no
                  status (a copy has no git metadata): a copy reference
    copy-clone    shutil.copytree of the same files: Python's copy goes through
                  CopyFile2, which block-clones on a ReFS Dev Drive (Windows 11
                  24H2 and later), so this row shows what cloning a prepared
                  tree would cost there; no status

ckpt reports its `method` (on Windows `ws new` takes the git path today) and
its `elapsed_ms` steps; they go to stages.tsv and their medians to
summary.txt. metadata.txt records the Windows version, CPU, memory, the
volume's file system, whether it is a Dev Drive and which filters are attached
to it, Defender's real-time state, and git's version.

Before each timed command the volume's write cache is flushed (FlushFileBuffers
on the volume handle; it needs an elevated process, and metadata.txt says
whether it ran). There is no `nice`: other load on the machine shows in the
spread, so read min and max as well as the median.

HOME and USERPROFILE point into the scratch directory, so neither tool reads
your global git configuration. Git's system configuration stays on (ckpt
removes GIT_CONFIG_* from the git it runs, so turning it off would apply to
one tool only): Git for Windows ships `core.autocrlf=true` there, which both
tools then apply, as on a real Windows machine. metadata.txt records it. All
samples, command logs, metadata and fixtures are retained at the printed
scratch path, including failures. Odd measured rounds reverse the variant
order. Requires Python 3.12+ and Git for Windows.
"""

import argparse
import csv
import ctypes
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

# No ckpt --sync row: `ws new --sync` is refused on Windows today (no
# filesystem barrier), and git does not flush a checkout either.
VARIANTS = ["git", "git-parallel", "copy-robocopy", "copy-clone", "ckpt"]


class Bench:
    def __init__(self, scratch: Path):
        self.scratch = scratch
        self.logs = scratch / "logs"
        self.logs.mkdir(parents=True)
        self.serial = 0
        self.last_log = None
        self.last_stdout = ""

    def run(self, args, cwd=None, ok=(0,), timed=False):
        """Run `args`, log it, fail the benchmark on an unexpected exit, and
        return the elapsed milliseconds (the child and its output only)."""
        self.serial += 1
        log = self.logs / str(self.serial)
        (log.parent / f"{log.name}.command").write_text(
            subprocess.list2cmdline([str(a) for a in args]) + "\n", encoding="utf-8"
        )
        start = time.perf_counter()
        proc = subprocess.run(
            [str(a) for a in args], cwd=cwd, capture_output=True, stdin=subprocess.DEVNULL
        )
        elapsed = round((time.perf_counter() - start) * 1000)
        (log.parent / f"{log.name}.stdout").write_bytes(proc.stdout)
        (log.parent / f"{log.name}.stderr").write_bytes(proc.stderr)
        (log.parent / f"{log.name}.status").write_text(f"{proc.returncode}\n")
        self.last_log = log
        self.last_stdout = proc.stdout.decode("utf-8", "replace")
        if proc.returncode not in ok:
            sys.exit(f"bench: command failed ({proc.returncode}), see {log}.*")
        return elapsed


def flush_volume(drive: str) -> bool:
    """FlushFileBuffers on the volume (`X:`); False when it could not run."""
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateFileW.restype = ctypes.c_void_p
    handle = kernel32.CreateFileW(
        f"\\\\.\\{drive}", 0x40000000, 0x3, None, 3, 0, None
    )  # GENERIC_WRITE, share read|write, OPEN_EXISTING
    if handle in (None, ctypes.c_void_p(-1).value):
        return False
    try:
        return bool(kernel32.FlushFileBuffers(ctypes.c_void_p(handle)))
    finally:
        kernel32.CloseHandle(ctypes.c_void_p(handle))


def remove_tree(path: Path):
    """rmtree that clears the read-only bit git sets on its object files."""

    def onexc(func, target, _exc):
        os.chmod(target, 0o700)
        func(target)

    if path.exists():
        shutil.rmtree(path, onexc=onexc)


def powershell(command: str) -> str:
    proc = subprocess.run(
        ["powershell", "-NoProfile", "-Command", command],
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
    )
    return (proc.stdout + proc.stderr).strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("repo")
    parser.add_argument("--bin", required=True, help="the ckpt.exe to measure")
    parser.add_argument("--dir", required=True, help="a directory on the volume to measure")
    parser.add_argument("--runs", type=int, default=7)
    parser.add_argument("--rev", default="HEAD")
    parser.add_argument("--label", default="unspecified")
    args = parser.parse_args()
    if sys.platform != "win32":
        sys.exit("bench: Windows only; on Linux use scripts/bench-ws-new.sh")
    if args.runs < 1:
        sys.exit("bench: --runs must be positive")
    binary = Path(args.bin).resolve()
    if not binary.is_file():
        sys.exit(f"bench: not a file: {binary}")
    base = Path(args.dir).resolve()
    base.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="ckpt-bench-wsnew-", dir=base))
    print(f"retained benchmark directory: {scratch}", flush=True)
    drive = scratch.drive  # "X:"
    bench = Bench(scratch)
    try:
        measure(bench, args, binary, scratch, drive)
    except BaseException:
        (scratch / "FAILED").write_text("failed\n")
        raise


def measure(bench, args, binary, scratch, drive):
    home = scratch / "home"
    home.mkdir()
    os.environ.update(
        {
            "HOME": str(home),
            "USERPROFILE": str(home),
            "GIT_AUTHOR_NAME": "bench",
            "GIT_AUTHOR_EMAIL": "bench@example.com",
            "GIT_COMMITTER_NAME": "bench",
            "GIT_COMMITTER_EMAIL": "bench@example.com",
        }
    )
    for name in (
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "XDG_CONFIG_HOME",
    ):
        os.environ.pop(name, None)
    flushed = flush_volume(drive)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    meta = [
        f"binary={binary}",
        f"binary_sha256={digest}",
        f"binary_label={args.label}",
        f"source={args.repo}",
        f"runs={args.runs}",
        "protocol=volume flushed before each timed command; first status; alternating variant order",
        f"volume_flush={'yes' if flushed else 'NO (not elevated?)'}",
        f"date_utc={time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}",
        f"platform={platform.platform()}",
        f"cpu={powershell('(Get-CimInstance Win32_Processor).Name')}",
        f"cpus={os.cpu_count()}",
        "memory_gb="
        + powershell("[int]((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory/1GB)"),
        "git=" + subprocess.run(["git", "--version"], capture_output=True, text=True).stdout.strip(),
        "git_system_config:",
        subprocess.run(["git", "config", "--system", "-l"], capture_output=True, text=True).stdout.strip(),
        "volume:",
        powershell(
            f"Get-Volume -DriveLetter {drive[0]} | Format-List DriveLetter,FileSystem,"
            "FileSystemLabel,Size,SizeRemaining,DriveType | Out-String"
        ),
        "devdrv:",
        powershell(f"fsutil devdrv query {drive}"),
        "defender_realtime_disabled="
        + powershell("(Get-MpPreference).DisableRealtimeMonitoring"),
    ]
    (scratch / "metadata.txt").write_text("\n".join(meta) + "\n", encoding="utf-8")

    src = scratch / "src"
    bench.run(["git", "clone", "-q", "--no-local", "--no-checkout", args.repo, src])
    bench.run(["git", "-C", src, "checkout", "-q", "--detach", args.rev])
    bench.run(["git", "-C", src, "rev-parse", "HEAD"])
    commit = bench.last_stdout.strip()
    with open(src / ".git" / "info" / "exclude", "a") as exclude:
        exclude.write("/.checkpoints/\n/.ckptignore\n")
    with open(scratch / "metadata.txt", "a") as out:
        out.write(f"commit={commit}\n")

    # Copy reference: the commit's files, extracted once (untimed).
    ref = scratch / "ref"
    ref.mkdir()
    bench.run(["git", "-C", src, "archive", "-o", scratch / "ref.tar", commit])
    with tarfile.open(scratch / "ref.tar") as archive:
        archive.extractall(ref, filter="tar")
    (scratch / "ref.tar").unlink()
    entries = sum(len(files) for _, _, files in os.walk(ref))
    with open(scratch / "metadata.txt", "a") as out:
        out.write(f"ref_files={entries}\n")

    samples = open(scratch / "samples.tsv", "w", newline="")
    stages = open(scratch / "stages.tsv", "w", newline="")
    sample_out = csv.writer(samples, delimiter="\t")
    stage_out = csv.writer(stages, delimiter="\t")
    sample_out.writerow(
        ["round", "position", "variant", "make_ms", "status_ms", "ready_ms", "method", "make_log", "status_log"]
    )
    stage_out.writerow(["round", "variant", "stage", "ms"])
    ws_root = scratch / "src.ws"

    def discard():
        remove_tree(ws_root)
        bench.run(["git", "-C", src, "worktree", "prune"])
        bench.run(["git", "-C", src, "for-each-ref", "--format=%(refname:short)", "refs/heads/"])
        for branch in bench.last_stdout.split():
            if branch.startswith("b") and branch[1:].isdigit():
                bench.run(["git", "-C", src, "branch", "-q", "-D", branch])

    n = 0
    for round_ in range(args.runs + 1):
        order = VARIANTS if round_ % 2 == 0 else list(reversed(VARIANTS))
        for position, variant in enumerate(order):
            n += 1
            name = f"b{n}"
            out = ws_root / name
            ws_root.mkdir(parents=True, exist_ok=True)
            method = "-"
            if variant.startswith("ckpt"):
                remove_tree(src / ".checkpoints")
                bench.run([binary, "init", "--project", "bench"], cwd=src)
            flush_volume(drive)
            if variant == "git":
                make = bench.run(["git", "-C", src, "worktree", "add", "-q", "-b", name, out, commit])
            elif variant == "git-parallel":
                make = bench.run(
                    ["git", "-c", "checkout.workers=0", "-C", src, "worktree", "add", "-q", "-b", name, out, commit]
                )
            elif variant == "copy-robocopy":
                # robocopy exits 1 when it copied files: success.
                make = bench.run(
                    ["robocopy", ref, out, "/E", "/NFL", "/NDL", "/NJH", "/NJS", "/NP"], ok=(0, 1)
                )
            elif variant == "copy-clone":
                start = time.perf_counter()
                shutil.copytree(ref, out, symlinks=True)
                make = round((time.perf_counter() - start) * 1000)
            else:
                flags = []
                make = bench.run(
                    [binary, "ws", "new", name, "--path", out, "--rev", commit, *flags, "--json"], cwd=src
                )
                doc = json.loads(bench.last_stdout)
                method = doc.get("method", "?")
                for stage, ms in doc.get("elapsed_ms", {}).items():
                    stage_out.writerow([round_, variant, stage, ms])
            make_log = bench.last_log
            if variant.startswith("copy"):
                sample_out.writerow([round_, position, variant, make, "-", make, method, make_log, "-"])
                discard()
                continue
            status = bench.run(["git", "-C", out, "status", "--porcelain"])
            if bench.last_stdout.strip():
                sys.exit(f"bench: dirty tree, see {bench.last_log}.stdout")
            status_log = bench.last_log
            bench.run(["git", "-C", out, "rev-parse", "HEAD"])
            if bench.last_stdout.strip() != commit:
                sys.exit("bench: wrong HEAD")
            sample_out.writerow(
                [round_, position, variant, make, status, make + status, method, make_log, status_log]
            )
            samples.flush()
            discard()
    samples.close()
    stages.close()
    if hashlib.sha256(binary.read_bytes()).hexdigest() != digest:
        sys.exit("bench: the binary changed during the run")
    summary = summarize(scratch)
    (scratch / "summary.txt").write_text(summary, encoding="utf-8")
    print(summary)
    (scratch / "SUCCESS").write_text("complete\n")
    print(f"samples and provenance retained: {scratch}")


def summarize(scratch: Path) -> str:
    rows = list(csv.DictReader(open(scratch / "samples.tsv"), delimiter="\t"))
    lines = ["variant method make_median status_median ready_median ready_min ready_max (ms; excludes round 0)"]
    for variant in dict.fromkeys(r["variant"] for r in rows):
        sample = [r for r in rows if r["variant"] == variant and int(r["round"]) > 0]
        if not sample:
            continue

        def med(key):
            if sample[0][key] == "-":
                return "-"
            return statistics.median(int(r[key]) for r in sample)

        ready = [int(r["ready_ms"]) for r in sample]
        methods = ",".join(sorted({r["method"] for r in sample}))
        lines.append(
            f"{variant} {methods} {med('make_ms')} {med('status_ms')} {med('ready_ms')} {min(ready)} {max(ready)}"
        )
    stages = [r for r in csv.DictReader(open(scratch / "stages.tsv"), delimiter="\t") if int(r["round"]) > 0]
    if stages:
        lines.append("")
        lines.append("variant stage median_ms (ckpt's own elapsed_ms; dotted steps nest)")
        for variant in dict.fromkeys(r["variant"] for r in stages):
            for stage in dict.fromkeys(r["stage"] for r in stages if r["variant"] == variant):
                values = [int(r["ms"]) for r in stages if r["variant"] == variant and r["stage"] == stage]
                lines.append(f"{variant} {stage} {statistics.median(values)}")
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    main()
