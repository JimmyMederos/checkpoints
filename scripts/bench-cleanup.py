#!/usr/bin/env python3
"""Compare read-only cleanup plans against the same disposable Git worktrees."""
import argparse
import json
import os
from pathlib import Path
import shutil
from statistics import median
import subprocess
import tempfile
import time


def fixture(base, env, count):
    project = base / "project"
    project.mkdir()

    def git(*args):
        subprocess.run(["git", *args], cwd=project, env=env, check=True,
                       stdout=subprocess.DEVNULL)

    git("init", "-q", "-b", "main")
    for n in range(10):
        src = project / f"src{n}"
        src.mkdir()
        for i in range(24):
            (src / f"module{i}").write_bytes(b"unit\n" * 200)
    (project / ".gitignore").write_bytes(b"target/\n")
    git("add", ".")
    git("-c", "user.name=Demo", "-c", "user.email=demo@example.invalid",
        "commit", "-qm", "base")
    git("update-ref", "refs/remotes/origin/main", "HEAD")
    for i in range(count):
        tree = base / f"tree{i}"
        git("worktree", "add", "-q", "--detach", str(tree), "HEAD")
        out = tree / "target"
        out.mkdir()
        (out / "CACHEDIR.TAG").write_bytes(b"Signature: 8a477f597d28d172789f06886806bc55\n")
        (out / "binary").write_bytes(b"A" * 65536)
        if i % 3 == 0:
            (tree / "notes").write_bytes(b"draft")
    return project


def measure(exe, project, env, count):
    start = time.monotonic()
    run = subprocess.run([exe, "cleanup", "plan", ".", "--json", "--idle", "0s"],
                         cwd=project, env=env, stdout=subprocess.PIPE)
    elapsed = time.monotonic() - start
    if run.returncode not in (0, 3):
        raise SystemExit(f"{exe} failed with exit {run.returncode}")
    data = json.loads(run.stdout)
    rows = data["worktrees"]
    if data["action"] != "plan" or len(rows) != count:
        raise SystemExit(f"{exe} did not return the expected inventory")
    # Process visibility depends on the host. Include partial scans, and fail
    # on any changed decision rather than timing different amounts of work.
    signature = [(r["path"], r["verdict"], r["assessment"], r["selection"] is not None,
                  sorted(reason["code"] for reason in r["reasons"]),
                  r["evidence"]["output_bytes"], r["evidence"]["rescue_bytes"])
                 for r in rows]
    return elapsed, (run.returncode, signature)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs="+", metavar="ckpt")
    parser.add_argument("--trees", default=64, type=int)
    parser.add_argument("--runs", default=3, type=int)
    args = parser.parse_args()
    if min(args.trees, args.runs) < 1:
        parser.error("trees and runs must be positive")
    binaries = [str(Path(shutil.which(exe) or exe).resolve(strict=True)) for exe in args.binaries]
    with tempfile.TemporaryDirectory(prefix="ckpt-bench-") as folder:
        env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "CKPT_"))}
        env.update(HOME=folder, XDG_CONFIG_HOME=folder, XDG_STATE_HOME=folder,
                   GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        project = fixture(Path(folder).resolve(), env, args.trees)
        results = [[] for _ in binaries]
        baseline = None
        for turn in range(args.runs):
            order = range(len(binaries))
            for i in (order if turn % 2 == 0 else reversed(order)):
                seconds, signature = measure(binaries[i], project, env, args.trees)
                if baseline is None:
                    baseline = signature
                    print(f"{args.trees} worktrees, preview exit {signature[0]} (3 means partial)")
                elif signature != baseline:
                    raise SystemExit("Decisions, blockers or estimates changed. Timing comparison stopped.")
                results[i].append(seconds)
        for exe, times in zip(binaries, results):
            print(f"{exe}  median {median(times):.3f}s  runs {[round(t, 3) for t in times]}")


if __name__ == "__main__":
    main()
