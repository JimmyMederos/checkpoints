#!/usr/bin/env python3
"""Rehearse HTTP saves/restart/recovery on an isolated Checkpoints Git snapshot.

No project builds, credentials, original edits or destructive verbs are used.
The retained lab contains snapshots, raw command jobs and independent hashes.
"""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import selectors
import signal
import stat
import subprocess
import sys
import time
from urllib.parse import urlsplit


def manifest(root, exclude=()):
    result = {}
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root)
        if any(rel == Path(name) or Path(name) in rel.parents for name in exclude):
            continue
        mode = path.lstat().st_mode
        if stat.S_ISREG(mode):
            result[str(rel)] = {"mode": stat.S_IMODE(mode), "bytes": path.stat().st_size,
                "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
        elif stat.S_ISLNK(mode):
            result[str(rel)] = {"link": os.readlink(path)}
        elif not stat.S_ISDIR(mode):
            result[str(rel)] = {"special": stat.S_IFMT(mode)}
    return result


def write_json(path, data):
    path.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")


def startup_url(process, timeout):
    deadline = time.monotonic() + timeout
    output = bytearray()
    with selectors.DefaultSelector() as selector:
        selector.register(process.stdout, selectors.EVENT_READ)
        while b"\n" not in output:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not selector.select(remaining):
                raise TimeoutError("reference server did not announce its session before the startup deadline")
            chunk = os.read(process.stdout.fileno(), 512 - len(output))
            if not chunk:
                raise RuntimeError("reference server exited before announcing its session")
            output.extend(chunk)
            if len(output) == 512 and b"\n" not in output:
                raise RuntimeError("reference server startup line exceeds its bound")
    url = urlsplit(output.split(b"\n", 1)[0].decode("ascii"))
    if url.scheme != "http" or url.hostname != "127.0.0.1" or not url.port or not url.path.startswith("/s/"):
        raise RuntimeError("reference server must announce a loopback session URL")
    return url


def stop_owned(process):
    """Stop only the Popen child this Session created; never find PIDs by name."""
    if process.poll() is None:
        process.terminate()
    try:
        return process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)
        raise RuntimeError("reference server needed forced shutdown; inspect its store and stderr")
    finally:
        process.stdout.close()


def git_bytes(argv, env, timeout=60):
    """Bound ordinary Git and its process group; reap the exact owned leader."""
    process = subprocess.Popen(argv, stdout=subprocess.PIPE, env=env, start_new_session=True)
    try:
        try:
            output, _ = process.communicate(timeout=timeout)
        except BaseException:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait(timeout=5)
            raise
        if process.returncode:
            raise subprocess.CalledProcessError(process.returncode, argv, output)
        return output
    finally:
        process.stdout.close()


