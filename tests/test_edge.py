"""The edge is the single entrypoint: control plane and coordinator together."""

import json
import os
import subprocess
import urllib.request

from conftest import BIN_DIR, REPO_ROOT, free_port, http_json, wait_http


def _write_agent_config(path, control, coord, node_port, storage, root):
    path.write_text(
        json.dumps(
            {
                "control_url": control,
                "id": "edge-smoke",
                "desired": {
                    "node_id": "edge-smoke",
                    "owner": "alice",
                    "location": "default",
                    "storage_dir": str(storage),
                    "quota_bytes": 10 * 1024 * 1024,
                    "bind_host": "127.0.0.1",
                    "bind_port": node_port,
                    "coordinator_url": coord,
                    "advertise_url": "",
                    "enabled": True,
                    "atrium_root": str(root),
                    "atrium_roots": [],
                    "local_only": [],
                    "ignore_extra": [],
                    "personal_volumes": [],
                    "storage_volumes": [],
                },
                "local_dirty": False,
            }
        )
    )


def test_edge_fronts_control_plane_and_coordinator(stack, tmp_path):
    rqlite_url = stack.start_rqlite()
    control_port = free_port()
    coord_port = free_port()
    node_port = free_port()
    edge_port = free_port()
    control = f"http://127.0.0.1:{control_port}"
    coord = f"http://127.0.0.1:{coord_port}"
    edge = f"http://127.0.0.1:{edge_port}"

    config = tmp_path / "edge-node.json"
    _write_agent_config(
        config,
        control,
        coord,
        node_port,
        tmp_path / "node",
        tmp_path / "Atrium",
    )
    (tmp_path / "Atrium").mkdir()

    env = os.environ.copy()
    env.update(
        {
            "ATRIUM_RQLITE_URL": rqlite_url,
            "ATRIUM_MESH_INPROCESS": "1",
            "ATRIUM_REPLICATION": "1",
        }
    )
    log = open(tmp_path / "atrium.log", "ab")
    atrium = subprocess.Popen(
        [
            str(BIN_DIR / "atrium"),
            "server",
            "--config",
            str(config),
            "run",
            "--listen",
            f"127.0.0.1:{control_port}",
            "--coord-listen",
            f"127.0.0.1:{coord_port}",
        ],
        stdout=log,
        stderr=subprocess.STDOUT,
        cwd=str(REPO_ROOT),
        env=env,
    )
    stack.procs.append(atrium)

    edge_log = open(tmp_path / "edge.log", "ab")
    edge_proc = subprocess.Popen(
        [
            str(BIN_DIR / "atrium"),
            "edge",
            "--bind",
            f"127.0.0.1:{edge_port}",
            "--backend",
            control,
            "--coordinator-backend",
            coord,
        ],
        stdout=edge_log,
        stderr=subprocess.STDOUT,
        cwd=str(REPO_ROOT),
    )
    stack.procs.append(edge_proc)

    wait_http(f"{control}/api/setup/status", timeout=30)
    wait_http(f"{coord}/health", timeout=30)
    wait_http(f"{edge}/api/edge/status", timeout=30)

    # One origin serves both planes.
    status, health = http_json("GET", f"{edge}/api/health")
    assert status == 200 and health["ok"], health

    # Register a probe node through the edge: this must reach the coordinator,
    # not the control plane.
    status, node = http_json(
        "POST",
        f"{edge}/api/storage/nodes",
        {"id": "probe-node", "url": "http://127.0.0.1:9", "location": "test"},
    )
    assert status == 200 and node["id"] == "probe-node", node
    status, nodes = http_json("GET", f"{edge}/api/storage/nodes")
    assert status == 200, nodes
    assert any(n["id"] == "probe-node" for n in nodes), nodes

    status, setup = http_json("GET", f"{edge}/api/setup/status")
    assert status == 200, setup
    mesh = setup["mesh"]
    assert mesh["control_url"] == edge, mesh
    assert mesh["coordinator_url"] == edge, mesh

    status, edge_status = http_json("GET", f"{edge}/api/edge/status")
    assert status == 200
    assert edge_status["coordinator"]["total_backends"] == 1

