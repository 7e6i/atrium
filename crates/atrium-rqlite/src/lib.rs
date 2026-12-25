use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PBKDF2_ITERATIONS: u32 = 210_000;
pub const SESSION_TTL_SECONDS: i64 = 7 * 24 * 3600;

pub type Row = BTreeMap<String, Value>;

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    if getrandom::getrandom(&mut buf).is_err() {
        let seed = now_secs().to_bits().to_le_bytes();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = seed[i % seed.len()].wrapping_add(i as u8);
        }
    }
    buf
}

pub fn random_token(n: usize) -> String {
    URL_SAFE_NO_PAD.encode(random_bytes(n))
}

pub fn session_token() -> String {
    random_token(32)
}

pub fn row_str(row: &Row, key: &str) -> String {
    row.get(key)
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        })
        .unwrap_or_default()
}

pub fn row_opt_str(row: &Row, key: &str) -> Option<String> {
    match row.get(key) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        Some(other) => Some(other.to_string()),
    }
}

pub fn row_i64(row: &Row, key: &str) -> i64 {
    row.get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

pub fn row_f64(row: &Row, key: &str) -> f64 {
    row.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0)
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS users (
    username TEXT PRIMARY KEY,
    salt TEXT NOT NULL,
    hash TEXT NOT NULL,
    iterations INTEGER NOT NULL,
    role TEXT NOT NULL DEFAULT 'member',
    provider TEXT NOT NULL DEFAULT 'local',
    subject TEXT NOT NULL DEFAULT '',
    display_name TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS auth_states (
    state TEXT PRIMARY KEY,
    nonce TEXT NOT NULL,
    verifier TEXT NOT NULL,
    redirect_to TEXT NOT NULL DEFAULT '/',
    expires REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    token TEXT PRIMARY KEY,
    username TEXT NOT NULL,
    expires REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS nodes (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL DEFAULT '',
    hostname TEXT NOT NULL DEFAULT '',
    version TEXT NOT NULL DEFAULT '',
    registered_at REAL NOT NULL,
    last_seen REAL NOT NULL,
    desired TEXT NOT NULL,
    status TEXT
);
CREATE TABLE IF NOT EXISTS node_manifests (
    node_id TEXT PRIMARY KEY,
    owner TEXT NOT NULL DEFAULT '',
    updated_at REAL NOT NULL,
    payload TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS node_latencies (
    from_node TEXT NOT NULL,
    to_node TEXT NOT NULL,
    rtt_ms REAL NOT NULL,
    measured_at REAL NOT NULL,
    PRIMARY KEY (from_node, to_node)
);
CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS warnings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at REAL NOT NULL,
    message TEXT NOT NULL,
    category TEXT NOT NULL DEFAULT 'warning'
);
CREATE TABLE IF NOT EXISTS mesh_leases (
    name TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    expires REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS mesh_nodes (
    id TEXT PRIMARY KEY,
    hostname TEXT NOT NULL DEFAULT '',
    tailscale_name TEXT NOT NULL DEFAULT '',
    tailnet_ip TEXT NOT NULL DEFAULT '',
    roles TEXT NOT NULL DEFAULT '[]',
    control_url TEXT NOT NULL DEFAULT '',
    coordinator_url TEXT NOT NULL DEFAULT '',
    healthy INTEGER NOT NULL DEFAULT 1,
    last_seen REAL NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS component_heartbeats (
    node_id TEXT NOT NULL,
    component TEXT NOT NULL,
    hostname TEXT NOT NULL DEFAULT '',
    owner TEXT NOT NULL DEFAULT '',
    channel TEXT NOT NULL DEFAULT '',
    version TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT '{}',
    last_seen REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (node_id, component)
);
CREATE TABLE IF NOT EXISTS component_commands (
    node_id TEXT NOT NULL,
    component TEXT NOT NULL,
    command TEXT NOT NULL,
    requested_at REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (node_id, component)
);
CREATE TABLE IF NOT EXISTS user_keys (
    username TEXT PRIMARY KEY,
    key_id TEXT NOT NULL,
    kdf TEXT NOT NULL,
    salt TEXT NOT NULL,
    nonce TEXT NOT NULL,
    wrapped_key TEXT NOT NULL,
    iterations INTEGER NOT NULL DEFAULT 600000,
    created_at REAL NOT NULL DEFAULT 0
);
"#;

#[derive(Clone)]
struct RqliteClient {
    url: String,
    auth: String,
    agent: ureq::Agent,
}

impl RqliteClient {
    fn new(url: String, auth: String) -> Self {
        Self {
            url: url.trim_end_matches('/').to_string(),
            auth,
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(8))
                .build(),
        }
    }

    fn request(&self, path: &str, payload: Option<Value>) -> Result<Value> {
        let url = format!("{}{}", self.url, path);
        let mut req = match payload {
            Some(_) => self
                .agent
                .post(&url)
                .set("Content-Type", "application/json")
                .set("Accept", "application/json"),
            None => self.agent.get(&url).set("Accept", "application/json"),
        };
        if !self.auth.is_empty() {
            req = req.set("Authorization", &format!("Basic {}", self.auth));
        }
        let result = match payload {
            Some(body) => req.send_string(&body.to_string()),
            None => req.call(),
        };
        let resp = match result {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                bail!("rqlite {path} returned {code}: {body}");
            }
            Err(err) => bail!("rqlite {path} unreachable: {err}"),
        };
        let raw = resp.into_string().context("read rqlite response")?;
        if raw.trim().is_empty() {
            return Ok(Value::Null);
        }
        // Some cluster operations (promote/demote) may return a plain-text
        // success body; keep that as a string instead of failing to decode.
        Ok(serde_json::from_str(&raw).unwrap_or_else(|_| Value::String(raw)))
    }
}

pub struct Db {
    client: RqliteClient,
}

fn to_rqlite_value(value: &Value) -> Value {
    match value {
        Value::Bool(b) => json!(if *b { 1 } else { 0 }),
        other => other.clone(),
    }
}

impl Db {
    pub fn connect(url: &str, auth: &str) -> Result<Self> {
        if url.trim().is_empty() {
            bail!("rqlite URL is required (set ATRIUM_RQLITE_URL or --rqlite-url)");
        }
        let db = Db {
            client: RqliteClient::new(url.trim().to_string(), auth.trim().to_string()),
        };
        // rqlite may accept /readyz slightly before Raft has elected a leader.
        let mut last_error = None;
        for _ in 0..80 {
            match db.init_schema() {
                Ok(()) => return Ok(db),
                Err(err) => {
                    let text = err.to_string().to_lowercase();
                    let transient = text.contains("leader")
                        || text.contains("503")
                        || text.contains("unreachable");
                    last_error = Some(err);
                    if !transient {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("rqlite schema initialization failed")))
    }

    pub fn url(&self) -> &str {
        &self.client.url
    }

    pub fn mode(&self) -> &'static str {
        "rqlite"
    }

    pub fn status(&self) -> Value {
        match self.client.request("/status", None) {
            Ok(value) => json!({
                "healthy": true,
                "leader": value["store"]["leader"],
                "raft": value["store"]["raft"],
                "nodes": value["store"]["nodes"],
                "url": self.client.url,
            }),
            Err(err) => json!({
                "healthy": false,
                "error": err.to_string(),
                "url": self.client.url,
            }),
        }
    }

    /// Full rqlite `/status` document (includes Raft membership and leader).
    pub fn cluster_status(&self) -> Result<Value> {
        self.client.request("/status", None)
    }

    /// Promote a non-voting rqlite member to a voting member.
    pub fn promote_node(&self, id: &str) -> Result<()> {
        self.client
            .request("/promote", Some(json!({"id": id})))?;
        Ok(())
    }

    /// Demote a voting rqlite member to a non-voting replica.
    pub fn demote_node(&self, id: &str) -> Result<()> {
        self.client
            .request("/demote", Some(json!({"id": id})))?;
        Ok(())
    }

    pub fn execute(&self, sql: &str, params: &[Value]) -> Result<usize> {
        let mut stmt = vec![Value::String(sql.to_string())];
        stmt.extend(params.iter().map(to_rqlite_value));
        let body = Value::Array(vec![Value::Array(stmt)]);
        let value = self.client.request("/db/execute", Some(body))?;
        let results = value["results"].as_array().cloned().unwrap_or_default();
        if let Some(first) = results.first() {
            if let Some(err) = first.get("error").and_then(|v| v.as_str()) {
                bail!("rqlite execute error: {err}");
            }
            return Ok(first["rows_affected"].as_u64().unwrap_or(0) as usize);
        }
        Ok(0)
    }

    pub fn execute_batch(&self, statements: &[(&str, Vec<Value>)]) -> Result<()> {
        if statements.is_empty() {
            return Ok(());
        }
        let mut body = Vec::new();
        for (sql, params) in statements {
            let mut stmt = vec![Value::String(sql.to_string())];
            stmt.extend(params.iter().map(to_rqlite_value));
            body.push(Value::Array(stmt));
        }
        let value = self
            .client
            .request("/db/execute?transaction", Some(Value::Array(body)))?;
        for result in value["results"].as_array().cloned().unwrap_or_default() {
            if let Some(err) = result.get("error").and_then(|v| v.as_str()) {
                bail!("rqlite batch error: {err}");
            }
        }
        Ok(())
    }

    pub fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        let mut stmt = vec![Value::String(sql.to_string())];
        stmt.extend(params.iter().map(to_rqlite_value));
        let body = Value::Array(vec![Value::Array(stmt)]);
        let value = self.client.request("/db/query?level=strong", Some(body))?;
        let results = value["results"].as_array().cloned().unwrap_or_default();
        let Some(first) = results.first() else {
            return Ok(Vec::new());
        };
        if let Some(err) = first.get("error").and_then(|v| v.as_str()) {
            bail!("rqlite query error: {err}");
        }
        let columns: Vec<String> = first["columns"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mut out = Vec::new();
        for values in first["values"].as_array().cloned().unwrap_or_default() {
            let mut map = Row::new();
            if let Some(arr) = values.as_array() {
                for (i, col) in columns.iter().enumerate() {
                    map.insert(col.clone(), arr.get(i).cloned().unwrap_or(Value::Null));
                }
            }
            out.push(map);
        }
        Ok(out)
    }

    pub fn query_one(&self, sql: &str, params: &[Value]) -> Result<Option<Row>> {
        Ok(self.query(sql, params)?.into_iter().next())
    }

    fn init_schema(&self) -> Result<()> {
        for stmt in SCHEMA.split(';') {
            let stmt = stmt.trim();
            if !stmt.is_empty() {
                self.execute(stmt, &[])
                    .with_context(|| format!("initialize schema: {stmt}"))?;
            }
        }
        Ok(())
    }

}

pub fn setting_json(db: &Db, key: &str) -> Result<Option<Value>> {
    let row = db.query_one("SELECT value FROM settings WHERE key = ?1", &[json!(key)])?;
    let Some(row) = row else {
        return Ok(None);
    };
    let raw = row_str(&row, "value");
    Ok(serde_json::from_str::<Value>(&raw).ok())
}

pub fn set_setting_json(db: &Db, key: &str, value: &Value) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO settings(key, value) VALUES(?1, ?2)",
        &[json!(key), json!(serde_json::to_string(value)?)],
    )?;
    Ok(())
}

pub fn delete_setting(db: &Db, key: &str) -> Result<()> {
    db.execute("DELETE FROM settings WHERE key = ?1", &[json!(key)])?;
    Ok(())
}
