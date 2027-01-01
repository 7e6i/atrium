#!/usr/bin/env python3
"""Atrium node agent — node-local API for Incus operations.

This process is intentionally API-only. The mesh user interface lives in the
hub (`app/`). The hub talks to this agent over HTTP/WebSocket using the node's
bearer token. Bind to localhost for local testing, or to a Tailscale/WireGuard
address in a real mesh.
"""

from __future__ import annotations

import argparse
import base64
import codecs
import fcntl
import hashlib
import json
import os
import platform
import pty
import re
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import sys
import termios
import threading
import time
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlparse

BASE_DIR = Path(__file__).resolve().parent
REPO_ROOT = BASE_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from common.images import IMAGES, IMAGE_BY_ID  # noqa: E402
from common.rates import format_rate_mbps, parse_rate_mbps  # noqa: E402

INCUS = os.environ.get("INCUS_BIN", "incus")
CONFIG_PATH = Path(os.environ.get("ATRIUM_NODE_CONFIG", BASE_DIR / "node.json"))
NAME_RE = re.compile(r"^[a-z][a-z0-9-]{1,60}[a-z0-9]$")
SNAP_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9-]{0,60}$")
VERSION = "0.2.0"
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


# ---------------------------------------------------------------------------
# Config
# ---------------------------------------------------------------------------
def default_config() -> dict:
    return {
        "name": socket.gethostname(),
        "listen": "127.0.0.1:8790",
        "token": secrets.token_hex(32),
        "zone": "",
    }


