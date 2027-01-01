#!/usr/bin/env python3
"""Exercise a trusted Linux release archive offline, in a disposable namespace."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import posixpath
import re
import shutil
import subprocess as sp
import sys
import tarfile
import tempfile


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def check_guides(package, name):
    files = {item.name for item in package if item.isfile()}
    for path in ("README.md", "docs/INTEGRATION.md", "docs/UPGRADING.md", "docs/HAZARDS.md",
                 "docs/CLEANUP-DIAGNOSTICS.md", "docs/INSTALLED-DEPENDENCIES.md",
                 "docs/AGENT-SESSIONS.md", "docs/CLEANUP-PLAN.md", "docs/STORAGE.md", "docs/FIND.md"):
        require(f"{name}/{path}" in files, f"missing guide {path}")
    guides = {path: package.extractfile(path).read().decode("utf-8")
              for path in sorted(files) if path.endswith(".md")}
    headings = {}
    for path, text in guides.items():
        require(text.strip(), f"empty {path}")
        headings[path] = {re.sub(r"[^\w -]", "", title.lower()).replace(" ", "-")
                          for title in re.findall(r"^#{1,6} +(.+)$", text, re.MULTILINE)}
    for path, text in guides.items():
        for link in re.findall(r"\]\(([^\s)]+)\)", text):
            if "://" in link:
                continue
            rel, _, anchor = link.partition("#")
            target = posixpath.normpath(posixpath.join(posixpath.dirname(path), rel)) if rel else path
            require(target.startswith(name + "/") and target in files, f"{path} links to absent {link}")
            if anchor:
                require(anchor in headings.get(target, ()), f"{path} links to absent heading {link}")


def unpack(archive, sums, root):
    name = f"ckpt-{platform.machine()}-unknown-linux-gnu"
    require(archive.name == name + ".tar.gz", f"expected {name}.tar.gz")
    contents = archive.read_bytes()
    sha = hashlib.sha256(contents).hexdigest()
    matches = [line.split()[0] for line in sums.read_text().splitlines()
               if line.split()[1:] == [archive.name]]
    require(matches == [sha], f"missing, ambiguous or incorrect SHA256 for {archive.name}")
    binaries = ("ckpt", "checkpoint-recover", "ckpt-holder-scan")
    with tarfile.open(fileobj=io.BytesIO(contents), mode="r:gz") as package:
        check_guides(package, name)
        for item in (*binaries, "SKILL.md", "skills/checkpoints/SKILL.md",
                     "docs/ACTIONS.md", "docs/ACTION-VALIDATION.md"):
            member = package.getmember(f"{name}/{item}")
            require(member.isfile() and member.size > 0, f"expected a nonempty regular file for {item}")
            dest = root / item
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(package.extractfile(member).read())
            dest.chmod(member.mode & 0o777)
    # A newer build host can silently raise the floor advertised by install.sh,
    # even with weak imports. Check the actual ELF version requirements.
    for binary in binaries:
        info = run(root, "readelf", "--version-info", root / binary).stdout
        versions = [tuple(map(int, v.split("."))) for v in re.findall(r"Name: GLIBC_([0-9.]+)", info)]
        require(versions, f"missing glibc requirements for {binary}")
        newest = max(versions)
        require(newest <= (2, 34), f"{binary} needs glibc {'.'.join(map(str, newest))}, expected at most 2.34")
    return sha


def run(cwd, *args, expect=0, env=None):
    p = sp.run(args, cwd=cwd, env=env, capture_output=True, text=True, timeout=90)
    require(p.returncode == expect,
            f"{args} in {cwd} exited {p.returncode}, expected {expect}\n{p.stdout}{p.stderr}")
    return p


def fixture(root):
    main, draft, spare = (root / name for name in ("main", "draft", "spare"))
    run(root, "git", "init", "-qb", "main", main)
    (main / "Cargo.toml").write_text('[package]\nname="checkdemo"\nversion="0.1.0"\nedition="2021"\n')
    (main / ".gitignore").write_text("Cargo.lock\ntarget/\n.env\n.venv/\nnode_modules/\n")
    (main / "package.json").write_text('{"private":true}\n')
    (main / "tracked").write_text("base")
    (main / "src").mkdir()
    (main / "src/lib.rs").write_text("#[test] fn from_a() { assert_eq!(2+2,4); }\n")
    run(main, "git", "add", ".")
    run(main, "git", "-c", "user.name=Demo", "-c", "user.email=demo@example.org", "commit", "-qm", "base")
    run(main, "git", "update-ref", "refs/remotes/origin/main", "HEAD")
    run(main, "git", "symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main")
    for tree in (draft, spare):
        run(main, "git", "worktree", "add", "-qb", tree.name, tree)

    # Same package, different tests. Both sources predate the first build.
    # Sharing the target can make Cargo report success by running from_a in B.
    (draft / "src/lib.rs").write_text("#[test] fn from_b() { assert_eq!(2+2,5); }\n")
    (draft / "tracked").write_text("index version")
    run(draft, "git", "add", "tracked")
    (draft / "tracked").write_text("later edit")
    (spare / ".env").write_text("ignored settings")
    (spare / "handoff").write_text("draft note")
    target = spare / "target"
    target.mkdir()
    (target / "CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
    (target / "output").write_bytes(b"x" * (8 << 20))
    return main, draft, spare


def check_actions(root, main, draft, cli):
    """Exercise the packaged command from a linked checkout with a staged draft."""
    def action(*args, refusal=None):
        return cli("action", *args, cwd=draft, refusal=refusal)

    (main / ".ckptignore").write_bytes(b"\xef\xbb\xbf/private-note\n")
    (draft / "private-note").write_text("excluded by the main checkout")
    (draft / ".env").write_text("excluded by action capture")
    tracked = draft / "tracked"
    index = Path(run(draft, "git", "rev-parse", "--path-format=absolute", "--git-path", "index").stdout.strip())
    staged = digest(index)
    preview = action("preview")
    require(preview["source"] == "primary" and not preview["blocked"]
            and "tracked" in preview["included"]
            and not {"private-note", ".env"}.intersection(preview["included"]), preview)

    receipt = action("run", "--", "sh", "-ec", "printf replacement > tracked")
    require(receipt["state"] == "complete" and tracked.read_text() == "replacement", receipt)
    key = receipt["id"]
    later = draft / "later.py"
    later.write_text("independent work")
    review = action("undo", key, "--", "tracked")
    require(review["selection"] and not review["applied"], review)
    tracked.write_text("newer draft")
    action("undo", key, "--pick", review["selection"], "--yes", "--", "tracked", refusal="action/changed")
    require(tracked.read_text() == "newer draft", "stale undo approval changed a newer draft")

    recovered = root / "recovered draft"
    action("recover", key, "before", "--into", recovered)
    require((recovered / "tracked").read_text() == "later edit"
            and not any((recovered / p).exists() for p in ("private-note", ".env", ".git", "later.py"))
            and tracked.read_text() == "newer draft", "separate recovery changed the live tree or coverage")

    # Put back the captured bytes before previewing a fresh, exact selection.
    tracked.write_text("replacement")
    for direction, expected in (("undo", "later edit"), ("redo", "replacement")):
        review = action(direction, key, "--", "tracked")
        require(review["selection"] and not review["applied"], review)
        result = action(direction, key, "--pick", review["selection"], "--yes", "--", "tracked")
        require(result["applied"] and tracked.read_text() == expected
                and later.read_text() == "independent work" and digest(index) == staged,
                f"{direction} failed to preserve the draft, later work or Git index")


def check_mixed(root, main, cli):
    py, js, local, clean = (root / name for name in ("python", "node", "local", "clean"))
    for tree in (py, js, local, clean):
        run(main, "git", "worktree", "add", "-qb", tree.name, tree)

    # Install working dependencies without network access. Both native
    # code and WebAssembly meet the explicit archive reviewer's size floor.
    venv = py / ".venv"
    run(py, sys.executable, "-m", "venv", "--without-pip", venv)
    package = next(venv.glob("lib/python*/site-packages")) / "demo_native"
    package.mkdir()
    native = package / "demo.so"
    source = root / "demo.c"
    source.write_text("int answer(void) { return 42; }\n")
    run(py, "cc", "-fPIC", "-shared", source, "-o", native)
    with native.open("ab") as f:
        f.write(bytes(1 << 20))
    (package / "__init__.py").write_text(
        "import ctypes, pathlib\nanswer = ctypes.CDLL(str(pathlib.Path(__file__).with_name('demo.so'))).answer()\n")
    dependency = js / "node_modules/demo"
    dependency.mkdir(parents=True)
    wasm = dependency / "data.wasm"
    # Valid custom section of length 2**20, with a three-byte name.
    wasm.write_bytes(b"\0asm\x01\0\0\0\0\x80\x80\x40\x03tag" + bytes((1 << 20) - 4))
    (dependency / "index.js").write_text(
        "const m = new WebAssembly.Module(require('fs').readFileSync(__dirname + '/data.wasm'));\n"
        "module.exports = WebAssembly.Module.customSections(m, 'tag')[0].byteLength;\n")

    def imports():
        run(py, venv / "bin/python", "-IB", "-c", "import demo_native; assert demo_native.answer == 42")
        run(js, "node", "-e", "require('assert').strictEqual(require('demo'), 1048572)")

    imports()
    (local / "tracked").write_text("unpushed")
    run(local, "git", "-c", "user.name=Demo", "-c", "user.email=demo@example.org",
        "commit", "-qam", "unpublished change")
    head = run(local, "git", "rev-parse", "HEAD").stdout
    target = local / "target"
    target.mkdir()
    (target / "CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
    artifact = target / "tool"
    artifact.write_bytes(Path("/usr/bin/true").read_bytes() + bytes(2 << 20))
    artifact.chmod(0o755)
    original = digest(artifact)
    expert = cli("cleanup", "--archive-output", "--idle", "0s")
    offered = {Path(w["path"]) / f for w in expert["worktrees"] for f in w["evidence"]["archive_files"]}
    require({native, wasm, artifact} <= offered, f"invalid dependency fixtures {offered}")

    review = cli("cleanup", "review", "--idle", "0s")
    require({Path(w["path"]) for w in review["worktrees"] if w["in_batch"]} == {clean}, review)
    require(cli("cleanup", "space", "--idle", "0s")["batch"]["count"] == 1, "different space estimate")
    recommend = ("cleanup", "recommend", "--idle", "0s")
    proposal = cli(*recommend)
    rows = {Path(row["path"]): row for row in proposal["actions"]}
    require(set(rows) == {local, clean} and rows[local]["action"] == "archive_output"
            and rows[clean]["action"] == "quarantine", proposal)
    subset = cli(*recommend, "--drive", local, "--only", rows[local]["selection"], "--estimate")
    require([r["path"] for r in subset["actions"]] == [str(local)], subset)
    volume, = subset["filesystems"]
    require(volume["device"] == local.stat().st_dev and volume["estimated_net_now_bytes"] > 0
            and volume["temporary_budget_bytes"] >= volume["archive_write_bytes"] > 0
            and volume["after_purge_additional_bytes"] == 0 and digest(artifact) == original, subset)
    result, = cli(*subset["apply_argv"][1:])["actions"]
    require(result["result"] == "output_archived" and not artifact.exists() and clean.is_dir()
            and run(local, "git", "rev-parse", "HEAD").stdout == head
            and (local / "tracked").read_text() == "unpushed", result)
    imports()
    restored = root / "recovered tool"
    cli(*result["recovery_argv"][1:-1], restored)
    require(digest(restored / "target/tool") == original, "selected artifact did not round-trip")

    note = clean / "handoff.md"
    note.write_text("untracked draft")
    require(note.name in cli("action", "preview", cwd=clean)["included"], "missing draft before capture")
    session = cli("agent", "run", "--record", "--", "rm", note.name, cwd=clean)
    handoff = cli(*session["handoff_argv"][1:], "--path", note.name, cwd=clean)
    hit = handoff["file_coverage"]
    require(handoff["actions"]["linked"] == 1 and hit["state"] == "verified" and not note.exists(), handoff)
    destination = root / "one note"
    cli(*hit["preview_argv"][1:], "--into", destination)
    require((destination / note.name).read_text() == "untracked draft" and not note.exists(),
            "recorded draft recovery failed")


def check(root, archive, sums):
    sha = unpack(archive, sums, root)
    ckpt = root / "ckpt"
    version = json.loads(run(root, ckpt, "--version", "--json").stdout)
    require(version["os"] == "linux" and version["arch"] == platform.machine(), version)
    required = {"action.run", "agent.handoff.path", "agent.run.record", "builds.plan", "cleanup.review",
                "cleanup.recommend", "cleanup.recommend.drive", "cleanup.recommend.estimate",
                "cleanup.recommend.only", "cleanup.space", "find.pick"}
    require(required <= set(version["features"]), version)
    guide = run(root, ckpt, "agent").stdout.encode()
    require(guide and guide == (root / "SKILL.md").read_bytes()
            == (root / "skills/checkpoints/SKILL.md").read_bytes(), "agent guide mismatch")
    main, draft, spare = fixture(root)

    def cli(*args, cwd=main, refusal=None, env=None):
        p = run(cwd, ckpt, args[0], "--json", *args[1:], expect=int(bool(refusal)), env=env)
        doc = json.loads(p.stdout)
        if refusal:
            require(doc["code"] == refusal, f"expected {refusal}, got {doc}")
        return doc

    def plan():
        doc = cli("cleanup", "plan", ".", "--idle", "0s")
        require(not doc["incomplete"] and not doc["projects"][0]["errors"], doc)
        rows = {Path(r["path"]): r for r in doc["worktrees"]}
        require(not rows[draft]["selection"] and any(
            r["code"] == "ws/reclaim-staged" for r in rows[draft]["reasons"]), rows[draft])
        return rows[spare]

    preview = plan()
    require(preview["verdict"] == "handoff_required" and preview["selection"]
            and not (main / ".checkpoints").exists(), preview)
    require(not cli("projects", "list")["projects"], "preview registered a project")

    cargo = ("cargo", "test", "--lib", "--offline")
    runner = (ckpt, "agent", "run", "--json", "--allocate")

    def tested(p, name, status):
        doc = json.loads(p.stdout)
        outcome = "FAILED" if status else "ok"
        require(p.returncode == doc["exit_code"] == status and not doc["release_pending"]
                and doc["session"]["state"] == "finished" and f"test {name} ... {outcome}" in p.stderr,
                f"expected {name} with exit {status}\n{p.stdout}{p.stderr}")
        return Path(doc["session"]["target"])

    first = run(main, *runner, "--register", "--", *cargo)
    target = tested(first, "from_a", 0)
    warm = run(main, *runner, "--", *cargo)
    require(tested(warm, "from_a", 0) == target and json.loads(warm.stdout)["target_source"] == "reused",
            "same checkout lost its warm target")
    for args, env in [(("--target", target), None), ((), dict(os.environ, CARGO_TARGET_DIR=str(target)))]:
        cli("agent", "run", *args, "--", *cargo, cwd=draft, env=env, refusal="builds/checkout-mismatch")

    # Keep a real foreground job open until the second checkout has finished.
    hold = 'echo "$CARGO_TARGET_DIR"; read -r go; exec "$@"'
    with sp.Popen([*runner, "--", "sh", "-ec", hold, "job", *cargo], cwd=spare,
                  stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.PIPE, text=True) as job:
        try:
            active = Path(job.stderr.readline().strip())
            require(active.is_absolute() and active != target, f"unexpected active target {active}")
            blocked = plan()
            require(not blocked["selection"] and any(
                r["code"] == "cleanup/claimed" for r in blocked["reasons"]), blocked)
            cli("agent", "run", "--", "touch", "launched", cwd=spare, refusal="agent/busy")
            require(not (spare / "launched").exists(), "competing child launched")
            cli("builds", "plan", active, "--idle", "0s", refusal="builds/claimed")
            failed = run(draft, *runner, "--", *cargo, expect=101)
            other = tested(failed, "from_b", 101)
            require(other not in (target, active), "worktrees shared a target")
        finally:
            out, err = job.communicate("go\n", timeout=90)
        require(tested(sp.CompletedProcess(job.args, job.returncode, out, err), "from_a", 0) == active,
                "active reservation changed")

    def apply(row, refusal=None):
        require(row["verdict"] == "handoff_required" and row["selection"], row)
        return cli("cleanup", "apply", row["selection"], "--idle", "0s", "--handoff", "--yes",
                   refusal=refusal)

    stale = plan()
    (spare / "handoff").write_text("last-minute edit")
    apply(stale, "cleanup/changed")
    require((spare / "target/output").is_file(), "stale approval removed output")
    action, = apply(plan())["actions"]
    require(action["result"] == "quarantined" and action["receipt"]["objects_verified"] > 0
            and not spare.exists(), action)
    back = action["move_back_argv"]
    require(back[:3] == ["ckpt", "ws", "reclaim"] and "--move-back" in back, back)
    cli(*back[1:])
    require((spare / ".env").read_text() == "ignored settings"
            and (spare / "handoff").read_text() == "last-minute edit"
            and not (spare / "target").exists()
            and run(spare, "git", "branch", "--show-current").stdout.strip() == "spare",
            "worktree recovery mismatch")

    build = cli("builds", "plan", target, "--idle", "0s")
    hashes = {f["source"]: digest(target / f["source"]) for f in build["files"]}
    require(hashes and build["selection"] and Path(build["target"]) == target, build)
    before = sum((target / f).stat().st_blocks * 512 for f in hashes)
    applied = cli("builds", "apply", target, build["selection"], "--idle", "0s", "--yes")
    saved = applied["allocation_reduction_bytes"]
    output = applied["archive"]
    after = sum((Path(output["directory"]) / f["gzip"]).stat().st_blocks * 512 for f in output["files"])
    require(saved == before - after > 0 and len(output["files"]) == len(hashes), applied)
    dest = root / "recovered"
    cli("cleanup", "recover", output["directory"], dest)
    for f in output["files"]:
        original = f["external_source"]
        require(not (target / original).exists() and digest(dest / f["source"]) == hashes.pop(original),
                f"archive recovery mismatch for {original}")
    require(not hashes and (draft / "tracked").read_text() == "later edit"
            and run(draft, "git", "show", ":tracked").stdout == "index version"
            and "from_b" in (draft / "src/lib.rs").read_text(), "unfinished work changed")
    check_mixed(root, main, cli)
    check_actions(root, main, draft, cli)
    print(json.dumps({
        **version,
        "archive_sha256": sha,
        "result": "pass",
        "action_recovery": "pass",
        "mixed_cleanup": "pass",
        "dependency_imports": ["python", "node"],
        "cargo_failure_exit": failed.returncode,
        "distinct_targets": len({target, active, other}),
        "recovered_executables": len(output["files"]),
        "allocation_reduction_bytes": saved,
    }, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--sums", type=Path, help="default: SHA256SUMS beside archive")
    parser.add_argument("--inside", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    archive = args.archive.resolve()
    sums = (args.sums or archive.with_name("SHA256SUMS")).resolve()
    if args.inside:
        tmp = Path.cwd()
        require(tmp.parent == Path("/tmp") and tmp.is_mount() and tmp == Path(os.environ["HOME"])
                and tmp == Path(os.environ["TMPDIR"]), "expected a disposable mount")
        with tempfile.TemporaryDirectory(prefix="release test ", dir=tmp) as scratch:
            check(Path(scratch), archive, sums)
        return

    # Use the actual toolchain, without rustup proxies, host Cargo config,
    # project registration, inherited agent variables or a privileged scanner.
    cargo = (sp.check_output(["rustup", "which", "cargo"], text=True).strip()
             if shutil.which("rustup") else shutil.which("cargo"))
    require(cargo, "Cargo is required")
    node = shutil.which("node")
    require(node, "Node.js is required")
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        env = dict(PATH=f"{Path(cargo).parent}:/usr/bin:/bin:{Path(node).parent}", HOME=tmp, TMPDIR=tmp,
                   LC_ALL="C", GIT_CONFIG_NOSYSTEM="1", CARGO_NET_OFFLINE="true")
        result = sp.run(["bwrap", "--die-with-parent", "--unshare-pid", "--unshare-net",
                         "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev",
                         "--tmpfs", tmp, "--chdir", tmp, sys.executable, "-I", Path(__file__).resolve(),
                         archive, "--sums", sums, "--inside"], env=env, timeout=240)
        sys.exit(result.returncode)


if __name__ == "__main__":
    main()
