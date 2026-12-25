use anyhow::{bail, Context, Result};
use reqwest::header::{COOKIE, SET_COOKIE};
use serde_json::{json, Value};

pub struct LoginSession {
    pub base: String,
    pub cookie: String,
}

async fn check_json(response: reqwest::Response) -> Result<Value> {
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["detail"].as_str().map(str::to_string))
            .unwrap_or_else(|| text.trim().to_string());
        bail!("server returned {status}: {detail}");
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// Sign in to the control plane for API authorization only. The account
/// password authenticates the session; it is never used here to unwrap or
/// upload any encryption key.
pub async fn login(server_url: &str, username: &str, password: &str) -> Result<LoginSession> {
    let base = server_url.trim().trim_end_matches('/').to_string();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let response = client
        .post(format!("{base}/api/auth/login"))
        .json(&json!({"username": username, "password": password}))
        .send()
        .await
        .context("sign in to Atrium server")?;
    let status = response.status();
    let cookie = response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|raw| raw.split(';').next())
        .find(|pair| pair.starts_with("atrium_session="))
        .map(str::to_string);
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        let detail = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["detail"].as_str().map(str::to_string))
            .unwrap_or(text);
        bail!("login failed ({status}): {detail}");
    }
    let cookie = cookie.ok_or_else(|| anyhow::anyhow!("server did not return a session cookie"))?;
    Ok(LoginSession { base, cookie })
}

pub async fn put_vault(session: &LoginSession, vault: &Value) -> Result<()> {
    let client = reqwest::Client::new();
    let response = client
        .put(format!("{}/api/client/vault", session.base))
        .header(COOKIE, &session.cookie)
        .json(&json!({"vault": vault}))
        .send()
        .await
        .context("upload client vault")?;
    check_json(response).await?;
    Ok(())
}

pub async fn get_vault(session: &LoginSession) -> Result<Option<Value>> {
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/api/client/vault", session.base))
        .header(COOKIE, &session.cookie)
        .send()
        .await
        .context("download client vault")?;
    let value = check_json(response).await?;
    Ok(value.get("vault").filter(|v| !v.is_null()).cloned())
}
