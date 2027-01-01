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
        check(job["actions"]["linked"] == 1 and job["cleanup_review"]["state"] == "preserve"
              and "modified" in job["cleanup_review"]["outstanding"], job)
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
        check(cli(*rescue["preview_argv"][1:])["text"] == "the last edit", rescue)
        recovered = restore(rescue)
        check((recovered / note.name).read_text() == "the last edit" and
              (recovered / ".env").read_text() == "keep this setting", "rescue content")
        print("4  Fresh approval removed output. Found and restored an unsaved note and ignored setting.")

        versions = cli("find", "parser.py", "--all")
        original = next(row for row in versions["matches"]
                        if row["source"] == "action" and row["side"] == "before")
        current = next(row for row in versions["matches"]
                       if row["source"] == "action" and row["side"] == "after")
        one = original["preview_argv"][1:]
        check(not cli(*one, "--against", current["pick"])["equal"], "draft diff missing")
        dest = base / "only one"
        cli(*one, "--into", dest)
        check(list(dest.iterdir()) == [dest / "parser.py"]
              and (dest / "parser.py").read_text() == "later draft", "single-file recovery")
        cli(*one, "--into", dest, code=1)
        check((dest / "parser.py").read_text() == "later draft", "existing recovery replaced")
        recovered.rename(base / "saved notes")
        check((restore(original) / "parser.py").read_text() == "later draft"
              and (busy / "parser.py").read_text() == "replacement"
              and run("git", "show", ":parser.py", cwd=busy) == "draft in index", "draft mismatch")
        session = owner["session"]["session_id"]
        check(cli("agent", "status", session)["session"]["state"] == "active", "owner lost")
        cli("agent", "finish", session)
        print("5  Recovered the previous edit separately. The live file and Git index are unchanged.")
        # Two clean handoffs and a seemingly identical checkout with one
        # ignored setting. Review membership and costs against the same plan.
        clean = [base / "trial one", base / "trial two"]
        extra = base / "trial three"
        for tree in [*clean, extra]:
            run("git", "worktree", "add", "--detach", tree, "HEAD")
        (extra / ".env").write_text("private")
        report = cli("cleanup", "review", "--idle", "0s")
        proposed = report["batch"]
        check(proposed["count"] == proposed["handoffs"] == 2 and
              {Path(r["path"]) for r in report["worktrees"] if r["in_batch"]} == set(clean), report)
        detail = next(r for r in report["worktrees"] if Path(r["path"]) == extra)
        check({"kind": "ignored", "path": ".env"} in detail["local"]["paths"], detail)
        plan = cli("cleanup", "plan", "--idle", "0s")
        mixed = cli("cleanup", "recommend", "--idle", "0s", "--estimate")
        check(plan["batch"] == proposed and
              {a["selection"] for a in mixed["actions"] if a["action"] == "quarantine"}
              == set(proposed["selections"]), (plan["batch"], proposed, mixed))
        costs = cli("cleanup", "space", "--idle", "0s")
        check(costs["batch"]["count"] == 2 and sum(v["batch"]["rescue_cost_logical_bytes"]
              for v in costs["filesystems"]) == proposed["rescue_logical_bytes"], costs)
        # Both clean copies have identical contents already saved with the spare.
        dedup = costs["filesystems"][0]["batch"]["dedup"]
        check(dedup["status"] == "complete" and dedup["incremental_payload_bytes"] == 0
              and dedup["reused_in_batch_bytes"] == dedup["reused_from_store_bytes"]
              == proposed["rescue_logical_bytes"] // 2 > 0, costs)
        check(mixed["filesystems"][0]["incremental_rescue_bytes"]
              == dedup["incremental_payload_bytes"], mixed)
        apply = ("cleanup", "apply", *proposed["selections"], "--idle", "0s", "--yes")
        check(cli(*apply, code=1)["code"] == "cleanup/handoff-required", "owner bypass")
        late = clean[1] / "draft"
        late.write_text("don't move")
        check(cli(*apply, "--handoff", code=1)["code"] == "cleanup/changed"
              and all(t.exists() for t in clean), "stale batch wrote before refusal")
        fresh = cli("cleanup", "review", "--idle", "0s")["batch"]
        check(fresh["count"] == 1, fresh)
        print("6  Checked shared storage costs and refused a stale batch before moving either tree.")

        # Keep an unpushed commit. Only its individual build artifact can move.
        local = clean[1]
        run("git", "add", late.name, cwd=local)
        run("git", "-c", "user.name=Demo", "-c", "user.email=demo@example.invalid",
            "commit", "-qm", "local work", cwd=local)
        head = run("git", "rev-parse", "HEAD", cwd=local)
        artifact = local / "target/tool"
        artifact.parent.mkdir()
        (artifact.parent / "CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
        binary = Path("/usr/bin/true").read_bytes() + b"x" * (2 << 20)
        artifact.write_bytes(binary)
        artifact.chmod(0o755)
        recommend = ("cleanup", "recommend", "--idle", "0s")
        mixed = cli(*recommend)
        check({Path(r["path"]): r["action"] for r in mixed["actions"]}
              == {clean[0]: "quarantine", local: "archive_output"}, mixed)
        binary = binary[:-1] + b"y"
        artifact.write_bytes(binary)
        check(cli(*mixed["apply_argv"][1:], code=1)["code"] == "cleanup/changed" and
              artifact.read_bytes() == binary and clean[0].exists(), "stale recommendation wrote")
        current = cli(*recommend)
        check(current["pick"] != mixed["pick"], "changed artifact kept approval")
        actions = cli(*current["apply_argv"][1:])["actions"]
        done, = [r for r in actions if r["result"] == "quarantined"]
        archive, = [r for r in actions if r["result"] == "output_archived"]
        check(not artifact.exists() and run("git", "rev-parse", "HEAD", cwd=local) == head, archive)
        dest = base / "recovered build"
        cli(*archive["recovery_argv"][1:-1], dest)
        check((dest / "target/tool").read_bytes() == binary, "artifact recovery mismatch")
        check(done["result"] == "quarantined" and not clean[0].exists()
              and late.read_text() == "don't move" and (extra / ".env").read_text() == "private", done)
        cli(*done["move_back_argv"][1:])
        check((clean[0] / "parser.py").read_text() == "original", "move back failed")
        print("7  Recovered a build and moved a worktree back. Local work and ignored settings survived.")
        # The artifact lives on another device, its private copy goes to HOME.
        far = Path("/second/other")
        run("git", "worktree", "add", "-q", "--detach", far)
        distant = far / "target/tool"
        distant.parent.mkdir()
        (distant.parent / "CACHEDIR.TAG").write_bytes((artifact.parent / "CACHEDIR.TAG").read_bytes())
        distant.write_bytes(binary)
        distant.chmod(0o755)
        artifact.write_bytes(binary)
        here = cli(*recommend, "--drive", "/tmp", "--estimate")
        check(Path(here["actions"][0]["path"]) == local and
              all(Path(a["path"]) != far for a in here["actions"]), here)
        there = cli(*recommend, "--drive", "/second", "--estimate")
        moved, = there["actions"]
        src, dest = far.stat().st_dev, base.stat().st_dev
        costs = {row["device"]: row for row in there["filesystems"]}
        check(src != dest and Path(moved["path"]) == far and
              costs[src]["estimated_net_now_bytes"] == distant.stat().st_blocks * 512 and
              costs[dest]["estimated_net_now_bytes"] == -moved["estimated_archive_bytes"] and
              costs[dest]["temporary_budget_bytes"] > 0, there)
        check(artifact.read_bytes() == distant.read_bytes() == binary, "pricing modified an artifact")
        remote, = cli(*there["apply_argv"][1:])["actions"]
        check(remote["result"] == "output_archived" and not distant.exists()
              and artifact.read_bytes() == binary, remote)
        restored = base / "second drive recovery"
        cli(*remote["recovery_argv"][1:-1], restored)
        check((restored / "target/tool").read_bytes() == binary, "cross-device recovery mismatch")
        print("8  Recovered the second drive's archive and left the home drive's build alone.")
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
            "--tmpfs", "/tmp", "--tmpfs", "/second", "--dir", "/tmp/home", "--chdir", "/tmp"]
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
