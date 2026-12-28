#!/usr/bin/env python3
"""Measure Linux action latency and allocated history bytes on disposable trees.

    python3 scripts/bench-actions.py /path/to/ckpt --scratch /path/on/disk

Each round starts with warm source files and empty private state. Undo and
redo include the exact-path preview and the approved invocation. Timings
exclude fixture creation, correctness checks and disk accounting. No code
from the archived project is run. Requires Git, findmnt and Python 3.10+.
"""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
from statistics import median
import subprocess
import sys
import tarfile
import tempfile
import time

# Pin the public source, independent of the branch and uncommitted work.
REVISION = "66916c2521a76a751335e85694802f0a872a1788"
REPO = Path(__file__).resolve().parents[1]


def run(cwd, env, *cmd):
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True,
                          stdin=subprocess.DEVNULL, timeout=180)
    if proc.returncode:
        raise RuntimeError(f"{cmd} exited {proc.returncode}\n{proc.stdout!r}\n{proc.stderr!r}")
    return proc.stdout


def mixed(root, env):
    files = {
        "build.gradle": "plugins { id 'java' }",
        "pom.xml": "<project/>",
        "src/main/java/example/build/Version.java": "class Version {}",
        "Cargo.toml": '[package]\nname="demo"\nversion="1.0.0"',
        "src/bin/demo.rs": "fn main() {}",
        "App.csproj": '<Project Sdk="Microsoft.NET.Sdk"/>',
        "lib/obj/Item.cs": "class Item {}",
        "pyproject.toml": '[project]\nname="demo"',
        "src/target/entry.py": "answer = 42",
        "package.json": '{"name":"demo"}',
        "web/app.js": "export const version = 1;",
        ".gitignore": ".env\nnode_modules/\n",
        ".env": "DEMO=excluded",
        "node_modules/example/index.js": "export default 1;",
    }
    for name, content in files.items():
        dest = root / name
        dest.parent.mkdir(exist_ok=True, parents=True)
        dest.write_text(content + "\n")
    run(root, env, "git", "init", "-q", "-b", "main")
    run(root, env, "git", "add", ".")
    included = set(files) - {".env", "node_modules/example/index.js"}
    return "src/main/java/example/build/Version.java", "web/app.js", included


def checkpoints(root, env):
    data = run(REPO, env, "git", "--no-replace-objects", "archive", "--format=tar", REVISION)
    names = set()
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:") as archive:
        for item in archive:
            if item.isdir():
                continue
            dest = root / item.name
            if not item.isfile() or ".." in Path(item.name).parts or not dest.is_relative_to(root):
                raise ValueError(f"unexpected archive entry {item.name!r}")
            dest.parent.mkdir(exist_ok=True, parents=True)
            dest.write_bytes(archive.extractfile(item).read())
            dest.chmod(item.mode & 0o777)
            names.add(item.name)
    return "crates/checkpoint-cli/src/lib.rs", "README.md", names


def allocated(folder):
    """Count allocated 512-byte blocks once per inode, including directories."""
    seen = set()
    total = 0
    for path in folder.rglob("*"):
        st = path.lstat()
        key = st.st_dev, st.st_ino
        if key not in seen:
            total += st.st_blocks * 512
            seen.add(key)
    return total


def sample(exe, base, fixture):
    root, state, home = (base / name for name in ("project", "state", "home"))
    for folder in (root, state, home):
        folder.mkdir(mode=0o700)
    env = dict(HOME=str(home), XDG_STATE_HOME=str(state), XDG_CONFIG_HOME=str(home),
               TMPDIR=str(base), PATH="/usr/bin:/bin", LANG="C.UTF-8",
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
               GIT_NO_LAZY_FETCH="1", GIT_ALLOW_PROTOCOL="")
    name, other, expected_files = fixture(root, env)
    original = (root / name).read_bytes()
    modified = original + b"// benchmark edit\n"
    independent = (root / other).read_bytes() + b"later work\n"
    measurements = {}

    def action(verb, *args):
        start = time.perf_counter_ns()
        raw = run(root, env, exe, "action", verb, "--json", *args)
        elapsed = (time.perf_counter_ns() - start) / 1_000_000
        return json.loads(raw), elapsed

    def record(step, ms):
        measurements[step] = {"ms": round(ms, 3), "allocated_bytes": allocated(state)}

    preview, _ = action("preview")
    if preview["blocked"] or allocated(state):
        raise RuntimeError("blocked paths or preview side effects")
    difference = expected_files.symmetric_difference(preview["included"])
    if difference:
        raise RuntimeError(f"unexpected coverage {sorted(difference)}")

    for step, cmd in [
        ("first_noop", ["/bin/true"]),
        ("repeat_noop", ["/bin/true"]),
        ("edit_one", ["/bin/sh", "-ec", 'echo "// benchmark edit" >> "$1"', "bench", name]),
    ]:
        receipt, ms = action("run", "--", *cmd)
        changed = receipt["before"] != receipt["after"]
        if receipt["state"] != "complete" or changed != (step == "edit_one"):
            raise RuntimeError(f"unexpected action result {receipt}")
        record(step, ms)

    if (root / name).read_bytes() != modified:
        raise RuntimeError("the timed command did not make the expected edit")
    (root / other).write_bytes(independent)
    for step, expected in [("undo", original), ("redo", modified)]:
        review, plan_ms = action(step, receipt["id"], "--", name)
        if not review["selection"] or [row["path"] for row in review["rows"]] != [name]:
            raise RuntimeError(f"unexpected selection {review}")
        result, apply_ms = action(step, receipt["id"], "--pick", review["selection"],
                                  "--yes", "--", name)
        if (not result["applied"] or (root / name).read_bytes() != expected
                or (root / other).read_bytes() != independent):
            raise RuntimeError(f"{step} failed the exact-path check")
        record(step, plan_ms + apply_ms)
    return (len(preview["included"]), preview["bytes"]), measurements


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ckpt", type=Path)
    parser.add_argument("--scratch", required=True, type=Path,
                        help="existing directory outside any project, on the disk to measure")
    parser.add_argument("--runs", default=5, type=int)
    args = parser.parse_args()
    if not sys.platform.startswith("linux") or args.runs < 1:
        parser.error("use Linux and a positive run count")
    exe = args.ckpt.resolve(strict=True)
    scratch = args.scratch.resolve(strict=True)
    fs = subprocess.check_output(
        ["findmnt", "-n", "-o", "FSTYPE", "-T", scratch], text=True
    ).strip()
    if fs in {"tmpfs", "ramfs"}:
        parser.error("choose a disk-backed --scratch directory")
    binary = hashlib.sha256(exe.read_bytes()).hexdigest()
    report = {"revision": REVISION, "binary_sha256": binary, "filesystem": fs, "runs": args.runs}
    for fixture in [mixed, checkpoints]:
        samples = []
        for _ in range(args.runs):
            with tempfile.TemporaryDirectory(prefix="ckpt-action-", dir=scratch) as tmp:
                coverage, steps = sample(exe, Path(tmp), fixture)
            samples.append(steps)
        summary = {}
        previous = 0
        for step in steps:
            times = [s[step]["ms"] for s in samples]
            size = median(s[step]["allocated_bytes"] for s in samples)
            summary[step] = {"median_ms": round(median(times), 3), "samples_ms": times,
                             "median_allocated_bytes": size, "growth_bytes": size - previous}
            previous = size
        report[fixture.__name__] = {"files": coverage[0], "bytes": coverage[1], "steps": summary}
    if hashlib.sha256(exe.read_bytes()).hexdigest() != binary:
        raise RuntimeError("benchmark binary changed during measurement")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
