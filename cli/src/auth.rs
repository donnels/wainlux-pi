//! Interactive `az login`-style device-code login and 0600 credential storage for wainlux-client.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug)]
pub struct LoginResult {
    pub username: String,
    pub roles: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct CredentialStore {
    servers: BTreeMap<String, StoredCredential>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredCredential {
    token: String,
    username: String,
    roles: Vec<String>,
}

fn normalize_server(server: &str) -> String {
    server.trim().trim_end_matches('/').to_owned()
}

fn credentials_path() -> Result<PathBuf, String> {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".config")))
        .ok_or("cannot locate config directory (set HOME or XDG_CONFIG_HOME)")?;
    Ok(base.join("wainlux-client").join("credentials.json"))
}

fn load_store() -> CredentialStore {
    let Ok(path) = credentials_path() else { return CredentialStore::default() };
    let Ok(raw) = std::fs::read_to_string(path) else { return CredentialStore::default() };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_store(store: &CredentialStore) -> Result<(), String> {
    let path = credentials_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension("tmp");
    let raw = serde_json::to_string_pretty(store).map_err(|e| format!("serialize credentials: {e}"))?;
    std::fs::write(&tmp, raw).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    std::fs::rename(&tmp, &path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    Ok(())
}

pub fn resolve_token(server: &str) -> Option<String> {
    if let Ok(token) = std::env::var("WAINLUX_TOKEN") {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let key = normalize_server(server);
    load_store().servers.get(&key).map(|c| c.token.clone())
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into()
}

pub fn login(server: &str, label: Option<&str>) -> Result<LoginResult, String> {
    let base = normalize_server(server);
    let label = label.unwrap_or("wainlux-client");
    let start: Value = agent()
        .post(&format!("{base}/api/auth/device/start"))
        .send_json(json!({"label": label}))
        .map_err(|e| format!("device login start failed: {e}"))?
        .into_body().read_json()
        .map_err(|e| format!("invalid device login response: {e}"))?;

    let device_code = start["device_code"].as_str().ok_or("missing device_code")?;
    let user_code = start["user_code"].as_str().ok_or("missing user_code")?;
    let verify_url = start["verification_uri_complete"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{base}/auth/device?code={user_code}"));
    let interval = start["interval"].as_u64().unwrap_or(2).clamp(1, 10);
    let expires_in = start["expires_in"].as_u64().unwrap_or(600);

    println!("To sign in, open this URL in a browser:");
    println!("  {verify_url}");
    println!("Confirm device code: {user_code}");
    println!("Waiting for browser approval (expires in {expires_in}s)...");

    let deadline = std::time::Instant::now() + Duration::from_secs(expires_in);
    loop {
        if std::time::Instant::now() >= deadline {
            return Err("device login timed out before approval".into());
        }
        std::thread::sleep(Duration::from_secs(interval));
        let poll = agent()
            .post(&format!("{base}/api/auth/device/poll"))
            .send_json(json!({"device_code": device_code}));
        match poll {
            Ok(resp) => {
                let body: Value = resp.into_body().read_json().map_err(|e| format!("invalid poll JSON: {e}"))?;
                match body["status"].as_str() {
                    Some("pending") => continue,
                    Some("approved") => {
                        let token = body["token"].as_str().ok_or("approved without token")?.to_owned();
                        let username = body["username"].as_str().unwrap_or("unknown").to_owned();
                        let roles: Vec<String> = body["roles"]
                            .as_array()
                            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                            .unwrap_or_default();
                        let mut store = load_store();
                        store.servers.insert(base, StoredCredential { token, username: username.clone(), roles: roles.clone() });
                        save_store(&store)?;
                        return Ok(LoginResult { username, roles });
                    }
                    Some("denied") => return Err("CLI login was denied in the browser.".into()),
                    Some("expired") => return Err("device code expired.".into()),
                    other => return Err(format!("unexpected poll status: {other:?}")),
                }
            }
            Err(ureq::Error::StatusCode(403)) => return Err("CLI login was denied in the browser.".into()),
            Err(ureq::Error::StatusCode(404 | 410)) => return Err("device code expired.".into()),
            Err(e) => return Err(format!("poll failed: {e}")),
        }
    }
}

pub fn logout(server: &str) -> Result<bool, String> {
    let key = normalize_server(server);
    let mut store = load_store();
    let removed = store.servers.remove(&key).is_some();
    if removed {
        save_store(&store)?;
    }
    Ok(removed)
}

pub fn whoami(server: &str) -> Result<Value, String> {
    let base = normalize_server(server);
    let token = resolve_token(&base).ok_or("not signed in (run `wainlux-client login --server <URL>` or set WAINLUX_TOKEN)")?;
    agent()
        .get(&format!("{base}/api/auth/me"))
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(|e| format!("whoami failed: {e}"))?
        .into_body().read_json()
        .map_err(|e| format!("invalid whoami response: {e}"))
}
