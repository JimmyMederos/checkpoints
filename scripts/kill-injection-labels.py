#!/usr/bin/env python3
"""Annotate retained campaign failures without changing the oracle or its exit.

Usage: python3 scripts/kill-injection-labels.py ARTIFACT_DIRECTORY
The directory must contain the completed campaign's summary.txt. JSON goes to
stdout; exit 1 still means raw failures, even when all are labelled H166.

Only the observed H166 branch-ref-lock outcome is labelled. Nothing/StageEdit/
Commit/DeleteTree do not identify H165 private edits or H162 marker removal, so
those cannot be inferred from a refusal string. Unknown cases stay unlabelled.
This is evidence classification, not a new proof of private-file preservation:
it uses the existing oracle's checks and does not claim it took new snapshots.
"""

import argparse
import json
from pathlib import Path
import re


R8 = "R8 untouched run did not become ready (state creating)"


def classify(message, target, result, trace):
    """Fail closed: every predicate is required; every raw rule is retained."""
    if "error" in result or "skip" in result:
        return None
    lines = message.splitlines()
    if len(lines) < 5 or not re.fullmatch(
        r"FAIL New(?:Fast|Slow)/(?:Caller|Tree)/root(?:\.\d+)+/"
        r"(?:openat|write)/\d+/Nothing", lines[0]
    ):
        return None
    try:
        rules = lines[3:next(i for i, line in enumerate(lines) if line.startswith("initial ckpt => "))]
    except StopIteration:
        return None
    if rules != [R8]:
        return None
    killed = result.get("killed")
    if not isinstance(killed, dict):
        return None
    for key in ("process", "syscall", "ordinal", "mutation", "fingerprint"):
        if key not in target or target[key] != killed.get(key):
            return None
    key = f"{killed['process']}/{killed['syscall']}/{killed['ordinal']}"
    if f"/{key}/Nothing" not in lines[0] or lines[2] != killed.get("detail"):
        return None
    mode = "Caller" if target.get("mode") == "caller" else "Tree" if target.get("mode") == "tree" else None
    if mode is None or f"/{mode}/" not in lines[0]:
        return None
    required = (
        "owner action Nothing: completed=true, diagnostic=None",
        "ckpt ws new agent --continue => 1\nREFUSED [ws/new-branch-locked]",
        "ckpt ws new agent --abandon => 0\n",
        "nothing proves whose it is, so ckpt left it",
    )
    if not all(text in message for text in required):
        return None
    pid = killed.get("pid")
    own_trace = [line for line in trace.splitlines() if line.startswith(f"{pid} ")]
    # Establish the actual selected child's command, not just a product message.
    execs = [line for line in own_trace if "execve(" in line]
    if not any(re.search(r'"update-ref", "refs/heads/agent", "[0-9a-f]{40,64}", ""\]', line) for line in execs):
        return None
    if mode == "Caller":
        if result.get("code") != 1 or not any(
            "+++ killed by SIGKILL +++" in line for line in own_trace
        ):
            return None
    else:
        # Tree mode terminates strace itself, so no final death line is
        # expected. A successful top-level driver result is emitted only
        # AFTER wait_deaths verifies pidfd death and the private session.
        # Error/timeout context containing a proposed hit is not that result.
        if result.get("code") != -9 or "initial ckpt => -9\n" not in message:
            return None
        if not any("--- stopped by SIGSTOP ---" in line for line in own_trace):
            return None
    # The interruption must be on ref-lock/reflog work, before ref publication.
    detail = killed["detail"]
    if not any(path in detail for path in (
        "/refs/heads/agent.lock", "/logs/refs/heads/agent"
    )):
        return None
    prior = [p for p in result.get("positions", [])
             if p.get("process") == killed["process"]
             and p.get("mutation", 0) <= killed["mutation"]]
    if not any(p.get("syscall") == "openat" and
               "/refs/heads/agent.lock" in p.get("detail", "") and
               "O_CREAT|O_EXCL" in p.get("detail", "") and
               "= -1" not in p["detail"] for p in prior):
        return None
    if any(p.get("syscall", "").startswith("rename") and
           "/refs/heads/agent.lock" in p.get("detail", "") for p in prior):
        return None
    return "H166/ref-lock"


def report(root):
    summary = (root / "summary.txt").read_text().strip()
    match = re.fullmatch(
        r"KILL-RESULT full=(true|false) killed=(\d+) checked=(\d+) "
        r"actions_completed=(\d+) action_not_applicable=(\d+) failures=(\d+) elapsed_ms=(\d+)", summary
    )
    if not match:
        raise ValueError("missing or malformed completed campaign summary")
    rows = []
    for path in sorted(root.glob("*/failure.txt")):
        message = path.read_text()
        try:
            label = classify(message, json.loads(path.with_name("target.json").read_text()),
                             json.loads(path.with_name("result.json").read_text()),
                             path.with_name("strace").read_text())
            error = None
        except (OSError, ValueError, KeyError, TypeError) as exc:
            label, error = None, str(exc)
        rows.append({"cell": message.splitlines()[0], "label": label,
                     "failure": str(path), "evidence_error": error})
    raw = int(match[6])
    if len(rows) > raw:
        raise ValueError("failure files exceed campaign total; wrong or mixed artifact directory")
    accepted = sum(row["label"] is not None for row in rows)
    return {"raw_summary": summary, "raw_failures": raw,
            "labelled_h166": accepted, "unlabelled_failures": raw - accepted,
            "failures_without_cell_artifact": raw - len(rows), "cells": rows}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifacts", type=Path)
    args = parser.parse_args()
    try:
        result = report(args.artifacts)
    except (OSError, ValueError) as exc:
        parser.exit(2, f"cannot classify: {exc}\n")
    print(json.dumps(result, indent=2))
    return 1 if result["raw_failures"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
