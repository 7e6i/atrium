use super::*;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use tokio::task::JoinHandle;

struct TestServer {
    base: String,
    _state: Arc<AppState>,
    dir: PathBuf,
    handle: JoinHandle<()>,
    rqlite: Child,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
        let _ = self.rqlite.kill();
        let _ = self.rqlite.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn rqlited_bin() -> PathBuf {
    if let Ok(path) = std::env::var("RQLITED_BIN") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    for candidate in [
        "/tmp/opencode/bin/rqlited",
        "/usr/local/bin/rqlited",
        "/usr/bin/rqlited",
    ] {
        if Path::new(candidate).is_file() {
            return PathBuf::from(candidate);
        }
    }
    PathBuf::from("rqlited")
}

async fn free_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// Serialize rqlited startup in tests. `free_port` closes its probe listener
/// before rqlited binds, so two tests starting at once can be handed the same
/// port; one rqlited then dies and the other test talks to the wrong database.
/// Holding this lock until the first node is ready means its ports are bound
/// before the next test picks any.
fn spawn_gate() -> &'static tokio::sync::Mutex<()> {
    static GATE: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn spawn_control(coordinator: &str) -> TestServer {
    spawn_control_with(coordinator, false).await
}

async fn spawn_control_with(coordinator: &str, zero_trust: bool) -> TestServer {
    let _spawn_guard = spawn_gate().lock().await;
    let dir = std::env::temp_dir().join(format!(
        "atrium-control-test-{}-{}",
        std::process::id(),
        db::random_token(6)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let rqlite_dir = dir.join("rqlite");
    let http_port = free_port().await;
    let raft_port = free_port().await;
    let mut rqlite = Command::new(rqlited_bin())
        .args([
            "-node-id",
            "test-node",
            "-http-addr",
            &format!("127.0.0.1:{http_port}"),
            "-raft-addr",
            &format!("127.0.0.1:{raft_port}"),
        ])
        .arg(&rqlite_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rqlited (install rqlite or set RQLITED_BIN)");
    let rqlite_url = format!("http://127.0.0.1:{http_port}");
    let ready_client = reqwest::Client::new();
    let mut ready = false;
    for _ in 0..300 {
        if let Ok(resp) = ready_client
            .get(format!("{rqlite_url}/readyz"))
            .send()
            .await
        {
            if resp.status().is_success() {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    if !ready {
        let _ = rqlite.kill();
        let _ = rqlite.wait();
        panic!("rqlited did not become ready at {rqlite_url}");
    }
    let args = Args {
        bind: None,
        data: Some(dir.clone()),
        coordinator: Some(coordinator.to_string()),
        control_url: Some("http://mesh.test".into()),
        rqlite_url: Some(rqlite_url),
        static_dir: None,
        zero_trust: Some(if zero_trust { "1".into() } else { "0".into() }),
    };
    let state = build_state(args).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    TestServer {
        base: format!("http://{addr}"),
        _state: state,
        dir,
        handle,
        rqlite,
    }
}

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

    async fn send(
        &mut self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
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
        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
        if let Some(cookie) = resp
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
        {
            let first = cookie.split(';').next().unwrap_or("").to_string();
            if first.starts_with("atrium_session=") {
                if first == "atrium_session=" {
                    self.cookie = None;
                } else {
                    self.cookie = Some(first);
                }
            }
        }
        let text = resp.text().await.unwrap_or_default();
        let data = serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}));
        (status, data)
    }

    async fn get(&mut self, path: &str) -> (StatusCode, Value) {
        self.send(reqwest::Method::GET, path, None).await
    }
    async fn post(&mut self, path: &str, body: Value) -> (StatusCode, Value) {
        self.send(reqwest::Method::POST, path, Some(body)).await
    }
    async fn post_node(&mut self, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        let mut req = self
            .client
            .post(format!("{}{}", self.base, path))
            .header("x-node-token", token);
        if let Some(cookie) = &self.cookie {
            req = req.header("Cookie", cookie);
        }
        let resp = req.json(&body).send().await.unwrap();
        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
        let text = resp.text().await.unwrap_or_default();
        let data = serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}));
        (status, data)
    }
    async fn put(&mut self, path: &str, body: Value) -> (StatusCode, Value) {
        self.send(reqwest::Method::PUT, path, Some(body)).await
    }
    async fn delete(&mut self, path: &str) -> (StatusCode, Value) {
        self.send(reqwest::Method::DELETE, path, None).await
    }
}

