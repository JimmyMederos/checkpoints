#!/usr/bin/env python3
"""Negative controls: residual labels must not conceal a different failure."""

from copy import deepcopy
import importlib.util
from pathlib import Path
import unittest


spec = importlib.util.spec_from_file_location(
    "labels", Path(__file__).with_name("kill-injection-labels.py")
)
labels = importlib.util.module_from_spec(spec)
spec.loader.exec_module(labels)


class LabelsTest(unittest.TestCase):
    def setUp(self):
        detail = 'openat(AT_FDCWD, "/world/project/.git/refs/heads/agent.lock", O_RDWR|O_CREAT|O_EXCL, 0666) = 3'
        hit = {"process": "root.23", "syscall": "openat", "ordinal": 45,
               "mutation": 2, "fingerprint": "fixture-lock-open", "detail": detail, "pid": 99}
        self.target = dict(hit, mode="caller")
        self.result = {"killed": deepcopy(hit), "positions": [deepcopy(hit)], "code": 1}
        self.message = (
            "FAIL NewFast/Caller/root.23/openat/45/Nothing\n"
            "process=root.23 pid=99 syscall=openat native_ordinal=45 mutation=2\n"
            + detail + "\n" + labels.R8 + "\ninitial ckpt => 1\n"
            "owner action Nothing: completed=true, diagnostic=None\n"
            "ckpt ws new agent --continue => 1\nREFUSED [ws/new-branch-locked]\n"
            "ckpt ws new agent --abandon => 0\n"
            "nothing proves whose it is, so ckpt left it\n"
        )
        self.trace = ('99 execve("/usr/bin/git", ["git", "update-ref", "refs/heads/agent", "'
                      + "a" * 40 + '", ""], []) = 0\n99 +++ killed by SIGKILL +++\n')

    def label(self):
        return labels.classify(self.message, self.target, self.result, self.trace)

    def test_exact_residual(self):
        self.assertEqual(self.label(), "H166/ref-lock")

    def tree_result(self):
        self.target["mode"] = "tree"
        self.result["code"] = -9
        self.message = self.message.replace("/Caller/", "/Tree/").replace("initial ckpt => 1", "initial ckpt => -9")
        self.trace = self.trace.replace("+++ killed by SIGKILL +++", "--- stopped by SIGSTOP ---")

    def test_tree_uses_successful_driver_death_verification(self):
        self.tree_result()
        self.assertEqual(self.label(), "H166/ref-lock")

    def test_tree_error_context_not_exempt(self):
        self.tree_result()
        self.result["error"] = "owned tracees did not die before recovery deadline"
        self.assertIsNone(self.label())

    def test_tree_without_stop_not_exempt(self):
        self.tree_result()
        self.trace = self.trace.replace("stopped by SIGSTOP", "unrelated event")
        self.assertIsNone(self.label())

    def test_tree_without_tracer_termination_not_exempt(self):
        self.tree_result()
        self.result["code"] = 0
        self.assertIsNone(self.label())

    def test_each_additional_rule_remains_unlabelled(self):
        original = self.message
        for rule in range(1, 9):
            with self.subTest(rule=rule):
                self.message = original.replace(labels.R8, labels.R8 + f"\nR{rule} another failure")
                self.assertIsNone(self.label())

    def test_other_action_not_exempt(self):
        self.message = self.message.replace("/Nothing", "/StageEdit")
        self.assertIsNone(self.label())

    def test_other_refusal_not_exempt(self):
        self.message = self.message.replace("ws/new-branch-locked", "ws/new-not-ours")
        self.assertIsNone(self.label())

    def test_failed_abandon_not_exempt(self):
        self.message = self.message.replace("--abandon => 0", "--abandon => 1")
        self.assertIsNone(self.label())

    def test_other_process_not_exempt(self):
        self.trace = self.trace.replace("99 execve", "100 execve")
        self.assertIsNone(self.label())

    def test_wrong_selected_position_not_exempt(self):
        self.result["killed"]["ordinal"] += 1
        self.assertIsNone(self.label())

    def test_no_death_evidence_not_exempt(self):
        self.trace = self.trace.replace("killed by SIGKILL", "exited with 0")
        self.assertIsNone(self.label())

    def test_no_exclusive_ref_lock_not_exempt(self):
        self.result["positions"][0]["detail"] = 'openat("/dev/null", O_RDWR) = 3'
        self.assertIsNone(self.label())

    def test_published_ref_not_exempt(self):
        self.result["positions"].insert(0, {"process": "root.23", "mutation": 1,
            "syscall": "rename", "detail": 'rename("/refs/heads/agent.lock", "/refs/heads/agent") = 0'})
        self.assertIsNone(self.label())

    def test_another_ready_failure_not_exempt(self):
        self.message = self.message.replace(labels.R8, "R8 untouched linked restore finished without attached git")
        self.assertIsNone(self.label())


if __name__ == "__main__":
    unittest.main()
