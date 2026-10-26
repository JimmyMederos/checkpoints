#!/usr/bin/env python3
"""Loopback reference UI for the supported Checkpoints save/recovery workflow."""
import argparse
from collections import deque
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import signal
import subprocess
import sys
import threading
import time
from urllib.parse import urlsplit

MAX_BODY = 16384
MAX_OUTPUT = 262144  # each stream, each job
MAX_JOBS = 24
ASSETS = Path(__file__).resolve().parent / "static"
SLUG = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}\Z")
REF = re.compile(r"[A-Za-z0-9][A-Za-z0-9_./-]{0,255}\Z")


class Invalid(ValueError):
    pass


def text(data, key, limit=4096, optional=False):
    value = data.get(key, "" if optional else None)
    if not isinstance(value, str) or len(value.encode("utf-8")) > limit or "\x00" in value:
        raise Invalid(f"{key} must be text of at most {limit} bytes")
    if not optional and not value:
        raise Invalid(f"{key} is required")
    return value


def path_input(data, key, directory=False):
    value = text(data, key)
    path = Path(value)
    if not path.is_absolute():
        raise Invalid(f"{key} must be an absolute path")
    if directory and not path.is_dir():
        raise Invalid(f"{key} must name an existing directory")
    return str(path)


def executable(raw):
    path = Path(raw)
    if not path.is_absolute():
        raise Invalid("Executable paths must be absolute")
    path = path.resolve(strict=True)
    if not path.is_file() or not os.access(path, os.X_OK):
        raise Invalid(f"Not an executable file: {path}")
    stat = path.stat()
    if stat.st_size > 256 * 1024 * 1024:
        raise Invalid("Executable is larger than the identity hashing limit")
    before = identity(path)
    with path.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").hexdigest()
    if identity(path) != before:
        raise Invalid("Executable changed while reading its identity; try again")
    return {"path": str(path), "sha256": digest, "bytes": stat.st_size,
            "version": "No version flag; identified by SHA-256", "identity": before}


def identity(path):
    stat = Path(path).stat()
    return (stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtime_ns)


def command(data, binaries):
    if not isinstance(data, dict):
        raise Invalid("Request must be a JSON object")
    allowed = {"action", "project", "store", "tree", "workspace", "ref", "out", "message"}
    if data.keys() - allowed:
        raise Invalid("Unknown command fields")
    action = text(data, "action", 32)
    project = path_input(data, "project", directory=True)
    store = path_input(data, "store")
    base = [binaries["ckpt"]["path"]]
    common = ["--store", store, "--json"]
    if action == "initialize":
        argv = base + ["init", "--root", project] + common
    elif action == "workspaces":
        argv = base + ["ws", "list"] + common
    elif action == "status":
        argv = base + ["ws", "status", path_input(data, "tree", directory=True)] + common
    elif action == "adopt":
        name = text(data, "workspace", 128)
        if not SLUG.fullmatch(name):
            raise Invalid("Workspace name must use letters, numbers, dots, underscores or hyphens")
        argv = base + ["ws", "adopt", path_input(data, "tree", directory=True), "--name", name] + common
    elif action == "save_workspace":
        name = text(data, "workspace", 128)
        if not SLUG.fullmatch(name):
            raise Invalid("Invalid workspace selector")
        argv = base + ["ws", "save", name] + common
    elif action == "save_project":
        message = text(data, "message", 2048, optional=True)
        argv = base + ["save", "--root", project] + (["--message=" + message] if message else []) + common
    elif action == "history":
        ref = text(data, "ref", 256, optional=True)
        if ref and not REF.fullmatch(ref):
            raise Invalid("Invalid checkpoint reference")
        argv = base + ["log"] + ([ref] if ref else []) + ["--limit", "50", "--all"] + common
    elif action == "recover":
        ref = text(data, "ref", 64)
        if not re.fullmatch(r"[a-f0-9]{64}", ref):
            raise Invalid("Choose a complete checkpoint ID from history")
        argv = [binaries["recover"]["path"], "--store", store, "--ref", ref,
                "--out", path_input(data, "out")]
    else:
        raise Invalid("Unsupported action")
    return argv, project


