"""Authentication/command boundary tests plus an opt-in real CLI workflow."""
import http.client
import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock
from types import SimpleNamespace

SPEC = importlib.util.spec_from_file_location("reference_server", Path(__file__).parents[1] / "server.py")
server = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(server)
REHEARSAL_SPEC = importlib.util.spec_from_file_location("reference_rehearsal", Path(__file__).parents[1] / "rehearse_repository.py")
rehearsal = importlib.util.module_from_spec(REHEARSAL_SPEC)
REHEARSAL_SPEC.loader.exec_module(rehearsal)


class Harness:
    def start(self, ckpt, recover, root, timeout=5):
        self.app = server.Application(str(ckpt), str(recover), str(root), None, timeout)
        self.http = server.Server(self.app)
        self.worker = threading.Thread(target=self.http.serve_forever, daemon=True)
        self.worker.start()

    def stop(self):
        self.app.stopping.set()
        self.http.shutdown()
        self.http.server_close()
        self.worker.join(3)
        if self.app.worker is not None:
            self.app.worker.join(3)

    def request(self, method, endpoint, data=None, headers=None):
        body = json.dumps(data) if data is not None else None
        full = {"X-Session-Token": self.app.token, "Origin": self.app.origin}
        if data is not None:
            full["Content-Type"] = "application/json"
        full.update(headers or {})
        connection = http.client.HTTPConnection("127.0.0.1", self.http.server_port, timeout=3)
        connection.request(method, self.app.prefix + endpoint, body, full)
        response = connection.getresponse()
        raw = response.read()
        status = response.status
        connection.close()
        return status, json.loads(raw)

    def run_action(self, action, **fields):
        status, result = self.request("POST", "api/jobs", {"action": action,
            "project": self.app.project, "store": self.app.store, **fields})
        self.assertEqual(status, 202, result)
        job_id = result["id"]
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            status, result = self.request("GET", "api/jobs")
            self.assertEqual(status, 200)
            job = next(job for job in result["jobs"] if job["id"] == job_id)
            if job["finished"] is not None:
                return job
            time.sleep(0.02)
        self.fail("Job did not finish")


