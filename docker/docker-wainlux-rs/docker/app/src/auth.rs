//! Dual-mode authentication (Standalone Argon2id + OIDC/Authentik break-glass coexistence),
//! 7 additive RBAC roles, CSPRNG browser sessions, az-login style CLI device codes,
//! SHA-256 scoped API/service tokens, and HMAC-signed phone upload QR tokens (ADR-038).

use crate::oidc::{percent_decode, OidcClient, OidcConfig};
use crate::{now, request_header, respond_json, App};
use argon2::password_hash::SaltString;
use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tiny_http::{Header, Method, Request, Response};

type HmacSha256 = Hmac<Sha256>;

const COOKIE_NAME: &str = "wainlux_session";
const DEVICE_CODE_TTL_SECS: u64 = 600;
const OIDC_STATE_TTL_SECS: u64 = 600;
const UPLOAD_TOKEN_TTL_SECS: u64 = 7200;
const MIN_PASSWORD_LEN: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Status,
    StatusSecrets,
    JobSubmit,
    JobEdit,
    Operator,
    Admin,
    ServiceDrain,
}

impl Role {
    pub const ALL: &'static [Role] = &[
        Role::Status,
        Role::StatusSecrets,
        Role::JobSubmit,
        Role::JobEdit,
        Role::Operator,
        Role::Admin,
        Role::ServiceDrain,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Status => "status",
            Role::StatusSecrets => "status_secrets",
            Role::JobSubmit => "job_submit",
            Role::JobEdit => "job_edit",
            Role::Operator => "operator",
            Role::Admin => "admin",
            Role::ServiceDrain => "service_drain",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "status" => Some(Role::Status),
            "status_secrets" => Some(Role::StatusSecrets),
            "job_submit" => Some(Role::JobSubmit),
            "job_edit" => Some(Role::JobEdit),
            "operator" => Some(Role::Operator),
            "admin" => Some(Role::Admin),
            "service_drain" => Some(Role::ServiceDrain),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AuthConfig {
    pub enabled: bool,
    pub stop_any_user: bool,
    pub bootstrap_admin_user: String,
    pub bootstrap_admin_password: Option<String>,
    pub session_idle_secs: u64,
    pub session_max_secs: u64,
    pub cookie_secure: bool,
    pub oidc: Option<OidcConfig>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            stop_any_user: true,
            bootstrap_admin_user: "admin".into(),
            bootstrap_admin_password: None,
            session_idle_secs: 28_800,
            session_max_secs: 86_400,
            cookie_secure: false,
            oidc: None,
        }
    }
}

