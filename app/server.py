#!/usr/bin/env python3
"""Atrium mesh hub — control plane, auth, invites, quotas, and web UI.

One hub process serves one mesh: one owner (admin) and many guests. Nodes are
registered by the owner and reached over HTTP/WebSocket using per-node tokens;
browsers only ever talk to this hub.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import hmac
import http.cookies
import json
import os
import re
import secrets
import socket
import sqlite3
import ssl
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlparse

BASE_DIR = Path(__file__).resolve().parent
REPO_ROOT = BASE_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from common.images import IMAGES, IMAGE_BY_ID  # noqa: E402
from common.rates import parse_limit_value  # noqa: E402

HOST = os.environ.get("ATRIUM_APP_HOST", "127.0.0.1")
PORT = int(os.environ.get("ATRIUM_APP_PORT", "8787"))
DB_PATH = Path(os.environ.get("ATRIUM_DB", BASE_DIR / "data" / "atrium.db"))
STATIC_DIR = BASE_DIR / "static"
VERSION = "0.2.0"
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
SESSION_DAYS = 7

NAME_RE = re.compile(r"^[a-z][a-z0-9-]{1,60}[a-z0-9]$")
EMAIL_RE = re.compile(r"^[^@\s]+@[^@\s]+\.[^@\s]+$")
NODE_NAME_RE = re.compile(r"^[a-zA-Z0-9][a-zA-Z0-9._-]{0,50}$")

DEFAULT_GUEST_PERMISSIONS = {
    "allow_containers": True,
    "allow_vms": False,
    "max_instances": 2,
    "max_cpus": 2,
    "max_memory_mb": 2048,
    "max_disk_gb": 20,
    "max_cpus_total": 4,
    "max_memory_mb_total": 4096,
    "max_disk_gb_total": 40,
    "max_ingress_mbps": 0,
    "max_egress_mbps": 0,
    "allow_console": True,
    "allow_snapshots": True,
    "allowed_node_ids": [],
}

JOBS: dict[str, dict] = {}
JOBS_LOCK = threading.Lock()


class ApiError(Exception):
    def __init__(self, message: str, status: int = 400):
        super().__init__(message)
        self.status = status


class DeviceError(RuntimeError):
    pass


def now_iso() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def parse_time(value: str | None) -> datetime | None:
    if not value:
        return None
    try:
        return datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None


# ---------------------------------------------------------------------------
# Database
# ---------------------------------------------------------------------------
def get_db() -> sqlite3.Connection:
    DB_PATH.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(DB_PATH, timeout=20)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA foreign_keys = ON")
    return conn


SCHEMA = """
CREATE TABLE IF NOT EXISTS mesh (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    name TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    mesh_id INTEGER NOT NULL DEFAULT 1,
    email TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL CHECK(role IN ('owner','guest')),
    status TEXT NOT NULL DEFAULT 'active',
    permissions_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    token_hash TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL,
    expires_at TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS invites (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    mesh_id INTEGER NOT NULL DEFAULT 1,
    token_hash TEXT NOT NULL UNIQUE,
    email TEXT,
    role TEXT NOT NULL DEFAULT 'guest',
    permissions_json TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    used_at TEXT,
    used_by INTEGER,
    created_by INTEGER,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS nodes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    mesh_id INTEGER NOT NULL DEFAULT 1,
    name TEXT NOT NULL UNIQUE,
    url TEXT NOT NULL,
    token TEXT NOT NULL,
    zone TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'active',
    bandwidth_json TEXT NOT NULL DEFAULT '{"ingress_mbps":0,"egress_mbps":0}',
    info_json TEXT NOT NULL DEFAULT '{}',
    last_seen_at TEXT,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS instances (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    mesh_id INTEGER NOT NULL DEFAULT 1,
    node_id INTEGER NOT NULL,
    owner_user_id INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    image TEXT NOT NULL DEFAULT '',
    spec_json TEXT NOT NULL DEFAULT '{}',
    limits_json TEXT NOT NULL DEFAULT '{"ingress_mbps":0,"egress_mbps":0}',
    created_at TEXT NOT NULL,
    FOREIGN KEY(node_id) REFERENCES nodes(id) ON DELETE CASCADE,
    FOREIGN KEY(owner_user_id) REFERENCES users(id)
);
CREATE TABLE IF NOT EXISTS audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    mesh_id INTEGER NOT NULL DEFAULT 1,
    actor_user_id INTEGER,
    action TEXT NOT NULL,
    details_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL
);
"""


def init_db() -> None:
    conn = get_db()
    try:
        conn.execute("PRAGMA journal_mode = WAL")
        conn.executescript(SCHEMA)
        conn.commit()
    finally:
        conn.close()


def audit(actor_id: int | None, action: str, details: dict | None = None) -> None:
    conn = get_db()
    try:
        conn.execute(
            "INSERT INTO audit (actor_user_id, action, details_json, created_at) VALUES (?, ?, ?, ?)",
            (actor_id, action, json.dumps(details or {}), now_iso()),
        )
        conn.commit()
    except sqlite3.Error:
        pass
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# Auth / permissions helpers
# ---------------------------------------------------------------------------
def hash_password(password: str) -> str:
    salt = secrets.token_bytes(16)
    derived = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt, 200_000)
    return f"pbkdf2_sha256$200000${salt.hex()}${derived.hex()}"


def verify_password(password: str, stored: str) -> bool:
    try:
        scheme, rounds, salt_hex, hash_hex = stored.split("$")
        if scheme != "pbkdf2_sha256":
            return False
        derived = hashlib.pbkdf2_hmac(
            "sha256", password.encode("utf-8"), bytes.fromhex(salt_hex), int(rounds)
        )
        return hmac.compare_digest(derived.hex(), hash_hex)
    except (ValueError, TypeError):
        return False


def token_hash(token: str) -> str:
    return hashlib.sha256(token.encode("utf-8")).hexdigest()


def normalize_permissions(raw) -> dict:
    perms = dict(DEFAULT_GUEST_PERMISSIONS)
    if not isinstance(raw, dict):
        return perms
    for key in ("allow_containers", "allow_vms", "allow_console", "allow_snapshots"):
        if key in raw:
            perms[key] = bool(raw[key])
    bounds = {
        "max_instances": (1, 100),
        "max_cpus": (1, 64),
        "max_memory_mb": (128, 65536),
        "max_disk_gb": (2, 1000),
        "max_cpus_total": (1, 512),
        "max_memory_mb_total": (128, 262144),
        "max_disk_gb_total": (2, 10000),
        "max_ingress_mbps": (0, 100000),
        "max_egress_mbps": (0, 100000),
    }
    for key, (low, high) in bounds.items():
        if key not in raw or raw[key] in (None, ""):
            continue
        try:
            value = int(raw[key])
        except (TypeError, ValueError) as exc:
            raise ApiError(f"Permission '{key}' must be an integer.") from exc
        if not low <= value <= high:
            raise ApiError(f"Permission '{key}' must be between {low} and {high}.")
        perms[key] = value
    if perms["max_cpus_total"] < perms["max_cpus"]:
        perms["max_cpus_total"] = perms["max_cpus"]
    if perms["max_memory_mb_total"] < perms["max_memory_mb"]:
        perms["max_memory_mb_total"] = perms["max_memory_mb"]
    if perms["max_disk_gb_total"] < perms["max_disk_gb"]:
        perms["max_disk_gb_total"] = perms["max_disk_gb"]
    if "allowed_node_ids" in raw and isinstance(raw["allowed_node_ids"], list):
        ids: list[int] = []
        for item in raw["allowed_node_ids"]:
            try:
                node_id = int(item)
            except (TypeError, ValueError):
                continue
            if node_id not in ids:
                ids.append(node_id)
        perms["allowed_node_ids"] = ids
    return perms


def guest_permissions(user) -> dict:
    return normalize_permissions(json.loads(user["permissions_json"] or "{}"))


def owner_permissions() -> dict:
    return {
        "all": True,
        "allow_containers": True,
        "allow_vms": True,
        "allow_console": True,
        "allow_snapshots": True,
        "unlimited": True,
    }


def public_user(user) -> dict:
    is_owner = user["role"] == "owner"
    perms = owner_permissions() if is_owner else guest_permissions(user)
    return {
        "id": user["id"],
        "email": user["email"],
        "display_name": user["display_name"],
        "role": user["role"],
        "status": user["status"],
        "permissions": perms,
        "created_at": user["created_at"],
    }


def create_session(conn: sqlite3.Connection, user_id: int) -> str:
    token = secrets.token_urlsafe(32)
    expires = (datetime.now(timezone.utc) + timedelta(days=SESSION_DAYS)).isoformat(timespec="seconds").replace("+00:00", "Z")
    conn.execute(
        "INSERT INTO sessions (token_hash, user_id, expires_at, created_at) VALUES (?, ?, ?, ?)",
        (token_hash(token), user_id, expires, now_iso()),
    )
    return token


def setup_required() -> bool:
    conn = get_db()
    try:
        mesh = conn.execute("SELECT id FROM mesh WHERE id = 1").fetchone()
        owner = conn.execute("SELECT id FROM users WHERE role = 'owner' LIMIT 1").fetchone()
        return mesh is None or owner is None
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# Device client
# ---------------------------------------------------------------------------
def device_request(node: dict, method: str, path: str, payload: dict | None = None, timeout: int = 15) -> dict:
    url = str(node["url"]).rstrip("/") + path
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers = {"Authorization": f"Bearer {node['token']}"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    request = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            body = response.read().decode("utf-8")
            parsed = json.loads(body) if body.strip() else {}
            if not isinstance(parsed, dict):
                raise DeviceError("Node returned an invalid response.")
            if parsed.get("ok") is False:
                raise DeviceError(str(parsed.get("error") or "Node request failed."))
            return parsed
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        message = f"Node '{node.get('name', '?')}' returned HTTP {exc.code}"
        try:
            parsed = json.loads(body)
            if isinstance(parsed, dict) and parsed.get("error"):
                message = str(parsed["error"])
        except json.JSONDecodeError:
            pass
        raise DeviceError(message) from exc
    except urllib.error.URLError as exc:
        raise DeviceError(f"Cannot reach node '{node.get('name', '?')}': {exc.reason}") from exc
    except (socket.timeout, TimeoutError) as exc:
        raise DeviceError(f"Node '{node.get('name', '?')}' timed out.") from exc
    except DeviceError:
        raise
    except Exception as exc:  # noqa: BLE001
        raise DeviceError(f"Node request failed: {exc}") from exc


def node_row_to_dict(row) -> dict:
    return {
        "id": row["id"],
        "name": row["name"],
        "url": row["url"],
        "token": row["token"],
        "zone": row["zone"],
        "status": row["status"],
        "bandwidth": json.loads(row["bandwidth_json"] or '{"ingress_mbps":0,"egress_mbps":0}'),
        "info": json.loads(row["info_json"] or "{}"),
        "last_seen_at": row["last_seen_at"],
        "created_at": row["created_at"],
    }


def public_node(node: dict, online: bool | None = None) -> dict:
    out = {k: v for k, v in node.items() if k != "token"}
    if online is not None:
        out["online"] = online
    return out


# ---------------------------------------------------------------------------
# Jobs
# ---------------------------------------------------------------------------
def new_job(user_id: int, kind: str, title: str, func) -> dict:
    job_id = uuid.uuid4().hex[:12]
    job = {
        "id": job_id,
        "user_id": user_id,
        "kind": kind,
        "title": title,
        "status": "running",
        "output": "",
        "error": None,
        "created_at": now_iso(),
        "finished_at": None,
    }
    with JOBS_LOCK:
        JOBS[job_id] = job

    def worker() -> None:
        try:
            output = func()
            with JOBS_LOCK:
                job["status"] = "success"
                job["output"] = output or ""
        except Exception as exc:  # noqa: BLE001
            with JOBS_LOCK:
                job["status"] = "error"
                job["error"] = str(exc)
        finally:
            with JOBS_LOCK:
                job["finished_at"] = now_iso()

    threading.Thread(target=worker, daemon=True, name=f"job-{job_id}").start()
    return dict(job)


def get_job(job_id: str) -> dict | None:
    with JOBS_LOCK:
        job = JOBS.get(job_id)
        return dict(job) if job else None


def prune_jobs() -> None:
    cutoff = time.time() - 3600
    with JOBS_LOCK:
        for job_id in list(JOBS):
            finished = JOBS[job_id].get("finished_at")
            if not finished:
                continue
            stamp = parse_time(finished)
            if stamp and stamp.timestamp() < cutoff:
                del JOBS[job_id]


# ---------------------------------------------------------------------------
# Domain helpers
# ---------------------------------------------------------------------------
def mesh_info() -> dict:
    conn = get_db()
    try:
        mesh = conn.execute("SELECT * FROM mesh WHERE id = 1").fetchone()
        return {"name": mesh["name"], "created_at": mesh["created_at"]} if mesh else {}
    finally:
        conn.close()


def get_nodes(conn: sqlite3.Connection) -> list[dict]:
    rows = conn.execute("SELECT * FROM nodes ORDER BY name").fetchall()
    return [node_row_to_dict(row) for row in rows]


def get_instance_row(conn: sqlite3.Connection, name: str) -> sqlite3.Row | None:
    return conn.execute(
        "SELECT i.*, n.name AS node_name, u.display_name AS owner_name "
        "FROM instances i JOIN nodes n ON n.id = i.node_id JOIN users u ON u.id = i.owner_user_id "
        "WHERE i.name = ?",
        (name,),
    ).fetchone()


def access_instance(conn: sqlite3.Connection, user: dict, name: str, permission: str | None = None) -> tuple[dict, dict]:
    row = conn.execute(
        "SELECT i.*, n.name AS node_name, u.display_name AS owner_name "
        "FROM instances i JOIN nodes n ON n.id = i.node_id JOIN users u ON u.id = i.owner_user_id "
        "WHERE i.name = ?",
        (name,),
    ).fetchone()
    if not row:
        raise ApiError(f"No instance named '{name}'.", 404)
    if user["role"] != "owner" and row["owner_user_id"] != user["id"]:
        raise ApiError(f"No instance named '{name}'.", 404)
    if permission and user["role"] != "owner" and not guest_permissions(user).get(permission):
        raise ApiError("You do not have permission to do that.", 403)
    node_row = conn.execute("SELECT * FROM nodes WHERE id = ?", (row["node_id"],)).fetchone()
    if not node_row:
        raise ApiError("The node for this instance no longer exists.", 502)
    return dict(row), node_row_to_dict(node_row)


def node_bandwidth(node: dict) -> tuple[float, float]:
    bw = node.get("bandwidth") or {}
    return float(bw.get("ingress_mbps") or 0), float(bw.get("egress_mbps") or 0)


def node_allocation(conn: sqlite3.Connection, node_id: int, exclude_name: str | None = None) -> tuple[float, float]:
    ingress = 0.0
    egress = 0.0
    for row in conn.execute("SELECT name, limits_json FROM instances WHERE node_id = ?", (node_id,)).fetchall():
        if exclude_name and row["name"] == exclude_name:
            continue
        limits = json.loads(row["limits_json"] or "{}")
        ingress += float(limits.get("ingress_mbps") or 0)
        egress += float(limits.get("egress_mbps") or 0)
    return ingress, egress


def resolve_bandwidth(
    requested_ingress: float,
    requested_egress: float,
    perms: dict | None,
    node: dict,
    alloc_ingress: float,
    alloc_egress: float,
) -> tuple[float, float]:
    budget_ingress, budget_egress = node_bandwidth(node)
    cap_ingress = float(perms.get("max_ingress_mbps") or 0) if perms else 0.0
    cap_egress = float(perms.get("max_egress_mbps") or 0) if perms else 0.0

    def one(requested: float, cap: float, used: float, budget: float, label: str) -> float:
        if cap > 0:
            if requested <= 0:
                requested = cap
            elif requested > cap + 1e-9:
                raise ApiError(
                    f"Requested {label} limit {requested:g} Mbps exceeds your per-instance allowance ({cap:g} Mbps)."
                )
        if budget > 0:
            remaining = max(0.0, budget - used)
            if requested <= 0:
                requested = remaining
                if requested <= 0:
                    raise ApiError(
                        f"No {label} bandwidth budget remaining on node '{node['name']}' "
                        f"({budget:g} Mbps total). Ask the mesh admin to adjust the budget."
                    )
            elif requested > remaining + 1e-9:
                raise ApiError(
                    f"Requested {label} limit {requested:g} Mbps exceeds the remaining node budget "
                    f"({remaining:g} Mbps of {budget:g} Mbps)."
                )
        return requested

    return (
        one(requested_ingress, cap_ingress, alloc_ingress, budget_ingress, "download"),
        one(requested_egress, cap_egress, alloc_egress, budget_egress, "upload"),
    )


def parse_instance_payload(payload: dict) -> dict:
    name = str(payload.get("name", "")).strip()
    if not NAME_RE.match(name):
        raise ApiError(
            "Name must be 3–63 characters, lowercase letters/numbers/hyphens, "
            "start with a letter and end with a letter or number."
        )
    kind = str(payload.get("kind", "container"))
    if kind not in ("container", "vm"):
        raise ApiError("Kind must be container or vm.")
    image = IMAGE_BY_ID.get(str(payload.get("image", "")).strip())
    if not image:
        raise ApiError("Choose one of the supported images.")
    if kind not in image["kinds"]:
        raise ApiError(f"{image['name']} does not support {kind}.")
    try:
        cpus = int(payload.get("cpus", 1))
        memory_mb = int(payload.get("memory_mb", 512))
        disk_gb = int(payload.get("disk_gb", 8))
    except (TypeError, ValueError) as exc:
        raise ApiError("CPU, memory and disk must be numbers.") from exc
    if not 1 <= cpus <= 64:
        raise ApiError("CPUs must be between 1 and 64.")
    if not 128 <= memory_mb <= 65536:
        raise ApiError("Memory must be between 128 MiB and 64 GiB.")
    min_disk = 8 if kind == "vm" else 2
    if not min_disk <= disk_gb <= 1000:
        raise ApiError(f"Disk must be between {min_disk} and 1000 GiB.")
    ingress = parse_limit_value(payload.get("ingress_mbps"), "Download limit")
    egress = parse_limit_value(payload.get("egress_mbps"), "Upload limit")
    node_id = payload.get("node_id")
    try:
        node_id = int(node_id) if node_id not in (None, "") else None
    except (TypeError, ValueError) as exc:
        raise ApiError("Invalid node id.") from exc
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
        "node_id": node_id,
    }


def choose_node(conn: sqlite3.Connection, user: dict, spec: dict) -> dict:
    nodes = get_nodes(conn)
    if user["role"] != "owner":
        perms = guest_permissions(user)
        if spec["kind"] == "container" and not perms["allow_containers"]:
            raise ApiError("Your account is not allowed to create system containers.", 403)
        if spec["kind"] == "vm" and not perms["allow_vms"]:
            raise ApiError("Your account is not allowed to create virtual machines.", 403)
        allowed_ids = perms.get("allowed_node_ids") or []
        if allowed_ids:
            nodes = [n for n in nodes if n["id"] in allowed_ids]
    if spec["node_id"] is not None:
        nodes = [n for n in nodes if n["id"] == spec["node_id"]]
    if not nodes:
        raise ApiError("No matching node is available for this instance.", 409)
    for node in nodes:
        if spec["kind"] == "vm":
            info = node.get("info") or {}
            if info.get("kvm") is False:
                continue
        return node
    raise ApiError("No available node supports virtual machines.", 409)


def check_quotas(conn: sqlite3.Connection, user: dict, spec: dict) -> None:
    if user["role"] == "owner":
        return
    perms = guest_permissions(user)
    rows = conn.execute("SELECT spec_json FROM instances WHERE owner_user_id = ?", (user["id"],)).fetchall()
    specs = [json.loads(r["spec_json"] or "{}") for r in rows]
    if len(specs) >= perms["max_instances"]:
        raise ApiError(f"Instance quota reached ({perms['max_instances']} allowed).", 403)
    if spec["cpus"] > perms["max_cpus"]:
        raise ApiError(f"CPUs per instance is limited to {perms['max_cpus']}.", 403)
    if spec["memory_mb"] > perms["max_memory_mb"]:
        raise ApiError(f"Memory per instance is limited to {perms['max_memory_mb']} MiB.", 403)
    if spec["disk_gb"] > perms["max_disk_gb"]:
        raise ApiError(f"Disk per instance is limited to {perms['max_disk_gb']} GiB.", 403)
    total_cpus = sum(int(s.get("cpus") or 0) for s in specs) + spec["cpus"]
    total_mem = sum(int(s.get("memory_mb") or 0) for s in specs) + spec["memory_mb"]
    total_disk = sum(int(s.get("disk_gb") or 0) for s in specs) + spec["disk_gb"]
    if total_cpus > perms["max_cpus_total"]:
        raise ApiError(f"Total CPU quota reached ({perms['max_cpus_total']} vCPUs).", 403)
    if total_mem > perms["max_memory_mb_total"]:
        raise ApiError(f"Total memory quota reached ({perms['max_memory_mb_total']} MiB).", 403)
    if total_disk > perms["max_disk_gb_total"]:
        raise ApiError(f"Total disk quota reached ({perms['max_disk_gb_total']} GiB).", 403)


def build_overview(user: dict) -> dict:
    conn = get_db()
    try:
        mesh = conn.execute("SELECT * FROM mesh WHERE id = 1").fetchone()
        owner_row = conn.execute("SELECT id FROM users WHERE role = 'owner' LIMIT 1").fetchone()
        owner_id = owner_row["id"] if owner_row else None
        nodes = get_nodes(conn)
        live_by_node: dict[int, tuple[bool, list[dict]]] = {}
        for node in nodes:
            online = False
            live: list[dict] = []
            try:
                info = device_request(node, "GET", "/api/info", timeout=3)
                conn.execute(
                    "UPDATE nodes SET info_json = ?, last_seen_at = ? WHERE id = ?",
                    (json.dumps(info), now_iso(), node["id"]),
                )
                node["info"] = info
                online = True
            except DeviceError:
                node["info"] = node.get("info") or {}
            if online:
                try:
                    live = device_request(node, "GET", "/api/instances", timeout=4).get("instances") or []
                except DeviceError:
                    online = False
                    live = []
            live_by_node[node["id"]] = (online, live)
        conn.commit()

        # Owner dashboard adopts instances that already existed on a node before
        # the hub first saw them, so they stay visible and manageable.
        if user["role"] == "owner" and owner_id:
            known = {r["name"] for r in conn.execute("SELECT name FROM instances").fetchall()}
            for node in nodes:
                online, live = live_by_node.get(node["id"], (False, []))
                if not online:
                    continue
                for inst in live:
                    inst_name = inst.get("name")
                    if not inst_name or inst_name in known:
                        continue
                    memory_mb = 0
                    mem_text = str(inst.get("memory") or "")
                    m = re.match(r"^([0-9.]+)\s*([MG])i?B$", mem_text, re.I)
                    if m:
                        memory_mb = int(float(m.group(1)) * (1024 if m.group(2).upper() == "G" else 1))
                    disk_gb = 0
                    disk_text = str(inst.get("disk") or "")
                    m = re.match(r"^([0-9.]+)\s*G", disk_text, re.I)
                    if m:
                        disk_gb = int(float(m.group(1)))
                    try:
                        cpus = int(str(inst.get("cpu") or 1))
                    except ValueError:
                        cpus = 1
                    spec = {"cpus": cpus, "memory_mb": memory_mb, "disk_gb": disk_gb}
                    limits = {
                        "ingress_mbps": float(inst.get("ingress_mbps") or 0),
                        "egress_mbps": float(inst.get("egress_mbps") or 0),
                    }
                    conn.execute(
                        "INSERT OR IGNORE INTO instances (node_id, owner_user_id, name, kind, image, spec_json, limits_json, created_at) "
                        "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                        (
                            node["id"],
                            owner_id,
                            inst_name,
                            inst.get("kind") or "container",
                            inst.get("image") or "",
                            json.dumps(spec),
                            json.dumps(limits),
                            inst.get("created_at") or now_iso(),
                        ),
                    )
                    known.add(inst_name)
            conn.commit()

        rows = conn.execute(
            "SELECT i.*, n.name AS node_name, u.display_name AS owner_name "
            "FROM instances i JOIN nodes n ON n.id = i.node_id JOIN users u ON u.id = i.owner_user_id "
            "ORDER BY i.name"
        ).fetchall()
        instances = []
        for row in rows:
            online, live = live_by_node.get(row["node_id"], (False, []))
            match = next((x for x in live if x.get("name") == row["name"]), None)
            if online and match is None:
                conn.execute("DELETE FROM instances WHERE id = ?", (row["id"],))
                conn.commit()
                continue
            if user["role"] != "owner" and row["owner_user_id"] != user["id"]:
                continue
            spec = json.loads(row["spec_json"] or "{}")
            limits = json.loads(row["limits_json"] or "{}")
            item = {
                "id": row["id"],
                "name": row["name"],
                "node_id": row["node_id"],
                "node_name": row["node_name"],
                "owner_user_id": row["owner_user_id"],
                "owner_name": row["owner_name"],
                "kind": row["kind"],
                "image": row["image"],
                "spec": spec,
                "limits": limits,
                "ingress_mbps": float(limits.get("ingress_mbps") or 0),
                "egress_mbps": float(limits.get("egress_mbps") or 0),
                "created_at": row["created_at"],
                "status": "node offline",
                "ips": [],
                "snapshot_count": 0,
            }
            if match:
                item.update(
                    {
                        "status": match.get("status") or "unknown",
                        "ips": match.get("ips") or [],
                        "description": match.get("description") or "",
                        "image_desc": match.get("image") or row["image"],
                        "cpu": match.get("cpu") or str(spec.get("cpus") or ""),
                        "memory": match.get("memory") or "",
                        "disk": match.get("disk") or "",
                        "ingress_mbps": float(match.get("ingress_mbps") or limits.get("ingress_mbps") or 0),
                        "egress_mbps": float(match.get("egress_mbps") or limits.get("egress_mbps") or 0),
                        "snapshot_count": match.get("snapshot_count") or 0,
                        "processes": match.get("processes"),
                    }
                )
            instances.append(item)

        out_nodes = []
        if user["role"] == "owner":
            for node in nodes:
                online, _ = live_by_node.get(node["id"], (False, []))
                out_nodes.append(public_node(node, online=online))
            guest_count = conn.execute("SELECT COUNT(*) AS c FROM users WHERE role = 'guest'").fetchone()["c"]
        else:
            guest_count = None
        counts = {
            "total": len(instances),
            "running": sum(1 for i in instances if str(i["status"]).lower() == "running"),
            "containers": sum(1 for i in instances if i["kind"] == "container"),
            "vms": sum(1 for i in instances if i["kind"] == "vm"),
        }
        return {
            "mesh": {"name": mesh["name"], "created_at": mesh["created_at"]} if mesh else {},
            "user": public_user(user),
            "images": IMAGES,
            "nodes": out_nodes,
            "instances": instances,
            "counts": counts,
            "guest_count": guest_count,
            "node_count": len(out_nodes),
            "server_time": now_iso(),
        }
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# Node / invite / user operations
# ---------------------------------------------------------------------------
def create_node(owner: dict, payload: dict) -> dict:
    name = str(payload.get("name", "")).strip()
    if not NODE_NAME_RE.match(name):
        raise ApiError("Node name may use letters, numbers, dots, underscores and hyphens (max 51 chars).")
    url = str(payload.get("url", "")).strip().rstrip("/")
    if not re.match(r"^https?://[^\s/]+", url):
        raise ApiError("Node URL must start with http:// or https://.")
    token = str(payload.get("token", "")).strip()
    if len(token) < 16:
        raise ApiError("Node token looks too short (copy it from the node's node.json).")
    zone = str(payload.get("zone", "")).strip()[:64]
    ingress_budget = parse_limit_value(payload.get("ingress_mbps"), "Download budget")
    egress_budget = parse_limit_value(payload.get("egress_mbps"), "Upload budget")
    probe = {"name": name, "url": url, "token": token}
    try:
        info = device_request(probe, "GET", "/api/info", timeout=10)
    except DeviceError as exc:
        raise ApiError(f"Could not verify node: {exc}", 502) from exc
    conn = get_db()
    try:
        existing = conn.execute("SELECT id FROM nodes WHERE name = ?", (name,)).fetchone()
        if existing:
            raise ApiError(f"A node named '{name}' already exists.", 409)
        try:
            cur = conn.execute(
                "INSERT INTO nodes (name, url, token, zone, bandwidth_json, info_json, last_seen_at, created_at) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    name,
                    url,
                    token,
                    zone,
                    json.dumps({"ingress_mbps": ingress_budget, "egress_mbps": egress_budget}),
                    json.dumps(info),
                    now_iso(),
                    now_iso(),
                ),
            )
        except sqlite3.IntegrityError as exc:
            raise ApiError(f"A node named '{name}' already exists.", 409) from exc
        conn.commit()
        audit(owner["id"], "node.add", {"node": name})
        node = node_row_to_dict(conn.execute("SELECT * FROM nodes WHERE id = ?", (cur.lastrowid,)).fetchone())
        return public_node(node, online=True)
    finally:
        conn.close()


def update_node(owner: dict, node_id: int, payload: dict) -> dict:
    conn = get_db()
    try:
        row = conn.execute("SELECT * FROM nodes WHERE id = ?", (node_id,)).fetchone()
        if not row:
            raise ApiError("Node not found.", 404)
        node = node_row_to_dict(row)
        url = str(payload.get("url", node["url"])).strip().rstrip("/")
        token = str(payload.get("token", node["token"])).strip()
        zone = str(payload.get("zone", node["zone"])).strip()[:64]
        if not re.match(r"^https?://[^\s/]+", url):
            raise ApiError("Node URL must start with http:// or https://.")
        bw = dict(node["bandwidth"])
        if "ingress_mbps" in payload:
            bw["ingress_mbps"] = parse_limit_value(payload.get("ingress_mbps"), "Download budget")
        if "egress_mbps" in payload:
            bw["egress_mbps"] = parse_limit_value(payload.get("egress_mbps"), "Upload budget")
        info = node.get("info") or {}
        if url != node["url"] or token != node["token"]:
            try:
                info = device_request({"name": node["name"], "url": url, "token": token}, "GET", "/api/info", timeout=10)
            except DeviceError as exc:
                raise ApiError(f"Could not verify node: {exc}", 502) from exc
        conn.execute(
            "UPDATE nodes SET url = ?, token = ?, zone = ?, bandwidth_json = ?, info_json = ? WHERE id = ?",
            (url, token, zone, json.dumps(bw), json.dumps(info), node_id),
        )
        conn.commit()
        audit(owner["id"], "node.update", {"node": node["name"]})
        return public_node(node_row_to_dict(conn.execute("SELECT * FROM nodes WHERE id = ?", (node_id,)).fetchone()), online=True)
    finally:
        conn.close()


def delete_node(owner: dict, node_id: int) -> None:
    conn = get_db()
    try:
        row = conn.execute("SELECT * FROM nodes WHERE id = ?", (node_id,)).fetchone()
        if not row:
            raise ApiError("Node not found.", 404)
        conn.execute("DELETE FROM nodes WHERE id = ?", (node_id,))
        conn.commit()
        audit(owner["id"], "node.remove", {"node": row["name"]})
    finally:
        conn.close()


def create_invite(owner: dict, payload: dict) -> dict:
    email = str(payload.get("email") or "").strip().lower() or None
    if email and not EMAIL_RE.match(email):
        raise ApiError("Invalid email address.")
    try:
        expires_hours = int(payload.get("expires_hours") or 72)
    except (TypeError, ValueError) as exc:
        raise ApiError("Invite expiry must be a number of hours.") from exc
    if not 1 <= expires_hours <= 720:
        raise ApiError("Invite expiry must be between 1 and 720 hours.")
    perms = normalize_permissions(payload.get("permissions"))
    token = secrets.token_urlsafe(24)
    expires = (datetime.now(timezone.utc) + timedelta(hours=expires_hours)).isoformat(timespec="seconds").replace("+00:00", "Z")
    conn = get_db()
    try:
        cur = conn.execute(
            "INSERT INTO invites (token_hash, email, role, permissions_json, expires_at, created_by, created_at) "
            "VALUES (?, ?, 'guest', ?, ?, ?, ?)",
            (token_hash(token), email, json.dumps(perms), expires, owner["id"], now_iso()),
        )
        conn.commit()
        audit(owner["id"], "invite.create", {"email": email})
        return {
            "id": cur.lastrowid,
            "token": token,
            "accept_url": f"/invite/{token}",
            "email": email,
            "role": "guest",
            "permissions": perms,
            "expires_at": expires,
        }
    finally:
        conn.close()


def list_invites() -> list[dict]:
    conn = get_db()
    try:
        rows = conn.execute(
            "SELECT i.*, u.display_name AS used_by_name FROM invites i LEFT JOIN users u ON u.id = i.used_by ORDER BY i.id DESC"
        ).fetchall()
        out = []
        for row in rows:
            used_by = row["used_by"]
            expires = parse_time(row["expires_at"])
            valid = used_by is None and expires is not None and expires > datetime.now(timezone.utc)
            out.append(
                {
                    "id": row["id"],
                    "email": row["email"],
                    "role": row["role"],
                    "permissions": json.loads(row["permissions_json"] or "{}"),
                    "expires_at": row["expires_at"],
                    "used_at": row["used_at"],
                    "used_by": used_by,
                    "used_by_name": row["used_by_name"],
                    "valid": valid,
                    "created_at": row["created_at"],
                }
            )
        return out
    finally:
        conn.close()


def get_invite_by_token(token: str) -> sqlite3.Row:
    conn = get_db()
    try:
        row = conn.execute("SELECT * FROM invites WHERE token_hash = ?", (token_hash(token),)).fetchone()
        if not row:
            raise ApiError("Invite not found.", 404)
        if row["used_by"] is not None:
            raise ApiError("This invite has already been used.", 410)
        expires = parse_time(row["expires_at"])
        if not expires or expires <= datetime.now(timezone.utc):
            raise ApiError("This invite has expired.", 410)
        return row
    finally:
        conn.close()


def accept_invite(token: str, payload: dict) -> tuple[str, dict]:
    invite = get_invite_by_token(token)
    email = (invite["email"] or str(payload.get("email") or "")).strip().lower()
    if not EMAIL_RE.match(email):
        raise ApiError("Enter a valid email address.")
    display_name = str(payload.get("display_name") or "").strip() or email.split("@")[0]
    password = str(payload.get("password") or "")
    if len(password) < 8:
        raise ApiError("Password must be at least 8 characters.")
    perms = normalize_permissions(json.loads(invite["permissions_json"] or "{}"))
    conn = get_db()
    try:
        if conn.execute("SELECT id FROM users WHERE email = ?", (email,)).fetchone():
            raise ApiError("An account with that email already exists on this mesh.", 409)
        cur = conn.execute(
            "INSERT INTO users (email, display_name, password_hash, role, status, permissions_json, created_at) "
            "VALUES (?, ?, ?, 'guest', 'active', ?, ?)",
            (email, display_name, hash_password(password), json.dumps(perms), now_iso()),
        )
        user_id = cur.lastrowid
        conn.execute("UPDATE invites SET used_at = ?, used_by = ? WHERE id = ?", (now_iso(), user_id, invite["id"]))
        session_token = create_session(conn, user_id)
        conn.commit()
        user = dict(conn.execute("SELECT * FROM users WHERE id = ?", (user_id,)).fetchone())
        audit(user_id, "invite.accept", {"email": email})
        return session_token, user
    finally:
        conn.close()


def list_users() -> list[dict]:
    conn = get_db()
    try:
        rows = conn.execute("SELECT * FROM users ORDER BY id").fetchall()
        out = []
        for row in rows:
            item = public_user(row)
            if row["role"] == "guest":
                owned = conn.execute("SELECT COUNT(*) AS c FROM instances WHERE owner_user_id = ?", (row["id"],)).fetchone()["c"]
                item["instance_count"] = owned
            out.append(item)
        return out
    finally:
        conn.close()


def update_user(owner: dict, user_id: int, payload: dict) -> dict:
    conn = get_db()
    try:
        row = conn.execute("SELECT * FROM users WHERE id = ?", (user_id,)).fetchone()
        if not row:
            raise ApiError("User not found.", 404)
        if row["role"] == "owner":
            raise ApiError("The mesh owner account cannot be modified here.", 400)
        perms = json.loads(row["permissions_json"] or "{}")
        if "permissions" in payload:
            perms = normalize_permissions(payload.get("permissions"))
        status = row["status"]
        if "status" in payload:
            if payload["status"] not in ("active", "suspended"):
                raise ApiError("Status must be active or suspended.")
            status = payload["status"]
        conn.execute(
            "UPDATE users SET permissions_json = ?, status = ? WHERE id = ?",
            (json.dumps(perms), status, user_id),
        )
        if status != "active":
            conn.execute("DELETE FROM sessions WHERE user_id = ?", (user_id,))
        conn.commit()
        audit(owner["id"], "user.update", {"user": row["email"], "status": status})
        return public_user(conn.execute("SELECT * FROM users WHERE id = ?", (user_id,)).fetchone())
    finally:
        conn.close()


def delete_user(owner: dict, user_id: int) -> None:
    conn = get_db()
    try:
        row = conn.execute("SELECT * FROM users WHERE id = ?", (user_id,)).fetchone()
        if not row:
            raise ApiError("User not found.", 404)
        if row["role"] == "owner":
            raise ApiError("The mesh owner account cannot be deleted.", 400)
        owned = conn.execute("SELECT COUNT(*) AS c FROM instances WHERE owner_user_id = ?", (user_id,)).fetchone()["c"]
        if owned:
            raise ApiError("This guest still owns instances. Delete their instances before removing the account.", 409)
        conn.execute("DELETE FROM sessions WHERE user_id = ?", (user_id,))
        conn.execute("DELETE FROM users WHERE id = ?", (user_id,))
        conn.commit()
        audit(owner["id"], "user.delete", {"user": row["email"]})
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# Instance operations
# ---------------------------------------------------------------------------
def create_instance(user: dict, payload: dict) -> dict:
    spec = parse_instance_payload(payload)
    conn = get_db()
    try:
        if conn.execute("SELECT id FROM instances WHERE name = ?", (spec["name"],)).fetchone():
            raise ApiError(f"An instance named '{spec['name']}' already exists.", 409)
        node = choose_node(conn, user, spec)
        check_quotas(conn, user, spec)
        perms = owner_permissions() if user["role"] == "owner" else guest_permissions(user)
        alloc_ingress, alloc_egress = node_allocation(conn, node["id"])
        ingress = float(perms.get("max_ingress_mbps") or 0) if user["role"] == "guest" else 0.0
        egress = float(perms.get("max_egress_mbps") or 0) if user["role"] == "guest" else 0.0
        ingress, egress = resolve_bandwidth(
            spec["ingress_mbps"],
            spec["egress_mbps"],
            perms if user["role"] == "guest" else None,
            node,
            alloc_ingress,
            alloc_egress,
        )
        device_payload = {
            "name": spec["name"],
            "kind": spec["kind"],
            "image": spec["image"]["id"],
            "cpus": spec["cpus"],
            "memory_mb": spec["memory_mb"],
            "disk_gb": spec["disk_gb"],
            "start": spec["start"],
            "ingress_mbps": ingress,
            "egress_mbps": egress,
        }
        node_dict = node
        spec_json = json.dumps(
            {
                "cpus": spec["cpus"],
                "memory_mb": spec["memory_mb"],
                "disk_gb": spec["disk_gb"],
                "start": spec["start"],
            }
        )
        limits_json = json.dumps({"ingress_mbps": ingress, "egress_mbps": egress})
        owner_id = user["id"]

        def work() -> str:
            response = device_request(node_dict, "POST", "/api/instances", device_payload, timeout=1800)
            inst = response.get("instance") or {}
            conn2 = get_db()
            try:
                try:
                    conn2.execute(
                        "INSERT INTO instances (node_id, owner_user_id, name, kind, image, spec_json, limits_json, created_at) "
                        "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                        (
                            node_dict["id"],
                            owner_id,
                            spec["name"],
                            spec["kind"],
                            inst.get("image") or spec["image"]["name"],
                            spec_json,
                            limits_json,
                            now_iso(),
                        ),
                    )
                except sqlite3.IntegrityError:
                    # Name raced with another create; remove the remote instance.
                    try:
                        device_request(node_dict, "POST", f"/api/instances/{spec['name']}/action", {"action": "delete"}, timeout=120)
                    except DeviceError:
                        pass
                    raise ApiError(f"An instance named '{spec['name']}' already exists.", 409)
                conn2.commit()
            finally:
                conn2.close()
            return f"Created {spec['kind']} '{spec['name']}' on node '{node_dict['name']}'"

        title = f"Create {spec['kind']} '{spec['name']}' from {spec['image']['name']} on {node_dict['name']}"
        return new_job(owner_id, "create", title, work)
    finally:
        conn.close()


def instance_action(user: dict, name: str, action: str) -> dict:
    if action not in ("start", "stop", "restart", "freeze", "unfreeze", "delete"):
        raise ApiError("Unknown action.")
    conn = get_db()
    try:
        row, node = access_instance(conn, user, name)
        if action == "delete" and user["role"] != "owner" and row["owner_user_id"] != user["id"]:
            raise ApiError("Not allowed.", 403)
        title = f"{action.capitalize()} '{name}'"

        def work() -> str:
            response = device_request(node, "POST", f"/api/instances/{urllib.parse.quote(name, safe='')}/action", {"action": action}, timeout=300)
            if action == "delete":
                conn2 = get_db()
                try:
                    conn2.execute("DELETE FROM instances WHERE name = ?", (name,))
                    conn2.commit()
                finally:
                    conn2.close()
            return str(response.get("output") or f"{action} complete")

        return new_job(user["id"], "action", title, work)
    finally:
        conn.close()


def update_instance_limits(user: dict, name: str, payload: dict) -> dict:
    ingress_req = parse_limit_value(payload.get("ingress_mbps"), "Download limit")
    egress_req = parse_limit_value(payload.get("egress_mbps"), "Upload limit")
    conn = get_db()
    try:
        row, node = access_instance(conn, user, name)
        perms = owner_permissions() if user["role"] == "owner" else guest_permissions(user)
        alloc_ingress, alloc_egress = node_allocation(conn, node["id"], exclude_name=name)
        ingress, egress = resolve_bandwidth(
            ingress_req,
            egress_req,
            perms if user["role"] == "guest" else None,
            node,
            alloc_ingress,
            alloc_egress,
        )
        limits_json = json.dumps({"ingress_mbps": ingress, "egress_mbps": egress})

        def work() -> str:
            response = device_request(
                node,
                "POST",
                f"/api/instances/{urllib.parse.quote(name, safe='')}/limits",
                {"ingress_mbps": ingress, "egress_mbps": egress},
                timeout=120,
            )
            conn2 = get_db()
            try:
                conn2.execute("UPDATE instances SET limits_json = ? WHERE name = ?", (limits_json, name))
                conn2.commit()
            finally:
                conn2.close()
            return str(response.get("output") or "Limits updated")

        return new_job(user["id"], "limits", f"Update bandwidth limits for '{name}'", work)
    finally:
        conn.close()


def list_snapshots(user: dict, name: str) -> list[dict]:
    conn = get_db()
    try:
        _row, node = access_instance(conn, user, name, permission="allow_snapshots")
    finally:
        conn.close()
    try:
        response = device_request(node, "GET", f"/api/instances/{urllib.parse.quote(name, safe='')}/snapshots", timeout=30)
    except DeviceError as exc:
        raise ApiError(str(exc), 502) from exc
    return response.get("snapshots") or []


def snapshot_action(user: dict, name: str, action: str, snap: str | None = None) -> dict:
    conn = get_db()
    try:
        _row, node = access_instance(conn, user, name, permission="allow_snapshots")
    finally:
        conn.close()
    encoded = urllib.parse.quote(name, safe="")
    if action == "create":
        title = f"Create snapshot of '{name}'"
        path = f"/api/instances/{encoded}/snapshots"
        payload = {"name": snap} if snap else {}
    elif action == "restore" and snap:
        title = f"Restore '{name}' to snapshot {snap}"
        path = f"/api/instances/{encoded}/snapshots/{urllib.parse.quote(snap, safe='')}/restore"
        payload = {}
    elif action == "delete" and snap:
        title = f"Delete snapshot {name}/{snap}"
        path = f"/api/instances/{encoded}/snapshots/{urllib.parse.quote(snap, safe='')}"
        payload = None
    else:
        raise ApiError("Unknown snapshot action.")

    def work() -> str:
        method = "DELETE" if action == "delete" else "POST"
        response = device_request(node, method, path, payload if method == "POST" else None, timeout=300)
        return str(response.get("output") or title)

    return new_job(user["id"], "snapshot", title, work)


# ---------------------------------------------------------------------------
# WebSocket console proxy
# ---------------------------------------------------------------------------
def open_device_ws(node: dict, instance_name: str, cols: int, rows: int):
    parsed = urlparse(node["url"])
    scheme = parsed.scheme or "http"
    host = parsed.hostname or "127.0.0.1"
    port = parsed.port or (443 if scheme == "https" else 80)
    base_path = parsed.path.rstrip("/")
    target = f"{base_path}/api/instances/{urllib.parse.quote(instance_name, safe='')}/console?cols={cols}&rows={rows}"
    key = base64.b64encode(os.urandom(16)).decode("ascii")
    try:
        sock = socket.create_connection((host, port), timeout=10)
        if scheme == "https":
            sock = ssl._create_unverified_context().wrap_socket(sock, server_hostname=host)
        request = (
            f"GET {target} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n"
            f"Authorization: Bearer {node['token']}\r\n\r\n"
        )
        sock.sendall(request.encode("ascii"))
        header = b""
        while b"\r\n\r\n" not in header:
            chunk = sock.recv(1)
            if not chunk:
                raise DeviceError("Node closed the console connection during handshake.")
            header += chunk
            if len(header) > 16384:
                raise DeviceError("Node sent an oversized console handshake.")
        first_line = header.split(b"\r\n", 1)[0].decode("latin1", errors="replace")
        if " 101 " not in first_line:
            raise DeviceError(f"Node refused console connection ({first_line}).")
        sock.settimeout(None)
        return sock
    except (OSError, DeviceError) as exc:
        if isinstance(exc, DeviceError):
            raise
        raise DeviceError(f"Cannot reach node console: {exc}") from exc


# ---------------------------------------------------------------------------
# HTTP handler
# ---------------------------------------------------------------------------
class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = f"AtriumHub/{VERSION}"

    def log_message(self, fmt: str, *args) -> None:
        print(f"[hub] {self.address_string()} {fmt % args}", flush=True)

    # ---------- helpers ----------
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

    def send_cookie(self, token: str, clear: bool = False) -> None:
        if clear:
            value = "atrium_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"
        else:
            value = f"atrium_session={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={SESSION_DAYS * 86400}"
        self.send_header("Set-Cookie", value)

    def read_json(self) -> dict:
        try:
            length = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            length = 0
        if length > 1_000_000:
            raise ApiError("Request body too large.", 413)
        raw = self.rfile.read(length) if length else b"{}"
        try:
            data = json.loads(raw.decode("utf-8") or "{}")
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise ApiError("Invalid JSON body.") from exc
        if not isinstance(data, dict):
            raise ApiError("JSON body must be an object.")
        return data

    def current_user(self) -> dict | None:
        raw_cookie = self.headers.get("Cookie") or ""
        cookies = http.cookies.SimpleCookie()
        try:
            cookies.load(raw_cookie)
        except http.cookies.CookieError:
            return None
        morsel = cookies.get("atrium_session")
        if not morsel:
            return None
        conn = get_db()
        try:
            row = conn.execute(
                "SELECT s.expires_at, u.* FROM sessions s JOIN users u ON u.id = s.user_id WHERE s.token_hash = ?",
                (token_hash(morsel.value),),
            ).fetchone()
            if not row:
                return None
            expires = parse_time(row["expires_at"])
            if not expires or expires <= datetime.now(timezone.utc) or row["status"] != "active":
                return None
            user = dict(row)
            user.pop("expires_at", None)
            return user
        finally:
            conn.close()

    def require_user(self) -> dict | None:
        user = self.current_user()
        if not user:
            self.send_error_json("Authentication required.", 401)
            return None
        return user

    def require_owner(self) -> dict | None:
        user = self.require_user()
        if not user:
            return None
        if user["role"] != "owner":
            self.send_error_json("Owner (mesh admin) permission required.", 403)
            return None
        return user

    def serve_static(self, path: str) -> None:
        rel = path.lstrip("/")
        if rel.startswith("static/"):
            rel = rel[len("static/"):]
        if rel == "":
            rel = "index.html"
        candidate = (STATIC_DIR / rel).resolve()
        try:
            candidate.relative_to(STATIC_DIR.resolve())
        except ValueError:
            self.send_error_json("Not found.", 404)
            return
        if not candidate.is_file():
            self.send_error_json("Not found.", 404)
            return
        content_types = {
            ".html": "text/html; charset=utf-8",
            ".css": "text/css; charset=utf-8",
            ".js": "text/javascript; charset=utf-8",
            ".svg": "image/svg+xml",
            ".json": "application/json; charset=utf-8",
            ".ico": "image/x-icon",
        }
        body = candidate.read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", content_types.get(candidate.suffix, "application/octet-stream"))
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        self.wfile.write(body)

    # ---------- console proxy ----------
    def handle_console(self, name: str, query_raw: str) -> None:
        user = self.current_user()
        if not user:
            self.send_error_json("Authentication required.", 401)
            return
        conn = get_db()
        try:
            _row, node = access_instance(conn, user, name, permission="allow_console")
        except ApiError as exc:
            self.send_error_json(str(exc), exc.status)
            return
        finally:
            conn.close()
        q = parse_qs(query_raw)
        try:
            cols = max(10, min(400, int((q.get("cols") or ["100"])[0])))
            rows = max(2, min(200, int((q.get("rows") or ["30"])[0])))
        except (TypeError, ValueError):
            cols, rows = 100, 30
        try:
            device_sock = open_device_ws(node, name, cols, rows)
        except DeviceError as exc:
            self.send_error_json(str(exc), 502)
            return
        key = self.headers.get("Sec-WebSocket-Key")
        if (self.headers.get("Upgrade") or "").lower() != "websocket" or not key:
            device_sock.close()
            self.send_error_json("WebSocket upgrade required.", 400)
            return
        accept = base64.b64encode(hashlib.sha1((key + WS_GUID).encode("ascii")).digest()).decode("ascii")
        self.send_response(101, "Switching Protocols")
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.wfile.flush()
        self.close_connection = True
        browser_sock = self.connection

        def pipe(src, dst) -> None:
            try:
                while True:
                    data = src.recv(65536)
                    if not data:
                        break
                    dst.sendall(data)
            except OSError:
                pass
            finally:
                try:
                    dst.shutdown(socket.SHUT_WR)
                except OSError:
                    pass

        forward = threading.Thread(target=pipe, args=(device_sock, browser_sock), daemon=True)
        forward.start()
        pipe(browser_sock, device_sock)
        forward.join(timeout=3)
        for sock in (browser_sock, device_sock):
            try:
                sock.close()
            except OSError:
                pass

    # ---------- GET ----------
    def do_GET(self) -> None:  # noqa: N802
        parsed = urlparse(self.path)
        path = unquote(parsed.path)
        try:
            if path == "/api/health":
                self.send_json({"ok": True, "status": "ok", "version": VERSION})
                return
            if path == "/api/auth/me":
                user = self.current_user()
                self.send_json(
                    {
                        "ok": True,
                        "setup_required": setup_required(),
                        "mesh": mesh_info(),
                        "user": public_user(user) if user else None,
                    }
                )
                return
            parts = path.strip("/").split("/")
            if len(parts) == 3 and parts[:2] == ["api", "invites"]:
                row = get_invite_by_token(parts[2])
                self.send_json(
                    {
                        "ok": True,
                        "invite": {
                            "mesh_name": mesh_info().get("name", "Atrium mesh"),
                            "email": row["email"],
                            "permissions": normalize_permissions(json.loads(row["permissions_json"] or "{}")),
                            "expires_at": row["expires_at"],
                        },
                    }
                )
                return
            if path == "/api/overview":
                user = self.require_user()
                if user:
                    prune_jobs()
                    self.send_json({"ok": True, "setup_required": setup_required(), **build_overview(user)})
                return
            if path == "/api/instances":
                user = self.require_user()
                if user:
                    self.send_json({"ok": True, "instances": build_overview(user)["instances"]})
                return
            if path == "/api/jobs":
                user = self.require_user()
                if user:
                    self.send_json({"ok": True})
                return
            if len(parts) == 3 and parts[:2] == ["api", "jobs"]:
                user = self.require_user()
                if user:
                    job = get_job(parts[2])
                    if not job or (job.get("user_id") != user["id"] and user["role"] != "owner"):
                        self.send_error_json("Job not found.", 404)
                    else:
                        job.pop("user_id", None)
                        self.send_json({"ok": True, "job": job})
                return
            if path == "/api/nodes":
                user = self.require_owner()
                if user:
                    conn = get_db()
                    try:
                        nodes = get_nodes(conn)
                    finally:
                        conn.close()
                    self.send_json({"ok": True, "nodes": [public_node(n) for n in nodes]})
                return
            if path == "/api/invites":
                user = self.require_owner()
                if user:
                    self.send_json({"ok": True, "invites": list_invites()})
                return
            if path == "/api/users":
                user = self.require_owner()
                if user:
                    self.send_json({"ok": True, "users": list_users()})
                return
            if len(parts) == 4 and parts[:2] == ["api", "instances"] and parts[3] == "snapshots":
                user = self.require_user()
                if user:
                    self.send_json({"ok": True, "snapshots": list_snapshots(user, parts[2])})
                return
            if len(parts) == 4 and parts[:2] == ["api", "instances"] and parts[3] == "console":
                self.handle_console(parts[2], parsed.query)
                return
            if path.startswith("/api/"):
                self.send_error_json("Unknown API endpoint.", 404)
                return
            if path == "/" or path.startswith("/invite/"):
                self.serve_static("/index.html")
                return
            self.serve_static(path)
        except ApiError as exc:
            self.send_error_json(str(exc), exc.status)
        except Exception as exc:  # noqa: BLE001
            self.send_error_json(f"Server error: {exc}", 500)

    # ---------- POST ----------
    def do_POST(self) -> None:  # noqa: N802
        parsed = urlparse(self.path)
        path = unquote(parsed.path)
        try:
            if path == "/api/setup":
                if not setup_required():
                    raise ApiError("This mesh is already set up.", 409)
                payload = self.read_json()
                mesh_name = str(payload.get("mesh_name") or "").strip()
                if not 1 <= len(mesh_name) <= 64:
                    raise ApiError("Mesh name must be between 1 and 64 characters.")
                email = str(payload.get("email") or "").strip().lower()
                if not EMAIL_RE.match(email):
                    raise ApiError("Enter a valid email address for the owner account.")
                display_name = str(payload.get("display_name") or "").strip() or email.split("@")[0]
                password = str(payload.get("password") or "")
                if len(password) < 8:
                    raise ApiError("Password must be at least 8 characters.")
                conn = get_db()
                try:
                    conn.execute("INSERT INTO mesh (id, name, created_at) VALUES (1, ?, ?)", (mesh_name, now_iso()))
                    cur = conn.execute(
                        "INSERT INTO users (email, display_name, password_hash, role, status, permissions_json, created_at) "
                        "VALUES (?, ?, ?, 'owner', 'active', '{}', ?)",
                        (email, display_name, hash_password(password), now_iso()),
                    )
                    token = create_session(conn, cur.lastrowid)
                    conn.commit()
                    user = dict(conn.execute("SELECT * FROM users WHERE id = ?", (cur.lastrowid,)).fetchone())
                finally:
                    conn.close()
                self.send_response(200)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_cookie(token)
                body = json.dumps({"ok": True, "user": public_user(user), "mesh": mesh_info()}).encode("utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if path == "/api/auth/login":
                payload = self.read_json()
                email = str(payload.get("email") or "").strip().lower()
                password = str(payload.get("password") or "")
                conn = get_db()
                try:
                    row = conn.execute("SELECT * FROM users WHERE email = ?", (email,)).fetchone()
                    if not row or not verify_password(password, row["password_hash"]):
                        raise ApiError("Invalid email or password.", 401)
                    if row["status"] != "active":
                        raise ApiError("This account has been suspended.", 403)
                    token = create_session(conn, row["id"])
                    conn.commit()
                    user = dict(row)
                finally:
                    conn.close()
                self.send_response(200)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_cookie(token)
                body = json.dumps({"ok": True, "user": public_user(user), "mesh": mesh_info()}).encode("utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if path == "/api/auth/logout":
                raw_cookie = self.headers.get("Cookie") or ""
                cookies = http.cookies.SimpleCookie()
                try:
                    cookies.load(raw_cookie)
                    morsel = cookies.get("atrium_session")
                    if morsel:
                        conn = get_db()
                        try:
                            conn.execute("DELETE FROM sessions WHERE token_hash = ?", (token_hash(morsel.value),))
                            conn.commit()
                        finally:
                            conn.close()
                except http.cookies.CookieError:
                    pass
                self.send_response(200)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_cookie("", clear=True)
                body = json.dumps({"ok": True}).encode("utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            parts = path.strip("/").split("/")
            if len(parts) == 4 and parts[:2] == ["api", "invites"] and parts[3] == "accept":
                payload = self.read_json()
                token, user = accept_invite(parts[2], payload)
                self.send_response(200)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_cookie(token)
                body = json.dumps({"ok": True, "user": public_user(user), "mesh": mesh_info()}).encode("utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return

            user = self.require_user()
            if not user:
                return
            if path == "/api/nodes":
                owner = self.require_owner()
                if not owner:
                    return
                node = create_node(owner, self.read_json())
                self.send_json({"ok": True, "node": node}, status=201)
                return
            if len(parts) == 3 and parts[:2] == ["api", "nodes"]:
                owner = self.require_owner()
                if not owner:
                    return
                try:
                    node_id = int(parts[2])
                except ValueError as exc:
                    raise ApiError("Invalid node id.") from exc
                self.send_json({"ok": True, "node": update_node(owner, node_id, self.read_json())})
                return
            if path == "/api/invites":
                owner = self.require_owner()
                if not owner:
                    return
                invite = create_invite(owner, self.read_json())
                self.send_json({"ok": True, "invite": invite}, status=201)
                return
            if len(parts) == 3 and parts[:2] == ["api", "users"]:
                owner = self.require_owner()
                if not owner:
                    return
                try:
                    user_id = int(parts[2])
                except ValueError as exc:
                    raise ApiError("Invalid user id.") from exc
                self.send_json({"ok": True, "user": update_user(owner, user_id, self.read_json())})
                return
            if path == "/api/instances":
                if user["role"] != "owner" and not (guest_permissions(user).get("allow_containers") or guest_permissions(user).get("allow_vms")):
                    raise ApiError("Your account is not allowed to create instances.", 403)
                job = create_instance(user, self.read_json())
                job.pop("user_id", None)
                self.send_json({"ok": True, "job": job}, status=202)
                return
            if len(parts) == 4 and parts[:2] == ["api", "instances"] and parts[3] == "action":
                job = instance_action(user, parts[2], str(self.read_json().get("action", "")))
                job.pop("user_id", None)
                self.send_json({"ok": True, "job": job}, status=202)
                return
            if len(parts) == 4 and parts[:2] == ["api", "instances"] and parts[3] == "limits":
                job = update_instance_limits(user, parts[2], self.read_json())
                job.pop("user_id", None)
                self.send_json({"ok": True, "job": job}, status=202)
                return
            if len(parts) == 4 and parts[:2] == ["api", "instances"] and parts[3] == "snapshots":
                payload = self.read_json()
                snap = str(payload.get("name", "")).strip() or None
                job = snapshot_action(user, parts[2], "create", snap)
                job.pop("user_id", None)
                self.send_json({"ok": True, "job": job}, status=202)
                return
            if (
                len(parts) == 6
                and parts[:2] == ["api", "instances"]
                and parts[3] == "snapshots"
                and parts[5] == "restore"
            ):
                self.read_json()
                job = snapshot_action(user, parts[2], "restore", parts[4])
                job.pop("user_id", None)
                self.send_json({"ok": True, "job": job}, status=202)
                return
            self.send_error_json("Unknown API endpoint.", 404)
        except ApiError as exc:
            self.send_error_json(str(exc), exc.status)
        except DeviceError as exc:
            self.send_error_json(str(exc), 502)
        except Exception as exc:  # noqa: BLE001
            self.send_error_json(f"Server error: {exc}", 500)

    # ---------- DELETE ----------
    def do_DELETE(self) -> None:  # noqa: N802
        parsed = urlparse(self.path)
        path = unquote(parsed.path)
        try:
            parts = path.strip("/").split("/")
            if len(parts) == 3 and parts[:2] == ["api", "invites"]:
                owner = self.require_owner()
                if not owner:
                    return
                try:
                    invite_id = int(parts[2])
                except ValueError as exc:
                    raise ApiError("Invalid invite id.") from exc
                conn = get_db()
                try:
                    conn.execute("DELETE FROM invites WHERE id = ?", (invite_id,))
                    conn.commit()
                finally:
                    conn.close()
                self.send_json({"ok": True})
                return
            if len(parts) == 3 and parts[:2] == ["api", "users"]:
                owner = self.require_owner()
                if not owner:
                    return
                try:
                    user_id = int(parts[2])
                except ValueError as exc:
                    raise ApiError("Invalid user id.") from exc
                delete_user(owner, user_id)
                self.send_json({"ok": True})
                return
            if len(parts) == 3 and parts[:2] == ["api", "nodes"]:
                owner = self.require_owner()
                if not owner:
                    return
                try:
                    node_id = int(parts[2])
                except ValueError as exc:
                    raise ApiError("Invalid node id.") from exc
                delete_node(owner, node_id)
                self.send_json({"ok": True})
                return
            user = self.require_user()
            if not user:
                return
            if len(parts) == 5 and parts[:2] == ["api", "instances"] and parts[3] == "snapshots":
                job = snapshot_action(user, parts[2], "delete", parts[4])
                job.pop("user_id", None)
                self.send_json({"ok": True, "job": job}, status=202)
                return
            self.send_error_json("Unknown API endpoint.", 404)
        except ApiError as exc:
            self.send_error_json(str(exc), exc.status)
        except DeviceError as exc:
            self.send_error_json(str(exc), 502)
        except Exception as exc:  # noqa: BLE001
            self.send_error_json(f"Server error: {exc}", 500)


def main() -> None:
    global HOST, PORT, DB_PATH
    parser = argparse.ArgumentParser(description="Atrium mesh hub (control plane + web portal).")
    parser.add_argument("--host", default=HOST, help="Address to bind (default: 127.0.0.1; use 0.0.0.0 to listen on all interfaces)")
    parser.add_argument("--port", type=int, default=PORT, help=f"Port to listen on (default: {PORT})")
    parser.add_argument("--db", default=str(DB_PATH), help="Path to the SQLite database")
    args = parser.parse_args()
    HOST, PORT, DB_PATH = args.host, args.port, Path(args.db)
    init_db()
    server = ThreadingHTTPServer((HOST, PORT), Handler)
    print(f"Atrium hub listening on http://{HOST}:{PORT}", flush=True)
    print(f"Database: {DB_PATH}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        print("\nStopping Atrium hub.", flush=True)
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