async fn setup_admin(http: &mut Http, username: &str, password: &str) {
    let (status, body) = http
        .post(
            "/api/auth/setup",
            json!({"username": username, "password": password}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Create an invite as the given admin and register a new member with it.
async fn create_member(admin: &mut Http, username: &str, password: &str) {
    let (status, body) = admin
        .post("/api/invites", json!({"role": "member"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["invite"]["token"]
        .as_str()
        .expect("invite token")
        .to_string();
    let mut invitee = Http::new(&admin.base);
    let (status, body) = invitee
        .post(
            "/api/auth/register",
            json!({
                "username": username,
                "password": password,
                "invite_code": token,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn enrollment_token(admin: &mut Http) -> String {
    let (status, body) = admin.post("/api/enrollment-tokens", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["token"].as_str().expect("enrollment token").to_string()
}

async fn set_node_owner(admin: &mut Http, id: &str, owner: &str) {
    let (status, listed) = admin.get("/api/nodes").await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let mut desired = listed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == id)
        .unwrap()["desired"]
        .clone();
    desired["owner"] = json!(owner);
    let (status, updated) = admin.put(&format!("/api/nodes/{id}"), desired).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["node"]["desired"]["owner"], owner);
}

#[tokio::test]
async fn auth_me_reports_database_unavailable_instead_of_logging_out() {
    let mut server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    setup_admin(&mut http, "alice", "password123").await;
    let (status, me) = http.get("/api/auth/me").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["authenticated"], true);

    // Simulate a rqlite leader-election blip: the database is unreachable.
    let _ = server.rqlite.kill();
    let _ = server.rqlite.wait();

    let (status, body) = http.get("/api/auth/me").await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "auth/me must not report logged-out when the database is down: {body}"
    );
    let (status, body) = http.get("/api/users").await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "authenticated routes must not turn a database blip into 401: {body}"
    );
}

#[tokio::test]
async fn auth_setup_login_logout_and_roles() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    let (_, me) = http.get("/api/auth/me").await;
    assert_eq!(me["needs_setup"], true);
    assert_eq!(me["authenticated"], false);
    setup_admin(&mut http, "alice", "password123").await;
    let (_, me) = http.get("/api/auth/me").await;
    assert_eq!(me["authenticated"], true);
    assert_eq!(me["role"], "admin");
    assert_eq!(me["is_admin"], true);

    let (status, _) = http
        .post(
            "/api/auth/setup",
            json!({"username": "bob", "password": "password123"}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    create_member(&mut http, "bob", "password123").await;
    let (_, users) = http.get("/api/users").await;
    assert_eq!(users["users"], json!(["alice", "bob"]));
    assert_eq!(users["roles"]["alice"], "admin");
    assert_eq!(users["roles"]["bob"], "member");

    http.post("/api/auth/logout", json!({})).await;
    assert_eq!(http.get("/api/auth/me").await.1["authenticated"], false);
    let (status, _) = http
        .post(
            "/api/auth/login",
            json!({"username": "alice", "password": "wrongpass1"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = http
        .post(
            "/api/auth/login",
            json!({"username": "bob", "password": "password123"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = http
        .put("/api/mesh", json!({"name": "hijack"}))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = http
        .post(
            "/api/users",
            json!({"username": "eve", "password": "password123"}),
        )
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _) = http.post("/api/invites", json!({"role": "member"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    http.post("/api/auth/logout", json!({})).await;
    http.post(
        "/api/auth/login",
        json!({"username": "alice", "password": "password123"}),
    )
    .await;
    let (status, _) = http.delete("/api/users/alice").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = http.delete("/api/users/bob").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn mesh_bootstrap_join_and_enrollment() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    let (_, status) = http.get("/api/setup/status").await;
    assert_eq!(status["needs_setup"], true);

    let (code, body) = http
        .post(
            "/api/mesh/bootstrap",
            json!({
                "mesh_name": "family",
                "network_mode": "tailscale",
                "admin_username": "owner",
                "admin_password": "password123",
                "auth_provider": "local",
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["authenticated"], true);
    assert_eq!(body["role"], "admin");
    assert_eq!(body["mesh"]["name"], "family");
    assert!(body["mesh"].get("join_token").is_none());

    let (code, _) = http
        .post(
            "/api/mesh/bootstrap",
            json!({
                "mesh_name": "other",
                "network_mode": "tailscale",
                "admin_username": "other",
                "admin_password": "password123",
            }),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);

    let (code, _) = http
        .post(
            "/api/mesh/join",
            json!({"token": "wrong", "node_id": "d1", "hostname": "h1"}),
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let token = enrollment_token(&mut http).await;
    let (code, joined) = http
        .post(
            "/api/mesh/join",
            json!({"token": token, "node_id": "d1", "hostname": "h1"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{joined}");
    assert_eq!(joined["mesh"]["name"], "family");
    assert_eq!(joined["owner"], "owner");
    assert!(joined["mesh"].get("join_token").is_none());
    assert!(
        joined["server_join"]["rqlite_join"]
            .as_str()
            .map(|s| !s.is_empty())
            .unwrap_or(false),
        "server_join should include a rqlite join target: {joined}"
    );

    let (code, _) = http
        .put(
            "/api/mesh",
            json!({"name": "family", "network_mode": "public-dns"}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, updated) = http
        .put(
            "/api/mesh",
            json!({
                "name": "family",
                "network_mode": "tailscale",
                "join_token": "amj_legacy",
                "rotate_token": true,
                "services": {"control": {"domain": "mesh.example.com", "url": "https://mesh.example.com"}},
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert!(updated["mesh"].get("join_token").is_none());
    assert_eq!(
        updated["mesh"]["services"]["control"]["domain"],
        "mesh.example.com"
    );

    let (_, mesh_status) = http.get("/api/mesh/status").await;
    assert_eq!(mesh_status["metadata"]["backend"], "rqlite");
    assert_eq!(mesh_status["metadata"]["rqlite"]["healthy"], true);
    assert_eq!(mesh_status["mesh"]["name"], "family");
}

#[tokio::test]
async fn node_volumes_validation() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    setup_admin(&mut http, "alice", "password123").await;
    let join_token = enrollment_token(&mut http).await;
    let (code, _) = http
        .post(
            "/api/nodes/register",
            json!({
                "id": "dev1", "name": "dev1", "hostname": "dev1", "version": "test",
                "token": join_token,
                "defaults": {
                    "node_id": "dev1", "owner": "alice", "location": "loc-a",
                    "storage_dir": "/tmp/dev1-store", "quota_bytes": 100000,
                    "bind_host": "0.0.0.0", "bind_port": 7363,
                    "coordinator_url": "http://127.0.0.1:7362", "advertise_url": "",
                    "enabled": true, "personal_volumes": [], "storage_volumes": [],
                },
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    let (_, directory) = http.get("/api/mesh/nodes").await;
    let registered = directory["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "dev1")
        .unwrap();
    assert_eq!(registered["roles"], json!(["storage"]));
    let base = json!({
        "name": "Dev One",
        "node_id": "dev1",
        "owner": "alice",
        "location": "loc-a",
        "storage_dir": "/tmp/dev1-store",
        "quota_bytes": 100000,
        "bind_host": "0.0.0.0",
        "bind_port": 7363,
        "coordinator_url": "http://127.0.0.1:7362",
        "advertise_url": "",
        "enabled": true,
        "personal_volumes": [{
            "path": "~/Documents", "kind": "folder", "owner": "",
            "ignore": [".env"], "always_keep": true,
            "used_bytes": 12, "quota_bytes": 100, "priority": 0
        }],
        "storage_volumes": [{"path": "/tmp/dev1-vol", "quota_bytes": 1000, "owner": ""}],
    });
    let mut bad = base.clone();
    bad["storage_volumes"] = json!([{"path": "/tmp/dev1-vol", "quota_bytes": 0, "owner": ""}]);
    let (code, _) = http.put("/api/nodes/dev1", bad).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
    let mut bad = base.clone();
    bad["storage_volumes"] = json!([
        {"path": "/tmp/a", "quota_bytes": 100, "owner": ""},
        {"path": "/tmp/a/", "quota_bytes": 100, "owner": ""}
    ]);
    let (code, _) = http.put("/api/nodes/dev1", bad).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);

    let mut ok = base.clone();
    ok["owner"] = json!("bob");
    ok["personal_volumes"][0]["owner"] = json!("alice");
    let (code, updated) = http.put("/api/nodes/dev1", ok).await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(updated["node"]["desired"]["owner"], "bob");
    assert_eq!(
        updated["node"]["desired"]["personal_volumes"][0]["owner"],
        "alice"
    );

}

#[tokio::test]
async fn only_the_owner_can_remove_a_node() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut alice = Http::new(&server.base);
    setup_admin(&mut alice, "alice", "password123").await;
    create_member(&mut alice, "bob", "password123").await;
    let join_token = enrollment_token(&mut alice).await;
    let defaults = json!({
        "node_id": "alice-node", "owner": "alice", "location": "loc-a",
        "storage_dir": "/tmp/alice-node", "quota_bytes": 100000,
        "bind_host": "0.0.0.0", "bind_port": 7363,
        "coordinator_url": "http://127.0.0.1:7362", "advertise_url": "",
        "enabled": true,
        "personal_volumes": [{"path": "~/Atrium", "kind": "folder", "owner": "alice", "ignore": []}],
        "storage_volumes": [{"path": "/tmp/alice-vol", "quota_bytes": 5000, "owner": ""}],
    });
    let (code, registered) = alice
        .post(
            "/api/nodes/register",
            json!({
                "id": "alice-node", "name": "alice-node", "hostname": "alice-node",
                "version": "test", "token": join_token, "defaults": defaults,
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{registered}");

    // Unauthenticated removal is refused.
    let mut anon = Http::new(&server.base);
    let (code, _) = anon.delete("/api/nodes/alice-node").await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);

    // Another signed-in user cannot remove alice's node.
    let mut bob = Http::new(&server.base);
    let (code, body) = bob
        .post(
            "/api/auth/login",
            json!({"username": "bob", "password": "password123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, body) = bob.delete("/api/nodes/alice-node").await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["detail"].as_str().unwrap_or(""),
        "You can only remove your own nodes."
    );
    // Other users can see the node exists but not its name, hostname or paths.
    let (code, listed) = bob.get("/api/nodes").await;
    assert_eq!(code, StatusCode::OK, "{listed}");
    let other = &listed["nodes"][0];
    assert_eq!(other["name"], "Node 1", "{listed}");
    assert_eq!(other["id"], "hidden-node-1", "{listed}");
    assert_eq!(other["hostname"], "", "{listed}");
    assert_eq!(other["desired"]["storage_dir"], "", "{listed}");
    assert_eq!(other["desired"]["storage_volumes"][0]["path"], "Volume 1", "{listed}");
    assert_eq!(other["desired"]["storage_volumes"][0]["quota_bytes"], 5000, "{listed}");
    assert_eq!(other["desired"]["personal_volumes"], json!([]), "{listed}");
    assert!(
        !listed.to_string().contains("/tmp/alice-node")
            && !listed.to_string().contains("/tmp/alice-vol")
            && !listed.to_string().contains("~/Atrium")
            && !listed.to_string().contains("alice-node"),
        "paths/names leaked: {listed}"
    );

    // The owner can remove it.
    let (code, body) = alice.delete("/api/nodes/alice-node").await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (_, nodes) = alice.get("/api/nodes").await;
    assert!(
        !nodes["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == "alice-node"),
        "{nodes}"
    );
}

#[test]
fn pool_capacity_sums_node_storage() {
    let nodes: std::collections::BTreeMap<String, Value> = [
        (
            "dev-a".to_string(),
            json!({"desired": {"storage_volumes": [{"path": "/tmp/a", "quota_bytes": 100}]}}),
        ),
        (
            "dev-b".to_string(),
            json!({"desired": {"storage_volumes": [{"path": "/tmp/b", "quota_bytes": 250}]}}),
        ),
        // No volumes: contributes nothing, even with a legacy quota field.
        (
            "dev-c".to_string(),
            json!({"desired": {"quota_bytes": 500, "storage_volumes": []}}),
        ),
        // Coordinator: enabled=false, contributes nothing.
        (
            "coord".to_string(),
            json!({"desired": {
                "enabled": false,
                "storage_volumes": [{"path": "/tmp/c", "quota_bytes": 1000}],
            }}),
        ),
    ]
    .into_iter()
    .collect();
    assert_eq!(storage::pool_capacity(&nodes), 350);
}

#[derive(Clone)]
struct MockCoord {
    nodes: Value,
    repos: Value,
}

async fn mock_nodes(State(m): State<MockCoord>) -> Json<Value> {
    Json(m.nodes)
}
async fn mock_repos(State(m): State<MockCoord>) -> Json<Value> {
    Json(m.repos)
}

#[tokio::test]
async fn storage_summary_and_quota_with_mock_coordinator() {
    let nodes = json!([
        {"id": "n1", "url": "http://n1", "location": "loc-a", "online": true},
        {"id": "n2", "url": "http://n2", "location": "loc-a", "online": true},
        {"id": "n3", "url": "http://n3", "location": "loc-b", "online": true}
    ]);
    let repos = json!([
        {"id": "alice", "owner": "alice", "objects": 4, "bytes": 20},
        {"id": "bob", "owner": "bob", "objects": 2, "bytes": 60}
    ]);
    let mock = MockCoord {
        nodes: nodes.clone(),
        repos: repos.clone(),
    };
    let app = Router::new()
        .route("/api/storage/nodes", get(mock_nodes))
        .route("/api/repos", get(mock_repos))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let coord = format!("http://{mock_addr}");
    let server = spawn_control(&coord).await;
    let mut http = Http::new(&server.base);
    setup_admin(&mut http, "alice", "password123").await;
    for (dev_id, owner, quota) in [("dev-alice", "alice", 100u64), ("dev-bob", "bob", 100u64)] {
        let join_token = enrollment_token(&mut http).await;
        let (code, _) = http
            .post(
                "/api/nodes/register",
                json!({
                    "id": dev_id, "name": dev_id, "hostname": dev_id, "version": "test",
                    "token": join_token,
                    "defaults": {
                        "node_id": dev_id, "owner": owner, "location": "loc-a",
                        "storage_dir": format!("/tmp/{dev_id}-primary"),
                        "quota_bytes": quota, "bind_host": "0.0.0.0", "bind_port": 7363,
                        "coordinator_url": coord, "advertise_url": "", "enabled": true,
                        "personal_volumes": [{"path": "~/Docs", "kind": "folder", "owner": "",
                            "ignore": [], "always_keep": true, "used_bytes": 0,
                            "quota_bytes": 0, "priority": 0}],
                        "storage_volumes": [{"path": format!("/tmp/{dev_id}-vol"), "quota_bytes": quota, "owner": ""}],
                    }
                }),
            )
            .await;
        assert_eq!(code, StatusCode::OK);
    }

    let (code, summary) = http.get("/api/storage/summary").await;
    assert_eq!(code, StatusCode::OK, "{summary}");
    assert_eq!(summary["online_nodes"], 3);
    assert_eq!(summary["distinct_locations"], 2);
    assert_eq!(summary["repositories"], 2);
    assert_eq!(summary["repository_bytes"], 80);
    assert_eq!(summary["quota"]["pool_capacity"], 200);
    assert_eq!(summary["quota"]["baseline"], 100);
    let users = summary["quota"]["accounts"].as_array().unwrap();
    let alice = users.iter().find(|u| u["user"] == "alice").unwrap();
    assert_eq!(alice["usage"], 20);

    let (code, _notifications) = http.get("/api/notifications").await;
    assert_eq!(code, StatusCode::OK);

    mock_handle.abort();
}

/// Coordinator stand-in that only answers `GET /api/repos` with a catalog.
async fn spawn_mock_catalog(repos: Value) -> (String, JoinHandle<()>) {
    let app = Router::new()
        .route("/api/repos", get(mock_repos))
        .with_state(MockCoord {
            nodes: json!([]),
            repos,
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn repos_catalog_requires_session_and_filters_owners() {
    let catalog = json!([
        {"id": "alice", "owner": "alice", "objects": 3, "bytes": 10},
        {"id": "bob", "owner": "bob", "objects": 5, "bytes": 20}
    ]);
    let (coord, mock_handle) = spawn_mock_catalog(catalog).await;
    let server = spawn_control(&coord).await;
    let mut http = Http::new(&server.base);

    let (code, _) = http.get("/api/repos").await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);

    setup_admin(&mut http, "alice", "password123").await;
    let (code, body) = http.get("/api/repos").await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["repos"].as_array().unwrap().len(), 2);

    create_member(&mut http, "bob", "password123").await;
    http.post("/api/auth/logout", json!({})).await;
    let (code, _) = http
        .post(
            "/api/auth/login",
            json!({"username": "bob", "password": "password123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK);

    // A member sees only their own repository, with the fields the UI needs.
    let (code, body) = http.get("/api/repos").await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let repos = body["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0]["id"], "bob");
    assert_eq!(repos[0]["owner"], "bob");
    assert_eq!(repos[0]["objects"], 5);
    assert_eq!(repos[0]["bytes"], 20);

    mock_handle.abort();
}

#[tokio::test]
async fn repos_catalog_reports_an_unreachable_coordinator() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    setup_admin(&mut http, "alice", "password123").await;
    let (code, body) = http.get("/api/repos").await;
    assert_eq!(code, StatusCode::BAD_GATEWAY, "{body}");
}

#[tokio::test]
async fn repo_reads_are_automatically_unlocked_by_password() {
    let catalog = json!([{"id": "alice", "owner": "alice", "objects": 1, "bytes": 4}]);
    let (coord, mock_handle) = spawn_mock_catalog(catalog).await;
    let server = spawn_control(&coord).await;
    let mut http = Http::new(&server.base);
    setup_admin(&mut http, "alice", "password123").await;

    // Signing in/setting up automatically creates and unlocks the data key.
    let (code, key_status) = http.get("/api/keys").await;
    assert_eq!(code, StatusCode::OK, "{key_status}");
    assert_eq!(key_status["has_key"], true, "{key_status}");
    assert_eq!(key_status["unlocked"], true, "{key_status}");

    // Unlocked, but traversal paths are refused before any repository is opened.
    for path in [
        "/api/repos/alice/snapshots/latest/ls?path=../../etc/passwd",
        "/api/repos/alice/snapshots/latest/file?path=/etc/passwd",
        "/api/repos/alice/snapshots/latest%3Alatest/ls",
    ] {
        let (code, body) = http.get(path).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{path}: {body}");
    }

    // An owner without a repository is a 404, not a backend error.
    let (code, body) = http.get("/api/repos/ghost/snapshots").await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{body}");

    // The catalog says alice has a repository, but the mock coordinator cannot
    // serve nodes, so opening it fails upstream.
    let (code, body) = http.get("/api/repos/alice/snapshots").await;
    assert_eq!(code, StatusCode::BAD_GATEWAY, "{body}");

    // Signing out and back in with the same password unlocks automatically.
    http.post("/api/auth/logout", json!({})).await;
    let (code, body) = http
        .post(
            "/api/auth/login",
            json!({"username": "alice", "password": "password123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, key_status) = http.get("/api/keys").await;
    assert_eq!(code, StatusCode::OK, "{key_status}");
    assert_eq!(key_status["unlocked"], true, "{key_status}");

    // New accounts get a password-managed key automatically too.
    create_member(&mut http, "bob", "password123").await;
    http.post("/api/auth/logout", json!({})).await;
    let (code, body) = http
        .post(
            "/api/auth/login",
            json!({"username": "bob", "password": "password123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, key_status) = http.get("/api/keys").await;
    assert_eq!(code, StatusCode::OK, "{key_status}");
    assert_eq!(key_status["has_key"], true, "{key_status}");
    assert_eq!(key_status["unlocked"], true, "{key_status}");
    let (code, body) = http.get("/api/repos/alice/snapshots").await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");

    mock_handle.abort();
}

#[tokio::test]
async fn password_change_rewraps_key_and_syncs_nodes() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    setup_admin(&mut http, "alice", "password123").await;
    let join_token = enrollment_token(&mut http).await;
    let defaults = json!({
        "node_id": "alice-node", "owner": "alice", "location": "loc-a",
        "storage_dir": "/tmp/alice-node", "quota_bytes": 0,
        "bind_host": "0.0.0.0", "bind_port": 7363,
        "coordinator_url": "http://127.0.0.1:7362", "advertise_url": "",
        "enabled": true, "personal_volumes": [], "storage_volumes": [],
    });
    let (code, registered) = http
        .post(
            "/api/nodes/register",
            json!({
                "id": "alice-node", "name": "alice-node", "hostname": "alice-node",
                "version": "test", "token": join_token, "defaults": defaults,
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{registered}");
    let node_token = registered["node_token"].as_str().unwrap().to_string();
    let (_, before) = http.get("/api/keys").await;
    let key_id_before = before["key_id"].as_str().unwrap().to_string();

    // The node heartbeat receives the key automatically without manual sends.
    let (code, status_reply) = http
        .post_node(
            "/api/nodes/alice-node/status",
            &node_token,
            json!({"hostname": "alice-node", "version": "test", "status": {}}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{status_reply}");
    assert_eq!(status_reply["key_push"]["key_id"], key_id_before);
    let first_push = status_reply["key_push"].clone();

    let (code, changed) = http
        .post(
            "/api/auth/password",
            json!({"current_password": "password123", "new_password": "newpassword123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{changed}");

    // Old password no longer works; the new password re-unlocks the same key.
    http.post("/api/auth/logout", json!({})).await;
    let (code, _) = http
        .post(
            "/api/auth/login",
            json!({"username": "alice", "password": "password123"}),
        )
        .await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    let (code, body) = http
        .post(
            "/api/auth/login",
            json!({"username": "alice", "password": "newpassword123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (_, after) = http.get("/api/keys").await;
    assert_eq!(after["key_id"], key_id_before);
    assert_eq!(after["unlocked"], true);

    let (code, status_reply) = http
        .post_node(
            "/api/nodes/alice-node/status",
            &node_token,
            json!({
                "hostname": "alice-node", "version": "test",
                "status": {
                    "node_key_id": key_id_before,
                    "key_result": {
                        "requested_at": first_push["requested_at"],
                        "ok": true,
                        "key_id": key_id_before,
                    }
                }
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{status_reply}");
    assert!(status_reply["key_push"].is_null(), "{status_reply}");
}

#[test]
fn snapshot_paths_cannot_escape_the_snapshot() {
    assert!(repos::valid_snapshot_path(""));
    assert!(repos::valid_snapshot_path("documents"));
    assert!(repos::valid_snapshot_path("documents/notes.txt"));
    assert!(repos::valid_snapshot_path("a.b/c d/e-f_g.txt"));

    assert!(!repos::valid_snapshot_path(".."));
    assert!(!repos::valid_snapshot_path("../etc/passwd"));
    assert!(!repos::valid_snapshot_path("documents/../../etc/passwd"));
    assert!(!repos::valid_snapshot_path("documents/.."));
    assert!(!repos::valid_snapshot_path("/etc/passwd"));
    assert!(!repos::valid_snapshot_path("\\windows\\system32"));
    assert!(!repos::valid_snapshot_path("C:\\Users\\me"));
    assert!(!repos::valid_snapshot_path("documents/\0notes.txt"));
}

#[tokio::test]
async fn mesh_node_registry_ingress_modes_and_health() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    let (code, health) = http.get("/api/health").await;
    assert_eq!(code, StatusCode::OK, "{health}");
    assert_eq!(health["ok"], true);
    assert_eq!(health["metadata"]["backend"], "rqlite");
    setup_admin(&mut http, "alice", "password123").await;
    let (code, node) = http
        .post(
            "/api/mesh/nodes",
            json!({
                "id": "node-a",
                "hostname": "node-a",
                "tailscale_name": "node-a.tailnet.ts.net",
                "tailnet_ip": "100.64.1.10",
                "roles": ["storage", "control", "rqlite-voter"],
                "control_url": "http://node-a.tailnet.ts.net:7361",
                "coordinator_url": "http://node-a.tailnet.ts.net:7362",
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{node}");
    assert_eq!(node["node"]["roles"][1], "control");
    let (_, nodes) = http.get("/api/mesh/nodes").await;
    assert_eq!(nodes["nodes"][0]["id"], "node-a");
    assert_eq!(nodes["nodes"][0]["tailnet_ip"], "100.64.1.10");

    let (code, updated) = http
        .put(
            "/api/mesh",
            json!({
                "name": "family",
                "network_mode": "tailscale",
                "ingress": {
                    "mode": "tailnet-lb",
                    "hostname": "mesh.example.com",
                    "public": false,
                    "backends": ["https://node-a.tailnet.ts.net:7361"]
                }
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(updated["mesh"]["ingress"]["mode"], "tailnet-lb");
    let (code, body) = http
        .put(
            "/api/mesh",
            json!({
                "name": "family",
                "network_mode": "tailscale",
                "ingress": {"mode": "public-edge", "public": true, "hostname": "mesh.example.com"}
            }),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
    let (_, status) = http.get("/api/mesh/status").await;
    assert_eq!(status["nodes"][0]["id"], "node-a");
    let (code, _) = http.delete("/api/mesh/nodes/node-a").await;
    assert_eq!(code, StatusCode::OK);
}

#[tokio::test]
async fn edge_proxies_to_healthy_backend_and_fails_over() {
    async fn live_root() -> axum::response::Response {
        (
            StatusCode::OK,
            [("content-type", "application/json")],
            "{\"backend\":\"live\"}",
        )
            .into_response()
    }
    let live_router = Router::new()
        .route("/api/health", get(|| async { Json(json!({"ok": true})) }))
        .fallback(live_root);
    let live_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live_addr = live_listener.local_addr().unwrap();
    let live_handle = tokio::spawn(async move {
        let _ = axum::serve(live_listener, live_router).await;
    });
    let dead_port = free_port().await;
    let state = edge::EdgeState::with_coordinators(vec![
        format!("http://127.0.0.1:{dead_port}"),
        format!("http://{live_addr}"),
    ], Vec::new());
    let edge_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let edge_addr = edge_listener.local_addr().unwrap();
    let edge_router = edge::edge_router(state.clone());
    let edge_handle = tokio::spawn(async move {
        let _ = axum::serve(edge_listener, edge_router).await;
    });
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{edge_addr}/hello"))
        .send()
        .await
        .unwrap();
    let status_code = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    assert_eq!(status_code, 200, "edge body: {text}");
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["backend"], "live");
    let status: Value = client
        .get(format!("http://{edge_addr}/api/edge/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["service"], "atrium-edge");
    assert_eq!(status["total_backends"], 2);
    edge_handle.abort();
    live_handle.abort();
}

#[tokio::test]
async fn edge_discovers_control_node_from_rqlite_and_proxies() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    let (code, node) = http
        .post(
            "/api/mesh/nodes",
            json!({
                "id": "control-a",
                "hostname": "control-a",
                "tailscale_name": "control-a.tailnet.ts.net",
                "tailnet_ip": "100.64.1.10",
                "roles": ["control", "rqlite-voter"],
                "control_url": server.base,
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{node}");
    let edge_state = edge::EdgeState::with_coordinators(Vec::new(), Vec::new());
    edge_state.refresh_from_rqlite(&server._state.db).await;
    let snapshot = edge_state.snapshot().await;
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].0, server.base);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = edge::edge_router(edge_state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = reqwest::Client::new();
    let status: Value = client
        .get(format!("http://{addr}/api/setup/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["needs_setup"], true);
    let edge_status: Value = client
        .get(format!("http://{addr}/api/edge/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(edge_status["total_backends"], 1);
    handle.abort();
}

#[tokio::test]
async fn assets_installer_and_download_manifest() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    let (code, index) = http.get("/").await;
    assert_eq!(code, StatusCode::OK);
    assert!(index["raw"]
        .as_str()
        .unwrap_or("")
        .contains("<div id=\"app\">"));
    let (code, _) = http.get("/install.sh").await;
    assert_eq!(
        code,
        StatusCode::NOT_FOUND,
        "served installers were removed; joining goes through the setup flow"
    );
    let (code, versions) = http.get("/api/downloads/versions").await;
    assert_eq!(code, StatusCode::OK);
    assert!(versions["downloads"].get("atrium").is_some());
}

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[tokio::test]
async fn public_mode_requires_oidc_and_providers_update() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    let (_, providers) = http.get("/api/auth/providers").await;
    assert_eq!(providers["auth_mode"], "local");
    assert!(providers["providers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["id"] == "oidc" && p["enabled"] == false));
    let (code, body) = http
        .post(
            "/api/mesh/bootstrap",
            json!({
                "mesh_name": "public", "network_mode": "public-dns",
                "admin_username": "admin", "admin_password": "password123",
                "auth_provider": "local"
            }),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["detail"].as_str().unwrap_or("").contains("OIDC"));

    std::env::set_var("ATRIUM_OIDC_ISSUER", "https://id.example.com");
    std::env::set_var("ATRIUM_OIDC_CLIENT_ID", "atrium");
    std::env::set_var("ATRIUM_AUTH_MODE", "hybrid");
    let (_, providers) = http.get("/api/auth/providers").await;
    assert_eq!(providers["auth_mode"], "hybrid");
    let oidc = providers["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "oidc")
        .unwrap();
    assert_eq!(oidc["enabled"], true);
    assert_eq!(oidc["login_url"], "/api/auth/oidc/login");
    let (code, body) = http
        .post(
            "/api/mesh/bootstrap",
            json!({
                "mesh_name": "public", "network_mode": "public-dns",
                "admin_username": "admin", "admin_password": "oidc-bootstrap-placeholder",
                "auth_provider": "oidc"
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["mesh"]["network_mode"], "public-dns");
    assert_eq!(body["authenticated"], false);
    let (_, setup_status) = http.get("/api/setup/status").await;
    assert_eq!(setup_status["needs_setup"], false);
    std::env::remove_var("ATRIUM_OIDC_ISSUER");
    std::env::remove_var("ATRIUM_OIDC_CLIENT_ID");
    std::env::remove_var("ATRIUM_AUTH_MODE");
}

#[tokio::test]
async fn node_upgrade_request_is_owner_or_admin_and_stored() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut http = Http::new(&server.base);
    setup_admin(&mut http, "alice", "password123").await;
    let join_token = enrollment_token(&mut http).await;

    let (code, body) = http
        .post(
            "/api/nodes/register",
            json!({
                "id": "dev1", "name": "dev1", "hostname": "dev1", "version": "0.1.0",
                "token": join_token,
                "defaults": {
                    "node_id": "dev1", "owner": "alice", "location": "loc-a",
                    "storage_dir": "/tmp/dev1-store", "quota_bytes": 100000,
                    "bind_host": "0.0.0.0", "bind_port": 7363,
                    "coordinator_url": "http://127.0.0.1:7362", "advertise_url": "",
                    "enabled": true, "personal_volumes": [], "storage_volumes": [],
                },
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    create_member(&mut http, "bob", "password123").await;
    let defaults = json!({
        "node_id": "bob-node", "owner": "bob", "location": "loc-b",
        "storage_dir": "/tmp/bob-node", "quota_bytes": 100000,
        "bind_host": "0.0.0.0", "bind_port": 7363,
        "coordinator_url": "http://127.0.0.1:7362", "advertise_url": "",
        "enabled": true, "personal_volumes": [], "storage_volumes": [],
    });
    let join_token = enrollment_token(&mut http).await;
    let (code, body) = http
        .post(
            "/api/nodes/register",
            json!({
                "id": "bob-node", "name": "bob-node", "hostname": "bob-node",
                "version": "0.1.0", "token": join_token, "defaults": defaults,
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    set_node_owner(&mut http, "bob-node", "bob").await;

    let (code, updated) = http
        .post("/api/nodes/dev1/upgrade", json!({"channel": "dev"}))
        .await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(updated["node"]["desired"]["upgrade"]["channel"], "stable");
    assert!(
        updated["node"]["desired"]["upgrade"]["requested_at"]
            .as_u64()
            .unwrap()
            > 0
    );

    let (code, all) = http
        .post("/api/nodes/upgrade", json!({"channel": "stable"}))
        .await;
    assert_eq!(code, StatusCode::OK, "{all}");
    // Admin bulk upgrade includes every node, including other users' nodes.
    assert_eq!(all["requested"], json!(["bob-node", "dev1"]));

    let mut bob = Http::new(&server.base);
    let (code, body) = bob
        .post(
            "/api/auth/login",
            json!({"username": "bob", "password": "password123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    // A member can upgrade their own node...
    let (code, body) = bob
        .post("/api/nodes/bob-node/upgrade", json!({"channel": "stable"}))
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    // ...but not somebody else's.
    let (code, body) = bob
        .post("/api/nodes/dev1/upgrade", json!({"channel": "stable"}))
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    let (code, body) = bob
        .post(
            "/api/nodes/upgrade",
            json!({"channel": "stable", "ids": ["bob-node", "dev1"]}),
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    let (code, all) = bob
        .post("/api/nodes/upgrade", json!({"channel": "stable"}))
        .await;
    assert_eq!(code, StatusCode::OK, "{all}");
    assert_eq!(all["requested"], json!(["bob-node"]));

    let mut anon = Http::new(&server.base);
    let (code, _) = anon
        .post("/api/nodes/dev1/upgrade", json!({"channel": "dev"}))
        .await;
    assert!(
        code == StatusCode::UNAUTHORIZED || code == StatusCode::FORBIDDEN,
        "{code}"
    );
}

#[tokio::test]
async fn edge_toggle_is_admin_only_and_admins_can_restart_any_node() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut alice = Http::new(&server.base);
    setup_admin(&mut alice, "alice", "password123").await;
    create_member(&mut alice, "bob", "password123").await;

    let defaults = |id: &str, owner: &str| {
        json!({
            "node_id": id, "owner": owner, "location": "loc-a",
            "storage_dir": format!("/tmp/{id}-store"), "quota_bytes": 0,
            "bind_host": "0.0.0.0", "bind_port": 7363,
            "coordinator_url": "http://127.0.0.1:7362", "advertise_url": "",
            "enabled": true, "personal_volumes": [],
            "storage_volumes": [{"path": format!("/tmp/{id}-vol"), "quota_bytes": 1000}],
        })
    };
    let alice_token = enrollment_token(&mut alice).await;
    let (code, body) = alice
        .post(
            "/api/nodes/register",
            json!({
                "id": "alice-node", "name": "alice-node", "hostname": "alice-node",
                "version": "test", "token": alice_token, "defaults": defaults("alice-node", "alice"),
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let bob_token = enrollment_token(&mut alice).await;
    let (code, body) = alice
        .post(
            "/api/nodes/register",
            json!({
                "id": "bob-node", "name": "bob-node", "hostname": "bob-node",
                "version": "test", "token": bob_token, "defaults": defaults("bob-node", "bob"),
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    set_node_owner(&mut alice, "bob-node", "bob").await;

    // Admin can toggle Edge on another user's node and preserve its storage.
    let (code, edge) = alice
        .post(
            "/api/nodes/bob-node/edge",
            json!({"enabled": true, "bind": "0.0.0.0:8099"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{edge}");
    assert_eq!(edge["node"]["desired"]["edge_enabled"], true);
    assert_eq!(edge["node"]["desired"]["edge_bind"], "0.0.0.0:8099");
    assert_eq!(edge["node"]["desired"]["storage_volumes"].as_array().unwrap().len(), 1);

    // Port conflicts and non-admin attempts are refused.
    let (code, body) = alice
        .post(
            "/api/nodes/bob-node/edge",
            json!({"enabled": true, "bind": "0.0.0.0:7363"}),
        )
        .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (code, body) = alice
        .post("/api/nodes/bob-node/command", json!({"action": "restart"}))
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, body) = alice
        .post("/api/nodes/alice-node/command", json!({"action": "restart"}))
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    let mut bob = Http::new(&server.base);
    let (code, body) = bob
        .post(
            "/api/auth/login",
            json!({"username": "bob", "password": "password123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, body) = bob
        .post("/api/nodes/bob-node/edge", json!({"enabled": false}))
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    let (code, body) = bob
        .post("/api/nodes/alice-node/command", json!({"action": "restart"}))
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    let (code, body) = bob
        .post("/api/nodes/bob-node/command", json!({"action": "restart"}))
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    // An owner's settings save cannot overwrite the admin-controlled Edge state.
    let (_, listed) = bob.get("/api/nodes").await;
    let mut desired = listed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "bob-node")
        .unwrap()["desired"]
        .clone();
    desired["edge_enabled"] = json!(false);
    let (code, updated) = bob.put("/api/nodes/bob-node", desired).await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(updated["node"]["desired"]["edge_enabled"], true);
}

#[tokio::test]
async fn map_groups_locations_redacts_others_and_reports_latency() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut admin = Http::new(&server.base);
    setup_admin(&mut admin, "alice", "password123").await;
    create_member(&mut admin, "bob", "password123").await;

    let specs = [
        (
            "alice-coord",
            "alice",
            "alice-private-name",
            "alice-private-host",
            "10001-1234",
            "100.64.1.10",
            "http://alice-coord.tailnet:7361",
        ),
        (
            "alice-home",
            "alice",
            "alice-home-name",
            "alice-home-host",
            "10001, US",
            "192.168.1.9",
            "",
        ),
        (
            "bob-laptop",
            "bob",
            "bob-laptop",
            "bob-laptop-host",
            "laptop",
            "100.64.1.21",
            "",
        ),
        (
            "bob-node",
            "bob",
            "bob-node",
            "bob-node-host",
            "10001",
            "100.64.1.20",
            "http://bob-node.tailnet:7444",
        ),
        (
            "bob-unresolved",
            "bob",
            "bob-unresolved",
            "bob-unresolved-host",
            "99999",
            "",
            "",
        ),
    ];
    let mut node_tokens = std::collections::HashMap::new();
    for (id, owner, name, hostname, location, tailnet_ip, control_url) in specs {
        let join_token = enrollment_token(&mut admin).await;
        let (code, body) = admin
            .post(
                "/api/nodes/register",
                json!({
                    "id": id,
                    "name": name,
                    "hostname": hostname,
                    "version": "test",
                    "token": join_token,
                    "tailscale_name": format!("{id}.tailnet.ts.net"),
                    "tailnet_ip": tailnet_ip,
                    "control_url": control_url,
                    "defaults": {
                        "node_id": id,
                        "owner": owner,
                        "location": location,
                        "storage_dir": format!("/tmp/{id}-secret-store"),
                        "quota_bytes": 0,
                        "bind_host": "0.0.0.0",
                        "bind_port": 7363,
                        "coordinator_url": "http://127.0.0.1:7362",
                        "advertise_url": "",
                        "enabled": true,
                        "personal_volumes": [],
                        "storage_volumes": [],
                    },
                }),
            )
            .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        if owner != "alice" {
            set_node_owner(&mut admin, id, owner).await;
        }
        node_tokens.insert(id.to_string(), body["node_token"].as_str().unwrap().to_string());
    }
    let alice_token = node_tokens["alice-coord"].clone();
    // Recognized ZIP formats are normalized on save; legacy tags are preserved.
    let (_, listed) = admin.get("/api/nodes").await;
    let listed_nodes = listed["nodes"].as_array().unwrap();
    let stored_location = |id: &str| {
        listed_nodes
            .iter()
            .find(|node| node["id"] == id)
            .unwrap()["desired"]["location"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(stored_location("alice-coord"), "10001");
    assert_eq!(stored_location("alice-home"), "10001");
    assert_eq!(stored_location("bob-laptop"), "laptop");

    // Saving through the existing PUT flow also normalizes recognized ZIPs
    // while preserving legacy values.
    let alice_coord_desired = listed_nodes
        .iter()
        .find(|node| node["id"] == "alice-coord")
        .unwrap()["desired"]
        .clone();
    let mut zip4_desired = alice_coord_desired;
    zip4_desired["location"] = json!("10001-5678");
    let (code, updated) = admin.put("/api/nodes/alice-coord", zip4_desired).await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(updated["node"]["desired"]["location"], "10001");
    let alice_home_desired = listed_nodes
        .iter()
        .find(|node| node["id"] == "alice-home")
        .unwrap()["desired"]
        .clone();
    let mut legacy_desired = alice_home_desired.clone();
    legacy_desired["location"] = json!("server");
    let (code, updated) = admin.put("/api/nodes/alice-home", legacy_desired).await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(updated["node"]["desired"]["location"], "server");
    let mut restored_desired = alice_home_desired;
    restored_desired["location"] = json!("10001, US");
    let (code, updated) = admin.put("/api/nodes/alice-home", restored_desired).await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(updated["node"]["desired"]["location"], "10001");

    let (code, body) = admin
        .post_node(
            "/api/nodes/alice-coord/status",
            &alice_token,
            json!({
                "hostname": "alice-private-host",
                "version": "test",
                "status": {
                    "log_tail": "alice-secret-log",
                    "error": "alice-secret-error",
                }
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    // Peer discovery returns only active peers with Tailscale addresses.
    let peers_resp = reqwest::Client::new()
        .get(format!("{}/api/nodes/alice-coord/peers", server.base))
        .header("x-node-token", &alice_token)
        .send()
        .await
        .unwrap();
    assert_eq!(peers_resp.status().as_u16(), 200);
    let peers: Value = peers_resp.json().await.unwrap();
    let peers = peers["peers"].as_array().unwrap();
    assert_eq!(peers.len(), 2, "{peers:?}");
    let bob_node_peer = peers.iter().find(|p| p["id"] == "bob-node").unwrap();
    assert_eq!(bob_node_peer["tailnet_ip"], "100.64.1.20");
    assert_eq!(bob_node_peer["health_port"], 7444);
    let bob_laptop_peer = peers.iter().find(|p| p["id"] == "bob-laptop").unwrap();
    assert_eq!(bob_laptop_peer["health_port"], 7361);
    assert!(!peers.iter().any(|p| p["id"] == "alice-coord" || p["id"] == "alice-home"));

    // Latency samples are node-authenticated and replace the reporter's set.
    let (code, body) = admin
        .post_node(
            "/api/nodes/alice-coord/latency",
            &alice_token,
            json!({"samples": [{"to_node": "bob-node", "rtt_ms": 12.5}]}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["reported"], 1);

    // Cache the ZIP geocodes so the test does not depend on the internet.
    db::set_setting_json(
        &server._state.db,
        "geocode_cache",
        &json!({
            "10001": {
                "status": "located",
                "lat": 40.7506,
                "lon": -73.9972,
                "display_name": "New York, New York, United States",
                "reason": "",
                "checked_at": db::now_secs(),
            },
            "99999": {
                "status": "not_found",
                "lat": null,
                "lon": null,
                "display_name": "",
                "reason": "ZIP/postal code not found in OpenStreetMap",
                "checked_at": db::now_secs(),
            },
            "10001-1234": {
                "status": "located",
                "lat": 40.7526381,
                "lon": -73.9971364,
                "display_name": "New York, New York, United States",
                "reason": "",
                "checked_at": db::now_secs(),
            },
            "10001-5678": {
                "status": "located",
                "lat": 40.7540000,
                "lon": -73.9971364,
                "display_name": "New York, New York, United States",
                "reason": "",
                "checked_at": db::now_secs(),
            }
        }),
    )
    .unwrap();

    let mut anon = Http::new(&server.base);
    let (code, _) = anon.get("/api/map").await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);

    let mut bob = Http::new(&server.base);
    let (code, body) = bob
        .post(
            "/api/auth/login",
            json!({"username": "bob", "password": "password123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, map) = bob.get("/api/map").await;
    assert_eq!(code, StatusCode::OK, "{map}");

    let locations = map["locations"].as_array().unwrap();
    assert_eq!(locations.len(), 1, "{map}");
    let new_york = &locations[0];
    assert_eq!(new_york["zip"], "10001");
    assert_eq!(new_york["label"], "10001");
    assert_eq!(new_york["place_name"], "New York, New York, United States");
    assert_eq!(new_york["lat"], 40.7506);
    assert_eq!(new_york["lon"], -73.9972);
    assert_eq!(new_york["source"], "geocode");
    assert_eq!(new_york["approximate"], true);
    assert_eq!(new_york["node_count"], 3, "{new_york}");
    let tags = new_york["tags"].as_array().unwrap();
    assert_eq!(tags, &vec![json!("10001")]);

    let nodes = new_york["nodes"].as_array().unwrap();
    // The viewer's own node sorts first and carries the reported latency.
    assert_eq!(nodes[0]["id"], "bob-node");
    assert_eq!(nodes[0]["name"], "bob-node");
    assert_eq!(nodes[0]["is_owner"], true);
    assert_eq!(nodes[0]["latency_ms"], 12.5);
    assert_eq!(nodes[0]["latency_samples"], 1);
    assert_eq!(new_york["latency_ms"], 12.5);
    for other in nodes.iter().filter(|n| n["is_owner"] == false) {
        assert_eq!(other["is_owner"], false);
        assert!(other["name"].as_str().unwrap().starts_with("Node "), "{other}");
        assert!(other["id"].as_str().unwrap().starts_with("hidden-node-"), "{other}");
    }

    let unlocated = map["unlocated"].as_array().unwrap();
    assert_eq!(unlocated.len(), 2, "{map}");
    let legacy = unlocated.iter().find(|g| g["tag"] == "laptop").unwrap();
    assert_eq!(legacy["node_count"], 1);
    assert!(legacy["reason"]
        .as_str()
        .unwrap()
        .contains("add a ZIP or postal code"));
    assert_eq!(legacy["nodes"][0]["id"], "bob-laptop");
    assert_eq!(legacy["nodes"][0]["is_owner"], true);
    let missing = unlocated.iter().find(|g| g["tag"] == "99999").unwrap();
    assert_eq!(missing["node_count"], 1);
    assert!(missing["reason"]
        .as_str()
        .unwrap()
        .contains("not found in OpenStreetMap"));
    assert_eq!(missing["nodes"][0]["id"], "bob-unresolved");

    let serialized = map.to_string();
    assert!(!serialized.contains("10001-1234"), "{serialized}");
    assert!(!serialized.contains("10001, US"), "{serialized}");
    for secret in [
        "alice-private-name",
        "alice-private-host",
        "alice-coord",
        "alice-home",
        "/tmp/alice-coord-secret-store",
        "/tmp/alice-home-secret-store",
        "alice-secret-log",
        "alice-secret-error",
    ] {
        assert!(!serialized.contains(secret), "map leaked {secret:?}: {serialized}");
    }

    // --- Explicit map positions vs. the location/ZIP fallback ---

    let (_, bob_listed) = bob.get("/api/nodes").await;
    let mut bob_desired = bob_listed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "bob-node")
        .unwrap()["desired"]
        .clone();

    // Coordinates and invalid values are rejected; only valid ZIP codes
    // (including ZIP+4) are accepted for map positions.
    let mut invalid = bob_desired.clone();
    invalid["map_position"] = json!({"lat": 91.0, "lon": -73.99});
    let (code, body) = bob.put("/api/nodes/bob-node", invalid).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let mut invalid = bob_desired.clone();
    invalid["map_position"] = json!({"postal_code": "laptop"});
    let (code, body) = bob.put("/api/nodes/bob-node", invalid).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Only the owner can set a node's map position.
    let alice_coord_desired = listed_nodes
        .iter()
        .find(|node| node["id"] == "alice-coord")
        .unwrap()["desired"]
        .clone();
    let mut foreign = alice_coord_desired.clone();
    foreign["map_position"] = json!({"postal_code": "10001-1234"});
    let (code, body) = bob.put("/api/nodes/alice-coord", foreign).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");

    // The owner sets a ZIP+4 map position while the location label stays the
    // five-digit failure domain. Geocoding it resolves to the more precise
    // cached point, separate from the five-digit fallback marker.
    bob_desired["map_position"] = json!({"postal_code": "10001-1234"});
    let (code, updated) = bob.put("/api/nodes/bob-node", bob_desired).await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(updated["node"]["desired"]["location"], "10001");
    assert_eq!(
        updated["node"]["desired"]["map_position"]["postal_code"],
        "10001-1234"
    );
    assert_eq!(updated["node"]["desired"]["map_position"]["source"], "postal");
    let first_updated_at = updated["node"]["desired"]["map_position"]["updated_at"].clone();
    assert!(first_updated_at.as_f64().unwrap() > 0.0);

    // Re-saving the same position keeps the original timestamp.
    let saved_desired = updated["node"]["desired"].clone();
    let (code, updated) = bob.put("/api/nodes/bob-node", saved_desired.clone()).await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(
        updated["node"]["desired"]["map_position"]["updated_at"],
        first_updated_at
    );

    // Moving a laptop updates the stored ZIP+4 and its timestamp.
    let mut moved_desired = saved_desired.clone();
    moved_desired["map_position"] = json!({"postal_code": "10001 5678"});
    let (code, updated) = bob.put("/api/nodes/bob-node", moved_desired).await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(
        updated["node"]["desired"]["map_position"]["postal_code"],
        "10001-5678"
    );
    let moved_updated_at = updated["node"]["desired"]["map_position"]["updated_at"].clone();
    assert!(moved_updated_at.as_f64().unwrap() > 0.0);

    // A node agent pushing its desired config cannot change or clear the
    // owner-managed map position.
    let mut node_push = updated["node"]["desired"].clone();
    node_push["map_position"] = json!({"postal_code": "99999"});
    let bob_token = node_tokens["bob-node"].clone();
    let (code, body) = bob
        .post_node("/api/nodes/bob-node/desired", &bob_token, node_push)
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    // Re-registration also preserves the stored position.
    let join_token = enrollment_token(&mut admin).await;
    let (code, body) = admin
        .post(
            "/api/nodes/register",
            json!({
                "id": "bob-node",
                "hostname": "bob-node-host",
                "version": "test",
                "token": join_token,
                "defaults": {
                    "node_id": "bob-node",
                    "owner": "bob",
                    "location": "default",
                    "storage_dir": "/tmp/other",
                    "bind_host": "0.0.0.0",
                    "bind_port": 7363,
                },
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let stored_position = body["desired"]["map_position"].clone();
    assert_eq!(stored_position["postal_code"], "10001-5678");
    assert_eq!(stored_position["source"], "postal");

    let (_, map) = bob.get("/api/map").await;
    let locations = map["locations"].as_array().unwrap();
    assert_eq!(locations.len(), 2, "{map}");
    let explicit = locations
        .iter()
        .find(|group| group["source"] == "postal")
        .expect("explicit map-position marker");
    assert_eq!(explicit["label"], "10001-5678");
    assert_eq!(explicit["approximate"], true);
    assert_eq!(explicit["lat"], json!(40.754));
    assert_eq!(explicit["lon"], json!(-73.9971364));
    assert_eq!(explicit["node_count"], 1);
    assert_eq!(explicit["nodes"][0]["id"], "bob-node");
    assert_eq!(explicit["nodes"][0]["map_source"], "postal");
    assert_eq!(explicit["nodes"][0]["has_map_position"], true);
    assert_eq!(
        explicit["nodes"][0]["map_position"]["postal_code"],
        "10001-5678"
    );
    let fallback = locations
        .iter()
        .find(|group| group["source"] == "geocode")
        .expect("fallback marker");
    assert_eq!(fallback["node_count"], 2, "{fallback}");
    assert_eq!(fallback["lat"], 40.7506);
    assert_eq!(fallback["lon"], -73.9972);

    // Other users (including admins) never see an owner's separate map
    // position: their view falls back to the location/ZIP and redacts it.
    let mut alice = Http::new(&server.base);
    let (code, body) = alice
        .post(
            "/api/auth/login",
            json!({"username": "alice", "password": "password123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, alice_map) = alice.get("/api/map").await;
    assert_eq!(code, StatusCode::OK, "{alice_map}");
    assert_eq!(alice_map["locations"].as_array().unwrap().len(), 1, "{alice_map}");
    assert_eq!(alice_map["locations"][0]["approximate"], true);
    assert_eq!(alice_map["locations"][0]["node_count"], 3);
    let serialized = alice_map.to_string();
    for secret in ["10001-5678", "40.754", "-73.9971364"] {
        assert!(
            !serialized.contains(secret),
            "map leaked map position {secret:?}: {serialized}"
        );
    }
    let (_, alice_listed) = alice.get("/api/nodes").await;
    let bob_view = alice_listed["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "bob-node")
        .unwrap();
    assert!(bob_view["desired"]["map_position"].is_null(), "{bob_view}");
}

#[tokio::test]
async fn user_roles_lists_and_changes_are_admin_only_and_keep_an_admin() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut alice = Http::new(&server.base);
    setup_admin(&mut alice, "alice", "password123").await;
    create_member(&mut alice, "bob", "password123").await;

    let (_, users) = alice.get("/api/users").await;
    assert_eq!(users["roles"]["alice"], "admin");
    assert_eq!(users["roles"]["bob"], "member");

    let mut bob = Http::new(&server.base);
    let (code, body) = bob
        .post(
            "/api/auth/login",
            json!({"username": "bob", "password": "password123"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, denied) = bob
        .put("/api/users/alice", json!({"role": "admin"}))
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{denied}");

    // The only administrator cannot demote themselves.
    let (code, body) = alice
        .put("/api/users/alice", json!({"role": "member"}))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");

    let (code, promoted) = alice
        .put("/api/users/bob", json!({"role": "admin"}))
        .await;
    assert_eq!(code, StatusCode::OK, "{promoted}");
    assert_eq!(promoted["role"], "admin");
    let (_, users) = alice.get("/api/users").await;
    assert_eq!(users["roles"]["bob"], "admin");

    // With a second admin, the original can step down.
    let (code, demoted) = alice
        .put("/api/users/alice", json!({"role": "member"}))
        .await;
    assert_eq!(code, StatusCode::OK, "{demoted}");
    let (_, users) = alice.get("/api/users").await;
    assert_eq!(users["roles"]["alice"], "member");
    assert_eq!(users["roles"]["bob"], "admin");
}

#[tokio::test]
async fn zero_trust_server_never_unlocks_keys_and_stores_opaque_vault() {
    let server = spawn_control_with("http://127.0.0.1:1", true).await;
    let mut http = Http::new(&server.base);
    setup_admin(&mut http, "alice", "password123").await;

    // Login/setup must not create or unlock a server-side data key.
    let (status, keys) = http.get("/api/keys").await;
    assert_eq!(status, StatusCode::OK, "{keys}");
    assert_eq!(keys["zero_trust"], true, "{keys}");
    assert_eq!(keys["has_key"], false, "{keys}");
    assert_eq!(keys["unlocked"], false, "{keys}");
    let (status, _) = http.get("/api/keys/node-key").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Server-side file decryption endpoints are disabled.
    let (status, body) = http.get("/api/repos/alice/snapshots").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body["detail"].as_str().unwrap_or("").contains("client"));

    // The client-encrypted vault blob is stored and returned opaquely.
    let vault = json!({"version": 1, "kdf": "pbkdf2-sha256", "wrapped": "ciphertext"});
    let (status, body) = http
        .put("/api/client/vault", json!({"vault": vault}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, stored) = http.get("/api/client/vault").await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(stored["vault"], vault);
    let (_, config) = http.get("/api/client/config").await;
    assert_eq!(config["zero_trust"], true);
}

#[tokio::test]
async fn component_heartbeats_registry_visibility_and_commands() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut admin = Http::new(&server.base);
    setup_admin(&mut admin, "alice", "password123").await;

    let heartbeat = |owner: &str| {
        json!({
            "node_id": "node-a",
            "component": "storage",
            "hostname": "node-a.example",
            "owner": owner,
            "channel": "stable",
            "version": "2026.12.25.1",
            "status": {
                "role": "storage",
                "volumes": [{"path": "/srv/atrium", "quota_bytes": 1024}],
            }
        })
    };
    let mut agent = Http::new(&server.base);

    // Agents can report without a user session.
    let (status, body) = agent
        .post("/api/components/heartbeat", heartbeat("alice"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["command"].is_null(), "{body}");

    // Invalid component names are rejected.
    let (status, _) = agent
        .post(
            "/api/components/heartbeat",
            json!({"node_id": "node-a", "component": "bogus"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The registry requires an authenticated user and includes status data.
    let anon = Http::new(&server.base);
    let (status, _) = Http::new(&server.base).get("/api/components").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let _ = anon;
    let (status, body) = admin.get("/api/components").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let components = body["components"].as_array().unwrap();
    assert_eq!(components.len(), 1);
    assert_eq!(components[0]["node_id"], "node-a");
    assert_eq!(components[0]["component"], "storage");
    assert_eq!(components[0]["online"], true);
    assert_eq!(
        components[0]["status"]["volumes"][0]["quota_bytes"],
        1024
    );

    // Other users do not see components owned by Alice, and cannot queue commands.
    create_member(&mut admin, "bob", "password123").await;
    let mut member = Http::new(&server.base);
    let (status, body) = member
        .post(
            "/api/auth/login",
            json!({"username": "bob", "password": "password123"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = member.get("/api/components").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["components"].as_array().unwrap().len(), 0);
    let (status, _) = member
        .post(
            "/api/components/node-a/storage/command",
            json!({"action": "restart"}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Admin queues restart; the next heartbeat delivers it exactly once.
    let (status, body) = admin
        .post(
            "/api/components/node-a/storage/command",
            json!({"action": "restart"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = agent
        .post("/api/components/heartbeat", heartbeat("alice"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["command"]["action"], "restart");
    let (_, body) = agent
        .post("/api/components/heartbeat", heartbeat("alice"))
        .await;
    assert!(body["command"].is_null(), "{body}");

    // Update commands are supported too, with validation and existence checks.
    let (status, body) = admin
        .post(
            "/api/components/node-a/storage/command",
            json!({"action": "update"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = agent
        .post("/api/components/heartbeat", heartbeat("alice"))
        .await;
    assert_eq!(body["command"]["action"], "update");

    let (status, _) = admin
        .post(
            "/api/components/node-a/storage/command",
            json!({"action": "bogus"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = admin
        .post(
            "/api/components/missing/storage/command",
            json!({"action": "restart"}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn invites_allow_client_account_onboarding() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut admin = Http::new(&server.base);
    setup_admin(&mut admin, "alice", "password123").await;
    let (_, status) = admin.get("/api/setup/status").await;
    assert_eq!(status["needs_setup"], false);
    assert_eq!(status["accounts_exist"], true);

    // Only admins can mint invites.
    let (code, _) = admin
        .post("/api/invites", json!({"role": "member"}))
        .await;
    assert_eq!(code, StatusCode::OK);
    let (_, listed) = admin.get("/api/invites").await;
    let token = listed["invites"][0]["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("ami_"));

    // Public onboarding with an invite creates a session and consumes the code.
    let mut invitee = Http::new(&server.base);
    let (code, body) = invitee
        .post(
            "/api/auth/register",
            json!({
                "username": "bob",
                "password": "password123",
                "invite_code": token,
            }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["authenticated"], true);
    assert_eq!(body["username"], "bob");
    assert_eq!(body["role"], "member");

    let (code, _) = Http::new(&server.base)
        .post(
            "/api/auth/register",
            json!({
                "username": "carol",
                "password": "password123",
                "invite_code": token,
            }),
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    let (code, _) = invitee
        .post("/api/invites", json!({"role": "admin"}))
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // Revoking an invite prevents registration with it.
    let (code, created) = admin
        .post("/api/invites", json!({"role": "member"}))
        .await;
    assert_eq!(code, StatusCode::OK);
    let token = created["invite"]["token"].as_str().unwrap().to_string();
    let (code, _) = admin.delete(&format!("/api/invites/{token}")).await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = Http::new(&server.base)
        .post(
            "/api/auth/register",
            json!({"username": "carol", "password": "password123", "invite_code": token}),
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn enrollment_tokens_are_admin_bound_and_claim_one_server() {
    let server = spawn_control("http://127.0.0.1:1").await;
    let mut alice = Http::new(&server.base);
    setup_admin(&mut alice, "alice", "password123").await;

    // Promote bob to a second administrator through an admin invite.
    let (code, inv) = alice.post("/api/invites", json!({"role": "admin"})).await;
    assert_eq!(code, StatusCode::OK, "{inv}");
    let inv_token = inv["invite"]["token"].as_str().unwrap().to_string();
    let mut bob = Http::new(&server.base);
    let (code, body) = bob
        .post(
            "/api/auth/register",
            json!({"username": "bob", "password": "password123", "invite_code": inv_token}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    // Each admin mints tokens bound to themselves.
    let (code, alice_token_body) = alice.post("/api/enrollment-tokens", json!({})).await;
    assert_eq!(code, StatusCode::OK, "{alice_token_body}");
    let alice_token = alice_token_body["token"].as_str().unwrap().to_string();
    assert_eq!(alice_token_body["owner"], "alice");
    assert!(alice_token.starts_with("ame_"));

    let (code, bob_token_body) = bob.post("/api/enrollment-tokens", json!({})).await;
    assert_eq!(code, StatusCode::OK, "{bob_token_body}");
    let bob_token = bob_token_body["token"].as_str().unwrap().to_string();
    assert_eq!(bob_token_body["owner"], "bob");
    assert_ne!(alice_token, bob_token);

    // Members cannot mint enrollment tokens.
    let (_, carol_invite) = alice.post("/api/invites", json!({"role": "member"})).await;
    let carol_invite_token = carol_invite["invite"]["token"].as_str().unwrap().to_string();
    let mut carol = Http::new(&server.base);
    let (code, body) = carol
        .post(
            "/api/auth/register",
            json!({"username": "carol", "password": "password123", "invite_code": carol_invite_token}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, _) = carol.post("/api/enrollment-tokens", json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // Mesh join returns the admin bound to the token.
    let (code, joined) = Http::new(&server.base)
        .post("/api/mesh/join", json!({"token": alice_token}))
        .await;
    assert_eq!(code, StatusCode::OK, "{joined}");
    assert_eq!(joined["owner"], "alice");
    let (code, joined_bob) = Http::new(&server.base)
        .post("/api/mesh/join", json!({"token": bob_token}))
        .await;
    assert_eq!(code, StatusCode::OK, "{joined_bob}");
    assert_eq!(joined_bob["owner"], "bob");

    // Legacy mesh-wide join tokens and missing tokens are rejected.
    for bad_token in ["", "amj_legacy_join_token"] {
        let (code, _) = Http::new(&server.base)
            .post("/api/mesh/join", json!({"token": bad_token}))
            .await;
        assert_eq!(code, StatusCode::FORBIDDEN);
        let (code, _) = Http::new(&server.base)
            .post(
                "/api/nodes/register",
                json!({
                    "id": "node-legacy",
                    "name": "node-legacy",
                    "hostname": "node-legacy-host",
                    "version": "test",
                    "token": bad_token,
                }),
            )
            .await;
        assert_eq!(code, StatusCode::FORBIDDEN);
    }

    // First server node registration claims the token and overrides any
    // client-supplied owner with the token's admin.
    let defaults = json!({
        "node_id": "node-a",
        "owner": "bob",
        "location": "default",
        "storage_dir": "/tmp/node-a",
        "bind_host": "0.0.0.0",
        "bind_port": 7363,
    });
    let register_body = json!({
        "id": "node-a",
        "name": "node-a",
        "hostname": "node-a-host",
        "version": "test",
        "token": alice_token,
        "defaults": defaults,
    });
    let (code, registered) = Http::new(&server.base)
        .post("/api/nodes/register", register_body.clone())
        .await;
    assert_eq!(code, StatusCode::OK, "{registered}");
    assert_eq!(registered["desired"]["owner"], "alice");

    // Same node may re-register with the same token, another node cannot.
    let (code, again) = Http::new(&server.base)
        .post("/api/nodes/register", register_body)
        .await;
    assert_eq!(code, StatusCode::OK, "{again}");
    let (code, _) = Http::new(&server.base)
        .post(
            "/api/nodes/register",
            json!({
                "id": "node-b",
                "name": "node-b",
                "hostname": "node-b-host",
                "version": "test",
                "token": alice_token,
                "defaults": {
                    "node_id": "node-b",
                    "owner": "alice",
                    "location": "default",
                    "storage_dir": "/tmp/node-b",
                    "bind_host": "0.0.0.0",
                    "bind_port": 7363,
                },
            }),
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // Revoked tokens cannot be used to initialize a server.
    let (code, _) = alice
        .delete(&format!("/api/enrollment-tokens/{alice_token}"))
        .await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = Http::new(&server.base)
        .post("/api/mesh/join", json!({"token": alice_token}))
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
}
