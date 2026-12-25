//! P1 acceptance: a storage node speaks the restic REST protocol.
//!
//! The first half drives the protocol directly (fast, always runs). The second
//! half runs the real `restic` binary against the node when it is installed,
//! which is the only way to prove compatibility rather than intent.

use std::io::Read;
use std::path::Path;
use std::process::Command;

use atrium_storage::{app, NodeConfig};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

struct Node {
    base: String,
    _tmp: TempDir,
    volume: std::path::PathBuf,
}

async fn start(quota: Option<u64>) -> Node {
    let tmp = tempfile::tempdir().unwrap();
    let volume = tmp.path().join("volume");
    let config = NodeConfig {
        id: "test-node".into(),
        volumes: vec![(volume.clone(), quota)],
    };
    let router = app(&config).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    Node {
        base: format!("http://{addr}"),
        _tmp: tmp,
        volume,
    }
}

fn sha_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn status(result: Result<ureq::Response, ureq::Error>) -> u16 {
    match result {
        Ok(resp) => resp.status(),
        Err(ureq::Error::Status(code, _)) => code,
        Err(err) => panic!("transport error: {err}"),
    }
}

fn body(result: Result<ureq::Response, ureq::Error>) -> Vec<u8> {
    let mut out = Vec::new();
    result
        .expect("request should succeed")
        .into_reader()
        .read_to_end(&mut out)
        .unwrap();
    out
}

