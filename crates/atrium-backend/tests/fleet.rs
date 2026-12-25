//! P2 acceptance: repository objects live on multiple storage nodes, reads
//! survive a node loss, and repair restores the replication factor.
//!
//! Runs the real coordinator against a throwaway `rqlited`, with three real
//! node routers. Skipped when `rqlited` is not installed.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use atrium_backend::{BackupSpec, FleetConfig, Repo};
use atrium_core::NodeInfo;
use atrium_storage::{app as node_app, NodeConfig};
use serde_json::json;
use tempfile::TempDir;

struct Rqlited {
    child: Child,
    url: String,
    _tmp: TempDir,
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
            "p2-test",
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

struct TestNode {
    id: String,
    url: String,
    volume: PathBuf,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestNode {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_node(id: &str, tmp: &TempDir) -> TestNode {
    let volume = tmp.path().join(format!("vol-{id}"));
    let config = NodeConfig {
        id: id.into(),
        volumes: vec![(volume.clone(), None)],
    };
    let router = node_app(&config).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    TestNode {
        id: id.into(),
        url: format!("http://{addr}"),
        volume,
        handle,
    }
}

fn repo_files(volume: &Path, repo: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    walk(&volume.join("repos").join(repo), &mut out);
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn objects_replicate_and_survive_node_loss() {
    let Some(rqlited) = spawn_rqlited() else {
        eprintln!("skipping: rqlited is not installed");
        return;
    };

    let tmp = tempfile::tempdir().unwrap();
    let nodes = vec![
        spawn_node("node-a", &tmp).await,
        spawn_node("node-b", &tmp).await,
        spawn_node("node-c", &tmp).await,
    ];

    // Coordinator on an ephemeral port, two replicas per object.
    let coordinator_router = atrium_coord::app(&rqlited.url, "", 2).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coord = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, coordinator_router).await.unwrap();
    });

    // Two locations for three nodes: the third copy must not pretend to add a
    // failure domain, but it still adds availability.
    for (node, location) in nodes.iter().zip(["loc-a", "loc-b", "loc-a"]) {
        let info: NodeInfo = ureq::post(&format!("{coord}/api/storage/nodes"))
            .send_json(json!({ "id": node.id, "url": node.url, "location": location }))
            .unwrap()
            .into_json()
            .unwrap();
        assert!(info.online, "{info:?}");
    }

    let source = tmp.path().join("Atrium");
    std::fs::create_dir_all(source.join("documents")).unwrap();
    std::fs::write(source.join("documents/notes.txt"), "hello atrium\n").unwrap();
    std::fs::write(source.join("documents/plan.md"), "# plan\n").unwrap();
    std::fs::write(source.join("readme.txt"), "root\n").unwrap();

    let config = FleetConfig::new("alice", &coord, "alice");
    let repo = Repo::init_fleet(config.clone(), "correct horse").unwrap();
    let mut spec = BackupSpec::root(&source, "test-node");
    spec.label = "atrium-root".into();
    let snapshot = repo.backup(&spec).unwrap();
    assert_eq!(snapshot.files, 3);

    // Explorer entries report the number of stored copies (min across packs).
    let listed = repo.ls_direct(&snapshot.id).unwrap();
    assert!(!listed.is_empty());
    for entry in &listed {
        assert_eq!(entry.copies, 2, "{} copies={}", entry.path, entry.copies);
    }
    let docs = repo.ls_snapshot(&snapshot.id, "documents").unwrap();
    assert!(!docs.is_empty());
    for entry in &docs {
        assert_eq!(entry.copies, 2, "{} copies={}", entry.path, entry.copies);
    }

    // Every object is recorded on exactly two distinct nodes.
    let objects: Vec<serde_json::Value> = ureq::get(&format!("{coord}/api/repos/alice/objects"))
        .call()
        .unwrap()
        .into_json()
        .unwrap();
    assert!(!objects.is_empty());
    for object in &objects {
        let holders = object["nodes"].as_array().unwrap();
        assert_eq!(
            holders.len(),
            2,
            "{} {} on {}",
            object["kind"],
            object["id"],
            object["nodes"]
        );
    }
    let repos: Vec<serde_json::Value> = ureq::get(&format!("{coord}/api/repos"))
        .call()
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(repos[0]["owner"], "alice");
    assert!(repos[0]["bytes"].as_u64().unwrap() > 0);

