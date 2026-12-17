#!/usr/bin/env python3
"""The two halves of the hosted Windows test run (.github/workflows/ci.yml).

usage: windows-test-jobs.py <rest|states|check>

`states` runs the test targets named in STATES below: the matrices and tables
that stop a workspace verb at every step and start many processes. `rest` runs
everything else `cargo test --workspace` runs: it asks cargo for every target and
leaves out exactly that list, so a target added later is in it, and none is in
neither. Both, and `check`, fail when a named target does not exist.
"""

import json
import subprocess
import sys

PACKAGE = "checkpoint-cli"
STATES = [
    "ws_new_matrix",
    "ws_new_states",
    "ws_recycle_crash",
    "ws_recycle_states",
    "ws_restore_matrix",
    "ws_restore_states",
    "ws_stale_crash",
]


def test_targets():
    """(package, target) of every integration test of the workspace."""
    asked = ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    out = subprocess.run(asked, stdout=subprocess.PIPE, check=True).stdout
    return [
        (package["name"], target["name"])
        for package in json.loads(out)["packages"]
        for target in package["targets"]
        if "test" in target["kind"]
    ]


def halves(targets):
    """The names that `--test` takes in each job, or why there are none."""
    for name in STATES:
        # `--test` names a target of every package that has it.
        owners = [package for package, target in targets if target == name]
        if owners != [PACKAGE]:
            sys.exit(f"{name} is to be one test target of {PACKAGE}, and is in: {owners}")
    return STATES, sorted({target for _, target in targets} - set(STATES))


def cargo_test(*which):
    command = ["cargo", "test", "--locked", "--workspace", "--no-fail-fast", *which]
    print("+", " ".join(command), flush=True)
    return subprocess.run(command).returncode


def main():
    job = sys.argv[1] if len(sys.argv) == 2 else ""
    if job not in ("rest", "states", "check"):
        sys.exit(__doc__)
    states, rest = halves(test_targets())
    if job == "check":
        print(f"{len(rest)} test targets in `rest`, {len(states)} in `states`")
        return 0
    named = [word for name in (rest if job == "rest" else states) for word in ("--test", name)]
    if job == "states":
        return cargo_test(*named)
    codes = [cargo_test("--lib", "--bins", "--examples", *named), cargo_test("--doc")]
    return next((code for code in codes if code), 0)


if __name__ == "__main__":
    sys.exit(main())