impl AuthConfig {
    pub fn from_env() -> Self {
        let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.into());
        Self {
            enabled: env("AUTH_ENABLED", "false").eq_ignore_ascii_case("true"),
            stop_any_user: !env("AUTH_STOP_ANY_USER", "true").eq_ignore_ascii_case("false"),
            bootstrap_admin_user: env("AUTH_BOOTSTRAP_ADMIN_USER", "admin"),
            bootstrap_admin_password: std::env::var("AUTH_BOOTSTRAP_ADMIN_PASSWORD")
                .ok()
                .filter(|v| !v.is_empty()),
            session_idle_secs: env("AUTH_SESSION_IDLE_SECS", "28800").parse().unwrap_or(28_800),
            session_max_secs: env("AUTH_SESSION_MAX_SECS", "86400").parse().unwrap_or(86_400),
            cookie_secure: env("AUTH_COOKIE_SECURE", "false").eq_ignore_ascii_case("true"),
            oidc: OidcConfig::from_env(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Actor {
    pub username: String,
    pub source: &'static str,
    pub roles: Vec<Role>,
    pub must_change_password: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
}

impl Actor {
    pub fn anonymous() -> Self {
        Self {
            username: "anonymous".into(),
            source: "disabled",
            roles: Role::ALL.to_vec(),
            must_change_password: false,
            token_id: None,
        }
    }

    pub fn has(&self, role: Role) -> bool {
        self.roles.contains(&role)
    }

    pub fn has_any(&self, allowed: &[Role]) -> bool {
        allowed.iter().any(|r| self.roles.contains(r))
    }

    pub fn can_read_secrets(&self) -> bool {
        self.has(Role::StatusSecrets)
    }

    pub fn audit_json(&self) -> Value {
        json!({
            "user": self.username,
            "source": self.source,
            "token_id": self.token_id,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredUser {
    username: String,
    password_hash: String,
    roles: Vec<Role>,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    must_change_password: bool,
    created_at: u64,
    updated_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredToken {
    id: String,
    owner: String,
    label: String,
    token_hash: String,
    roles: Vec<Role>,
    created_at: u64,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default)]
    last_used_at: Option<u64>,
    #[serde(default)]
    revoked: bool,
}

#[derive(Clone, Debug)]
struct Session {
    actor: Actor,
    created_at: u64,
    last_seen_at: u64,
}

#[derive(Clone, Debug)]
struct PendingDevice {
    device_code: String,
    user_code: String,
    label: String,
    requested_roles: Option<Vec<Role>>,
    expires_at: u64,
    approved_token: Option<String>,
    approved_user: Option<String>,
    approved_roles: Option<Vec<Role>>,
    denied: bool,
}

#[derive(Clone, Debug)]
struct PendingOidc {
    nonce: String,
    code_verifier: String,
    redirect_uri: String,
    redirect_after: String,
    created_at: u64,
}

#[derive(Default)]
struct AuthState {
    users: Vec<StoredUser>,
    tokens: Vec<StoredToken>,
    sessions: HashMap<String, Session>,
    device_codes: Vec<PendingDevice>,
    oidc_states: HashMap<String, PendingOidc>,
}

pub struct AuthManager {
    pub config: AuthConfig,
    auth_dir: PathBuf,
    hmac_key: [u8; 32],
    state: Mutex<AuthState>,
    pub oidc: Option<OidcClient>,
}

impl AuthManager {
    pub fn init(data_dir: &str, config: AuthConfig) -> Result<Self, String> {
        let auth_dir = PathBuf::from(data_dir).join("auth");
        let mut hmac_key = [0u8; 32];
        let mut users = Vec::new();
        let mut tokens = Vec::new();

        if config.enabled {
            std::fs::create_dir_all(&auth_dir).map_err(|e| format!("create {}: {e}", auth_dir.display()))?;
            let _ = std::fs::set_permissions(&auth_dir, std::fs::Permissions::from_mode(0o700));
            hmac_key = load_or_create_hmac_key(&auth_dir.join("hmac.key"))?;
            users = load_json_vec(&auth_dir.join("users.json"))?;
            tokens = load_json_vec(&auth_dir.join("tokens.json"))?;

            if users.is_empty() {
                let username = config.bootstrap_admin_user.trim().to_owned();
                if !valid_username(&username) {
                    return Err(format!("invalid AUTH_BOOTSTRAP_ADMIN_USER '{username}'"));
                }
                let (password, must_change) = match &config.bootstrap_admin_password {
                    Some(pw) => {
                        if pw.len() < MIN_PASSWORD_LEN {
                            return Err(format!("AUTH_BOOTSTRAP_ADMIN_PASSWORD must be at least {MIN_PASSWORD_LEN} characters"));
                        }
                        (pw.clone(), false)
                    }
                    None => {
                        let generated = random_urlsafe(18);
                        eprintln!("=== AUTH BOOTSTRAP ADMIN (logged once; change on first sign-in) ===");
                        eprintln!("  user:     {username}");
                        eprintln!("  password: {generated}");
                        eprintln!("====================================================================");
                        (generated, true)
                    }
                };
                let hash = hash_password(&password)?;
                let ts = now();
                users.push(StoredUser {
                    username,
                    password_hash: hash,
                    roles: vec![
                        Role::Admin,
                        Role::Operator,
                        Role::Status,
                        Role::StatusSecrets,
                        Role::JobSubmit,
                        Role::JobEdit,
                    ],
                    disabled: false,
                    must_change_password: must_change,
                    created_at: ts,
                    updated_at: ts,
                });
                save_json_atomic(&auth_dir.join("users.json"), &users)?;
            }
        } else {
            let _ = getrandom::getrandom(&mut hmac_key);
        }

        let oidc = config.oidc.clone().map(OidcClient::new);
        Ok(Self {
            config,
            auth_dir,
            hmac_key,
            state: Mutex::new(AuthState {
                users,
                tokens,
                ..Default::default()
            }),
            oidc,
        })
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    fn audit(&self, event: &str, actor: Option<&Actor>, details: Value) {
        if !self.config.enabled {
            return;
        }
        let record = json!({
            "event": event,
            "at": now(),
            "actor": actor.map(Actor::audit_json),
            "details": details,
        });
        let path = self.auth_dir.join("audit.jsonl");
        let _guard = crate::trace::LOG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            let _ = writeln!(f, "{record}");
        }
    }

    pub fn read_audit(&self, limit: usize) -> Vec<Value> {
        let Ok(raw) = std::fs::read_to_string(self.auth_dir.join("audit.jsonl")) else {
            return Vec::new();
        };
        let mut items: Vec<Value> = raw.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
        if items.len() > limit {
            items = items.split_off(items.len() - limit);
        }
        items
    }

    /// Mints a short-lived HMAC-SHA256 upload token scoped strictly to one `attempt_id`.
    pub fn mint_upload_token(&self, attempt_id: &str) -> String {
        let exp = now().saturating_add(UPLOAD_TOKEN_TTL_SECS);
        let sig = self.upload_hmac(attempt_id, exp);
        format!("{exp}.{sig}")
    }

    pub fn verify_upload_token(&self, attempt_id: &str, token: &str) -> bool {
        let Some((exp_str, sig_hex)) = token.split_once('.') else { return false };
        let Ok(exp) = exp_str.parse::<u64>() else { return false };
        if now() > exp {
            return false;
        }
        let expected = self.upload_hmac(attempt_id, exp);
        ct_eq(sig_hex.as_bytes(), expected.as_bytes())
    }

    fn upload_hmac(&self, attempt_id: &str, exp: u64) -> String {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.hmac_key).expect("HMAC key");
        mac.update(format!("audio-upload:{attempt_id}:{exp}").as_bytes());
        hex_encode(&mac.finalize().into_bytes())
    }

    /// Resolves the caller from `Authorization: Bearer ...` or `Cookie: wainlux_session=...`.
    pub fn authenticate_request(&self, req: &Request) -> Option<Actor> {
        if !self.config.enabled {
            return Some(Actor::anonymous());
        }
        if let Some(auth_hdr) = request_header(req, "Authorization") {
            if let Some(token) = auth_hdr.strip_prefix("Bearer ").or_else(|| auth_hdr.strip_prefix("bearer ")) {
                return self.verify_bearer(token.trim());
            }
        }
        if let Some(cookie_hdr) = request_header(req, "Cookie") {
            if let Some(sid) = extract_cookie(cookie_hdr, COOKIE_NAME) {
                return self.verify_session(sid);
            }
        }
        None
    }

    fn verify_bearer(&self, plaintext: &str) -> Option<Actor> {
        if plaintext.is_empty() {
            return None;
        }
        let hash = sha256_hex(plaintext.as_bytes());
        let current = now();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let idx = state.tokens.iter().position(|t| !t.revoked && ct_eq(t.token_hash.as_bytes(), hash.as_bytes()))?;
        if state.tokens[idx].expires_at.is_some_and(|exp| current > exp) {
            return None;
        }
        let owner = state.tokens[idx].owner.clone();
        // If owned by a local user who was disabled, deny the token immediately.
        if let Some(user) = state.users.iter().find(|u| u.username == owner) {
            if user.disabled {
                return None;
            }
        }
        state.tokens[idx].last_used_at = Some(current);
        let token = &state.tokens[idx];
        Some(Actor {
            username: token.owner.clone(),
            source: "token",
            roles: token.roles.clone(),
            must_change_password: false,
            token_id: Some(token.id.clone()),
        })
    }

    fn verify_session(&self, sid: &str) -> Option<Actor> {
        let current = now();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let session = state.sessions.get_mut(sid)?;
        if current.saturating_sub(session.created_at) > self.config.session_max_secs
            || current.saturating_sub(session.last_seen_at) > self.config.session_idle_secs
        {
            state.sessions.remove(sid);
            return None;
        }
        session.last_seen_at = current;
        let mut actor = session.actor.clone();
        // Refresh local user's disabled/roles/must_change_password live so admin changes take effect immediately.
        if actor.source == "local" {
            let user = state.users.iter().find(|u| u.username == actor.username)?;
            if user.disabled {
                state.sessions.remove(sid);
                return None;
            }
            actor.roles = user.roles.clone();
            actor.must_change_password = user.must_change_password;
            if let Some(s) = state.sessions.get_mut(sid) {
                s.actor = actor.clone();
            }
        }
        Some(actor)
    }

    fn create_session(&self, actor: Actor) -> String {
        let sid = random_hex(32);
        let ts = now();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Prune expired sessions opportunistically.
        let max_s = self.config.session_max_secs;
        let idle_s = self.config.session_idle_secs;
        state.sessions.retain(|_, s| {
            ts.saturating_sub(s.created_at) <= max_s && ts.saturating_sub(s.last_seen_at) <= idle_s
        });
        state.sessions.insert(sid.clone(), Session { actor, created_at: ts, last_seen_at: ts });
        sid
    }

    fn session_cookie_header(&self, req: &Request, sid: &str, max_age: Option<u64>) -> Header {
        let secure = self.config.cookie_secure
            || request_header(req, "X-Forwarded-Proto").is_some_and(|v| v.eq_ignore_ascii_case("https"));
        let mut cookie = format!("{COOKIE_NAME}={sid}; Path=/; HttpOnly; SameSite=Lax");
        if let Some(age) = max_age {
            cookie.push_str(&format!("; Max-Age={age}"));
        }
        if secure {
            cookie.push_str("; Secure");
        }
        Header::from_bytes("Set-Cookie", cookie).unwrap()
    }

    fn clear_cookie_header(&self, req: &Request) -> Header {
        self.session_cookie_header(req, "", Some(0))
    }

    fn mint_token_locked(&self, state: &mut AuthState, owner: &str, label: &str, roles: Vec<Role>, expires_at: Option<u64>) -> Result<(StoredToken, String), String> {
        let plaintext = format!("wlx_{}", random_urlsafe(32));
        let token = StoredToken {
            id: format!("tok_{}", random_hex(8)),
            owner: owner.to_owned(),
            label: label.to_owned(),
            token_hash: sha256_hex(plaintext.as_bytes()),
            roles,
            created_at: now(),
            expires_at,
            last_used_at: None,
            revoked: false,
        };
        state.tokens.push(token.clone());
        save_json_atomic(&self.auth_dir.join("tokens.json"), &state.tokens)?;
        Ok((token, plaintext))
    }

    pub fn check_access(&self, method: &Method, path: &str, actor: &Actor) -> Result<(), (u16, &'static str)> {
        if !self.config.enabled {
            return Ok(());
        }
        // Emergency STOP policy (configurable via AUTH_STOP_ANY_USER).
        if method == &Method::Post && path == "/api/stop" {
            if self.config.stop_any_user || actor.has_any(&[Role::Operator, Role::ServiceDrain]) {
                return Ok(());
            }
            return Err((403, "STOP requires operator or service_drain role"));
        }
        // Forced password change blocks all non-auth routes except STOP above.
        if actor.must_change_password {
            if path.starts_with("/api/auth/") {
                return Ok(());
            }
            return Err((403, "password change required before accessing this endpoint"));
        }

        let allowed: &[Role] = match (method, path) {
            // Self-service auth routes (already checked auth)
            (_, "/api/auth/me" | "/api/auth/password" | "/api/auth/device/approve") => return Ok(()),
            (_, p) if p == "/api/auth/my-tokens" || p.starts_with("/api/auth/my-tokens/") => return Ok(()),
            // Admin-only auth management
            (_, p) if p.starts_with("/api/auth/users") || p.starts_with("/api/auth/tokens") || p == "/api/auth/audit" => {
                &[Role::Admin]
            }
            // Read-only status endpoints
            (Method::Get, "/api/health" | "/api/power" | "/api/state") => {
                &[Role::Status, Role::StatusSecrets, Role::Operator, Role::Admin, Role::JobEdit, Role::ServiceDrain]
            }
            (Method::Get, "/api/machine" | "/api/materials" | "/api/jigs" | "/api/templates") => {
                &[Role::Status, Role::StatusSecrets, Role::JobSubmit, Role::JobEdit, Role::Operator, Role::Admin]
            }
            (
                Method::Get,
                "/api/steps"
                | "/api/config"
                | "/api/mode"
                | "/api/assets"
                | "/api/assets/tiger.png"
                | "/api/hat/recording"
                | "/api/hat/audio-volume"
                | "/api/hat/feedback"
                | "/api/pending-verdicts"
                | "/api/audio-analyses/availability"
                | "/api/audio-analyses/retention",
            ) => &[Role::Status, Role::StatusSecrets, Role::JobEdit, Role::Operator, Role::Admin],
            (Method::Get, p) if p.starts_with("/api/jobs/toc") => {
                &[Role::Status, Role::StatusSecrets, Role::Operator, Role::Admin]
            }
            // Secrets / logs / trace / reports
            (Method::Get, "/api/log" | "/api/hat/microphone-test.wav") => &[Role::StatusSecrets, Role::Operator],
            (Method::Get, p) if p.starts_with("/api/jobs/") && p.contains("/trace/") => &[Role::StatusSecrets, Role::Operator],
            (Method::Get, p) if p.starts_with("/api/audio-analyses/") && (p.ends_with("/metadata") || p.ends_with("/retention") || p.ends_with("/report")) => {
                &[Role::StatusSecrets, Role::Operator]
            }
            // Review & active preview reads
            (Method::Get, "/api/jobs/review" | "/api/attempt/preview") => {
                &[Role::StatusSecrets, Role::JobEdit, Role::Operator]
            }
            // Job submission & preview
            (Method::Post, "/api/jobs/review" | "/api/jobs/preview") => &[Role::JobSubmit, Role::JobEdit],
            // Job editing & discarding
            (Method::Post, "/api/jobs/form") | (Method::Delete, "/api/jobs/review") => &[Role::JobEdit],
            // Operator execution, mode, tests, HAT, audio mutations, upload QR
            (
                Method::Post,
                "/api/mode"
                | "/api/tests/preview"
                | "/api/plan"
                | "/api/run"
                | "/api/verdict"
                | "/api/hat/audio-volume"
                | "/api/hat/audio-test"
                | "/api/hat/display-test"
                | "/api/hat/led-test"
                | "/api/hat/microphone-test"
                | "/api/hat/feedback"
                | "/api/hat/maintenance"
                | "/api/audio-analyses",
            )
            | (Method::Delete, "/api/state" | "/api/hat/microphone-test") => &[Role::Operator],
            (Method::Get, p) if p.starts_with("/api/audio-analyses/") && p.ends_with("/upload-qr.svg") => &[Role::Operator],
            (Method::Post, p)
                if p.starts_with("/api/audio-analyses/")
                    && (p.ends_with("/delete") || p.ends_with("/pin") || p.ends_with("/redact") || p.ends_with("/report")) =>
            {
                &[Role::Operator]
            }
            _ => return Ok(()),
        };

        if actor.has_any(allowed) {
            Ok(())
        } else {
            Err((403, "insufficient role for this operation"))
        }
    }
}

/// Returns true if a route is publicly accessible even when `AUTH_ENABLED=true`.
pub fn is_public_route(method: &Method, path: &str) -> bool {
    match (method, path) {
        (Method::Get, "/" | "/login" | "/manifest.webmanifest" | "/api" | "/openapi.yaml" | "/docs" | "/docs/" | "/examples/audio-analysis") => true,
        (Method::Get, p) if p.starts_with("/assets/") || p.starts_with("/docs/") => true,
        (Method::Get, "/auth/oidc/login" | "/auth/oidc/callback" | "/auth/device") => true,
        (Method::Get, "/api/auth/status") => true,
        (Method::Post, "/api/auth/login" | "/api/auth/logout" | "/api/auth/device/start" | "/api/auth/device/poll") => true,
        _ => false,
    }
}

/// Redacts `/api/state` for `status`-only callers (hides card/attempt details while keeping laser on/phase/loaded flags).
pub fn redact_state_for_status(mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        let has_review = obj.get("review_id").is_some_and(|v| !v.is_null());
        obj.insert("review_loaded".into(), json!(has_review));
        obj.insert("review_id".into(), Value::Null);
        obj.insert("receive_trace".into(), Value::Null);
        obj.insert("hat_microphone_result".into(), Value::Null);
        if let Some(attempt) = obj.get("attempt").and_then(Value::as_object) {
            obj.insert(
                "attempt".into(),
                json!({
                    "id": attempt.get("id").cloned().unwrap_or(Value::Null),
                    "mode": attempt.get("mode").cloned().unwrap_or(Value::Null),
                    "redacted": true,
                }),
            );
        }
        if let Some(outcome) = obj.get("outcome").and_then(Value::as_object) {
            obj.insert(
                "outcome".into(),
                json!({
                    "ok": outcome.get("ok").cloned().unwrap_or(Value::Null),
                    "elapsed_ms": outcome.get("elapsed_ms").cloned().unwrap_or(Value::Null),
                    "redacted": true,
                }),
            );
        }
        obj.insert("redacted".into(), json!(true));
    }
    value
}

/// Redacts `/api/jobs/toc` entries for `status`-only callers.
pub fn redact_toc_for_status(entries: Vec<Value>) -> Vec<Value> {
    entries
        .into_iter()
        .map(|entry| {
            json!({
                "attempt_id": entry.get("attempt_id").cloned().unwrap_or(Value::Null),
                "ok": entry.get("ok").cloned().unwrap_or(Value::Null),
                "verdict": entry.get("verdict").cloned().unwrap_or(Value::Null),
                "redacted": true,
            })
        })
        .collect()
}

/// Dispatches `/auth/*` and `/api/auth/*` routes. Returns `Ok(())` if handled, `Err(req)` if not an auth route.
pub(crate) fn try_handle_auth_route(app: &App, req: Request, actor: Option<&Actor>) -> Result<(), Request> {
    let url = req.url().to_owned();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let method = req.method().clone();

    match (&method, path) {
        (Method::Get, "/api/auth/status") => {
            let body = json!({
                "enabled": app.auth.enabled(),
                "authenticated": actor.is_some(),
                "stop_any_user": app.auth.config.stop_any_user,
                "oidc_enabled": app.auth.oidc.is_some(),
                "oidc_name": app.auth.oidc.as_ref().map(|o| o.config.display_name.as_str()),
                "user": actor,
            });
            respond_json(req, 200, body);
            return Ok(());
        }
        (Method::Get, "/auth/oidc/login") => {
            handle_oidc_login(app, req, query);
            return Ok(());
        }
        (Method::Get, "/auth/oidc/callback") => {
            handle_oidc_callback(app, req, query);
            return Ok(());
        }
        (Method::Get, "/auth/device") => {
            handle_device_page(app, req, query);
            return Ok(());
        }
        (Method::Post, "/api/auth/login") => {
            handle_local_login(app, req);
            return Ok(());
        }
        (Method::Post, "/api/auth/logout") => {
            handle_logout(app, req, actor);
            return Ok(());
        }
        (Method::Post, "/api/auth/device/start") => {
            handle_device_start(app, req);
            return Ok(());
        }
        (Method::Post, "/api/auth/device/poll") => {
            handle_device_poll(app, req);
            return Ok(());
        }
        _ => {}
    }

    if !path.starts_with("/api/auth/") {
        return Err(req);
    }

    let Some(actor) = actor else {
        respond_json(req, 401, json!({"error": "authentication required"}));
        return Ok(());
    };
    if let Err((status, msg)) = app.auth.check_access(&method, path, actor) {
        respond_json(req, status, json!({"error": msg}));
        return Ok(());
    }

    match (&method, path) {
        (Method::Get, "/api/auth/me") => {
            respond_json(req, 200, json!({"user": actor}));
        }
        (Method::Post, "/api/auth/password") => handle_change_password(app, req, actor),
        (Method::Post, "/api/auth/device/approve") => handle_device_approve(app, req, actor),
        (Method::Get, "/api/auth/my-tokens") => handle_list_tokens(app, req, Some(&actor.username)),
        (Method::Post, "/api/auth/my-tokens") => handle_create_my_token(app, req, actor),
        (Method::Delete, p) if p.starts_with("/api/auth/my-tokens/") => {
            let id = p.trim_start_matches("/api/auth/my-tokens/");
            handle_revoke_token(app, req, actor, id, Some(&actor.username));
        }
        (Method::Get, "/api/auth/users") => handle_list_users(app, req),
        (Method::Post, "/api/auth/users") => handle_create_user(app, req, actor),
        (Method::Patch, p) if p.starts_with("/api/auth/users/") => {
            let target = percent_decode(p.trim_start_matches("/api/auth/users/"));
            handle_update_user(app, req, actor, &target);
        }
        (Method::Delete, p) if p.starts_with("/api/auth/users/") => {
            let target = percent_decode(p.trim_start_matches("/api/auth/users/"));
            handle_delete_user(app, req, actor, &target);
        }
        (Method::Post, p) if p.starts_with("/api/auth/users/") && p.ends_with("/reset-password") => {
            let target = percent_decode(p.trim_start_matches("/api/auth/users/").trim_end_matches("/reset-password"));
            handle_reset_password(app, req, actor, &target);
        }
        (Method::Get, "/api/auth/tokens") => handle_list_tokens(app, req, None),
        (Method::Post, "/api/auth/tokens") => handle_admin_create_token(app, req, actor),
        (Method::Delete, p) if p.starts_with("/api/auth/tokens/") => {
            let id = p.trim_start_matches("/api/auth/tokens/");
            handle_revoke_token(app, req, actor, id, None);
        }
        (Method::Get, "/api/auth/audit") => {
            let limit = query_param(query, "limit").and_then(|v| v.parse().ok()).unwrap_or(100).clamp(1, 500);
            respond_json(req, 200, json!({"events": app.auth.read_audit(limit)}));
        }
        _ => respond_json(req, 404, json!({"error": "not found"})),
    }
    Ok(())
}

fn read_json_body<T: for<'de> Deserialize<'de>>(req: &mut Request) -> Result<T, (u16, String)> {
    let raw = crate::read_body(req, 64 * 1024).map_err(|(c, m)| (c, m.to_owned()))?;
    serde_json::from_str(&raw).map_err(|e| (400, format!("invalid JSON: {e}")))
}

#[derive(Deserialize)]
struct LoginReq {
    username: String,
    password: String,
}

fn handle_local_login(app: &App, mut req: Request) {
    if !app.auth.enabled() {
        respond_json(req, 400, json!({"error": "authentication is disabled"}));
        return;
    }
    let body: LoginReq = match read_json_body(&mut req) {
        Ok(v) => v,
        Err((c, m)) => { respond_json(req, c, json!({"error": m})); return; }
    };
    let username = body.username.trim();
    let user = {
        let state = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
        state.users.iter().find(|u| u.username == username).cloned()
    };
    let Some(user) = user else {
        app.auth.audit("login_failed", None, json!({"username": username, "reason": "unknown_user"}));
        respond_json(req, 401, json!({"error": "invalid username or password"}));
        return;
    };
    if user.disabled {
        app.auth.audit("login_failed", None, json!({"username": username, "reason": "disabled"}));
        respond_json(req, 403, json!({"error": "account is disabled"}));
        return;
    }
    if !verify_password(&body.password, &user.password_hash) {
        app.auth.audit("login_failed", None, json!({"username": username, "reason": "bad_password"}));
        respond_json(req, 401, json!({"error": "invalid username or password"}));
        return;
    }
    let actor = Actor {
        username: user.username,
        source: "local",
        roles: user.roles,
        must_change_password: user.must_change_password,
        token_id: None,
    };
    let sid = app.auth.create_session(actor.clone());
    app.auth.audit("login_success", Some(&actor), json!({"method": "local"}));
    let cookie = app.auth.session_cookie_header(&req, &sid, Some(app.auth.config.session_max_secs));
    let ct = Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(
        Response::from_string(json!({"user": actor}).to_string())
            .with_status_code(200)
            .with_header(ct)
            .with_header(cache)
            .with_header(cookie),
    );
}

fn handle_logout(app: &App, req: Request, actor: Option<&Actor>) {
    if let Some(cookie_hdr) = request_header(&req, "Cookie") {
        if let Some(sid) = extract_cookie(cookie_hdr, COOKIE_NAME) {
            app.auth.state.lock().unwrap_or_else(|e| e.into_inner()).sessions.remove(sid);
        }
    }
    if let Some(actor) = actor {
        app.auth.audit("logout", Some(actor), json!({}));
    }
    let clear = app.auth.clear_cookie_header(&req);
    let ct = Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(
        Response::from_string(json!({"logged_out": true}).to_string())
            .with_status_code(200)
            .with_header(ct)
            .with_header(cache)
            .with_header(clear),
    );
}

#[derive(Deserialize)]
struct ChangePasswordReq {
    current_password: String,
    new_password: String,
}

fn handle_change_password(app: &App, mut req: Request, actor: &Actor) {
    if actor.source != "local" {
        respond_json(req, 400, json!({"error": "only local accounts can change passwords here"}));
        return;
    }
    let body: ChangePasswordReq = match read_json_body(&mut req) {
        Ok(v) => v,
        Err((c, m)) => { respond_json(req, c, json!({"error": m})); return; }
    };
    if body.new_password.len() < MIN_PASSWORD_LEN {
        respond_json(req, 400, json!({"error": format!("new password must be at least {MIN_PASSWORD_LEN} characters")}));
        return;
    }
    let current_hash = {
        let state = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
        state.users.iter().find(|u| u.username == actor.username).map(|u| u.password_hash.clone())
    };
    let Some(current_hash) = current_hash else {
        respond_json(req, 404, json!({"error": "local account not found"}));
        return;
    };
    if !verify_password(&body.current_password, &current_hash) {
        app.auth.audit("password_change_failed", Some(actor), json!({"reason": "bad_current_password"}));
        respond_json(req, 401, json!({"error": "current password is incorrect"}));
        return;
    }
    let new_hash = match hash_password(&body.new_password) {
        Ok(h) => h,
        Err(e) => { respond_json(req, 500, json!({"error": e})); return; }
    };
    {
        let mut state = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(u) = state.users.iter_mut().find(|u| u.username == actor.username) {
            u.password_hash = new_hash;
            u.must_change_password = false;
            u.updated_at = now();
        }
        if let Err(e) = save_json_atomic(&app.auth.auth_dir.join("users.json"), &state.users) {
            respond_json(req, 500, json!({"error": e}));
            return;
        }
    }
    app.auth.audit("password_changed", Some(actor), json!({}));
    respond_json(req, 200, json!({"password_changed": true}));
}

fn handle_oidc_login(app: &App, req: Request, query: &str) {
    let Some(oidc) = &app.auth.oidc else {
        respond_json(req, 404, json!({"error": "OIDC is not configured"}));
        return;
    };
    let host = request_header(&req, "Host").unwrap_or("localhost:8081");
    let scheme = request_header(&req, "X-Forwarded-Proto").unwrap_or("http");
    let redirect_uri = oidc.redirect_uri_for(scheme, host);
    let redirect_after = query_param(query, "next")
        .filter(|n| n.starts_with('/') && !n.starts_with("//"))
        .unwrap_or_else(|| "/".into());

    let state_val = random_urlsafe(24);
    let nonce = random_urlsafe(24);
    let code_verifier = random_urlsafe(43);

    let auth_url = match oidc.authorization_url(&redirect_uri, &state_val, &nonce, &code_verifier) {
        Ok(u) => u,
        Err(e) => {
            app.auth.audit("oidc_login_error", None, json!({"error": e}));
            respond_redirect(req, &format!("/?auth_error={}", crate::oidc::percent_encode(&format!("SSO unavailable (use local break-glass): {e}"))));
            return;
        }
    };
    {
        let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
        let ts = now();
        st.oidc_states.retain(|_, v| ts.saturating_sub(v.created_at) <= OIDC_STATE_TTL_SECS);
        st.oidc_states.insert(state_val, PendingOidc { nonce, code_verifier, redirect_uri, redirect_after, created_at: ts });
    }
    respond_redirect(req, &auth_url);
}

fn handle_oidc_callback(app: &App, req: Request, query: &str) {
    let Some(oidc) = &app.auth.oidc else {
        respond_json(req, 404, json!({"error": "OIDC is not configured"}));
        return;
    };
    if let Some(err) = query_param(query, "error") {
        let desc = query_param(query, "error_description").unwrap_or_default();
        app.auth.audit("oidc_callback_error", None, json!({"error": err, "description": desc}));
        respond_redirect(req, &format!("/?auth_error={}", crate::oidc::percent_encode(&format!("SSO refused: {err}"))));
        return;
    }
    let (Some(code), Some(state_val)) = (query_param(query, "code"), query_param(query, "state")) else {
        respond_redirect(req, "/?auth_error=Missing+OIDC+code+or+state");
        return;
    };
    let pending = {
        let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
        st.oidc_states.remove(&state_val)
    };
    let Some(pending) = pending else {
        respond_redirect(req, "/?auth_error=Expired+or+invalid+SSO+state");
        return;
    };
    if now().saturating_sub(pending.created_at) > OIDC_STATE_TTL_SECS {
        respond_redirect(req, "/?auth_error=SSO+login+timed+out");
        return;
    }
    let verified = match oidc.exchange_and_verify(&code, &pending.redirect_uri, &pending.code_verifier, &pending.nonce) {
        Ok(u) => u,
        Err(e) => {
            app.auth.audit("oidc_verify_failed", None, json!({"error": e}));
            respond_redirect(req, &format!("/?auth_error={}", crate::oidc::percent_encode(&format!("SSO verification failed: {e}"))));
            return;
        }
    };
    if verified.roles.is_empty() {
        app.auth.audit("oidc_no_roles", None, json!({"username": verified.username, "groups": verified.groups}));
        respond_redirect(req, "/?auth_error=Your+SSO+account+has+no+mapped+Wainlux+roles");
        return;
    }
    let actor = Actor {
        username: verified.username,
        source: "oidc",
        roles: verified.roles,
        must_change_password: false,
        token_id: None,
    };
    let sid = app.auth.create_session(actor.clone());
    app.auth.audit("login_success", Some(&actor), json!({"method": "oidc", "sub": verified.subject, "groups": verified.groups}));
    let cookie = app.auth.session_cookie_header(&req, &sid, Some(app.auth.config.session_max_secs));
    let loc = Header::from_bytes("Location", pending.redirect_after).unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(Response::empty(302).with_header(loc).with_header(cache).with_header(cookie));
}

#[derive(Deserialize)]
struct DeviceStartReq {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    roles: Option<Vec<Role>>,
}

fn handle_device_start(app: &App, mut req: Request) {
    if !app.auth.enabled() {
        respond_json(req, 400, json!({"error": "authentication is disabled"}));
        return;
    }
    let body: DeviceStartReq = read_json_body(&mut req).unwrap_or(DeviceStartReq { label: None, roles: None });
    let label = body
        .label
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s.len() <= 80)
        .unwrap_or_else(|| "wainlux-client".into());
    let device_code = random_urlsafe(32);
    let user_code = random_user_code();
    let ts = now();
    let expires_at = ts + DEVICE_CODE_TTL_SECS;
    {
        let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
        st.device_codes.retain(|d| d.expires_at > ts);
        if st.device_codes.len() >= 64 {
            st.device_codes.remove(0);
        }
        st.device_codes.push(PendingDevice {
            device_code: device_code.clone(),
            user_code: user_code.clone(),
            label: label.clone(),
            requested_roles: body.roles,
            expires_at,
            approved_token: None,
            approved_user: None,
            approved_roles: None,
            denied: false,
        });
    }
    let host = request_header(&req, "Host").unwrap_or("localhost:8081").to_owned();
    let scheme = request_header(&req, "X-Forwarded-Proto").unwrap_or("http").to_owned();
    respond_json(
        req,
        200,
        json!({
            "device_code": device_code,
            "user_code": user_code,
            "verification_uri": format!("/auth/device?code={user_code}"),
            "verification_uri_complete": format!("{scheme}://{host}/auth/device?code={user_code}"),
            "label": label,
            "expires_in": DEVICE_CODE_TTL_SECS,
            "interval": 2,
        }),
    );
}

#[derive(Deserialize)]
struct DevicePollReq {
    device_code: String,
}

fn handle_device_poll(app: &App, mut req: Request) {
    let body: DevicePollReq = match read_json_body(&mut req) {
        Ok(v) => v,
        Err((c, m)) => { respond_json(req, c, json!({"error": m})); return; }
    };
    let ts = now();
    let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(idx) = st.device_codes.iter().position(|d| ct_eq(d.device_code.as_bytes(), body.device_code.as_bytes())) else {
        respond_json(req, 404, json!({"status": "expired", "error": "unknown or expired device code"}));
        return;
    };
    if st.device_codes[idx].expires_at <= ts {
        st.device_codes.remove(idx);
        respond_json(req, 410, json!({"status": "expired"}));
        return;
    }
    if st.device_codes[idx].denied {
        st.device_codes.remove(idx);
        respond_json(req, 403, json!({"status": "denied"}));
        return;
    }
    if st.device_codes[idx].approved_token.is_some() {
        let entry = st.device_codes.remove(idx);
        respond_json(
            req,
            200,
            json!({
                "status": "approved",
                "token": entry.approved_token,
                "username": entry.approved_user,
                "roles": entry.approved_roles,
            }),
        );
        return;
    }
    respond_json(req, 200, json!({"status": "pending"}));
}

#[derive(Deserialize)]
struct DeviceApproveReq {
    user_code: String,
    approve: bool,
    #[serde(default)]
    roles: Option<Vec<Role>>,
}

fn handle_device_approve(app: &App, mut req: Request, actor: &Actor) {
    if actor.source == "token" {
        respond_json(req, 403, json!({"error": "device login must be approved from an interactive browser session"}));
        return;
    }
    let body: DeviceApproveReq = match read_json_body(&mut req) {
        Ok(v) => v,
        Err((c, m)) => { respond_json(req, c, json!({"error": m})); return; }
    };
    let code_norm = body.user_code.trim().to_ascii_uppercase();
    let ts = now();
    let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(idx) = st.device_codes.iter().position(|d| d.user_code == code_norm && d.expires_at > ts) else {
        respond_json(req, 404, json!({"error": "device code not found or expired"}));
        return;
    };
    if !body.approve {
        st.device_codes[idx].denied = true;
        app.auth.audit("device_denied", Some(actor), json!({"user_code": code_norm}));
        respond_json(req, 200, json!({"status": "denied"}));
        return;
    }
    // Intersect granted roles with the approving actor's own roles so no privilege escalation is possible.
    let desired = body.roles.or_else(|| st.device_codes[idx].requested_roles.clone()).unwrap_or_else(|| actor.roles.clone());
    let granted: Vec<Role> = desired.into_iter().filter(|r| actor.roles.contains(r)).collect();
    if granted.is_empty() {
        respond_json(req, 403, json!({"error": "no requested roles are held by your account"}));
        return;
    }
    let label = format!("CLI: {}", st.device_codes[idx].label);
    let (tok, plaintext) = match app.auth.mint_token_locked(&mut st, &actor.username, &label, granted.clone(), None) {
        Ok(pair) => pair,
        Err(e) => { respond_json(req, 500, json!({"error": e})); return; }
    };
    st.device_codes[idx].approved_token = Some(plaintext);
    st.device_codes[idx].approved_user = Some(actor.username.clone());
    st.device_codes[idx].approved_roles = Some(granted.clone());
    drop(st);
    app.auth.audit("device_approved", Some(actor), json!({"token_id": tok.id, "label": label, "roles": granted}));
    respond_json(req, 200, json!({"status": "approved", "token_id": tok.id, "roles": granted}));
}

fn handle_device_page(app: &App, req: Request, query: &str) {
    let code = query_param(query, "code").unwrap_or_default().to_ascii_uppercase();
    let safe_code: String = code.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(16).collect();
    let oidc_btn = if let Some(oidc) = &app.auth.oidc {
        format!(
            r#"<a class="btn primary" href="/auth/oidc/login?next=%2Fauth%2Fdevice%3Fcode%3D{}">Sign in with {}</a>"#,
            crate::oidc::percent_encode(&safe_code),
            html_escape(&oidc.config.display_name)
        )
    } else {
        String::new()
    };
    let html = format!(r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Approve CLI Login | Wainlux</title>
<style>
body{{font:15px system-ui,sans-serif;max-width:460px;margin:40px auto;padding:0 16px;color:#172633;background:#f8f9fc}}
.card{{background:#fff;border:1px solid #91a3b1;border-radius:8px;padding:20px}}
h1{{font-size:20px;margin:0 0 12px}} label{{display:block;margin:10px 0 4px;font-weight:600}}
input{{width:100%;padding:8px 10px;border:1px solid #91a3b1;border-radius:4px;font-size:15px;box-sizing:border-box}}
.row{{display:flex;gap:10px;margin-top:16px}} .btn{{display:inline-block;padding:10px 16px;border-radius:4px;border:1px solid #8b1e2d;cursor:pointer;text-decoration:none;font-size:14px}}
.primary{{background:#8b1e2d;color:#fff}} .secondary{{background:#fff;color:#172633;border-color:#91a3b1}}
#msg{{margin-top:12px;font-weight:600}} .err{{color:#ac2632}} .ok{{color:#196c53}}
</style></head><body><div class="card"><h1>Approve CLI Login</h1>
<div id="signed-out" hidden><p>Sign in first to approve the CLI session.</p>{oidc_btn}
<form id="login-form"><label>Username</label><input id="u" autocomplete="username" required>
<label>Password</label><input id="p" type="password" autocomplete="current-password" required>
<div class="row"><button class="btn secondary" type="submit">Local Sign In</button></div></form></div>
<div id="signed-in" hidden><p>Signed in as <strong id="who"></strong> (<span id="roles"></span>).</p>
<label>Device Code</label><input id="code" value="{safe_code}" placeholder="ABCD-EFGH">
<div class="row"><button class="btn primary" id="approve" type="button">Approve CLI Login</button><button class="btn secondary" id="deny" type="button">Deny</button></div></div>
<p id="msg"></p></div>
<script>
async function refresh(){{
  const r=await fetch('/api/auth/status',{{cache:'no-store'}});const s=await r.json();
  if(s.authenticated&&s.user){{document.getElementById('signed-out').hidden=true;document.getElementById('signed-in').hidden=false;document.getElementById('who').textContent=s.user.username;document.getElementById('roles').textContent=s.user.roles.join(', ');}}
  else{{document.getElementById('signed-out').hidden=false;document.getElementById('signed-in').hidden=true;}}
}}
document.getElementById('login-form').onsubmit=async e=>{{e.preventDefault();const m=document.getElementById('msg');
  const r=await fetch('/api/auth/login',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{username:document.getElementById('u').value,password:document.getElementById('p').value}})}});
  const d=await r.json();if(!r.ok){{m.className='err';m.textContent=d.error||'Login failed';return;}}m.textContent='';refresh();}};
async function decide(approve){{const m=document.getElementById('msg');
  const r=await fetch('/api/auth/device/approve',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{user_code:document.getElementById('code').value,approve}})}});
  const d=await r.json();if(!r.ok){{m.className='err';m.textContent=d.error||'Failed';return;}}
  m.className='ok';m.textContent=approve?'CLI login approved. You can return to your terminal.':'CLI login denied.';}}
document.getElementById('approve').onclick=()=>decide(true);
document.getElementById('deny').onclick=()=>decide(false);
refresh();
</script></body></html>"#);
    let ct = Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(Response::from_string(html).with_header(ct).with_header(cache));
}

fn handle_list_users(app: &App, req: Request) {
    let st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
    let users: Vec<Value> = st
        .users
        .iter()
        .map(|u| {
            json!({
                "username": u.username,
                "roles": u.roles,
                "disabled": u.disabled,
                "must_change_password": u.must_change_password,
                "created_at": u.created_at,
                "updated_at": u.updated_at,
            })
        })
        .collect();
    respond_json(req, 200, json!({"users": users}));
}

#[derive(Deserialize)]
struct CreateUserReq {
    username: String,
    password: String,
    roles: Vec<Role>,
    #[serde(default)]
    must_change_password: bool,
}

fn handle_create_user(app: &App, mut req: Request, actor: &Actor) {
    let body: CreateUserReq = match read_json_body(&mut req) {
        Ok(v) => v,
        Err((c, m)) => { respond_json(req, c, json!({"error": m})); return; }
    };
    let username = body.username.trim().to_owned();
    if !valid_username(&username) {
        respond_json(req, 400, json!({"error": "invalid username (1..64 ASCII letters, digits, ._@-)" }));
        return;
    }
    if body.password.len() < MIN_PASSWORD_LEN {
        respond_json(req, 400, json!({"error": format!("password must be at least {MIN_PASSWORD_LEN} characters")}));
        return;
    }
    if body.roles.is_empty() {
        respond_json(req, 400, json!({"error": "assign at least one role"}));
        return;
    }
    let hash = match hash_password(&body.password) {
        Ok(h) => h,
        Err(e) => { respond_json(req, 500, json!({"error": e})); return; }
    };
    let ts = now();
    let roles = dedup_roles(body.roles);
    {
        let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.users.iter().any(|u| u.username == username) {
            respond_json(req, 409, json!({"error": "user already exists"}));
            return;
        }
        st.users.push(StoredUser {
            username: username.clone(),
            password_hash: hash,
            roles: roles.clone(),
            disabled: false,
            must_change_password: body.must_change_password,
            created_at: ts,
            updated_at: ts,
        });
        if let Err(e) = save_json_atomic(&app.auth.auth_dir.join("users.json"), &st.users) {
            respond_json(req, 500, json!({"error": e}));
            return;
        }
    }
    app.auth.audit("user_created", Some(actor), json!({"username": username, "roles": roles}));
    respond_json(req, 201, json!({"username": username, "roles": roles}));
}

#[derive(Deserialize)]
struct UpdateUserReq {
    #[serde(default)]
    roles: Option<Vec<Role>>,
    #[serde(default)]
    disabled: Option<bool>,
}

fn handle_update_user(app: &App, mut req: Request, actor: &Actor, target: &str) {
    let body: UpdateUserReq = match read_json_body(&mut req) {
        Ok(v) => v,
        Err((c, m)) => { respond_json(req, c, json!({"error": m})); return; }
    };
    let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(idx) = st.users.iter().position(|u| u.username == target) else {
        respond_json(req, 404, json!({"error": "user not found"}));
        return;
    };
    let new_roles = body.roles.map(dedup_roles).unwrap_or_else(|| st.users[idx].roles.clone());
    let new_disabled = body.disabled.unwrap_or(st.users[idx].disabled);
    if new_roles.is_empty() {
        respond_json(req, 400, json!({"error": "user must keep at least one role"}));
        return;
    }
    let other_active_admins = st
        .users
        .iter()
        .enumerate()
        .filter(|(i, u)| *i != idx && !u.disabled && u.roles.contains(&Role::Admin))
        .count();
    if other_active_admins == 0 && (new_disabled || !new_roles.contains(&Role::Admin)) {
        respond_json(req, 409, json!({"error": "cannot disable or demote the last active local admin"}));
        return;
    }
    st.users[idx].roles = new_roles.clone();
    st.users[idx].disabled = new_disabled;
    st.users[idx].updated_at = now();
    if let Err(e) = save_json_atomic(&app.auth.auth_dir.join("users.json"), &st.users) {
        respond_json(req, 500, json!({"error": e}));
        return;
    }
    drop(st);
    app.auth.audit("user_updated", Some(actor), json!({"username": target, "roles": new_roles, "disabled": new_disabled}));
    respond_json(req, 200, json!({"username": target, "roles": new_roles, "disabled": new_disabled}));
}

fn handle_delete_user(app: &App, req: Request, actor: &Actor, target: &str) {
    let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(idx) = st.users.iter().position(|u| u.username == target) else {
        respond_json(req, 404, json!({"error": "user not found"}));
        return;
    };
    let other_active_admins = st
        .users
        .iter()
        .enumerate()
        .filter(|(i, u)| *i != idx && !u.disabled && u.roles.contains(&Role::Admin))
        .count();
    if other_active_admins == 0 && st.users[idx].roles.contains(&Role::Admin) {
        respond_json(req, 409, json!({"error": "cannot delete the last active local admin"}));
        return;
    }
    st.users.remove(idx);
    st.sessions.retain(|_, s| !(s.actor.source == "local" && s.actor.username == target));
    if let Err(e) = save_json_atomic(&app.auth.auth_dir.join("users.json"), &st.users) {
        respond_json(req, 500, json!({"error": e}));
        return;
    }
    drop(st);
    app.auth.audit("user_deleted", Some(actor), json!({"username": target}));
    respond_json(req, 200, json!({"deleted": target}));
}

#[derive(Deserialize)]
struct ResetPasswordReq {
    new_password: String,
    #[serde(default = "default_true")]
    must_change_password: bool,
}

fn default_true() -> bool { true }

fn handle_reset_password(app: &App, mut req: Request, actor: &Actor, target: &str) {
    let body: ResetPasswordReq = match read_json_body(&mut req) {
        Ok(v) => v,
        Err((c, m)) => { respond_json(req, c, json!({"error": m})); return; }
    };
    if body.new_password.len() < MIN_PASSWORD_LEN {
        respond_json(req, 400, json!({"error": format!("password must be at least {MIN_PASSWORD_LEN} characters")}));
        return;
    }
    let hash = match hash_password(&body.new_password) {
        Ok(h) => h,
        Err(e) => { respond_json(req, 500, json!({"error": e})); return; }
    };
    let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(u) = st.users.iter_mut().find(|u| u.username == target) else {
        respond_json(req, 404, json!({"error": "user not found"}));
        return;
    };
    u.password_hash = hash;
    u.must_change_password = body.must_change_password;
    u.updated_at = now();
    if let Err(e) = save_json_atomic(&app.auth.auth_dir.join("users.json"), &st.users) {
        respond_json(req, 500, json!({"error": e}));
        return;
    }
    drop(st);
    app.auth.audit("password_reset", Some(actor), json!({"username": target}));
    respond_json(req, 200, json!({"reset": target}));
}

fn handle_list_tokens(app: &App, req: Request, owner_filter: Option<&str>) {
    let st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
    let tokens: Vec<Value> = st
        .tokens
        .iter()
        .filter(|t| owner_filter.is_none_or(|o| t.owner == o))
        .map(|t| {
            json!({
                "id": t.id,
                "owner": t.owner,
                "label": t.label,
                "roles": t.roles,
                "created_at": t.created_at,
                "expires_at": t.expires_at,
                "last_used_at": t.last_used_at,
                "revoked": t.revoked,
            })
        })
        .collect();
    respond_json(req, 200, json!({"tokens": tokens}));
}

#[derive(Deserialize)]
struct CreateTokenReq {
    label: String,
    #[serde(default)]
    owner: Option<String>,
    roles: Vec<Role>,
    #[serde(default)]
    expires_in_secs: Option<u64>,
}

fn handle_create_my_token(app: &App, mut req: Request, actor: &Actor) {
    let body: CreateTokenReq = match read_json_body(&mut req) {
        Ok(v) => v,
        Err((c, m)) => { respond_json(req, c, json!({"error": m})); return; }
    };
    let label = body.label.trim();
    if label.is_empty() || label.len() > 80 {
        respond_json(req, 400, json!({"error": "token label must be 1..80 characters"}));
        return;
    }
    let roles: Vec<Role> = dedup_roles(body.roles).into_iter().filter(|r| actor.roles.contains(r)).collect();
    if roles.is_empty() {
        respond_json(req, 403, json!({"error": "personal tokens may only carry roles you hold"}));
        return;
    }
    let expires_at = body.expires_in_secs.map(|s| now().saturating_add(s));
    let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
    let (tok, plaintext) = match app.auth.mint_token_locked(&mut st, &actor.username, label, roles.clone(), expires_at) {
        Ok(pair) => pair,
        Err(e) => { respond_json(req, 500, json!({"error": e})); return; }
    };
    drop(st);
    app.auth.audit("token_created", Some(actor), json!({"token_id": tok.id, "owner": actor.username, "label": label, "roles": roles}));
    respond_json(req, 201, json!({"id": tok.id, "token": plaintext, "owner": tok.owner, "label": tok.label, "roles": tok.roles, "expires_at": tok.expires_at}));
}

fn handle_admin_create_token(app: &App, mut req: Request, actor: &Actor) {
    let body: CreateTokenReq = match read_json_body(&mut req) {
        Ok(v) => v,
        Err((c, m)) => { respond_json(req, c, json!({"error": m})); return; }
    };
    let label = body.label.trim();
    if label.is_empty() || label.len() > 80 {
        respond_json(req, 400, json!({"error": "token label must be 1..80 characters"}));
        return;
    }
    let owner = body.owner.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&actor.username);
    if !valid_username(owner) {
        respond_json(req, 400, json!({"error": "invalid token owner"}));
        return;
    }
    let roles = dedup_roles(body.roles);
    if roles.is_empty() {
        respond_json(req, 400, json!({"error": "assign at least one role"}));
        return;
    }
    let expires_at = body.expires_in_secs.map(|s| now().saturating_add(s));
    let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
    let (tok, plaintext) = match app.auth.mint_token_locked(&mut st, owner, label, roles.clone(), expires_at) {
        Ok(pair) => pair,
        Err(e) => { respond_json(req, 500, json!({"error": e})); return; }
    };
    drop(st);
    app.auth.audit("token_created", Some(actor), json!({"token_id": tok.id, "owner": owner, "label": label, "roles": roles}));
    respond_json(req, 201, json!({"id": tok.id, "token": plaintext, "owner": tok.owner, "label": tok.label, "roles": tok.roles, "expires_at": tok.expires_at}));
}

fn handle_revoke_token(app: &App, req: Request, actor: &Actor, token_id: &str, owner_filter: Option<&str>) {
    let mut st = app.auth.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(tok) = st.tokens.iter_mut().find(|t| t.id == token_id && owner_filter.is_none_or(|o| t.owner == o)) else {
        respond_json(req, 404, json!({"error": "token not found"}));
        return;
    };
    tok.revoked = true;
    if let Err(e) = save_json_atomic(&app.auth.auth_dir.join("tokens.json"), &st.tokens) {
        respond_json(req, 500, json!({"error": e}));
        return;
    }
    drop(st);
    app.auth.audit("token_revoked", Some(actor), json!({"token_id": token_id}));
    respond_json(req, 200, json!({"revoked": token_id}));
}

fn respond_redirect(req: Request, location: &str) {
    let loc = Header::from_bytes("Location", location).unwrap();
    let cache = Header::from_bytes("Cache-Control", "no-store").unwrap();
    let _ = req.respond(Response::empty(302).with_header(loc).with_header(cache));
}

pub fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if k == key { Some(percent_decode(v)) } else { None }
    })
}

fn extract_cookie<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        if k.trim() == name { Some(v.trim()) } else { None }
    })
}