    // Kill one node: the snapshots must still open and read.
    nodes[0].handle.abort();
    // Give the abort a moment to drop the listener.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let reopened = Repo::open_fleet(config.clone(), "correct horse").unwrap();
    let snaps = reopened.snapshots().unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(
        reopened.read("latest:documents/notes.txt").unwrap(),
        b"hello atrium\n"
    );
    assert_eq!(reopened.read("latest:readme.txt").unwrap(), b"root\n");

    // Bring every object back to two live copies first, so the next step has a
    // guaranteed source regardless of which replica the dead node held.
    let report: serde_json::Value = ureq::post(&format!("{coord}/api/repos/alice/repair"))
        .send_json(json!({}))
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(report["failed"], 0, "repair report: {report}");

    // Repair: delete a verified copy on a live node and let the coordinator
    // restore the replication factor from the other holder.
    let pack = objects
        .iter()
        .find(|o| o["kind"] == "data")
        .expect("a data pack exists")
        .clone();
    let pack_id = pack["id"].as_str().unwrap();
    let mut deleted_from = None;
    for node in nodes.iter().skip(1) {
        let holders = pack["nodes"].as_array().unwrap();
        if !holders.iter().any(|h| h.as_str() == Some(&node.id)) {
            continue;
        }
        let path = node
            .volume
            .join("repos/alice/data")
            .join(&pack_id[..2])
            .join(pack_id);
        if path.is_file() {
            std::fs::remove_file(&path).unwrap();
            deleted_from = Some(node.id.clone());
            break;
        }
    }
    let deleted_from = deleted_from.expect("deleted one replica");
    assert!(!repo_files(&nodes[1].volume, "alice").iter().any(|p| p
        .file_name()
        .and_then(|n| n.to_str())
        == Some(pack_id)
        && deleted_from == nodes[1].id));

    let report: serde_json::Value = ureq::post(&format!("{coord}/api/repos/alice/repair"))
        .send_json(json!({}))
        .unwrap()
        .into_json()
        .unwrap();
    assert!(
        report["replicated"].as_u64().unwrap() >= 1,
        "repair report: {report}"
    );
    assert_eq!(report["failed"], 0, "repair report: {report}");

    // The pack exists on two live nodes again (the dead node's record is
    // dropped, the deleted live copy is replaced).
    let on_disk = nodes
        .iter()
        .skip(1)
        .filter(|n| {
            n.volume
                .join("repos/alice/data")
                .join(&pack_id[..2])
                .join(pack_id)
                .is_file()
        })
        .count();
    assert_eq!(on_disk, 2, "repair should restore two live copies");

    let objects: Vec<serde_json::Value> = ureq::get(&format!("{coord}/api/repos/alice/objects"))
        .call()
        .unwrap()
        .into_json()
        .unwrap();
    for object in &objects {
        let holders = object["nodes"].as_array().unwrap();
        if object["id"].as_str() == Some(pack_id) {
            // Offline holders stay recorded on purpose (the node may return),
            // but both live nodes must have a copy.
            for live in ["node-b", "node-c"] {
                assert!(
                    holders.iter().any(|h| h.as_str() == Some(live)),
                    "{live} missing from {object}"
                );
            }
        }
    }

    // Full restore still works after all of that.
    let target = tmp.path().join("restore");
    let restored = reopened.restore("latest", &target).unwrap();
    assert_eq!(restored.files, 3);
    assert_eq!(
        std::fs::read_to_string(target.join("documents/plan.md")).unwrap(),
        "# plan\n"
    );

    // GC: a placement row whose holders all lost the object is dropped even
    // though there is no live copy left to repair from. The old code hit the
    // "no live replica" branch and left the stale holders in rqlite forever.
    let ghost = "ab".repeat(32);
    ureq::post(&format!("{coord}/api/repos/alice/objects"))
        .send_json(json!({
            "kind": "data",
            "id": ghost,
            "size": 12,
            "nodes": ["node-b", "node-c"],
        }))
        .unwrap();
    let report: serde_json::Value = ureq::post(&format!("{coord}/api/repos/alice/repair"))
        .send_json(json!({}))
        .unwrap()
        .into_json()
        .unwrap();
    assert!(
        report["failed"].as_u64().unwrap() >= 1,
        "an unrecoverable object must be reported: {report}"
    );
    let objects: Vec<serde_json::Value> = ureq::get(&format!("{coord}/api/repos/alice/objects"))
        .call()
        .unwrap()
        .into_json()
        .unwrap();
    assert!(
        !objects.iter().any(|o| o["id"] == ghost.as_str()),
        "stale placement row survived repair: {objects:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prune_lease_is_exclusive() {
    let Some(rqlited) = spawn_rqlited() else {
        eprintln!("skipping: rqlited is not installed");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let nodes = vec![
        spawn_node("node-a", &tmp).await,
        spawn_node("node-b", &tmp).await,
    ];
    let coordinator_router = atrium_coord::app(&rqlited.url, "", 1).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coord = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, coordinator_router).await.unwrap();
    });
    for node in &nodes {
        ureq::post(&format!("{coord}/api/storage/nodes"))
            .send_json(json!({ "id": node.id, "url": node.url, "location": "loc-a" }))
            .unwrap();
    }