def load_config() -> dict:
    if not CONFIG_PATH.exists():
        config = default_config()
        CONFIG_PATH.parent.mkdir(parents=True, exist_ok=True)
        CONFIG_PATH.write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
        try:
            os.chmod(CONFIG_PATH, 0o600)
        except OSError:
            pass
        return config
    try:
        data = json.loads(CONFIG_PATH.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise SystemExit(f"Cannot read node config {CONFIG_PATH}: {exc}")
    config = default_config()
    config.update({k: data[k] for k in config if k in data})
    if not config.get("name") or not config.get("token") or ":" not in str(config.get("listen", "")):
        raise SystemExit(f"Invalid node config in {CONFIG_PATH}")
    return config


CONFIG = load_config()


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
class IncusError(RuntimeError):
    pass


def now_iso() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def run_incus(args: list[str], timeout: int = 60) -> tuple[int, str, str]:
    try:
        proc = subprocess.run([INCUS, *args], capture_output=True, text=True, timeout=timeout)
        return proc.returncode, proc.stdout, proc.stderr
    except FileNotFoundError:
        return 127, "", "The `incus` command was not found in PATH."
    except subprocess.TimeoutExpired:
        return 124, "", f"Command timed out after {timeout}s: incus {' '.join(args[:2])}"
    except Exception as exc:  # noqa: BLE001
        return 1, "", str(exc)


def incus_json(args: list[str], timeout: int = 60):
    rc, out, err = run_incus(args, timeout=timeout)
    if rc != 0:
        raise IncusError((err or out or f"incus exited with status {rc}").strip())
    try:
        return json.loads(out) if out.strip() else []
    except json.JSONDecodeError as exc:
        raise IncusError(f"Unexpected non-JSON output from Incus: {exc}") from exc


def incus_text(args: list[str], timeout: int = 60) -> str:
    rc, out, err = run_incus(args, timeout=timeout)
    if rc != 0:
        raise IncusError((err or out or f"incus exited with status {rc}").strip())
    return (out or "").strip()


def parse_memory() -> dict:
    info: dict[str, int] = {}
    try:
        with open("/proc/meminfo", encoding="utf-8") as fh:
            for line in fh:
                key, _, rest = line.partition(":")
                fields = rest.strip().split()
                if fields and fields[0].isdigit():
                    info[key] = int(fields[0]) * 1024
    except OSError:
        pass
    total = info.get("MemTotal", 0)
    available = info.get("MemAvailable", info.get("MemFree", 0))
    return {"total": total, "available": available, "used": max(0, total - available)}


def host_info() -> dict:
    mem = parse_memory()
    try:
        disk = shutil.disk_usage("/")
        disk_info = {"total": disk.total, "used": disk.used, "free": disk.free}
    except OSError:
        disk_info = {"total": 0, "used": 0, "free": 0}
    try:
        load = [round(v, 2) for v in os.getloadavg()]
    except OSError:
        load = [0.0, 0.0, 0.0]
    try:
        uptime = float(Path("/proc/uptime").read_text().split()[0])
    except (OSError, ValueError, IndexError):
        uptime = 0.0
    return {
        "hostname": socket.gethostname(),
        "kernel": os.uname().release,
        "architecture": platform.machine(),
        "cpus": os.cpu_count() or 1,
        "load": load,
        "memory": mem,
        "disk": disk_info,
        "uptime_seconds": int(uptime),
    }


def incus_info() -> dict:
    info: dict = {
        "version": None,
        "server_version": None,
        "storage_pools": [],
        "networks": [],
    }
    try:
        text = incus_text(["version"])
        for line in text.splitlines():
            key, _, value = line.partition(":")
            key = key.strip().lower()
            value = value.strip()
            if key == "client version":
                info["version"] = value
            elif key == "server version":
                info["server_version"] = value
    except IncusError:
        pass
    try:
        pools = incus_json(["storage", "list", "--format", "json"])
        info["storage_pools"] = [
            {"name": p.get("name"), "driver": p.get("driver"), "used_by": len(p.get("used_by") or [])}
            for p in pools
        ]
    except IncusError:
        pass
    try:
        networks = incus_json(["network", "list", "--format", "json"])
        info["networks"] = [
            {"name": n.get("name"), "type": n.get("type"), "managed": n.get("managed")}
            for n in networks
            if n.get("managed")
        ]
    except IncusError:
        pass
    return info


def list_instances() -> list[dict]:
    raw = incus_json(["list", "--format", "json"])
    result = []
    for item in raw:
        cfg = item.get("config") or {}
        state = item.get("state") or {}
        net = state.get("network") or {}
        ips4: list[str] = []
        ips6: list[str] = []
        if isinstance(net, dict):
            for iface in net.values():
                if not isinstance(iface, dict):
                    continue
                for addr in iface.get("addresses") or []:
                    if addr.get("scope") != "global":
                        continue
                    value = addr.get("address")
                    if not value:
                        continue
                    if addr.get("family") == "inet" and value not in ips4:
                        ips4.append(value)
                    elif addr.get("family") == "inet6" and value not in ips6:
                        ips6.append(value)
        ips = ips4 + ips6
        expanded = item.get("expanded_devices") or {}
        root = expanded.get("root") if isinstance(expanded, dict) else None
        root = root if isinstance(root, dict) else {}
        nic_name = ""
        nic_dev: dict = {}
        if isinstance(expanded, dict):
            for dev_key, dev in expanded.items():
                if isinstance(dev, dict) and dev.get("type") == "nic":
                    nic_name = dev_key
                    nic_dev = dev
                    break
        kind = "vm" if item.get("type") == "virtual-machine" else "container"
        snapshots = item.get("snapshots") or []
        result.append(
            {
                "name": item.get("name"),
                "status": item.get("status") or "unknown",
                "type": item.get("type"),
                "kind": kind,
                "architecture": item.get("architecture"),
                "created_at": item.get("created_at"),
                "last_used_at": item.get("last_used_at"),
                "description": item.get("description") or cfg.get("image.description") or "",
                "os": cfg.get("image.os") or "",
                "release": cfg.get("image.release") or "",
                "image": cfg.get("image.description") or cfg.get("image.os") or "",
                "cpu": cfg.get("limits.cpu") or "",
                "memory": cfg.get("limits.memory") or "",
                "disk": root.get("size") or "",
                "nic": nic_name,
                "device_overrides": list((item.get("devices") or {}).keys()),
                "ingress_mbps": parse_rate_mbps(nic_dev.get("limits.ingress")),
                "egress_mbps": parse_rate_mbps(nic_dev.get("limits.egress")),
                "ips": ips,
                "pid": state.get("pid"),
                "processes": state.get("processes"),
                "snapshot_count": len(snapshots),
            }
        )
    result.sort(key=lambda inst: (inst.get("name") or "").lower())
    return result


def get_instance(name: str) -> dict | None:
    for inst in list_instances():
        if inst["name"] == name:
            return inst
    return None


def validate_create(payload: dict) -> dict:
    name = str(payload.get("name", "")).strip()
    if not NAME_RE.match(name):
        raise ValueError(
            "Name must be 3–63 characters, lowercase letters/numbers/hyphens, "
            "start with a letter and end with a letter or number."
        )
    kind = str(payload.get("kind", "container"))
    if kind not in ("container", "vm"):
        raise ValueError("Kind must be container or vm.")
    image = IMAGE_BY_ID.get(str(payload.get("image", "")).strip())
    if not image:
        raise ValueError("Unsupported image.")
    if kind not in image["kinds"]:
        raise ValueError(f"{image['name']} does not support {kind}.")
    try:
        cpus = int(payload.get("cpus", 1))
        memory_mb = int(payload.get("memory_mb", 512))
        disk_gb = int(payload.get("disk_gb", 8))
    except (TypeError, ValueError) as exc:
        raise ValueError("CPU, memory and disk must be numbers.") from exc
    if not 1 <= cpus <= 64:
        raise ValueError("CPUs must be between 1 and 64.")
    if not 128 <= memory_mb <= 65536:
        raise ValueError("Memory must be between 128 MiB and 64 GiB.")
    min_disk = 8 if kind == "vm" else 2
    if not min_disk <= disk_gb <= 1000:
        raise ValueError(f"Disk must be between {min_disk} and 1000 GiB.")
    ingress = float(payload.get("ingress_mbps") or 0)
    egress = float(payload.get("egress_mbps") or 0)
    if ingress < 0 or egress < 0:
        raise ValueError("Bandwidth limits cannot be negative.")
    return {
        "name": name,
        "kind": kind,
        "image": image,
        "cpus": cpus,
        "memory_mb": memory_mb,
        "disk_gb": disk_gb,
        "start": bool(payload.get("start", True)),
        "ingress_mbps": ingress,
        "egress_mbps": egress,
    }


def set_bandwidth_limits(name: str, ingress_mbps: float, egress_mbps: float) -> str:
    inst = get_instance(name)
    if not inst:
        raise IncusError(f"No instance named '{name}'.")
    nic = inst.get("nic") or "eth0"
    overridden = nic in (inst.get("device_overrides") or [])
    has_limits = ingress_mbps > 0 or egress_mbps > 0
    if has_limits:
        if not overridden:
            command = ["config", "device", "override", name, nic]
        else:
            command = ["config", "device", "set", name, nic]
        if ingress_mbps > 0:
            command.append(f"limits.ingress={format_rate_mbps(ingress_mbps)}")
        if egress_mbps > 0:
            command.append(f"limits.egress={format_rate_mbps(egress_mbps)}")
        rc, out, err = run_incus(command, timeout=60)
        if rc != 0:
            raise IncusError((err or out or f"incus exited with status {rc}").strip()[-4000:])
        overridden = True
    if overridden:
        unsets = []
        if ingress_mbps <= 0:
            unsets.append("limits.ingress")
        if egress_mbps <= 0:
            unsets.append("limits.egress")
        if unsets:
            rc, out, err = run_incus(["config", "device", "unset", name, nic, *unsets], timeout=60)
            if rc != 0:
                raise IncusError((err or out or f"incus exited with status {rc}").strip()[-4000:])
    return (
        f"Bandwidth limits for '{name}': download "
        f"{'unlimited' if ingress_mbps <= 0 else f'{ingress_mbps:g} Mbps'}, upload "
        f"{'unlimited' if egress_mbps <= 0 else f'{egress_mbps:g} Mbps'}"
    )


def create_instance(payload: dict) -> dict:
    spec = validate_create(payload)
    name = spec["name"]
    if get_instance(name):
        raise IncusError(f"An instance named '{name}' already exists.")
    command = ["launch" if spec["start"] else "init", f"images:{spec['image']['id']}", name]
    if spec["kind"] == "vm":
        command.append("--vm")
    command += [
        "-c",
        f"limits.cpu={spec['cpus']}",
        "-c",
        f"limits.memory={spec['memory_mb']}MiB",
        "-d",
        f"root,size={spec['disk_gb']}GiB",
    ]
    rc, out, err = run_incus(command, timeout=1800)
    if rc != 0:
        detail = (err or out or f"incus exited with status {rc}").strip()
        try:
            if get_instance(name):
                run_incus(["delete", "--force", name], timeout=120)
        except Exception:  # noqa: BLE001
            pass
        raise IncusError(detail[-6000:])
    if spec["ingress_mbps"] > 0 or spec["egress_mbps"] > 0:
        set_bandwidth_limits(name, spec["ingress_mbps"], spec["egress_mbps"])
    inst = get_instance(name)
    return inst or {"name": name, "status": "unknown"}


def instance_action(name: str, action: str) -> str:
    if not NAME_RE.match(name):
        raise IncusError("Invalid instance name.")
    if not get_instance(name):
        raise IncusError(f"No instance named '{name}'.")
    commands = {
        "start": ["start", name],
        "stop": ["stop", name],
        "restart": ["restart", name],
        "freeze": ["freeze", name],
        "unfreeze": ["unfreeze", name],
        "delete": ["delete", "--force", name],
    }
    if action not in commands:
        raise IncusError("Unknown action.")
    rc, out, err = run_incus(commands[action], timeout=180)
    if rc != 0:
        raise IncusError((err or out or f"incus exited with status {rc}").strip()[-6000:])
    return (out or err or "Done").strip()


def list_snapshots(name: str) -> list[dict]:
    if not get_instance(name):
        raise IncusError(f"No instance named '{name}'.")
    raw = incus_json(["snapshot", "list", name, "--format", "json"])
    snaps = []
    for item in raw or []:
        if isinstance(item, str):
            snaps.append({"name": item, "created_at": ""})
        elif isinstance(item, dict):
            snaps.append(
                {
                    "name": item.get("name") or item.get("snapshot") or "",
                    "created_at": item.get("created_at") or "",
                    "stateful": item.get("stateful", False),
                }
            )
    return snaps


def snapshot_action(name: str, action: str, snap: str | None = None) -> str:
    if not get_instance(name):
        raise IncusError(f"No instance named '{name}'.")
    if action == "create":
        snap_name = snap or datetime.now().strftime("snap-%Y%m%d-%H%M%S")
        if not SNAP_RE.match(snap_name):
            raise IncusError("Snapshot names may use letters, numbers and hyphens only.")
        command = ["snapshot", "create", name, snap_name]
        title = f"Snapshot {name} → {snap_name}"
    else:
        if not snap or not SNAP_RE.match(snap):
            raise IncusError("Invalid snapshot name.")
        if action == "restore":
            command = ["snapshot", "restore", name, snap]
            title = f"Restore {name} → {snap}"
        elif action == "delete":
            command = ["snapshot", "delete", name, snap]
            title = f"Delete snapshot {name}/{snap}"
        else:
            raise IncusError("Unknown snapshot action.")
    rc, out, err = run_incus(command, timeout=300)
    if rc != 0:
        raise IncusError((err or out or f"incus exited with status {rc}").strip()[-6000:])
    return title


# ---------------------------------------------------------------------------
# WebSocket helpers (device console)
# ---------------------------------------------------------------------------
def ws_encode(opcode: int, payload: bytes) -> bytes:
    header = bytearray([0x80 | opcode])
    length = len(payload)
    if length < 126:
        header.append(length)
    elif length < 65536:
        header.append(126)
        header += struct.pack("!H", length)
    else:
        header.append(127)
        header += struct.pack("!Q", length)
    return bytes(header) + payload


def ws_send(sock, opcode: int, payload: bytes, lock: threading.Lock) -> None:
    with lock:
        sock.sendall(ws_encode(opcode, payload))


def ws_send_json(sock, obj: dict, lock: threading.Lock) -> None:
    ws_send(sock, 0x1, json.dumps(obj).encode("utf-8"), lock)


def recv_exact(sock, count: int) -> bytes:
    chunks: list[bytes] = []
    while count > 0:
        chunk = sock.recv(count)
        if not chunk:
            raise ConnectionError("socket closed")
        chunks.append(chunk)
        count -= len(chunk)
    return b"".join(chunks)


def ws_recv(sock) -> tuple[bool, int, bytes]:
    first, second = recv_exact(sock, 2)
    fin = bool(first & 0x80)
    opcode = first & 0x0F
    masked = bool(second & 0x80)
    length = second & 0x7F
    if length == 126:
        length = struct.unpack("!H", recv_exact(sock, 2))[0]
    elif length == 127:
        length = struct.unpack("!Q", recv_exact(sock, 8))[0]
    mask = recv_exact(sock, 4) if masked else None
    payload = recv_exact(sock, length) if length else b""
    if mask:
        payload = bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))
    return fin, opcode, payload