class BoundaryTests(Harness, unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="ckpt-reference-test-")
        self.root = Path(self.temp.name)
        self.binary = self.root / "trusted-ckpt"
        self.binary.write_text('#!/usr/bin/python3\nimport json,os,sys\nprint(json.dumps({"argv":sys.argv[1:],"git_dir":os.getenv("GIT_DIR")}))\n')
        self.binary.chmod(0o700)
        self.start(self.binary, self.binary, self.root)

    def tearDown(self):
        self.stop()
        self.temp.cleanup()

    def test_host_origin_and_token_are_required_before_commands_run(self):
        request = {"action":"initialize", "project":str(self.root), "store":str(self.root/"store")}
        for headers in [{"Host":"evil.test"}, {"Origin":"http://evil.test"},
                        {"X-Session-Token":"wrong"}, {"X-Session-Token":"\xff"}, {"Origin":"null"}]:
            status, _ = self.request("POST", "api/jobs", request, headers)
            self.assertEqual(status, 403)
        self.assertEqual(self.app.snapshot(), [])
        status, _ = self.request("GET", "api/session", headers={"X-Session-Token":"wrong"})
        self.assertEqual(status, 403)

    def test_only_fixed_commands_and_absolute_bounded_paths_are_admitted(self):
        base = {"action":"initialize", "project":str(self.root), "store":str(self.root/"store")}
        for change in [{"action":"load"}, {"argv":["rm","-rf","/"]}, {"store":"relative"},
                       {"project":"x"*5000}, {"action":"adopt","tree":str(self.root),"workspace":"--yes"},
                       {"action":"recover","ref":"main","out":str(self.root/"out")},
                       {"ckpt":"/untrusted/binary"}]:
            status, _ = self.request("POST", "api/jobs", {**base, **change})
            self.assertEqual(status, 400, change)
        self.assertEqual(self.app.snapshot(), [])

    def test_literal_argv_and_clean_environment_reach_the_child(self):
        old = os.environ.get("GIT_DIR")
        os.environ["GIT_DIR"] = "/hostile/override"
        try:
            note = "$(touch /tmp/should-not-run); --yes"
            job = self.run_action("save_project", message=note)
        finally:
            if old is None:
                os.environ.pop("GIT_DIR", None)
            else:
                os.environ["GIT_DIR"] = old
        self.assertEqual(job["state"], "succeeded", job)
        self.assertIn("--message="+note, job["result"]["argv"])
        self.assertIsNone(job["result"]["git_dir"])
        self.assertEqual(job["argv"][0], str(self.binary))

    def test_changed_executable_refuses_before_launch(self):
        self.binary.write_text(self.binary.read_text()+"\n# changed\n")
        status, result = self.request("POST", "api/jobs", {"action":"initialize",
            "project":str(self.root),"store":str(self.root/"store")})
        self.assertEqual(status, 400)
        self.assertIn("executable changed", result["error"])
        self.assertEqual(self.app.snapshot(), [])

    def test_output_and_runtime_are_bounded_and_jobs_are_serial(self):
        self.stop()
        self.binary.write_text("#!/usr/bin/python3\nimport time\ntime.sleep(20)\n")
        self.start(self.binary, self.binary, self.root, timeout=0.15)
        payload = {"action":"initialize","project":str(self.root),"store":str(self.root/"store")}
        self.assertEqual(self.request("POST", "api/jobs", payload)[0], 202)
        self.assertEqual(self.request("POST", "api/jobs", payload)[0], 409)
        deadline = time.monotonic()+3
        while self.app.active and time.monotonic()<deadline:
            time.sleep(0.02)
        self.assertEqual(self.app.snapshot()[0]["state"], "timed_out")
        self.stop()
        self.binary.write_text("#!/usr/bin/python3\nimport sys\nsys.stdout.write('x'*1000000)\nsys.stdout.flush()\n")
        self.start(self.binary, self.binary, self.root)
        job = self.run_action("initialize")
        self.assertEqual(job["state"], "output_limit")
        self.assertLessEqual(len(job["stdout"].encode()), server.MAX_OUTPUT)

    def test_server_stop_terminates_an_actual_running_child(self):
        self.stop()
        pid_file = self.root / "child.pid"
        self.binary.write_text(
            "#!/usr/bin/python3\nimport os,time\n"
            f"open({str(pid_file) + '.tmp'!r},'w').write(str(os.getpid()))\n"
            f"os.replace({str(pid_file) + '.tmp'!r},{str(pid_file)!r})\n"
            "time.sleep(20)\n"
        )
        self.start(self.binary, self.binary, self.root)
        payload = {"action":"initialize","project":str(self.root),"store":str(self.root/"store")}
        self.assertEqual(self.request("POST", "api/jobs", payload)[0], 202)
        deadline = time.monotonic()+3
        while not pid_file.exists() and time.monotonic()<deadline:
            time.sleep(0.01)
        self.assertTrue(pid_file.exists(), "the child must reach its running state")
        pid = int(pid_file.read_text())
        self.app.stopping.set()
        self.app.worker.join(3)
        self.assertFalse(self.app.worker.is_alive())
        self.assertEqual(self.app.snapshot()[0]["state"], "server_stopped")
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def test_sigterm_cli_shutdown_stops_child_and_restart_rotates_session(self):
        self.stop()
        pid_file = self.root / "signal-child.pid"
        self.binary.write_text(
            "#!/usr/bin/python3\nimport os,time\n"
            f"open({str(pid_file) + '.tmp'!r},'w').write(str(os.getpid()))\n"
            f"os.replace({str(pid_file) + '.tmp'!r},{str(pid_file)!r})\n"
            "time.sleep(20)\n"
        )
        process = subprocess.Popen([sys.executable, str(Path(server.__file__)),
            "--ckpt", str(self.binary), "--recover", str(self.binary), "--project", str(self.root)],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            from urllib.parse import urlsplit
            url = urlsplit(process.stdout.readline().strip())
            self.assertEqual(url.hostname, "127.0.0.1")
            connection = http.client.HTTPConnection(url.hostname, url.port, timeout=3)
            connection.request("POST", url.path + "api/jobs", json.dumps({"action":"initialize",
                "project":str(self.root), "store":str(self.root/"store")}),
                {"Origin":f"http://{url.netloc}", "X-Session-Token":url.path.split("/")[2],
                 "Content-Type":"application/json"})
            response = connection.getresponse()
            self.assertEqual(response.status, 202)
            response.read()
            connection.close()
            deadline = time.monotonic()+3
            while not pid_file.exists() and time.monotonic()<deadline:
                time.sleep(0.01)
            self.assertTrue(pid_file.exists(), "actual child must start before SIGTERM")
            pid = int(pid_file.read_text())
            process.send_signal(signal.SIGTERM)
            self.assertEqual(process.wait(timeout=5), 0)
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)
            self.start(self.binary, self.binary, self.root)
            self.assertEqual(self.app.snapshot(), [], "new sessions must not invent old job outcomes")
            self.assertNotEqual(self.app.token, url.path.split("/")[2])
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            process.stdout.close()
            process.stderr.close()

    def test_assets_and_body_boundary_do_not_expose_other_files(self):
        status, _ = self.request("GET", "../server.py")
        self.assertEqual(status, 404)
        connection = http.client.HTTPConnection("127.0.0.1", self.http.server_port, timeout=3)
        connection.request("POST", self.app.prefix+"api/jobs", "x"*(server.MAX_BODY+1),
            {"Origin":self.app.origin,"X-Session-Token":self.app.token,"Content-Type":"application/json"})
        response = connection.getresponse()
        self.assertEqual(response.status, 400)
        response.read()
        connection.close()
        self.assertEqual(self.app.snapshot(), [])

    def test_rehearsal_startup_deadline_reaps_its_exact_owned_child(self):
        process = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"],
            stdout=subprocess.PIPE)
        try:
            with mock.patch.object(rehearsal.subprocess, "Popen", return_value=process):
                with self.assertRaisesRegex(TimeoutError, "startup deadline"):
                    rehearsal.Session(SimpleNamespace(ckpt=self.binary, recover=self.binary),
                        self.root, self.root, 99, startup_timeout=0.1)
            self.assertIsNotNone(process.poll(), "constructor failure must wait for its child")
            self.assertTrue(process.stdout.closed)
            with self.assertRaises(ProcessLookupError):
                os.kill(process.pid, 0)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=3)
            process.stdout.close()

    def test_rehearsal_git_timeout_stops_group_and_reaps_exact_leader(self):
        # An isolated test subreaper can also collect the real grandchild after
        # the helper stops its group, leaving no orphan/zombie test workload.
        # Production helper custody promises only group stop + leader reap.
        control = r'''
import ctypes,importlib.util,json,os,pathlib,signal,subprocess,sys,time
from unittest import mock
libc=ctypes.CDLL(None,use_errno=True)
assert libc.prctl(36,1,0,0,0) == 0
spec=importlib.util.spec_from_file_location('rehearsal',sys.argv[1])
r=importlib.util.module_from_spec(spec);spec.loader.exec_module(r)
ready=pathlib.Path(sys.argv[2])
work="import json,os,time\nchild=os.fork()\nif child:\n" + \
     "    with open("+repr(str(ready)+'.tmp')+",'w') as out: json.dump({'parent':os.getpid(),'child':child},out)\n" + \
     "    os.replace("+repr(str(ready)+'.tmp')+","+repr(str(ready))+")\ntime.sleep(30)\n"
process=subprocess.Popen([sys.executable,'-c',work],stdout=subprocess.PIPE,start_new_session=True)
try:
    deadline=time.monotonic()+3
    while not ready.exists() and time.monotonic()<deadline: time.sleep(.01)
    assert ready.exists(), 'actual descendant must start before timing the helper'
    pids=json.loads(ready.read_text())
    with mock.patch.object(r.subprocess,'Popen',return_value=process):
        try:
            r.git_bytes([sys.executable,'-c',work],dict(os.environ),timeout=0.1)
            raise AssertionError('timeout guard did not fire')
        except subprocess.TimeoutExpired:
            pass
    assert pids['child'] > 0
    found,status=os.waitpid(pids['child'],0)
    assert found == pids['child'] and os.waitstatus_to_exitcode(status) == -signal.SIGKILL
    try:
        os.waitpid(pids['parent'],os.WNOHANG)
        raise AssertionError('helper left its leader unreaped')
    except ChildProcessError:
        pass
finally:
    try: os.killpg(process.pid,signal.SIGKILL)
    except ProcessLookupError: pass
    process.wait(timeout=3)
    if ready.exists():
        try: os.waitpid(json.loads(ready.read_text())['child'],0)
        except ChildProcessError: pass
'''
        subprocess.run([sys.executable, '-I', '-c', control, str(Path(rehearsal.__file__)),
                        str(self.root / 'git-timeout-ready.json')], check=True, timeout=8)