fn valid_username(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@'))
}

fn dedup_roles(roles: Vec<Role>) -> Vec<Role> {
    let mut out = Vec::new();
    for r in roles {
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

fn pi_argon2() -> Argon2<'static> {
    let params = Params::new(16_384, 2, 1, None).expect("valid Argon2id params");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

pub fn hash_password(password: &str) -> Result<String, String> {
    let mut salt_bytes = [0u8; 16];
    getrandom::getrandom(&mut salt_bytes).map_err(|e| format!("CSPRNG failed: {e}"))?;
    let salt = SaltString::encode_b64(&salt_bytes).map_err(|e| format!("salt encode: {e}"))?;
    pi_argon2()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| format!("Argon2id hash failed: {e}"))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else { return false };
    pi_argon2().verify_password(password.as_bytes(), &parsed).is_ok()
}

fn load_or_create_hmac_key(path: &Path) -> Result<[u8; 32], String> {
    if let Ok(bytes) = std::fs::read(path) {
        if bytes.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }
    }
    let mut key = [0u8; 32];
    getrandom::getrandom(&mut key).map_err(|e| format!("CSPRNG failed: {e}"))?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, key).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    Ok(key)
}

fn load_json_vec<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))
}

fn save_json_atomic<T: Serialize>(path: &Path, data: &T) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    let raw = serde_json::to_string_pretty(data).map_err(|e| format!("serialize: {e}"))?;
    std::fs::write(&tmp, raw).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
}

fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&Sha256::digest(data))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn random_hex(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    getrandom::getrandom(&mut buf).expect("CSPRNG");
    hex_encode(&buf)
}

fn random_urlsafe(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    getrandom::getrandom(&mut buf).expect("CSPRNG");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

fn random_user_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut buf = [0u8; 8];
    getrandom::getrandom(&mut buf).expect("CSPRNG");
    let chars: Vec<char> = buf.iter().map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char).collect();
    format!("{}{}", chars[..4].iter().collect::<String>(), format!("-{}", chars[4..].iter().collect::<String>()))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}