class Application:
    def __init__(self, ckpt, recover, project, store, timeout=120):
        self.binaries = {"ckpt": executable(ckpt), "recover": executable(recover)}
        self.project = str(Path(project).resolve(strict=True))
        if not Path(self.project).is_dir():
            raise Invalid("Project must be a directory")
        self.store = str(Path(store).absolute()) if store else str(Path(self.project) / ".checkpoints")
        self.timeout = timeout
        self.token = secrets.token_urlsafe(32)
        self.prefix = "/s/" + self.token + "/"
        self.origin = None
        self.lock = threading.Lock()
        self.jobs = deque(maxlen=MAX_JOBS)
        self.active = False
        self.worker = None
        self.stopping = threading.Event()
        # Git and Checkpoints overrides, hooks, loaders and credentials from
        # the launcher's environment are not passed to child commands.
        self.env = {"PATH": os.defpath, "HOME": str(Path.home()), "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"}

    def submit(self, data):
        argv, cwd = command(data, self.binaries)
        for binary in self.binaries.values():
            if identity(binary["path"]) != tuple(binary["identity"]):
                raise Invalid("A trusted executable changed; restart the reference app")
        with self.lock:
            if self.active or self.stopping.is_set():
                return None
            self.active = True
            job = {"id": secrets.token_hex(8), "action": data["action"], "request": data,
                   "argv": argv, "cwd": cwd, "state": "queued", "started": time.time(),
                   "finished": None, "exit_code": None, "stdout": "", "stderr": "", "result": None}
            self.jobs.appendleft(job)
        self.worker = threading.Thread(target=self.run, args=(job,))
        self.worker.start()
        return job["id"]

    def run(self, job):
        process = None
        overflow = threading.Event()
        try:
            with self.lock:
                if self.stopping.is_set():
                    job["state"] = "server_stopped"
                    return
                job["state"] = "running"
            process = subprocess.Popen(job["argv"], cwd=job["cwd"], env=self.env,
                                       stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                       stderr=subprocess.PIPE, start_new_session=True)

            def stop():
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

            def collect(stream, field):
                output = bytearray()
                while chunk := stream.read(8192):
                    remaining = MAX_OUTPUT - len(output)
                    output.extend(chunk[:remaining])
                    with self.lock:
                        job[field] = output.decode("utf-8", errors="replace")
                    if len(chunk) > remaining:
                        overflow.set()
                        stop()
                        break
                stream.close()

            readers = [threading.Thread(target=collect, args=(process.stdout, "stdout"), daemon=True),
                       threading.Thread(target=collect, args=(process.stderr, "stderr"), daemon=True)]
            for reader in readers:
                reader.start()
            deadline = time.monotonic() + self.timeout
            reason = None
            while process.poll() is None:
                if self.stopping.is_set():
                    reason = "server_stopped"
                elif overflow.is_set():
                    reason = "output_limit"
                elif time.monotonic() >= deadline:
                    reason = "timed_out"
                if reason:
                    stop()
                    break
                time.sleep(0.05)
            process.wait()
            # Kill descendants that retained an output pipe after their parent
            # exited; the UI never waits forever on inherited pipe handles.
            for reader in readers:
                reader.join(timeout=1)
            if any(reader.is_alive() for reader in readers):
                stop()
                reason = reason or "output_incomplete"
                for reader in readers:
                    reader.join(timeout=1)
            if overflow.is_set():
                reason = "output_limit"
            with self.lock:
                job["exit_code"] = process.returncode
                job["state"] = reason or ("succeeded" if process.returncode == 0 else
                                            "cannot_tell" if process.returncode == 3 else "failed")
                if not reason:
                    try:
                        job["result"] = json.loads(job["stdout"])
                    except ValueError:
                        pass
        except Exception as error:
            with self.lock:
                job["state"] = "failed"
                job["stderr"] += str(error)
        finally:
            if process is not None and process.poll() is None:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait()
            with self.lock:
                job["finished"] = time.time()
                self.active = False

    def snapshot(self):
        with self.lock:
            return json.loads(json.dumps(list(self.jobs)))