@unittest.skipUnless(os.getenv("CKPT_REFERENCE_CKPT") and os.getenv("CKPT_REFERENCE_RECOVER"),
                     "Set CKPT_REFERENCE_CKPT and CKPT_REFERENCE_RECOVER to run the real workflow")
class RealWorkflow(Harness, unittest.TestCase):
    def test_initialize_adopt_save_status_history_and_fresh_recovery(self):
        with tempfile.TemporaryDirectory(prefix="ckpt-reference-real-") as temp:
            project, tree = Path(temp)/"project", Path(temp)/"agent"
            project.mkdir()
            tree.mkdir()
            (project/"project.txt").write_bytes(b"project seed\n")
            (tree/"agent.txt").write_bytes(b"before edit\n")
            self.start(os.environ["CKPT_REFERENCE_CKPT"], os.environ["CKPT_REFERENCE_RECOVER"], project)
            try:
                def succeeded(action, **fields):
                    job=self.run_action(action, **fields)
                    self.assertEqual(job["state"], "succeeded", job)
                    return job["result"]
                succeeded("initialize")
                succeeded("save_project", message="project seed")
                succeeded("adopt", tree=str(tree), workspace="agent")
                listing=succeeded("workspaces")
                workspace=listing["workspaces"][0]["workspace_id"]
                first=succeeded("save_workspace", workspace=workspace)["checkpoint_id"]
                status=succeeded("status", tree=str(tree))
                self.assertEqual(status["saved"]["state"], "saved", status)
                (tree/"agent.txt").write_bytes(b"after edit\n")
                status=succeeded("status", tree=str(tree))
                self.assertEqual(status["saved"]["state"], "unsaved", status)
                second=succeeded("save_workspace", workspace=workspace)["checkpoint_id"]
                history=succeeded("history", ref=workspace)
                self.assertEqual([row["id"] for row in history["entries"]], [second, first])
                old_token = self.app.token
                self.stop()
                self.start(os.environ["CKPT_REFERENCE_CKPT"], os.environ["CKPT_REFERENCE_RECOVER"], project)
                self.assertNotEqual(self.app.token, old_token)
                self.assertEqual(self.app.snapshot(), [])
                self.assertEqual(succeeded("status", tree=str(tree))["saved"]["checkpoint"], second)
                history=succeeded("history", ref=workspace)
                self.assertEqual([row["id"] for row in history["entries"]], [second, first])
                for id, name, expected in [(first,"one",b"before edit\n"),(second,"two",b"after edit\n")]:
                    out=Path(temp)/name
                    receipt=succeeded("recover", ref=id, out=str(out))
                    self.assertEqual(receipt["corrupt"], 0)
                    self.assertEqual((out/"agent.txt").read_bytes(), expected)
                occupied=Path(temp)/"occupied"
                occupied.mkdir()
                (occupied/"agent.txt").write_bytes(b"preserve existing\n")
                refused=self.run_action("recover", ref=first, out=str(occupied))
                self.assertEqual(refused["state"], "failed")
                self.assertEqual(refused["exit_code"], 1)
                self.assertIn("recover/out-exists", refused["stderr"])
                self.assertEqual((occupied/"agent.txt").read_bytes(), b"preserve existing\n")
            finally:
                self.stop()


if __name__ == "__main__":
    unittest.main()
