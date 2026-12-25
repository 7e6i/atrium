//! P3 acceptance: with no node running, the portal lists repository history
//! and downloads a file through the control plane.
//!
//! This runs the real coordinator and one real node router against a throwaway
//! `rqlited`, writes a repository with the same code a node uses, and then
//! drives `/api/repos*` over HTTP. Skipped when `rqlited` is not installed.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use atrium_backend::{BackupSpec, FleetConfig, Repo};
use atrium_control::state::AppState;
use atrium_storage::{app as node_app, NodeConfig};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::{json, Value};

struct Rqlited {
    child: Child,
    url: String,
    _tmp: tempfile::TempDir,
}

impl Drop for Rqlited {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn have(cmd: &str) -> bool {
    Command::new(cmd)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn spawn_rqlited() -> Option<Rqlited> {
    if !have("rqlited") {
        return None;
    }
    let tmp = tempfile::tempdir().unwrap();
    let http = free_port();
    let raft = free_port();
    let child = Command::new("rqlited")
        .args([
            "-node-id",
            "p3-portal",
            "-http-addr",
            &format!("127.0.0.1:{http}"),
            "-raft-addr",
            &format!("127.0.0.1:{raft}"),
            tmp.path().join("rqlite").to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rqlited");
    let url = format!("http://127.0.0.1:{http}");
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(resp) = ureq::get(&format!("{url}/readyz")).call() {
            if resp.status() == 200 {
                return Some(Rqlited {
                    child,
                    url,
                    _tmp: tmp,
                });
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("rqlited did not become ready");
}

/// Minimal HTTP client with one session cookie and no redirect surprises.
struct Http {
    client: reqwest::Client,
    base: String,
    cookie: Option<String>,
}

impl Http {
    fn new(base: &str) -> Self {
        Self {
            client: reqwest::Client::new(),
            base: base.trim_end_matches('/').to_string(),
            cookie: None,
        }
    }

    async fn request(
        &mut self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> reqwest::Response {
        let mut req = self
            .client
            .request(method, format!("{}{}", self.base, path));
        if let Some(cookie) = &self.cookie {
            req = req.header("Cookie", cookie);
        }
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req.send().await.unwrap();
        if let Some(cookie) = resp
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
        {
            let first = cookie.split(';').next().unwrap_or("").to_string();
            if first.starts_with("atrium_session=") && first != "atrium_session=" {
                self.cookie = Some(first);
            }
        }
        resp
    }

    async fn get(&mut self, path: &str) -> (u16, Value) {
        let resp = self.request(reqwest::Method::GET, path, None).await;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text})),
        )
    }

    async fn post(&mut self, path: &str, body: Value) -> (u16, Value) {
        let resp = self.request(reqwest::Method::POST, path, Some(body)).await;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text})),
        )
    }

    async fn post_node(&mut self, path: &str, token: &str, body: Value) -> (u16, Value) {
        let mut req = self
            .client
            .post(format!("{}{}", self.base, path))
            .header("x-node-token", token);
        if let Some(cookie) = &self.cookie {
            req = req.header("Cookie", cookie);
        }
        let resp = req.json(&body).send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text})),
        )
    }

    async fn upload(&mut self, path: &str, bytes: &[u8]) -> (u16, Value) {
        let mut req = self
            .client
            .post(format!("{}{}", self.base, path))
            .header("Content-Type", "application/octet-stream");
        if let Some(cookie) = &self.cookie {
            req = req.header("Cookie", cookie);
        }
        let resp = req.body(bytes.to_vec()).send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text})),
        )
    }

    async fn download(&mut self, path: &str) -> (u16, Option<String>, Vec<u8>) {
        let resp = self.request(reqwest::Method::GET, path, None).await;
        let status = resp.status().as_u16();
        let disposition = resp
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = resp.bytes().await.unwrap_or_default().to_vec();
        (status, disposition, body)
    }
}