def set_pty_size(fd: int, rows: int, cols: int) -> None:
    rows = max(2, min(200, int(rows)))
    cols = max(10, min(400, int(cols)))
    try:
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    except OSError:
        pass


# ---------------------------------------------------------------------------
# HTTP handler
# ---------------------------------------------------------------------------
class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = f"AtriumNode/{VERSION}"

    def log_message(self, fmt: str, *args) -> None:
        print(f"[node] {self.address_string()} {fmt % args}", flush=True)

    def send_json(self, data, status: int = 200) -> None:
        body = json.dumps(data, default=str).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def send_error_json(self, message: str, status: int = 400) -> None:
        self.send_json({"ok": False, "error": message}, status=status)

    def authorized(self) -> bool:
        header = self.headers.get("Authorization") or ""
        if not header.lower().startswith("bearer "):
            return False
        supplied = header[7:].strip()
        return secrets.compare_digest(supplied, str(CONFIG["token"]))

    def require_auth(self) -> bool:
        if self.authorized():
            return True
        self.send_error_json("Unauthorized.", 401)
        return False

    def read_json(self) -> dict:
        try:
            length = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            length = 0
        if length > 1_000_000:
            raise ValueError("Request body too large.")
        raw = self.rfile.read(length) if length else b"{}"
        try:
            data = json.loads(raw.decode("utf-8") or "{}")
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise ValueError("Invalid JSON body.") from exc
        if not isinstance(data, dict):
            raise ValueError("JSON body must be an object.")
        return data

    # ---------- console ----------
    def handle_console(self, name: str, query: dict) -> None:
        if not self.require_auth():
            return
        if not NAME_RE.match(name):
            self.send_error_json("Invalid instance name.", 400)
            return
        inst = get_instance(name)
        if not inst:
            self.send_error_json(f"No instance named '{name}'.", 404)
            return
        if inst["status"].lower() != "running":
            self.send_error_json("Start the instance before opening a console.", 409)
            return
        upgrade = (self.headers.get("Upgrade") or "").lower()
        key = self.headers.get("Sec-WebSocket-Key")
        if upgrade != "websocket" or not key:
            self.send_error_json("WebSocket upgrade required.", 400)
            return
        try:
            cols = int((query.get("cols") or ["100"])[0])
            rows = int((query.get("rows") or ["30"])[0])
        except (TypeError, ValueError):
            cols, rows = 100, 30
        cols = max(10, min(400, cols))
        rows = max(2, min(200, rows))

        accept = base64.b64encode(hashlib.sha1((key + WS_GUID).encode("ascii")).digest()).decode("ascii")
        self.send_response(101, "Switching Protocols")
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.wfile.flush()
        self.close_connection = True

        sock = self.connection
        send_lock = threading.Lock()
        stop_event = threading.Event()
        master_fd = -1
        proc = None
        try:
            master_fd, slave_fd = pty.openpty()
            set_pty_size(slave_fd, rows, cols)
            env = os.environ.copy()
            env["TERM"] = "xterm-256color"
            env["COLORTERM"] = "truecolor"
            env.setdefault("LANG", "C.UTF-8")
            if inst["kind"] == "vm":
                command = [INCUS, "console", "--force", name]
            else:
                command = [
                    INCUS,
                    "exec",
                    "--force-interactive",
                    "--env",
                    "TERM=xterm-256color",
                    name,
                    "--",
                    "sh",
                    "-c",
                    "if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi",
                ]
            proc = subprocess.Popen(
                command,
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                close_fds=True,
                start_new_session=True,
                env=env,
            )
            os.close(slave_fd)
            ws_send_json(sock, {"type": "ready", "name": name, "kind": inst["kind"]}, send_lock)

            def reader() -> None:
                decoder = codecs.getincrementaldecoder("utf-8")("replace")
                try:
                    while not stop_event.is_set():
                        try:
                            data = os.read(master_fd, 8192)
                        except OSError:
                            break
                        if not data:
                            break
                        text = decoder.decode(data)
                        if text:
                            ws_send_json(sock, {"type": "output", "data": text}, send_lock)
                    tail = decoder.decode(b"", final=True)
                    if tail:
                        ws_send_json(sock, {"type": "output", "data": tail}, send_lock)
                except Exception:  # noqa: BLE001
                    pass
                finally:
                    code = None
                    if proc is not None:
                        try:
                            code = proc.wait(timeout=2)
                        except Exception:  # noqa: BLE001
                            code = None
                    try:
                        ws_send_json(sock, {"type": "exit", "code": code}, send_lock)
                        ws_send(sock, 0x8, struct.pack("!H", 1000), send_lock)
                    except Exception:  # noqa: BLE001
                        pass

            threading.Thread(target=reader, daemon=True, name=f"console-{name}").start()

            while not stop_event.is_set():
                try:
                    _fin, opcode, payload = ws_recv(sock)
                except (ConnectionError, OSError):
                    break
                if opcode == 0x8:
                    break
                if opcode == 0x9:
                    try:
                        ws_send(sock, 0xA, payload, send_lock)
                    except OSError:
                        break
                    continue
                if opcode == 0xA:
                    continue
                if opcode not in (0x1, 0x2):
                    continue
                if opcode == 0x2:
                    try:
                        os.write(master_fd, payload)
                    except OSError:
                        break
                    continue
                try:
                    message = json.loads(payload.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError):
                    continue
                msg_type = message.get("type")
                if msg_type == "input":
                    data = message.get("data")
                    if isinstance(data, str) and data:
                        try:
                            os.write(master_fd, data.encode("utf-8"))
                        except OSError:
                            break
                elif msg_type == "resize":
                    try:
                        new_cols = int(message.get("cols", cols))
                        new_rows = int(message.get("rows", rows))
                    except (TypeError, ValueError):
                        continue
                    cols = max(10, min(400, new_cols))
                    rows = max(2, min(200, new_rows))
                    set_pty_size(master_fd, rows, cols)
                    if proc is not None:
                        try:
                            os.kill(proc.pid, signal.SIGWINCH)
                        except OSError:
                            pass
        except Exception as exc:  # noqa: BLE001
            try:
                ws_send_json(sock, {"type": "error", "message": str(exc)}, send_lock)
            except Exception:  # noqa: BLE001
                pass
        finally:
            stop_event.set()
            if proc is not None:
                try:
                    proc.terminate()
                except Exception:  # noqa: BLE001
                    pass
                try:
                    proc.wait(timeout=2)
                except Exception:  # noqa: BLE001
                    try:
                        proc.kill()
                    except Exception:  # noqa: BLE001
                        pass
            if master_fd >= 0:
                try:
                    os.close(master_fd)
                except OSError:
                    pass
            try:
                sock.close()
            except OSError:
                pass

    # ---------- routes ----------
    def do_GET(self) -> None:  # noqa: N802
        parsed = urlparse(self.path)
        path = unquote(parsed.path)
        try:
            if path == "/api/health":
                self.send_json({"ok": True, "service": "atrium-node", "name": CONFIG["name"], "version": VERSION})
                return
            if path == "/":
                self.send_json(
                    {
                        "ok": True,
                        "service": "atrium-node",
                        "version": VERSION,
                        "message": "API-only node agent. Use the mesh hub for provisioning.",
                    }
                )
                return
            if not self.require_auth():
                return
            if path == "/api/info":
                instances = []
                error = None
                try:
                    instances = list_instances()
                except IncusError as exc:
                    error = str(exc)
                self.send_json(
                    {
                        "ok": True,
                        "name": CONFIG["name"],
                        "zone": CONFIG.get("zone", ""),
                        "version": VERSION,
                        "host": host_info(),
                        "incus": incus_info(),
                        "kvm": os.path.exists("/dev/kvm"),
                        "images": IMAGES,
                        "instances_count": len(instances),
                        "incus_error": error,
                    }
                )
                return
            if path == "/api/instances":
                self.send_json({"ok": True, "instances": list_instances()})
                return
            parts = path.strip("/").split("/")
            if len(parts) == 4 and parts[:2] == ["api", "instances"] and parts[3] == "snapshots":
                self.send_json({"ok": True, "snapshots": list_snapshots(parts[2])})
                return
            if len(parts) == 4 and parts[:2] == ["api", "instances"] and parts[3] == "console":
                self.handle_console(parts[2], parse_qs(parsed.query))
                return
            self.send_error_json("Unknown API endpoint.", 404)
        except IncusError as exc:
            self.send_error_json(str(exc), 502)
        except ValueError as exc:
            self.send_error_json(str(exc), 400)
        except Exception as exc:  # noqa: BLE001
            self.send_error_json(f"Node agent error: {exc}", 500)

    def do_POST(self) -> None:  # noqa: N802
        parsed = urlparse(self.path)
        path = unquote(parsed.path)
        try:
            if not self.require_auth():
                return
            if path == "/api/instances":
                inst = create_instance(self.read_json())
                self.send_json({"ok": True, "instance": inst}, status=201)
                return
            parts = path.strip("/").split("/")
            if len(parts) == 4 and parts[:2] == ["api", "instances"] and parts[3] == "action":
                payload = self.read_json()
                action = str(payload.get("action", ""))
                output = instance_action(parts[2], action)
                self.send_json({"ok": True, "output": output})
                return
            if len(parts) == 4 and parts[:2] == ["api", "instances"] and parts[3] == "limits":
                payload = self.read_json()
                ingress = float(payload.get("ingress_mbps") or 0)
                egress = float(payload.get("egress_mbps") or 0)
                if ingress < 0 or egress < 0:
                    raise ValueError("Bandwidth limits cannot be negative.")
                output = set_bandwidth_limits(parts[2], ingress, egress)
                self.send_json({"ok": True, "output": output})
                return
            if len(parts) == 4 and parts[:2] == ["api", "instances"] and parts[3] == "snapshots":
                payload = self.read_json()
                snap = str(payload.get("name", "")).strip() or None
                output = snapshot_action(parts[2], "create", snap)
                self.send_json({"ok": True, "output": output})
                return
            if (
                len(parts) == 6
                and parts[:2] == ["api", "instances"]
                and parts[3] == "snapshots"
                and parts[5] == "restore"
            ):
                self.read_json()
                output = snapshot_action(parts[2], "restore", parts[4])
                self.send_json({"ok": True, "output": output})
                return
            self.send_error_json("Unknown API endpoint.", 404)
        except IncusError as exc:
            self.send_error_json(str(exc), 502)
        except ValueError as exc:
            self.send_error_json(str(exc), 400)
        except Exception as exc:  # noqa: BLE001
            self.send_error_json(f"Node agent error: {exc}", 500)

    def do_DELETE(self) -> None:  # noqa: N802
        parsed = urlparse(self.path)
        path = unquote(parsed.path)
        try:
            if not self.require_auth():
                return
            parts = path.strip("/").split("/")
            if len(parts) == 5 and parts[:2] == ["api", "instances"] and parts[3] == "snapshots":
                output = snapshot_action(parts[2], "delete", parts[4])
                self.send_json({"ok": True, "output": output})
                return
            self.send_error_json("Unknown API endpoint.", 404)
        except IncusError as exc:
            self.send_error_json(str(exc), 502)
        except Exception as exc:  # noqa: BLE001
            self.send_error_json(f"Node agent error: {exc}", 500)


def main() -> None:
    global CONFIG, CONFIG_PATH
    parser = argparse.ArgumentParser(description="Atrium node agent (API-only Incus service).")
    parser.add_argument("--config", default=str(CONFIG_PATH), help=f"Path to node config (default: {CONFIG_PATH})")
    parser.add_argument("--listen", default=None, help="Override bind address, e.g. 127.0.0.1:8790 or 100.x.y.z:8790")
    args = parser.parse_args()
    CONFIG_PATH = Path(args.config)
    CONFIG = load_config()
    if args.listen:
        CONFIG["listen"] = args.listen
    if ":" not in str(CONFIG.get("listen", "")):
        raise SystemExit("Listen address must be in host:port form.")
    host, _, port_text = str(CONFIG["listen"]).rpartition(":")
    host = host.strip("[]") or "127.0.0.1"
    port = int(port_text)
    server = ThreadingHTTPServer((host, port), Handler)
    print(f"Atrium node '{CONFIG['name']}' listening on http://{host}:{port}", flush=True)
    print(f"Config: {CONFIG_PATH}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        print("\nStopping Atrium node agent.", flush=True)
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
