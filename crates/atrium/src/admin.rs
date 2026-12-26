//! Headless server control CLI.
//!
//! Server components serve no web portal, so account/invite/enrollment
//! administration is available from the Atrium GUI (via a client) or from the
//! `atrium admin` commands below. These commands call the control-plane API.

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::io::{IsTerminal, Write};

#[derive(Args, Debug)]
pub struct AdminArgs {
    /// Control-plane URL.
    #[arg(
        long,
        global = true,
        env = "ATRIUM_SERVER_URL",
        default_value = "http://127.0.0.1:7361"
    )]
    server: String,
    /// Administrator username (local password auth).
    #[arg(long, global = true, env = "ATRIUM_ADMIN_USER", default_value = "admin")]
    username: String,
    /// Administrator password (defaults to ATRIUM_ADMIN_PASSWORD or stdin prompt).
    #[arg(
        long,
        global = true,
        env = "ATRIUM_ADMIN_PASSWORD",
        hide_env_values = true
    )]
    password: Option<String>,
    #[command(subcommand)]
    cmd: AdminCmd,
}

#[derive(Subcommand, Debug)]
pub enum AdminCmd {
    /// Create the first administrator account and bootstrap a new mesh.
    Bootstrap(BootstrapArgs),
    /// Manage account invite codes.
    Invite {
        #[command(subcommand)]
        cmd: InviteCmd,
    },
    /// List users and manage roles.
    User {
        #[command(subcommand)]
        cmd: UserCmd,
    },
    /// Manage per-admin server enrollment tokens.
    Enrollment {
        #[command(subcommand)]
        cmd: EnrollmentCmd,
    },
}

#[derive(Args, Debug)]
pub struct BootstrapArgs {
    /// Mesh name.
    #[arg(long, default_value = "atrium")]
    mesh_name: String,
    /// Connectivity mode: tailscale, local, public-dns or cloudflare-tunnel.
    #[arg(long, default_value = "tailscale")]
    network_mode: String,
    /// Auth provider: local or oidc.
    #[arg(long, default_value = "local")]
    auth_provider: String,
    /// Optional explicit control-plane URL stored in mesh config.
    #[arg(long)]
    control_url: Option<String>,
    /// Optional explicit coordinator URL stored in mesh config.
    #[arg(long)]
    coordinator_url: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum InviteCmd {
    /// Create an invite code for a new account.
    Create {
        #[arg(long, default_value = "member")]
        role: String,
        #[arg(long, default_value_t = 168)]
        expires_hours: u64,
    },
    /// List active invite codes.
    List,
    /// Revoke an invite code.
    Revoke { token: String },
}

#[derive(Subcommand, Debug)]
pub enum UserCmd {
    /// List users and roles.
    List,
    /// Change a user's role (admin or member).
    Role { username: String, role: String },
    /// Delete a user account.
    Delete { username: String },
}

#[derive(Subcommand, Debug)]
pub enum EnrollmentCmd {
    /// Mint a single-server enrollment token.
    Create {
        #[arg(long, default_value_t = 24)]
        expires_hours: u64,
    },
    /// List active enrollment tokens and claim state.
    List,
    /// Revoke an enrollment token.
    Revoke { token: String },
}

fn read_password() -> Result<String> {
    if std::io::stdin().is_terminal() {
        eprint!("Administrator password: ");
        let _ = std::io::stderr().flush();
    }
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("read administrator password")?;
    let password = line.trim_end_matches(['\r', '\n']).to_string();
    if password.is_empty() {
        bail!("administrator password is required");
    }
    Ok(password)
}

fn request(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> Result<(Value, Option<String>)> {
    let mut req = agent.request(method, url);
    if let Some(cookie) = cookie {
        req = req.set("Cookie", cookie);
    }
    let result = match body {
        Some(body) => req.send_json(body),
        None => req.call(),
    };
    match result {
        Ok(resp) => {
            let set_cookie = resp
                .header("set-cookie")
                .map(|v| v.split(';').next().unwrap_or("").to_string());
            let text = resp.into_string().unwrap_or_default();
            let value = if text.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}))
            };
            Ok((value, set_cookie))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            bail!("server returned HTTP {code}: {text}");
        }
        Err(ureq::Error::Transport(err)) => {
            bail!("could not reach control plane at {url}: {err}")
        }
    }
}