fn entry_names(listing: &Value) -> Vec<String> {
    let mut names: Vec<String> = listing["entries"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap_or("").to_string())
        .collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn portal_lists_and_downloads_without_a_node() {
    let Some(rqlited) = spawn_rqlited() else {
        eprintln!("skipping: rqlited is not installed");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();

    // One storage node and a coordinator with a single replica per object.
    let volume = tmp.path().join("vol-node-a");
    let node_router = node_app(&NodeConfig {
        id: "node-a".into(),
        volumes: vec![(volume, None)],
    })
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_url = format!("http://{}", listener.local_addr().unwrap());
    let node_handle = tokio::spawn(async move {
        axum::serve(listener, node_router).await.unwrap();
    });

    let coord_router = atrium_coord::app(&rqlited.url, "", 1).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coord = format!("http://{}", listener.local_addr().unwrap());
    let coord_handle = tokio::spawn(async move {
        axum::serve(listener, coord_router).await.unwrap();
    });

    let client = reqwest::Client::new();
    let registered = client
        .post(format!("{coord}/api/storage/nodes"))
        .json(&json!({"id": "node-a", "url": node_url, "location": "loc-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(registered.status().as_u16(), 200);
    assert_eq!(registered.json::<Value>().await.unwrap()["online"], true);

    // The control plane, with its own state (no node process anywhere).
    let state = Arc::new(AppState {
        db: Arc::new(atrium_control::db::Db::connect(&rqlited.url, "").unwrap()),
        client: reqwest::Client::new(),
        app_dir: tmp.path().join("control"),
        coordinator_url: coord.clone(),
        control_url: String::new(),
        static_dir: PathBuf::new(),
        repo_root: PathBuf::from("."),
        unlocked: Mutex::new(std::collections::HashMap::new()),
        unlocked_users: Mutex::new(std::collections::HashMap::new()),
        zero_trust: false,
    });
    let control_router = atrium_control::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let control = format!("http://{}", listener.local_addr().unwrap());
    let control_handle = tokio::spawn(async move {
        axum::serve(listener, control_router).await.unwrap();
    });

    let mut http = Http::new(&control);
    let (code, body) = http
        .post(
            "/api/mesh/bootstrap",
            json!({
                "mesh_name": "p3", "network_mode": "tailscale",
                "admin_username": "alice", "admin_password": "password123",
                "auth_provider": "local",
            }),
        )
        .await;
    assert_eq!(code, 200, "{body}");
    let (code, key) = http.get("/api/keys/node-key").await;
    assert_eq!(code, 200, "{key}");
    let key: [u8; 32] = STANDARD
        .decode(key["key"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();

    // Write a repository exactly as a node would: same id, same password.
    let password = atrium_core::crypto::repo_password(&key, "alice");
    let source = tmp.path().join("Atrium");
    std::fs::create_dir_all(source.join("documents")).unwrap();
    std::fs::write(source.join("documents/notes.txt"), "hello atrium\n").unwrap();
    std::fs::write(source.join("documents/plan.md"), "# plan\n").unwrap();
    std::fs::write(source.join("readme.txt"), "root\n").unwrap();
    let config = FleetConfig::new(atrium_core::repo_id("alice"), &coord, "alice");
    let repo = Repo::init_fleet(config, &password).unwrap();
    let snapshot = repo
        .backup(&BackupSpec::root(&source, "test-node"))
        .unwrap();
    assert_eq!(snapshot.files, 3);

    // Catalog: the admin sees alice's repository with its byte count.
    let (code, catalog) = http.get("/api/repos").await;
    assert_eq!(code, 200, "{catalog}");
    let alice = catalog["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|repo| repo["id"] == "alice")
        .expect("alice's repository is listed")
        .clone();
    assert_eq!(alice["owner"], "alice");
    assert!(alice["objects"].as_u64().unwrap() > 0);
    assert!(alice["bytes"].as_u64().unwrap() > 0);

    // History: the snapshot the node wrote, newest first.
    let (code, history) = http.get("/api/repos/alice/snapshots").await;
    assert_eq!(code, 200, "{history}");
    assert_eq!(history["owner"], "alice");
    let snaps = history["snapshots"].as_array().unwrap();
    assert_eq!(snaps.len(), 1, "{history}");
    assert_eq!(snaps[0]["id"], snapshot.id);
    assert_eq!(snaps[0]["files"], 3);
    assert_eq!(snaps[0]["host"], "test-node");

    // Browse: root shows the folder and the file, not the whole subtree.
    let (code, listing) = http.get("/api/repos/alice/snapshots/latest/ls").await;
    assert_eq!(code, 200, "{listing}");
    assert_eq!(entry_names(&listing), vec!["documents", "readme.txt"]);
    assert_eq!(listing["entries"][0]["kind"], "dir");
    assert_eq!(listing["entries"][1]["kind"], "file");

    let (code, listing) = http
        .get("/api/repos/alice/snapshots/latest/ls?path=documents")
        .await;
    assert_eq!(code, 200, "{listing}");
    assert_eq!(entry_names(&listing), vec!["notes.txt", "plan.md"]);

    // Download: the bytes, with an attachment name.
    let (code, disposition, body) = http
        .download("/api/repos/alice/snapshots/latest/file?path=documents/notes.txt")
        .await;
    assert_eq!(code, 200);
    assert_eq!(body, b"hello atrium\n");
    assert!(
        disposition.unwrap_or_default().contains("notes.txt"),
        "the download is named after the file"
    );

    // A folder is not a file, and a missing path is a 404.
    let (code, _, _) = http
        .download("/api/repos/alice/snapshots/latest/file?path=documents")
        .await;
    assert_eq!(code, 404);
    let (code, _, _) = http
        .download("/api/repos/alice/snapshots/latest/file?path=documents/missing.txt")
        .await;
    assert_eq!(code, 404);
    let (code, _, _) = http
        .download("/api/repos/alice/snapshots/latest/file?path=../secret")
        .await;
    assert_eq!(code, 400);

    // Live manifest: a node watches its roots and publishes an encrypted
    // path list. The tree view marks each node's copy local / synced / cloud.
    let (code, invite) = http
        .post("/api/enrollment-tokens", json!({}))
        .await;
    assert_eq!(code, 200, "{invite}");
    let join_token = invite["token"].as_str().expect("enrollment token").to_string();
    let defaults = json!({
        "node_id": "test-node",
        "owner": "alice",
        "location": "test",
        "storage_dir": tmp.path().join("store").to_string_lossy(),
        "quota_bytes": 1024 * 1024,
        "bind_host": "127.0.0.1",
        "bind_port": 7363,
        "coordinator_url": coord,
        "advertise_url": "",
        "enabled": true,
        "personal_volumes": [
            {"path": "~/Atrium", "kind": "folder", "owner": "alice", "ignore": []}
        ],
        "storage_volumes": []
    });
    let (code, registered) = http
        .post(
            "/api/nodes/register",
            json!({
                "id": "test-node", "name": "test-node", "hostname": "test-node",
                "version": "test", "token": join_token, "defaults": defaults,
            }),
        )
        .await;
    assert_eq!(code, 200, "{registered}");
    let node_token = registered["node_token"].as_str().unwrap().to_string();

    // Capture the snapshot's mtimes so the manifest can distinguish a synced
    // file from one edited to the same byte size.
    let (code, snapshot_docs) = http
        .get("/api/repos/alice/snapshots/latest/ls?path=documents")
        .await;
    assert_eq!(code, 200, "{snapshot_docs}");
    let snapshot_entry = |name: &str| {
        snapshot_docs["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == name)
            .unwrap_or_else(|| panic!("missing snapshot entry {name}: {snapshot_docs}"))
            .clone()
    };
    let notes_mtime = snapshot_entry("notes.txt")["mtime_ms"].as_i64().unwrap_or(0);
    let plan_mtime = snapshot_entry("plan.md")["mtime_ms"].as_i64().unwrap_or(0);

    // notes.txt matches the snapshot (synced); plan.md has the same size but a
    // newer mtime (local); new.txt is only local; readme is cloud only.
    let manifest = json!({
        "version": 1,
        "entries": [
            {"path": "documents", "kind": "dir", "size": 0},
            {"path": "documents/notes.txt", "kind": "file", "size": 13, "mtime_ms": notes_mtime},
            {"path": "documents/plan.md", "kind": "file", "size": 7, "mtime_ms": plan_mtime + 1000},
            {"path": "documents/new.txt", "kind": "file", "size": 5, "mtime_ms": 12345},
        ]
    });
    let plain = serde_json::to_vec(&manifest).unwrap();
    let sealed =
        atrium_core::crypto::seal_live_manifest(&key, "alice", "test-node", &plain).unwrap();
    let (code, body) = http
        .post_node(
            "/api/nodes/test-node/manifest",
            &node_token,
            json!({"payload": STANDARD.encode(sealed)}),
        )
        .await;
    assert_eq!(code, 200, "{body}");

    let (code, tree) = http.get("/api/repos/alice/tree").await;
    assert_eq!(code, 200, "{tree}");
    let node_columns = tree["nodes"].as_array().unwrap();
    assert_eq!(node_columns.len(), 1, "{tree}");
    assert_eq!(node_columns[0]["id"], "test-node");
    assert!(node_columns[0]["manifest_updated_at"].is_number(), "{tree}");
    let root_entries = tree["entries"].as_array().unwrap();
    let root = |name: &str| {
        root_entries
            .iter()
            .find(|entry| entry["path"] == name)
            .unwrap_or_else(|| panic!("missing root entry {name}: {tree}"))
            .clone()
    };
    assert_eq!(root("documents")["nodes"]["test-node"], "synced");
    assert_eq!(root("readme.txt")["nodes"]["test-node"], "cloud");

    let (code, docs) = http.get("/api/repos/alice/tree?path=documents").await;
    assert_eq!(code, 200, "{docs}");
    let doc_entries = docs["entries"].as_array().unwrap();
    let doc = |name: &str| {
        doc_entries
            .iter()
            .find(|entry| entry["path"] == name)
            .unwrap_or_else(|| panic!("missing documents entry {name}: {docs}"))
            .clone()
    };
    assert_eq!(doc("notes.txt")["nodes"]["test-node"], "synced");
    assert_eq!(doc("notes.txt")["downloadable"], true);
    assert_eq!(doc("plan.md")["nodes"]["test-node"], "local");
    assert_eq!(doc("plan.md")["downloadable"], true);
    assert_eq!(doc("new.txt")["nodes"]["test-node"], "local");
    assert_eq!(doc("new.txt")["downloadable"], false);
    assert_eq!(doc("new.txt")["copies"], 0);
    assert_eq!(doc("new.txt")["kind"], "file");

    // Whole logical tree: one flat list across all folders, with per-node
    // status, downloadable flag and the recursive query alias.
    for path in ["/api/repos/alice/tree/all", "/api/repos/alice/tree?recursive=1"] {
        let (code, full) = http.get(path).await;
        assert_eq!(code, 200, "{path}: {full}");
        assert_eq!(full["truncated"], false, "{path}: {full}");
        assert_eq!(full["owner"], "alice", "{path}: {full}");
        let entries = full["entries"].as_array().unwrap();
        let find = |target: &str| {
            entries
                .iter()
                .find(|entry| entry["path"] == target)
                .unwrap_or_else(|| panic!("missing full-tree entry {target}: {full}"))
                .clone()
        };
        assert_eq!(find("documents")["nodes"]["test-node"], "synced");
        assert_eq!(find("documents")["kind"], "dir");
        assert_eq!(find("documents/notes.txt")["nodes"]["test-node"], "synced");
        assert_eq!(find("documents/notes.txt")["downloadable"], true);
        assert_eq!(find("documents/plan.md")["nodes"]["test-node"], "local");
        assert_eq!(find("documents/new.txt")["nodes"]["test-node"], "local");
        assert_eq!(find("documents/new.txt")["downloadable"], false);
        assert_eq!(find("readme.txt")["nodes"]["test-node"], "cloud");
        assert_eq!(find("readme.txt")["downloadable"], true);
    }

    // ----- Portal uploads: auth, path validation and roundtrip. -----
    let upload_base = "/api/repos/alice/tree/upload?path=";
    let (code, _) = Http::new(&control)
        .upload(&format!("{upload_base}anonymous.txt"), b"nope")
        .await;
    assert_eq!(code, 401, "unauthenticated upload is rejected");

    // A member cannot browse another owner's tree or upload to it (no
    // permission leak), but their first upload creates their own repository.
    let (code, invite) = http
        .post("/api/invites", json!({"role": "member"}))
        .await;
    assert_eq!(code, 200, "{invite}");
    let token = invite["invite"]["token"]
        .as_str()
        .expect("invite token")
        .to_string();
    let mut bob = Http::new(&control);
    let (code, body) = bob
        .post(
            "/api/auth/register",
            json!({"username": "bob", "password": "password456", "invite_code": token}),
        )
        .await;
    assert_eq!(code, 200, "{body}");
    for path in [
        "/api/repos/alice/tree/all",
        "/api/repos/alice/tree?recursive=1",
        "/api/repos/alice/tree",
    ] {
        let (code, denied) = bob.get(path).await;
        assert_eq!(code, 403, "{path}: {denied}");
    }
    let (code, body) = bob.upload(&format!("{upload_base}bob.txt"), b"nope").await;
    assert_eq!(code, 403, "another member cannot upload to alice: {body}");
    let (code, body) = bob
        .upload("/api/repos/bob/tree/upload?path=hello.txt", b"hi bob")
        .await;
    assert_eq!(code, 200, "upload creates the owner's repository: {body}");
    let (code, _, body) = bob
        .download("/api/repos/bob/tree/file?path=hello.txt")
        .await;
    assert_eq!(code, 200);
    assert_eq!(body, b"hi bob");

    // Invalid paths are rejected as 400 and do not create a snapshot.
    for bad in [
        "",
        "../escape.txt",
        "/absolute.txt",
        "documents//empty.txt",
        "documents/",
        "documents%5Cwindows.txt",
        "C%3Aevil.txt",
    ] {
        let (code, body) = http.upload(&format!("{upload_base}{bad}"), b"bad").await;
        assert_eq!(code, 400, "path {bad:?} rejected: {body}");
    }
    let (code, history) = http.get("/api/repos/alice/snapshots").await;
    assert_eq!(code, 200, "{history}");
    assert_eq!(history["snapshots"].as_array().unwrap().len(), 1);

    // Upload a file into a subfolder: it becomes visible, downloadable and
    // marked cloud-only on the node (it is not on that node's disk).
    let payload = b"uploaded from the portal\n";
    let (code, body) = http
        .upload(&format!("{upload_base}documents/uploaded.txt"), payload)
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["owner"], "alice");
    assert_eq!(body["path"], "documents/uploaded.txt");
    assert_eq!(body["size"], payload.len());
    assert_eq!(body["replaced"], false);
    assert_eq!(body["snapshot"]["host"], "atrium-portal");
    assert_eq!(body["snapshot"]["label"], "portal");

    let (code, docs) = http.get("/api/repos/alice/tree?path=documents").await;
    assert_eq!(code, 200, "{docs}");
    let uploaded = docs["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == "uploaded.txt")
        .unwrap_or_else(|| panic!("uploaded file missing from tree: {docs}"))
        .clone();
    assert_eq!(uploaded["kind"], "file");
    assert_eq!(uploaded["size"], payload.len());
    assert_eq!(uploaded["downloadable"], true);
    assert_eq!(uploaded["nodes"]["test-node"], "cloud");

    let (code, _, body) = http
        .download("/api/repos/alice/tree/file?path=documents/uploaded.txt")
        .await;
    assert_eq!(code, 200);
    assert_eq!(body, payload);

    // Replacing an existing file is explicit in the response and wins in the
    // logical view; another portal upload keeps the earlier portal file.
    let replacement = b"replacement bytes\n";
    let (code, body) = http
        .upload(&format!("{upload_base}documents/uploaded.txt"), replacement)
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["replaced"], true);
    let (code, body) = http
        .upload(&format!("{upload_base}cloud/remote.md"), b"cloud note")
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["replaced"], false);
    let (code, _, body) = http
        .download("/api/repos/alice/tree/file?path=documents/uploaded.txt")
        .await;
    assert_eq!(code, 200);
    assert_eq!(body, replacement);
    let (code, _, body) = http
        .download("/api/repos/alice/tree/file?path=cloud/remote.md")
        .await;
    assert_eq!(code, 200);
    assert_eq!(body, b"cloud note");

    // A folder at the destination, or a file as a parent, is a conflict.
    let (code, body) = http
        .upload(&format!("{upload_base}documents"), b"cannot replace folder")
        .await;
    assert_eq!(code, 409, "{body}");
    let (code, body) = http
        .upload(&format!("{upload_base}readme.txt/child.txt"), b"bad parent")
        .await;
    assert_eq!(code, 409, "{body}");

    control_handle.abort();
    coord_handle.abort();
    node_handle.abort();
}