    let source = tmp.path().join("Atrium");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), "a").unwrap();
    let config = FleetConfig::new("bob", &coord, "bob");
    let repo = Repo::init_fleet(config.clone(), "pw").unwrap();
    repo.backup(&BackupSpec::root(&source, "node")).unwrap();

    let backend = repo.backend().expect("fleet backend");
    backend
        .acquire_lease("prune-one", Duration::from_secs(60))
        .unwrap();

    // A second process cannot take the lease...
    let other = Repo::open_fleet(config.clone(), "pw").unwrap();
    let other_backend = other.backend().unwrap();
    assert!(other_backend
        .acquire_lease("prune-two", Duration::from_secs(60))
        .is_err());

    // ...and cannot prune.
    let err = other
        .forget_and_prune(&atrium_backend::KeepPolicy {
            last: Some(1),
            ..Default::default()
        })
        .unwrap_err();
    assert!(format!("{err:#}").contains("busy"), "{err:#}");

    backend.release_lease("prune-one").unwrap();
    other_backend
        .acquire_lease("prune-two", Duration::from_secs(60))
        .unwrap();
    other_backend.release_lease("prune-two").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_repository_from_old_key_is_reset() {
    let Some(rqlited) = spawn_rqlited() else {
        eprintln!("skipping: rqlited is not installed");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let nodes = vec![
        spawn_node("node-a", &tmp).await,
        spawn_node("node-b", &tmp).await,
    ];
    let coordinator_router = atrium_coord::app(&rqlited.url, "", 2).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coord = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, coordinator_router).await.unwrap();
    });
    for (node, location) in nodes.iter().zip(["loc-a", "loc-b"]) {
        ureq::post(&format!("{coord}/api/storage/nodes"))
            .send_json(json!({"id": node.id, "url": node.url, "location": location}))
            .unwrap();
    }
    let source = tmp.path().join("Atrium");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("notes.txt"), "old key data\n").unwrap();
    let config = FleetConfig::new("alice", &coord, "alice");
    let old = Repo::init_fleet(config.clone(), "old password").unwrap();
    let snap = old.backup(&BackupSpec::root(&source, "node-a")).unwrap();
    assert_eq!(snap.files, 1);

    // Opening with the new key must not be mistaken for a transport failure;
    // open_or_init_fleet replaces the stale repository with a fresh one.
    let wrong = Repo::open_fleet(config.clone(), "new password").unwrap_err();
    assert!(atrium_backend::is_wrong_password_error(&wrong), "{wrong:#}");
    let fresh = Repo::open_or_init_fleet(config.clone(), "new password").unwrap();
    assert!(fresh.snapshots().unwrap().is_empty());
    let fresh_snap = fresh.backup(&BackupSpec::root(&source, "node-a")).unwrap();
    assert_eq!(fresh_snap.files, 1);
    assert_eq!(
        fresh.read("latest:notes.txt").unwrap(),
        b"old key data\n"
    );
    // A directory left over from the old key must not be listed as part of
    // the new repository just because another node still has the file.
    let snapshot_dir = nodes[0].volume.join("repos/alice/snapshots");
    if let Some(source) = std::fs::read_dir(&snapshot_dir)
        .ok()
        .and_then(|mut entries| entries.find_map(|entry| entry.ok()).map(|entry| entry.path()))
    {
        std::fs::copy(source, snapshot_dir.join("ab".repeat(32))).unwrap();
    }
    let reopened = Repo::open_fleet(config, "new password").unwrap();
    assert_eq!(reopened.snapshots().unwrap().len(), 1);
    assert!(!repo_files(&nodes[0].volume, "alice").is_empty());
    assert!(!repo_files(&nodes[1].volume, "alice").is_empty());
}
