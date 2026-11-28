#!/usr/bin/env python3
"""Terminal strace decoding regression; no live processes or product seams."""

import importlib.util
from pathlib import Path
from types import SimpleNamespace
import unittest

spec = importlib.util.spec_from_file_location(
    "driver", Path(__file__).with_name("kill-injection-driver.py"))
driver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(driver)

# Relevant root/waiter events copied from the retained CI trace. Interleaved
# unrelated Git events are omitted. The controller aborted at ???(, so the
# retained trace contains NO exit for 1527981. Do not invent that evidence.
TRACE = """1527981 wait4(1527983 <unfinished ...>
1527981 <... wait4 resumed>, [{WIFEXITED(s) && WEXITSTATUS(s) == 0}], WNOHANG, NULL) = 1527983
1527977 exit_group(1 <unfinished ...>
1527981 ???( <unfinished ...>
1527977 <... exit_group resumed>)       = ?
1527991 +++ exited with 1 +++
1527989 +++ exited with 1 +++
1527980 +++ exited with 1 +++"""
ROOT, WAITER = 1527977, 1527981


def controller():
    target = {"mode": "caller", "process": "root.3", "syscall": "openat",
              "ordinal": 35, "mutation": 1, "fingerprint": "selected"}
    c = driver.Controller(SimpleNamespace(pid=700001), "/world", target, "/artifacts", 0)
    c.killed = dict(target, pid=1527982)
    c.identities.update({ROOT: "root", WAITER: "root.2", 1527984: "root.4"})
    c.leaders.update({ROOT: ROOT, WAITER: ROOT, 1527984: 1527984})
    return c


def feed(c, lines=TRACE):
    for line in lines.splitlines():
        c.consume(line)