struct Api {
    agent: ureq::Agent,
    base: String,
    cookie: Option<String>,
}

impl Api {
    fn new(base: &str) -> Self {
        Self {
            agent: ureq::AgentBuilder::new()
                .timeout(std::time::Duration::from_secs(30))
                .build(),
            base: base.trim().trim_end_matches('/').to_string(),
            cookie: None,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    fn call(&mut self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        let url = self.url(path);
        let cookie = self.cookie.clone();
        let (value, set_cookie) =
            request(&self.agent, method, &url, cookie.as_deref(), body)?;
        if let Some(cookie) = set_cookie {
            if cookie.starts_with("atrium_session=") {
                self.cookie = if cookie == "atrium_session=" {
                    None
                } else {
                    Some(cookie)
                };
            }
        }
        Ok(value)
    }

    fn login(&mut self, username: &str, password: &str) -> Result<()> {
        let result = self.call(
            "POST",
            "/api/auth/login",
            Some(json!({"username": username, "password": password})),
        )?;
        if self.cookie.is_none() {
            bail!("login failed: {}", serde_json::to_string(&result)?);
        }
        Ok(())
    }
}

fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

pub async fn run(args: AdminArgs) -> Result<()> {
    let server = args.server;
    let username = args.username;
    let mut api = Api::new(&server);
    match args.cmd {
        AdminCmd::Bootstrap(opts) => {
            let password = match args.password {
                Some(password) => password,
                None => read_password()?,
            };
            let mut body = json!({
                "mesh_name": opts.mesh_name,
                "network_mode": opts.network_mode,
                "admin_username": username,
                "admin_password": password,
                "auth_provider": opts.auth_provider,
            });
            if let Some(url) = opts.control_url {
                body["control_url"] = json!(url);
            }
            if let Some(url) = opts.coordinator_url {
                body["coordinator_url"] = json!(url);
            }
            let result = api.call("POST", "/api/mesh/bootstrap", Some(body))?;
            print_json(&result)?;
        }
        AdminCmd::Invite { cmd } => {
            let password = match args.password {
                Some(password) => password,
                None => read_password()?,
            };
            api.login(&username, &password)?;
            let result = match cmd {
                InviteCmd::Create {
                    role,
                    expires_hours,
                } => api.call(
                    "POST",
                    "/api/invites",
                    Some(json!({"role": role, "expires_hours": expires_hours})),
                )?,
                InviteCmd::List => api.call("GET", "/api/invites", None)?,
                InviteCmd::Revoke { token } => api.call(
                    "DELETE",
                    &format!("/api/invites/{token}"),
                    None,
                )?,
            };
            print_json(&result)?;
        }
        AdminCmd::User { cmd } => {
            let password = match args.password {
                Some(password) => password,
                None => read_password()?,
            };
            api.login(&username, &password)?;
            let result = match cmd {
                UserCmd::List => api.call("GET", "/api/users", None)?,
                UserCmd::Role { username, role } => api.call(
                    "PUT",
                    &format!("/api/users/{username}"),
                    Some(json!({"role": role})),
                )?,
                UserCmd::Delete { username } => {
                    api.call("DELETE", &format!("/api/users/{username}"), None)?
                }
            };
            print_json(&result)?;
        }
        AdminCmd::Enrollment { cmd } => {
            let password = match args.password {
                Some(password) => password,
                None => read_password()?,
            };
            api.login(&username, &password)?;
            let result = match cmd {
                EnrollmentCmd::Create { expires_hours } => api.call(
                    "POST",
                    "/api/enrollment-tokens",
                    Some(json!({"expires_hours": expires_hours})),
                )?,
                EnrollmentCmd::List => {
                    api.call("GET", "/api/enrollment-tokens", None)?
                }
                EnrollmentCmd::Revoke { token } => api.call(
                    "DELETE",
                    &format!("/api/enrollment-tokens/{token}"),
                    None,
                )?,
            };
            print_json(&result)?;
        }
    }
    Ok(())
}