fn payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protocol_round_trip() {
    let node = start(None).await;
    let repo = format!("{}/repos/demo", node.base);

    // --- create ----------------------------------------------------------
    assert_eq!(
        status(ureq::post(&format!("{repo}/?create=true")).call()),
        200
    );
    assert_eq!(
        status(ureq::post(&format!("{repo}/")).call()),
        400,
        "create without ?create=true is refused"
    );

    // --- config ----------------------------------------------------------
    assert_eq!(status(ureq::head(&format!("{repo}/config")).call()), 404);
    let config = br#"{"version":2,"id":"abc","chunker_polynomial":"3da3358b4dc173"}"#;
    assert_eq!(
        status(ureq::post(&format!("{repo}/config")).send_bytes(config)),
        200
    );
    let head = ureq::head(&format!("{repo}/config")).call().unwrap();
    assert_eq!(
        head.header("Content-Length")
            .and_then(|v| v.parse::<usize>().ok()),
        Some(config.len())
    );
    assert_eq!(body(ureq::get(&format!("{repo}/config")).call()), config);
    assert_eq!(
        status(ureq::post(&format!("{repo}/config")).send_bytes(config)),
        403,
        "a repository config is written once"
    );

    // --- pack upload, flat and sharded URLs -----------------------------
    let pack = payload(256 * 1024, 7);
    let pack_id = sha_hex(&pack);
    assert_eq!(
        status(ureq::post(&format!("{repo}/data/{pack_id}")).send_bytes(&pack)),
        200
    );

    // Re-upload is idempotent (clients retry on transport failures).
    assert_eq!(
        status(ureq::post(&format!("{repo}/data/{pack_id}")).send_bytes(&pack)),
        200
    );

    let got = body(ureq::get(&format!("{repo}/data/{pack_id}")).call());
    assert_eq!(got, pack);

    let head = ureq::head(&format!("{repo}/data/{pack_id}"))
        .call()
        .unwrap();
    assert_eq!(
        head.header("Content-Length")
            .and_then(|v| v.parse::<usize>().ok()),
        Some(pack.len())
    );

    // Range reads are how restic checks individual pack headers.
    let resp = ureq::get(&format!("{repo}/data/{pack_id}"))
        .set("Range", "bytes=10-19")
        .call()
        .unwrap();
    assert_eq!(resp.status(), 206);
    assert_eq!(
        resp.header("Content-Range")
            .map(str::to_string)
            .unwrap_or_default(),
        format!("bytes 10-19/{}", pack.len())
    );
    assert_eq!(
        body(
            ureq::get(&format!("{repo}/data/{pack_id}"))
                .set("Range", "bytes=10-19")
                .call()
        ),
        &pack[10..20]
    );
    assert_eq!(
        status(
            ureq::get(&format!("{repo}/data/{pack_id}"))
                .set("Range", "bytes=999999999-")
                .call()
        ),
        416
    );

    // A sharded URL (rest-server style) resolves to the same object.
    assert_eq!(
        status(ureq::get(&format!("{repo}/data/{}/{pack_id}", &pack_id[..2])).call()),
        200
    );
    assert_eq!(
        status(ureq::get(&format!("{repo}/data/ff/{pack_id}")).call()),
        400,
        "shard must match the id"
    );

    // --- other object types are flat ------------------------------------
    let index = b"index bytes".to_vec();
    let index_id = sha_hex(&index);
    assert_eq!(
        status(ureq::post(&format!("{repo}/index/{index_id}")).send_bytes(&index)),
        200
    );

    // --- integrity -------------------------------------------------------
    let wrong = sha_hex(b"something else");
    assert_eq!(
        status(ureq::post(&format!("{repo}/index/{wrong}")).send_bytes(b"contents")),
        400,
        "content must hash to the object id"
    );
    assert_eq!(
        status(ureq::get(&format!("{repo}/index/{wrong}")).call()),
        404,
        "a rejected upload must not be stored"
    );

    // --- listing ---------------------------------------------------------
    let v2: serde_json::Value = serde_json::from_slice(&body(
        ureq::get(&format!("{repo}/data/"))
            .set("Accept", "application/vnd.x.restic.rest.v2")
            .call(),
    ))
    .unwrap();
    let entries = v2.as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], pack_id);
    assert_eq!(entries[0]["size"], pack.len());

    let v1: serde_json::Value =
        serde_json::from_slice(&body(ureq::get(&format!("{repo}/data/")).call())).unwrap();
    assert_eq!(v1, serde_json::json!([pack_id.clone()]));

    let index_list: serde_json::Value =
        serde_json::from_slice(&body(ureq::get(&format!("{repo}/index")).call())).unwrap();
    assert_eq!(index_list, serde_json::json!([index_id.clone()]));

    // The older query form lists the same thing.
    let query_list: serde_json::Value = serde_json::from_slice(&body(
        ureq::get(&format!("{repo}/?o=list&type=index")).call(),
    ))
    .unwrap();
    assert_eq!(query_list, serde_json::json!([index_id.clone()]));

    // --- stats and quota accounting --------------------------------------
    let stats: serde_json::Value =
        serde_json::from_slice(&body(ureq::get(&format!("{}/stats", node.base)).call())).unwrap();
    // config + pack + index
    assert_eq!(stats["repo_objects"], 3);
    assert!(
        stats["used_bytes"].as_u64().unwrap() >= (config.len() + pack.len() + index.len()) as u64
    );

    // --- delete ----------------------------------------------------------
    assert_eq!(
        status(ureq::delete(&format!("{repo}/data/{pack_id}")).call()),
        200
    );
    assert_eq!(
        status(ureq::get(&format!("{repo}/data/{pack_id}")).call()),
        404
    );
    assert_eq!(
        status(ureq::delete(&format!("{repo}/data/{pack_id}")).call()),
        200,
        "deletion is idempotent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repositories_are_isolated() {
    let node = start(None).await;
    let object = payload(4096, 3);
    let id = sha_hex(&object);

    for repo in ["alice", "bob"] {
        let base = format!("{}/repos/{repo}", node.base);
        assert_eq!(
            status(ureq::post(&format!("{base}/?create=true")).call()),
            200
        );
        assert_eq!(
            status(ureq::post(&format!("{base}/data/{id}")).send_bytes(&object)),
            200
        );
    }

    assert_eq!(
        status(ureq::delete(&format!("{}/repos/alice/data/{id}", node.base)).call()),
        200
    );
    assert_eq!(
        status(ureq::get(&format!("{}/repos/alice/data/{id}", node.base)).call()),
        404
    );
    assert_eq!(
        status(ureq::get(&format!("{}/repos/bob/data/{id}", node.base)).call()),
        200,
        "deleting from one repository must not touch another"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_survives_a_restart() {
    let node = start(None).await;
    let repo = format!("{}/repos/demo", node.base);
    assert_eq!(
        status(ureq::post(&format!("{repo}/?create=true")).call()),
        200
    );
    let object = b"durable".to_vec();
    let id = sha_hex(&object);
    assert_eq!(
        status(ureq::post(&format!("{repo}/index/{id}")).send_bytes(&object)),
        200
    );

    // Build a second node over the same volume, as a process restart would.
    let config = NodeConfig {
        id: "restarted".into(),
        volumes: vec![(node.volume.clone(), None)],
    };
    let router = app(&config).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let base = format!("http://{addr}/repos/demo");
    assert_eq!(
        body(ureq::get(&format!("{base}/index/{id}")).call()),
        object
    );
    let stats: serde_json::Value =
        serde_json::from_slice(&body(ureq::get(&format!("http://{addr}/stats")).call())).unwrap();
    assert_eq!(stats["repo_objects"], 1);
    assert!(stats["used_bytes"].as_u64().unwrap() >= object.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_quota_overruns_and_traversal() {
    let node = start(Some(64 * 1024)).await;
    let repo = format!("{}/repos/demo", node.base);
    assert_eq!(
        status(ureq::post(&format!("{repo}/?create=true")).call()),
        200
    );

    let too_big = payload(128 * 1024, 1);
    let id = sha_hex(&too_big);
    assert_eq!(
        status(ureq::post(&format!("{repo}/data/{id}")).send_bytes(&too_big)),
        507
    );

    let fits = payload(8 * 1024, 2);
    let id = sha_hex(&fits);
    assert_eq!(
        status(ureq::post(&format!("{repo}/data/{id}")).send_bytes(&fits)),
        200
    );

    assert_eq!(
        status(ureq::post(&format!("{}/repos/../evil/?create=true", node.base)).call()),
        404,
        "path traversal does not route"
    );
    assert_eq!(
        status(ureq::post(&format!("{}/repos/bad.name/?create=true", node.base)).call()),
        400
    );
    assert_eq!(
        status(ureq::get(&format!("{}/repos/demo/index/nothex", node.base)).call()),
        400
    );
}

fn binary(name: &str) -> Option<String> {
    let out = Command::new(name).arg("version").output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn run(command: &mut Command) -> (bool, String) {
    let out = command.output().expect("spawn command");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restic_binary_round_trip() {
    let Some(version) = binary("restic") else {
        eprintln!("skipping: restic is not installed");
        return;
    };
    eprintln!("using {version}");

    let node = start(None).await;
    let repo = format!("rest:{}/repos/restic-cli/", node.base);
    let work = tempfile::tempdir().unwrap();
    let source = work.path().join("Atrium");
    std::fs::create_dir_all(source.join("documents")).unwrap();
    std::fs::write(source.join("documents/notes.txt"), "hello from restic\n").unwrap();
    std::fs::write(source.join("documents/plan.md"), "# plan\n").unwrap();

    let env = |cmd: &mut Command| {
        cmd.env("RESTIC_REPOSITORY", &repo)
            .env("RESTIC_PASSWORD", "correct horse battery staple")
            .env("RESTIC_CACHE_DIR", work.path().join("cache"))
            .env("RESTIC_PROGRESS_FPS", "0")
            .current_dir(work.path());
    };

    let mut init = Command::new("restic");
    env(&mut init);
    init.arg("init");
    let (ok, out) = run(&mut init);
    assert!(ok, "restic init failed:\n{out}");

    let mut backup = Command::new("restic");
    env(&mut backup);
    backup.arg("backup").arg(&source);
    let (ok, out) = run(&mut backup);
    assert!(ok, "restic backup failed:\n{out}");

    let mut snapshots = Command::new("restic");
    env(&mut snapshots);
    snapshots.args(["snapshots", "--json"]);
    let (ok, out) = run(&mut snapshots);
    assert!(ok, "restic snapshots failed:\n{out}");
    let snaps: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(snaps.as_array().unwrap().len(), 1, "{out}");

    let mut check = Command::new("restic");
    env(&mut check);
    check.args(["check", "--read-data"]);
    let (ok, out) = run(&mut check);
    assert!(ok, "restic check --read-data failed:\n{out}");

    let restore_to = work.path().join("restored");
    let mut restore = Command::new("restic");
    env(&mut restore);
    restore
        .arg("restore")
        .arg("latest")
        .arg("--target")
        .arg(&restore_to);
    let (ok, out) = run(&mut restore);
    assert!(ok, "restic restore failed:\n{out}");
    assert_eq!(
        std::fs::read_to_string(restore_to.join(&source).join("documents/notes.txt")).unwrap(),
        "hello from restic\n"
    );

    // Pruning exercises delete, index rewriting and repository locks.
    let mut forget = Command::new("restic");
    env(&mut forget);
    forget.args(["forget", "latest", "--prune"]);
    let (ok, out) = run(&mut forget);
    assert!(ok, "restic forget --prune failed:\n{out}");

    let mut snapshots = Command::new("restic");
    env(&mut snapshots);
    snapshots.args(["snapshots", "--json"]);
    let (ok, out) = run(&mut snapshots);
    assert!(ok, "restic snapshots failed:\n{out}");
    let snaps: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(snaps.as_array().unwrap().len(), 0, "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rustic_binary_round_trip() {
    let Some(version) = binary("rustic") else {
        eprintln!("skipping: rustic is not installed");
        return;
    };
    eprintln!("using {version}");

    let node = start(None).await;
    let repo = format!("rest:{}/repos/rustic-cli/", node.base);
    let work = tempfile::tempdir().unwrap();
    let source = work.path().join("Atrium");
    std::fs::create_dir_all(source.join("documents")).unwrap();
    std::fs::write(source.join("documents/notes.txt"), "hello from rustic\n").unwrap();

    let credentials = work.path().join("password");
    std::fs::write(&credentials, "correct horse battery staple").unwrap();

    let base = |cmd: &mut Command| {
        cmd.env("RUSTIC_REPOSITORY", &repo)
            .env("RUSTIC_PASSWORD_FILE", &credentials)
            .env("RUSTIC_CACHE_DIR", work.path().join("cache"))
            .env("RUSTIC_NO_PROGRESS", "true")
            .current_dir(work.path());
    };

    let mut init = Command::new("rustic");
    base(&mut init);
    init.arg("init");
    let (ok, out) = run(&mut init);
    assert!(ok, "rustic init failed:\n{out}");

    let mut backup = Command::new("rustic");
    base(&mut backup);
    backup.arg("backup").arg(&source);
    let (ok, out) = run(&mut backup);
    assert!(ok, "rustic backup failed:\n{out}");

    let mut ls = Command::new("rustic");
    base(&mut ls);
    ls.args(["ls", "latest"]);
    let (ok, out) = run(&mut ls);
    assert!(ok, "rustic ls failed:\n{out}");
    assert!(out.contains("notes.txt"), "{out}");

    let _ = Path::new(&source);
}
