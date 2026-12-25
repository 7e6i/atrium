import hashlib
import json
import os
import shutil
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from contextlib import contextmanager
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
BIN_DIR = REPO_ROOT / "target" / "debug"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def http_json(method, url, payload=None, timeout=5.0):
    data = None
    headers = {"Accept": "application/json"}
    if payload is not None:
        data = json.dumps(payload).encode()
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", "replace")
            try:
                return resp.status, json.loads(raw) if raw else {}
            except json.JSONDecodeError:
                return resp.status, {"raw": raw}
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", "replace")
        try:
            body = json.loads(raw) if raw else {}
        except json.JSONDecodeError:
            body = {"raw": raw}
        return exc.code, body


def wait_http(url, timeout=10.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=1.0) as resp:
                if resp.status < 500:
                    return
        except Exception:
            pass
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {url}")


class Stack:
    def __init__(self, tmp_path):
        self.tmp = tmp_path
        self.procs = []
        self.coord_url = None
        self.control_url = None
        self.rqlite_url = None
        self.nodes = {}

    def start_rqlite(self):
        if self.rqlite_url:
            return self.rqlite_url
        rqlited = os.environ.get("RQLITED_BIN") or shutil.which("rqlited") or "/tmp/opencode/bin/rqlited"
        if not (Path(rqlited).is_file() or shutil.which(rqlited)):
            raise AssertionError(
                "rqlited is required for integration tests; install rqlite or set RQLITED_BIN"
            )
        http_port = free_port()
        raft_port = free_port()
        http_addr = f"127.0.0.1:{http_port}"
        raft_addr = f"127.0.0.1:{raft_port}"
        self._spawn(
            [
                rqlited,
                "-node-id",
                "test-node",
                "-http-addr",
                http_addr,
                "-raft-addr",
                raft_addr,
                str(self.tmp / "rqlite"),
            ],
            "rqlite.log",
        )
        self.rqlite_url = f"http://{http_addr}"
        wait_http(f"{self.rqlite_url}/readyz", timeout=20)
        return self.rqlite_url

    def _spawn(self, cmd, log_name):
        log = open(self.tmp / log_name, "ab")
        proc = subprocess.Popen(
            cmd,
            stdout=log,
            stderr=subprocess.STDOUT,
            stdin=subprocess.DEVNULL,
            cwd=str(REPO_ROOT),
        )
        self.procs.append(proc)
        return proc

    def start_coordinator(self, replication=3):
        rqlite_url = self.start_rqlite()
        port = free_port()
        self.coord_url = f"http://127.0.0.1:{port}"
        self._spawn(
            [
                str(BIN_DIR / "atrium"),
                "coord",
                "--bind",
                f"127.0.0.1:{port}",
                "--rqlite-url",
                rqlite_url,
                "--replication",
                str(replication),
                "--health-interval",
                "1",
            ],
            "coord.log",
        )
        wait_http(f"{self.coord_url}/health")
        return self.coord_url

    def start_node(self, node_id, location, quota_bytes=10 * 1024 * 1024, start=True):
        port = free_port()
        url = f"http://127.0.0.1:{port}"
        data = self.tmp / f"node-{node_id}"
        proc = None
        if start:
            proc = self._spawn(
                [
                    str(BIN_DIR / "atrium"),
                    "node",
                    "--id",
                    node_id,
                    "--bind",
                    f"127.0.0.1:{port}",
                    "--data",
                    str(data),
                    "--quota-bytes",
                    str(quota_bytes),
                ],
                f"node-{node_id}.log",
            )
            wait_http(f"{url}/health")
            status, _ = http_json(
                "POST",
                f"{self.coord_url}/api/storage/nodes",
                {"id": node_id, "url": url, "location": location},
            )
            assert status < 300
        self.nodes[node_id] = {
            "id": node_id,
            "url": url,
            "port": port,
            "location": location,
            "proc": proc,
            "data": data,
        }
        return self.nodes[node_id]

    def start_control(self, extra_env=None):
        rqlite_url = self.start_rqlite()
        port = free_port()
        self.control_url = f"http://127.0.0.1:{port}"
        env = os.environ.copy()
        env.update(
            {
                "ATRIUM_APP_DIR": str(self.tmp / "app"),
                "ATRIUM_APP_PORT": str(port),
                "ATRIUM_APP_HOST": "127.0.0.1",
                "ATRIUM_RQLITE_URL": rqlite_url,
                "ATRIUM_INTERNAL_COORDINATOR_URL": self.coord_url,
            }
        )
        if extra_env:
            env.update(extra_env)
        log = open(self.tmp / "control.log", "ab")
        proc = subprocess.Popen(
            [str(BIN_DIR / "atrium"), "control"],
            stdout=log,
            stderr=subprocess.STDOUT,
            stdin=subprocess.DEVNULL,
            cwd=str(REPO_ROOT),
            env=env,
        )
        self.procs.append(proc)
        wait_http(f"{self.control_url}/api/auth/me", timeout=15)
        return self.control_url

    def stop(self):
        for proc in reversed(self.procs):
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()


@pytest.fixture
def stack(tmp_path):
    required = ("atrium",)
    missing = [name for name in required if not (BIN_DIR / name).is_file()]
    if missing:
        pytest.skip(f"debug binaries not built: {missing}")
    s = Stack(tmp_path)
    yield s
    s.stop()
