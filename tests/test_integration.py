"""End-to-end integration: real coordinator, nodes and control plane.

The snapshot engine itself is covered by Rust tests; these exercise the
processes: rqlited-backed placement, node loss, repair, and quota accounting.
"""

import hashlib
import json
import time
import urllib.request

from conftest import http_json, wait_http


def _check(status, body, what):
    assert 200 <= status < 300, f"{what}: {status} {body}"


def create_repo(node, repo):
    status, body = http_json("POST", f"{node['url']}/repos/{repo}/?create=true")
    _check(status, body, f"create repo on {node['id']}")


def put_object(node, repo, kind, obj_id, data):
    req = urllib.request.Request(
        f"{node['url']}/repos/{repo}/{kind}/{obj_id}",
        data=data,
        method="POST",
        headers={"Content-Type": "application/octet-stream"},
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        assert resp.status == 200


def get_object(node, repo, kind, obj_id):
    with urllib.request.urlopen(
        f"{node['url']}/repos/{repo}/{kind}/{obj_id}", timeout=10
    ) as resp:
        return resp.read()


def record_object(coord, repo, kind, obj_id, size, nodes):
    status, body = http_json(
        "POST",
        f"{coord}/api/repos/{repo}/objects",
        {"kind": kind, "id": obj_id, "size": size, "nodes": nodes},
    )
    _check(status, body, "record placement")


def wait_offline(coord, node_id, timeout=15.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        status, nodes = http_json("GET", f"{coord}/api/storage/nodes")
        assert status == 200
        match = next((n for n in nodes if n["id"] == node_id), None)
        if match and not match["online"]:
            return
        time.sleep(0.2)
    raise AssertionError(f"{node_id} did not go offline")


def test_repository_placement_and_repair(stack):
    coord = stack.start_coordinator(replication=2)
    nodes = [
        stack.start_node("node-a", "loc-a"),
        stack.start_node("node-b", "loc-b"),
        stack.start_node("node-c", "loc-a"),
    ]
    for node in nodes:
        create_repo(node, "alice")

    # A tiny restic-style repository: config plus one content-addressed pack.
    config = b'{"version":2,"id":"0000000000000000000000000000000000000000000000000000000000000000"}'
    req = urllib.request.Request(
        f"{nodes[0]['url']}/repos/alice/config", data=config, method="POST"
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        assert resp.status == 200

    data = bytes(range(256)) * 512
    obj_id = hashlib.sha256(data).hexdigest()
    put_object(nodes[0], "alice", "data", obj_id, data)
    put_object(nodes[1], "alice", "data", obj_id, data)
    record_object(coord, "alice", "data", obj_id, len(data), ["node-a", "node-b"])
    record_object(coord, "alice", "config", "config", len(config), ["node-a"])

    status, repos = http_json("GET", f"{coord}/api/repos")
    assert status == 200
    alice = next(r for r in repos if r["id"] == "alice")
    assert alice["bytes"] >= len(data)
    assert alice["objects"] == 2

    status, objects = http_json("GET", f"{coord}/api/repos/alice/objects")
    assert status == 200
    pack = next(o for o in objects if o["id"] == obj_id)
    assert sorted(pack["nodes"]) == ["node-a", "node-b"]

    # Kill one holder. Reads still work from the other, and repair restores a
    # second live copy on the remaining node.
    nodes[1]["proc"].terminate()
    nodes[1]["proc"].wait(timeout=5)
    wait_offline(coord, "node-b")
    assert get_object(nodes[0], "alice", "data", obj_id) == data

    status, report = http_json("POST", f"{coord}/api/repos/alice/repair", {})
    assert status == 200, report
    assert report["failed"] == 0, report
    assert report["replicated"] >= 1, report

    status, objects = http_json("GET", f"{coord}/api/repos/alice/objects")
    pack = next(o for o in objects if o["id"] == obj_id)
    assert "node-a" in pack["nodes"] and "node-c" in pack["nodes"], pack
    assert len(pack["nodes"]) >= 2, pack
    # The repaired copy is on disk and byte-identical.
    put_id = hashlib.sha256(get_object(nodes[2], "alice", "data", obj_id)).hexdigest()
    assert put_id == obj_id


def test_control_quota_uses_repository_bytes(stack):
    stack.start_coordinator(replication=1)
    stack.start_control()
    cookie = control_login(stack)
    mesh_status, mesh_body = control_request(stack, "GET", "/api/mesh", cookie=cookie)
    _check(mesh_status, mesh_body, "read mesh config")
    invite_status, invite_body = control_request(
        stack, "POST", "/api/enrollment-tokens", {}, cookie=cookie
    )
    _check(invite_status, invite_body, "mint enrollment token")
    join_token = invite_body["token"]

    defaults = {
        "node_id": "dev-alice",
        "owner": "alice",
        "location": "loc-a",
        "storage_dir": "/tmp/dev-alice",
        "quota_bytes": 1024 * 1024,
        "bind_host": "127.0.0.1",
        "bind_port": 7363,
        "coordinator_url": stack.coord_url,
        "advertise_url": "",
        "enabled": True,
        "personal_volumes": [
            {"path": "~/Docs", "kind": "folder", "owner": "", "ignore": []}
        ],
        "storage_volumes": [
            {"path": "/tmp/dev-alice-vol", "quota_bytes": 1024 * 1024, "owner": ""}
        ],
    }
    status, body = http_json(
        "POST",
        f"{stack.control_url}/api/nodes/register",
        {
            "id": "dev-alice",
            "name": "dev-alice",
            "hostname": "dev-alice",
            "version": "test",
            "token": join_token,
            "defaults": defaults,
        },
    )
    _check(status, body, "register node")
    desired = body["desired"]
    desired["owner"] = "alice"
    status, body = control_request(
        stack, "PUT", "/api/nodes/dev-alice", desired, cookie=cookie
    )
    _check(status, body, "assign node owner")

    # The catalog attributes repository bytes to the owner.
    status, body = http_json(
        "POST", f"{stack.coord_url}/api/repos/alice", {"owner": "alice"}
    )
    _check(status, body, "register repo")
    record_object(stack.coord_url, "alice", "data", "a" * 64, 4096, [])

    status, quota = control_request(stack, "GET", "/api/quota", cookie=cookie)
    assert status == 200, quota
    assert quota["pool_capacity"] == 1024 * 1024
    # The admin account plus the node owner (who has no login) both count.
    assert quota["users"] == 2
    assert quota["baseline"] == 512 * 1024
    account = next(a for a in quota["accounts"] if a["user"] == "alice")
    assert account["usage"] == 4096
    assert account["over"] is False


def control_login(stack, username="admin", password="password123"):
    status, auth = http_json("GET", f"{stack.control_url}/api/auth/me")
    path = "/api/auth/setup" if auth.get("needs_setup") else "/api/auth/login"
    req = urllib.request.Request(
        f"{stack.control_url}{path}",
        data=json.dumps({"username": username, "password": password}).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req) as resp:
        return resp.headers.get("Set-Cookie", "").split(";")[0]


def control_request(stack, method, path, payload=None, cookie=None):
    headers = {"Accept": "application/json"}
    if cookie:
        headers["Cookie"] = cookie
    data = None
    if payload is not None:
        data = json.dumps(payload).encode()
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(
        f"{stack.control_url}{path}", data=data, headers=headers, method=method
    )
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            raw = resp.read().decode()
            return resp.status, json.loads(raw) if raw else {}
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode()
        return exc.code, json.loads(raw) if raw else {}