class ExitTraceTest(unittest.TestCase):
    def test_retained_incomplete_trace_still_fails(self):
        c = controller()
        feed(c)
        with self.assertRaises(driver.Failure):
            c.check_pending()

    def test_same_thread_terminal_completion_preserves_selected_hit(self):
        # These terminal lines are synthetic completions, not retained evidence.
        for ending in ("+++ exited with 1 +++", "+++ killed by SIGKILL +++"):
            with self.subTest(ending=ending):
                c = controller()
                hit = c.killed.copy()
                feed(c)
                c.consume(f"{WAITER} {ending}")
                c.check_pending()
                self.assertEqual(c.killed, hit)
                self.assertEqual(c.positions, [])
                self.assertEqual(dict(c.ordinals), {})
                self.assertEqual(dict(c.mutations), {})
                self.assertEqual(len(c.exit_unknown_tails), 1)

    def test_sibling_or_leader_exit_does_not_complete_waiter(self):
        c = controller()
        feed(c)
        c.consume(f"{ROOT} +++ exited with 1 +++")
        with self.assertRaises(driver.Failure):
            c.check_pending()

    def test_any_other_same_thread_event_fails(self):
        for body in ('write(1, "hidden", 6) = 6',
                     'openat(AT_FDCWD, "hidden", O_WRONLY|O_CREAT, 0600) = 4',
                     'fsync(4) = 0', 'getpid() = 1527981',
                     '<... ??? resumed>) = 0', '<... ??? resumed>) = -1 EIO',
                     '<... ??? resumed> = ?', '<... write resumed>) = 6',
                     '???() = ?', '???( <unfinished ...>',
                     '--- SIGCHLD {si_signo=SIGCHLD} ---',
                     '+++ detached +++', '+++ exited with 1 +++ trailing'):
            with self.subTest(body=body):
                c = controller()
                feed(c)
                with self.assertRaises(driver.Failure):
                    c.consume(f"{WAITER} {body}")

    def test_unreturned_anonymous_resume_then_terminal_completes(self):
        # Shape from hosted CI run 46112558936 (strace pads the result).
        c = controller()
        hit = c.killed.copy()
        feed(c)
        c.consume(f"{WAITER} <... ??? resumed>)                = ?")
        c.consume(f"{WAITER} +++ exited with 1 +++")
        c.check_pending()
        self.assertEqual(c.killed, hit)
        self.assertEqual(c.positions, [])
        self.assertEqual(len(c.exit_unknown_tails), 1)
        self.assertIn("resumed", c.exit_unknown_tails[0])

    def test_unreturned_anonymous_resume_is_not_a_completion(self):
        c = controller()
        feed(c)
        c.consume(f"{WAITER} <... ??? resumed>) = ?")
        with self.assertRaises(driver.Failure):
            c.check_pending()
        for body in ('<... ??? resumed>) = ?', 'write(1, "hidden", 6) = 6',
                     '???( <unfinished ...>', '--- SIGCHLD {si_signo=SIGCHLD} ---'):
            with self.subTest(body=body):
                c = controller()
                feed(c)
                c.consume(f"{WAITER} <... ??? resumed>) = ?")
                with self.assertRaises(driver.Failure):
                    c.consume(f"{WAITER} {body}")

    def test_anonymous_resume_without_an_anonymous_entry_fails(self):
        c = controller()
        c.consume(f"{ROOT} exit_group(1 <unfinished ...>")
        with self.assertRaises(driver.Failure):
            c.consume(f"{WAITER} <... ??? resumed>) = ?")

    def test_terminal_cannot_hide_a_later_same_thread_call(self):
        c = controller()
        feed(c)
        c.consume(f"{WAITER} +++ exited with 1 +++")
        with self.assertRaises(driver.Failure):
            c.consume(f'{WAITER} write(1, "late", 4) = 4')

    def test_existing_unfinished_call_cannot_be_overwritten(self):
        c = controller()
        c.consume(f"{ROOT} exit_group(1 <unfinished ...>")
        c.consume(f"{WAITER} write(1, \"hidden\", 6 <unfinished ...>")
        with self.assertRaises(driver.Failure):
            c.consume(f"{WAITER} ???( <unfinished ...>")

    def test_deferred_entry_is_checked_before_current_event(self):
        for pre_cut in (False, True):
            for body in ('+++ exited with 1 +++', 'write(1, "hidden", 6) = 6'):
                with self.subTest(pre_cut=pre_cut, body=body):
                    c = controller()
                    c.consume(f"{ROOT} exit_group(1 <unfinished ...>")
                    c.deferred[WAITER].append((f"{WAITER} ???( <unfinished ...>", pre_cut))
                    if pre_cut or body.startswith('write'):
                        with self.assertRaises(driver.Failure):
                            c.consume(f"{WAITER} {body}")
                    else:
                        c.consume(f"{WAITER} {body}")
                        c.check_pending()
                        self.assertEqual(len(c.exit_unknown_tails), 1)

    def test_unrelated_thread_writes_are_still_counted(self):
        c = controller()
        feed(c)
        c.consume('1527984 write(1, "visible", 7) = 7')
        self.assertEqual(len(c.positions), 1)
        self.assertEqual(c.positions[0]["syscall"], "write")
        c.consume(f"{WAITER} +++ exited with 1 +++")
        c.check_pending()

    def test_exit_must_have_started_in_same_group(self):
        for prefix in ([], ['1527984 exit_group(1 <unfinished ...>'],
                       [f'{ROOT} exit(1 <unfinished ...>']):
            with self.subTest(prefix=prefix):
                c = controller()
                for line in prefix:
                    c.consume(line)
                with self.assertRaises(driver.Failure):
                    c.consume(f"{WAITER} ???( <unfinished ...>")

    def test_counting_and_pre_cut_events_have_no_exception(self):
        for mode in ("count", "not-killed", "deferred-pre-cut"):
            with self.subTest(mode=mode):
                c = controller()
                if mode == "count":
                    c.target = None
                    c.killed = None
                elif mode == "not-killed":
                    c.killed = None
                else:
                    c.replaying_pre_cut = True
                c.consume(f"{ROOT} exit_group(1 <unfinished ...>")
                with self.assertRaises(driver.Failure):
                    c.consume(f"{WAITER} ???( <unfinished ...>")

    def test_returned_exit_group_is_not_teardown_evidence(self):
        for resumed in (False, True):
            for result in ('-1 EPERM (Operation not permitted)', '0'):
                with self.subTest(resumed=resumed, result=result):
                    c = controller()
                    if resumed:
                        c.consume(f"{ROOT} exit_group(1 <unfinished ...>")
                        call = '<... exit_group resumed>)'
                    else:
                        call = 'exit_group(1)'
                    with self.assertRaises(driver.Failure):
                        c.consume(f"{ROOT} {call} = {result}")

    def test_deferred_terminal_cannot_hide_current_write(self):
        c = controller()
        c.consume(f"{ROOT} exit_group(1 <unfinished ...>")
        c.deferred[WAITER].extend([
            (f"{WAITER} ???( <unfinished ...>", False),
            (f"{WAITER} +++ exited with 1 +++", False),
        ])
        with self.assertRaises(driver.Failure):
            c.consume(f'{WAITER} write(1, "hidden", 6) = 6')

    def test_unseen_anonymous_formats_still_fail(self):
        for body in ('???() = ?', '???(0) = 1', '???(0) = -1 EIO',
                     '???(0 <unfinished ...>'):
            with self.subTest(body=body):
                c = controller()
                c.consume(f"{ROOT} exit_group(1 <unfinished ...>")
                with self.assertRaises(driver.Failure):
                    c.consume(f"{WAITER} {body}")


def run():
    result = unittest.TextTestRunner(verbosity=2).run(
        unittest.defaultTestLoader.loadTestsFromTestCase(ExitTraceTest))
    if not result.wasSuccessful():
        raise AssertionError("terminal trace regression checks failed")


if __name__ == "__main__":
    run()
