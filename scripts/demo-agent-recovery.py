#!/usr/bin/env python3
"""Exercise the Linux CLI in a disposable, offline filesystem. Requires bubblewrap."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from time import monotonic


def check(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def allocated(folder):
    return sum(p.stat().st_blocks * 512 for p in folder.rglob("*") if p.is_file())


def demo():
    started = monotonic()
    with tempfile.TemporaryDirectory(prefix="agent demo ") as directory:
        base = Path(directory)
        main, busy, spare = (base / name for name in ("project", "editor", "completed"))

        def run(*args, cwd=main, code=0):
            p = subprocess.run(args, cwd=cwd, capture_output=True, text=True, timeout=30)
            check(p.returncode == code, f"{args} exited {p.returncode}\n{p.stdout}{p.stderr}")
            return p.stdout

        def cli(*args, **options):
            return json.loads(run("/ckpt", "--json", *args, **options))

        def restore(hit):
            args = hit["recovery_argv"]
            check(args[0] == "ckpt", hit)
            cli(*args[1:])
            return base / "ckpt-recovered"

        run("git", "init", "-qb", "main", main, cwd=base)
        (main / "parser.py").write_text("original")
        (main / ".gitignore").write_text("target/\n.env\n")
        run("git", "add", ".")
        run("git", "-c", "user.name=Demo", "-c", "user.email=demo@example.invalid",
            "commit", "-qm", "initial")
        run("git", "update-ref", "refs/remotes/origin/main", "HEAD")
        run("git", "symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main")
        cli("projects", "add", ".")
        for tree in (busy, spare):
            run("git", "worktree", "add", "-qb", tree.name, tree)

        print("1  Register once. Two agents create worktrees with ordinary Git.")
        (busy / "parser.py").write_text("draft in index")
        run("git", "add", "parser.py", cwd=busy)
        (busy / "parser.py").write_text("later draft")
        (spare / ".env").write_text("keep this setting")
        note = spare / "notes.md"
        note.write_text("handoff")
        output = spare / "target"
        output.mkdir()
        (output / "CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
        (output / "objects").write_bytes(b"x" * (16 << 20))

        job = cli("agent", "run", "--allocate", "--", "/ckpt", "action", "run",
                  "--", "sh", "-ec", "printf replacement >parser.py", cwd=busy)
        handoff = cli(*job["handoff_argv"][1:])
        check(handoff["actions"]["linked"] == 1 and handoff["build_claim"] == "released"
              and handoff["workspace"]["released_at"] is None, handoff)
        print("2  One recorded edit. The build reservation ended. The workspace stayed put.")

        def review():
            doc = cli("cleanup", "plan", "--idle", "0s")
            rows = {Path(row["path"]): row for row in doc["worktrees"]}
            check(doc["review"]["default_branch_matches"] == 2 and
                  rows[busy]["selection"] is None and rows[spare]["verdict"] == "handoff_required", doc)
            return rows[spare]["apply_argv"][1:]

        owner = cli("agent", "start", "--task", "review staged changes", cwd=busy)
        state = Path.home() / ".local/state/ckpt"
        before = allocated(base) + allocated(state)
        t = monotonic()
        stale = review()
        elapsed = monotonic() - t
        check(not (main / ".checkpoints").exists(), "preview created a store")
        note.write_text("the last edit")
        check(cli(*stale, code=1)["code"] == "cleanup/changed" and note.exists(), "stale selection")
        print("3  A late edit invalidated the selection. Both drafts survived.")

        result, = cli(*review())["actions"]
        check(result["result"] == "quarantined" and not spare.exists(), result)
        after = allocated(base) + allocated(state)
        saved = allocated(main / ".checkpoints")
        found = cli("find", "notes.md", "--all")
        rescue = next(row for row in found["matches"] if row["source"] == "rescue")
        recovered = restore(rescue)
        check((recovered / note.name).read_text() == "the last edit" and
              (recovered / ".env").read_text() == "keep this setting", "rescue content")
        print("4  Fresh approval removed output. Found and restored an unsaved note and ignored setting.")

        versions = cli("find", "parser.py", "--all")
        original = next(row for row in versions["matches"]
                        if row["source"] == "action" and row["side"] == "before")
        recovered.rename(base / "saved notes")
        check((restore(original) / "parser.py").read_text() == "later draft"
              and (busy / "parser.py").read_text() == "replacement"
              and run("git", "show", ":parser.py", cwd=busy) == "draft in index", "draft mismatch")
        session = owner["session"]["session_id"]
        check(cli("agent", "status", session)["session"]["state"] == "active", "owner lost")
        cli("agent", "finish", session)
        print("5  Recovered the previous edit separately. The live file and Git index are unchanged.")
        print(json.dumps({"fixture_net_bytes_before_restore": before - after,
                          "checkpoint_store_bytes": saved,
                          "private_state_bytes": allocated(state),
                          "review_ms": round(elapsed * 1000),
                          "total_ms": round((monotonic() - started) * 1000)}, indent=2))


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: python3 scripts/demo-agent-recovery.py /path/to/ckpt")
    args = ["bwrap", "--unshare-all", "--new-session", "--die-with-parent", "--clearenv",
            "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "HOME", "/tmp/home",
            "--setenv", "LANG", "C.UTF-8", "--proc", "/proc", "--dev", "/dev",
            "--tmpfs", "/tmp", "--dir", "/tmp/home", "--chdir", "/tmp"]
    for path in ("/usr", "/bin", "/lib", "/lib64"):
        if Path(path).exists():
            args.extend(["--ro-bind", path, path])
    for path, name in ((sys.argv[1], "/ckpt"), (__file__, "/demo.py")):
        args.extend(["--ro-bind", str(Path(path).resolve(strict=True)), name])
    args.extend(["--", "/usr/bin/python3", "-I", "-B", "-c",
                 "import runpy; runpy.run_path('/demo.py')['demo']()"])
    sys.exit(subprocess.run(args, stdin=subprocess.DEVNULL, timeout=180).returncode)


if __name__ == "__main__":
    main()