class Session:
    def __init__(self, args, project, lab, ordinal, startup_timeout=10):
        self.project = project
        self.store = project / ".checkpoints"
        self.lab = lab
        self.ordinal = ordinal
        self.jobs = []
        self.stderr = (lab / f"server-{ordinal}.stderr").open("w")
        self.process = None
        try:
            self.process = subprocess.Popen([sys.executable, str(Path(__file__).with_name("server.py")),
                "--ckpt", str(args.ckpt), "--recover", str(args.recover), "--project", str(project)],
                stdout=subprocess.PIPE, stderr=self.stderr)
            self.url = startup_url(self.process, startup_timeout)
        except BaseException:
            try:
                if self.process is not None:
                    stop_owned(self.process)
            finally:
                self.stderr.close()
            raise

    def request(self, method, suffix, data=None):
        connection = http.client.HTTPConnection(self.url.hostname, self.url.port, timeout=10)
        headers = {"X-Session-Token": self.url.path.split("/")[2], "Origin": f"http://{self.url.netloc}"}
        if data is not None:
            headers["Content-Type"] = "application/json"
        connection.request(method, self.url.path + "api/" + suffix,
            json.dumps(data) if data is not None else None, headers)
        response = connection.getresponse()
        value = json.loads(response.read())
        status = response.status
        connection.close()
        assert status in (200, 202), (status, value)
        return value

    def run(self, action, **fields):
        request = {"action": action, "project": str(self.project), "store": str(self.store), **fields}
        job_id = self.request("POST", "jobs", request)["id"]
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            job = next(row for row in self.request("GET", "jobs")["jobs"] if row["id"] == job_id)
            if job["finished"] is not None:
                self.jobs.append(job)
                write_json(self.lab / f"jobs-{self.ordinal}.json", self.jobs)
                assert job["state"] == "succeeded", job
                return job["result"]
            time.sleep(0.05)
        raise AssertionError(f"{action} did not finish")

    def close(self):
        try:
            assert stop_owned(self.process) == 0
        finally:
            self.stderr.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--revision", required=True)
    parser.add_argument("--lab", type=Path, required=True, help="new retained lab directory")
    parser.add_argument("--ckpt", type=Path, required=True)
    parser.add_argument("--recover", type=Path, required=True)
    args = parser.parse_args()
    for key in ("source", "lab", "ckpt", "recover"):
        setattr(args, key, getattr(args, key).absolute())
    args.lab.mkdir(mode=0o700)
    original, tree, project = (args.lab / name for name in ("original", "agent", "project"))
    env = {**os.environ, "GIT_OPTIONAL_LOCKS": "0", "GIT_TERMINAL_PROMPT": "0"}
    def git(*argv):
        return git_bytes(["git", "-c", "core.hooksPath=/dev/null", *map(str, argv)], env)
    git("clone", "--no-local", "--no-hardlinks", "--no-checkout", args.source, original)
    git("-C", original, "checkout", "--detach", args.revision)
    revision = git("-C", original, "rev-parse", "HEAD").decode().strip()
    original_before = manifest(original)
    write_json(args.lab / "original-before.json", original_before)
    git("clone", "--no-local", "--no-hardlinks", original, tree)
    project.mkdir()
    (project / "README.txt").write_text("Isolated Checkpoints HTTP workflow store\n")
    # Explicit Checkpoints policy; Git-ignored notes remain selected.
    (tree / ".ckptignore").write_text("target/\ninternal/scratch/\n")
    with (tree / ".gitignore").open("a") as output:
        output.write("\n/internal/\n")
    (tree / "internal/scratch").mkdir(parents=True)
    (tree / "internal/scratch/transient.txt").write_text("Explicitly excluded temporary output\n")
    notes = tree / "internal/agent notes.md"
    notes.write_text("Plan: clarify fresh-output recovery; retain the original repository.\n")
    notes.chmod(0o640)
    session = Session(args, project, args.lab, 1)
    try:
        write_json(args.lab / "binaries.json", session.request("GET", "session")["binaries"])
        session.run("initialize")
        session.run("save_project", message="rehearsal seed")
        session.run("adopt", tree=str(tree), workspace="checkpoints-dogfood")
        workspace = session.run("workspaces")["workspaces"][0]["workspace_id"]
        git_after_adopt = manifest(tree / ".git")
        baseline = session.run("save_workspace", workspace=workspace)
        assert session.run("status", tree=str(tree))["saved"]["state"] == "saved"
        # Actual bounded documentation task, plus making an existing shebang tool executable.
        readme = tree / "scripts/reference_gui/README.md"
        with readme.open("a") as output:
            output.write("\nAfter a server restart, reopen the same project and store, inspect status and\n"
                "history, then recover the exact saved checkpoint into a fresh directory.\n")
        (tree / "scripts/reference_gui/server.py").chmod(0o755)
        notes.write_text("Reviewed restart recovery: retain checkpoint IDs and compare the fresh copy.\n")
        assert session.run("status", tree=str(tree))["saved"]["state"] == "unsaved"
        selected = session.run("save_workspace", workspace=workspace)
        assert selected["policy"]["source"] == "tree" and selected["policy"]["patterns"] == 2
        expected = manifest(tree, (".git", ".checkpoint-workspace", "target", "internal/scratch"))
        write_json(args.lab / "expected-selected.json", expected)
        assert session.run("save_workspace", workspace=workspace)["unchanged"]
        # Agent/event pipes are not ordinary source files. Skipped-entry
        # metadata can itself change checkpoint identity; inspect the receipt.
        event_pipe = tree / "internal/agent-events.pipe"
        os.mkfifo(event_pipe, 0o600)
        try:
            skipped = session.run("save_workspace", workspace=workspace)
            assert any(notice["code"] == "files/special-files-skipped" and
                any(row["path"] == "internal/agent-events.pipe" for row in notice["rows"])
                for notice in skipped["notices"]), "special-file skip must be reported"
        finally:
            event_pipe.unlink()
        notes.write_text("Later draft: this must not replace the selected historical note.\n")
        with readme.open("a") as output:
            output.write("\nLater review draft, outside the selected checkpoint.\n")
        latest = session.run("save_workspace", workspace=workspace)
        assert len({baseline["checkpoint_id"], selected["checkpoint_id"], latest["checkpoint_id"]}) == 3
    finally:
        session.close()
    session = Session(args, project, args.lab, 2)
    try:
        assert session.request("GET", "jobs")["jobs"] == []
        assert session.run("status", tree=str(tree))["saved"]["checkpoint"] == latest["checkpoint_id"]
        history = session.run("history", ref=workspace)
        ids = list(dict.fromkeys(save["checkpoint_id"] for save in (baseline, selected, skipped, latest)))
        assert [row["id"] for row in history["entries"]] == list(reversed(ids))
        source_before_recovery = manifest(tree)
        out = args.lab / "recovered-selected"
        receipt = session.run("recover", ref=selected["checkpoint_id"], out=str(out))
        recovered = manifest(out)
        write_json(args.lab / "recovered-selected.json", recovered)
        assert recovered == expected, "independent path/content/mode comparison failed"
        assert receipt["corrupt"] == 0 and receipt["bad"] == []
        assert recovered["internal/agent notes.md"]["mode"] == 0o640
        assert recovered["scripts/reference_gui/server.py"]["mode"] == 0o755
        assert manifest(tree) == source_before_recovery, "recovery mutated the active source"
        assert manifest(tree / ".git") == git_after_adopt, "Git metadata changed after adoption"
        assert manifest(original) == original_before, "isolated original snapshot changed"
        write_json(args.lab / "summary.json", {"source_revision": revision,
            "baseline": baseline["checkpoint_id"], "selected": selected["checkpoint_id"],
            "latest": latest["checkpoint_id"], "recovered_files": len(recovered),
            "special_skip_checkpoint": skipped["checkpoint_id"], "special_skip_reported": True,
            "recovered_bytes": sum(row.get("bytes", 0) for row in recovered.values()),
            "exact_content_modes": True, "source_unchanged": True, "original_unchanged": True,
            "git_unchanged_after_adopt": True, "server_restarted": True})
    finally:
        session.close()
    print(args.lab / "summary.json")


if __name__ == "__main__":
    main()
