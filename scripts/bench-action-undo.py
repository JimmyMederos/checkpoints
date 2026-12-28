#!/usr/bin/env python3
"""Run the public oops-agent undo scenarios against an installed Linux ckpt.

    python3 scripts/bench-action-undo.py [--declared-paths] /path/to/ckpt /path/to/oops-agent/bench/undo

Requires bubblewrap, Git and Python 3.10+. Only the isolated child imports
the external harness. Its normal runner grades every scenario. This experiment
blindly approves *every* ready path, including any simultaneous human edits.
Do not use that policy to automate real work.
"""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import subprocess
import sys


class Unsupported(Exception):
    """The CLI declined to start an action before the simulated command."""


def adapter(base, declared_paths):
    class Action(base):
        supports_step = True

        def prepare(self, sb):
            super().prepare(sb)
            self.turns = {}
            self.active = {}
            self.finished = []
            self.undone = []
            self.skipped = Counter()
            self.declared = 0
            self.exports = None

        def action(self, verb, *args):
            proc = self.run(["/ckpt", "action", "--json", verb, *args])
            doc = json.loads(proc.stdout)
            if proc.returncode:
                refusals = {"action/pending", "action/incomplete", "action/not-covered"}
                if verb == "start" and doc["code"] in refusals:
                    raise Unsupported(doc["code"])
                raise RuntimeError(self.log[-1])
            return doc

        def turn_start(self, session, prompt):
            self.latest = session
            self.turns[session] = []

        def pre_tool(self, session, call_id, tool, tool_input):
            args = []
            if declared_paths and tool in ("Edit", "Write") and tool_input.get("file_path"):
                args = ["--path", tool_input["file_path"]]
                self.declared += 1
            action_id = self.action("start", *args)["id"]
            self.active[call_id] = action_id
            self.turns[session].append(action_id)

        def post_tool(self, session, call_id, tool, tool_input):
            action_id = self.active.pop(call_id)
            self.action("finish", action_id)
            self.finished.append(action_id)

        def reverse(self, verb, action_id):
            rows = self.action(verb, action_id)["rows"]
            paths = [r["path"] for r in rows if r["state"] == "ready"]
            self.skipped.update(r["state"] for r in rows if r["state"] != "ready")
            if not paths:
                return False
            token = self.action(verb, action_id, "--", *paths)["selection"]
            if not token:
                raise RuntimeError("the explicit path review did not produce a selection")
            result = self.action(verb, action_id, "--pick", token, "--yes", "--", *paths)
            if not result["applied"]:
                raise RuntimeError("the CLI did not confirm application")
            return True

        def undo(self, step=None):
            turn = self.turns[self.latest]
            for action_id in reversed(turn if step is None else [turn[step - 1]]):
                if self.reverse("undo", action_id):
                    self.undone.append(action_id)

        def redo(self):
            for action_id in reversed(self.undone):
                self.reverse("redo", action_id)

        def stores(self):
            # The upstream grader can search only Git. On demand, index
            # exactly what action recover can extract, in separate disposable
            # directories. Nothing is staged or edited in the tested project.
            if self.exports is None:
                self.exports = []
                for action_id in self.finished:
                    for side in ("before", "after"):
                        dest = self.sb.root / f"recovered-{action_id}-{side}"
                        self.action("recover", action_id, side, "--into", str(dest))
                        self.sb.git("init", "-q", cwd=dest)
                        self.sb.git("add", "-f", "-A", "--", ".", cwd=dest)
                        self.exports.append(dest / ".git")
            return self.exports

    return Action


def benchmark(declared_paths):
    sys.path.insert(0, "/bench")
    import run
    from tools.base import Tool

    action = adapter(Tool, declared_paths)
    refusals = Counter()
    rows = []
    for case in run.sc.SCENARIOS:
        tool = action()
        try:
            row = run.run_scenario(case, lambda: tool)
        except Unsupported as error:
            # Stop at a refused pre-hook. Simulating the operation anyway
            # would charge the tool for changes it refused to protect.
            refusals[str(error)] += 1
            row = dict(id=case.id, category=case.category, title=case.title,
                       result=run.NA, redo=run.REDO_NONE, notes=[str(error)])
        row["declared_calls"] = tool.declared
        row["actions_undone"] = len(tool.undone)
        row["unapplied_rows"] = dict(tool.skipped)
        rows.append(row)

    summary = run.summary(rows)
    summary["start_refusals"] = dict(refusals)
    summary["declared_calls"] = sum(r["declared_calls"] for r in rows)
    summary["undo_removed_work"] = [
        r["id"] for r in rows if any("taken away by the undo" in n for n in r["notes"])
    ]
    summary["agent_change_not_undone"] = [
        r["id"] for r in rows if any("the agent's change was not undone" in n for n in r["notes"])
    ]
    # The upstream redo grade includes no-ops. Count actual reversals as well.
    summary["redo_after_applied_undo"] = dict(Counter(
        r["redo"] for r in rows if r["actions_undone"]
    ))
    files = ("/ckpt", "/adapter.py", "run.py", "harness.py", "scenarios.py", "tools/base.py")
    print(json.dumps({
        "tool": "ckpt action per tool call, blind approval of all ready paths",
        "declared_paths": declared_paths,
        "version": subprocess.check_output(["/ckpt", "--version"], text=True).strip(),
        "git": subprocess.check_output(["git", "--version"], text=True).strip(),
        "python": sys.version.split()[0],
        "sha256": {p: hashlib.sha256((Path("/bench") / p).read_bytes()).hexdigest()
                   for p in files},
        "summary": summary, "scenarios": rows,
    }, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--declared-paths", action="store_true",
                        help="pass the declared Edit or Write file to action start --path")
    parser.add_argument("ckpt", type=Path)
    parser.add_argument("harness", type=Path)
    args = parser.parse_args()
    cmd = ["bwrap", "--unshare-all", "--new-session", "--die-with-parent", "--clearenv",
           "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "HOME", "/tmp",
           "--setenv", "LANG", "C.UTF-8", "--proc", "/proc", "--dev", "/dev",
           "--tmpfs", "/tmp", "--chdir", "/tmp"]
    for path in ("/usr", "/bin", "/lib", "/lib64"):
        if Path(path).exists():
            cmd.extend(["--ro-bind", path, path])
    for path, name in ((args.ckpt, "/ckpt"), (args.harness, "/bench"),
                       (Path(__file__), "/adapter.py")):
        cmd.extend(["--ro-bind", str(path.resolve(strict=True)), name])
    cmd.extend(["--", "/usr/bin/python3", "-I", "-B", "-c",
                f"import runpy; runpy.run_path('/adapter.py')['benchmark']({args.declared_paths})"])
    sys.exit(subprocess.run(cmd, stdin=subprocess.DEVNULL).returncode)


if __name__ == "__main__":
    main()