class Server(ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 16

    def __init__(self, application, port=0):
        self.application = application
        super().__init__(("127.0.0.1", port), Handler)
        application.origin = "http://127.0.0.1:" + str(self.server_port)


class Handler(BaseHTTPRequestHandler):
    server_version = "CheckpointReference/1"

    def setup(self):
        super().setup()
        self.connection.settimeout(5)

    def log_message(self, *_args):
        pass  # Never place the session-bearing URL in access logs.

    def respond(self, status, data, kind="application/json; charset=utf-8"):
        encoded = json.dumps(data).encode() if not isinstance(data, bytes) else data
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(encoded)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Content-Security-Policy", "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'")
        self.end_headers()
        self.wfile.write(encoded)

    def checked_path(self, api=False, post=False):
        app = self.server.application
        host = app.origin.removeprefix("http://")
        if self.headers.get_all("Host") != [host]:
            self.respond(403, {"error": "Untrusted Host"})
            return None
        origins = self.headers.get_all("Origin") or []
        if (post and origins != [app.origin]) or (origins and origins != [app.origin]):
            self.respond(403, {"error": "Untrusted Origin"})
            return None
        parsed = urlsplit(self.path)
        if parsed.query or parsed.fragment or not parsed.path.startswith(app.prefix):
            self.respond(404, {"error": "Unknown session"})
            return None
        if api:
            tokens = self.headers.get_all("X-Session-Token") or []
            if len(tokens) != 1 or not tokens[0].isascii() or not secrets.compare_digest(tokens[0], app.token):
                self.respond(403, {"error": "Session authentication required"})
                return None
        return parsed.path[len(app.prefix):]

    def do_GET(self):
        app = self.server.application
        path = self.checked_path(api="/api/" in self.path)
        if path is None:
            return
        if path == "api/session":
            self.respond(200, {"project": app.project, "store": app.store,
                               "binaries": app.binaries, "timeout": app.timeout})
        elif path == "api/jobs":
            self.respond(200, {"jobs": app.snapshot()})
        elif path in ("", "app.js", "style.css"):
            name = path or "index.html"
            kind = {"index.html": "text/html; charset=utf-8", "app.js": "text/javascript; charset=utf-8",
                    "style.css": "text/css; charset=utf-8"}[name]
            self.respond(200, (ASSETS / name).read_bytes(), kind)
        else:
            self.respond(404, {"error": "Unknown resource"})

    def do_POST(self):
        path = self.checked_path(api=True, post=True)
        if path is None:
            return
        if path != "api/jobs":
            self.respond(404, {"error": "Unknown resource"})
            return
        try:
            if self.headers.get("Transfer-Encoding") is not None:
                raise Invalid("Transfer encoding is not accepted")
            lengths = self.headers.get_all("Content-Length") or []
            if len(lengths) != 1 or not lengths[0].isdigit() or not 0 < int(lengths[0]) <= MAX_BODY:
                raise Invalid("A bounded Content-Length is required")
            if self.headers.get("Content-Type") != "application/json":
                raise Invalid("Content-Type must be application/json")
            raw = self.rfile.read(int(lengths[0]))
            data = json.loads(raw)
            id = self.server.application.submit(data)
            self.respond(202 if id else 409, {"id": id} if id else {"error": "A command is already running"})
        except (Invalid, ValueError, OSError) as error:
            self.respond(400, {"error": str(error)})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ckpt", required=True, help="trusted absolute ckpt executable path")
    parser.add_argument("--recover", required=True, help="trusted absolute checkpoint-recover executable path")
    parser.add_argument("--project", required=True, help="existing project directory")
    parser.add_argument("--store", help="absolute store path (default: project/.checkpoints)")
    parser.add_argument("--port", type=int, default=0, help="loopback port; default chooses a free port")
    parser.add_argument("--timeout", type=int, default=120, help="command timeout seconds (1..600)")
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("The reference app currently supports the Linux workflow")
    if not 1 <= args.timeout <= 600:
        parser.error("timeout must be 1..600 seconds")
    if args.store and not Path(args.store).is_absolute():
        parser.error("store must be an absolute path")
    app = Application(args.ckpt, args.recover, args.project, args.store, args.timeout)
    server = Server(app, args.port)
    # Service managers and ordinary `kill` use SIGTERM, not KeyboardInterrupt.
    # Route both through the same child-stop/join path before closing the app.
    def terminate(_signum, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, terminate)
    print(app.origin + app.prefix, flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        app.stopping.set()
        if app.worker is not None:
            app.worker.join()
        server.server_close()


if __name__ == "__main__":
    main()
