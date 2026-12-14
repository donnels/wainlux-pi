//! End-to-end authentication, RBAC, device-code CLI login, scoped upload QR,
//! and OIDC/PKCE/RS256 JWKS integration tests (ADR-038).

use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn start_auth_server(stop_any_user: bool, oidc: Option<app::oidc::OidcConfig>) -> (SocketAddr, std::path::PathBuf) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let data = std::env::temp_dir().join(format!("laser-auth-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    let cfg = app::Config {
        listen: "127.0.0.1:0".into(),
        data_dir: data.to_string_lossy().into(),
        driver: "sim".into(),
        port_path: String::new(),
        materials_path: concat!(env!("CARGO_MANIFEST_DIR"), "/../materials.toml").into(),
        templates_path: concat!(env!("CARGO_MANIFEST_DIR"), "/../use-cases").into(),
        test_catalog_path: concat!(env!("CARGO_MANIFEST_DIR"), "/../tests.toml").into(),
        jigs_path: concat!(env!("CARGO_MANIFEST_DIR"), "/../jigs").into(),
        audio_analyzer_url: None,
        audio_analyzer_token: None,
        debug: true,
        run_trace_max_bytes: 4 * 1024 * 1024,
        hat_audio_input: false,
        hat_audio_output: false,
        hat_recording_max_seconds: 3600,
        hat_recording_sync_cue: true,
        ups_health_url: None,
        hat_display: false,
        hat_display_url: None,
        hat_display_off_secs: 300,
        log_retention_days: 90,
        auth: app::auth::AuthConfig {
            enabled: true,
            stop_any_user,
            bootstrap_admin_user: "admin".into(),
            bootstrap_admin_password: Some("AdminPass123!".into()),
            session_idle_secs: 3600,
            session_max_secs: 7200,
            cookie_secure: false,
            oidc,
        },
    };
    let addr = app::serve(cfg).unwrap();
    (addr, data)
}

fn req_json(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<Value>,
    cookie: Option<&str>,
    bearer: Option<&str>,
) -> (u16, Value, Option<String>) {
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(5)).build();
    let mut req = agent.request(method, &format!("http://{addr}{path}"));
    if let Some(c) = cookie {
        req = req.set("Cookie", c);
    }
    if let Some(b) = bearer {
        req = req.set("Authorization", &format!("Bearer {b}"));
    }
    let resp = match body {
        Some(b) => req.set("Content-Type", "application/json").send_string(&b.to_string()),
        None => req.call(),
    };
    let (status, set_cookie, text) = match resp {
        Ok(r) => {
            let status = r.status();
            let sc = r.header("Set-Cookie").map(|v| v.split(';').next().unwrap_or(v).to_owned());
            (status, sc, r.into_string().unwrap_or_default())
        }
        Err(ureq::Error::Status(status, r)) => {
            let sc = r.header("Set-Cookie").map(|v| v.split(';').next().unwrap_or(v).to_owned());
            (status, sc, r.into_string().unwrap_or_default())
        }
        Err(e) => panic!("HTTP error on {method} {path}: {e}"),
    };
    let val = serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}));
    (status, val, set_cookie)
}

fn login(addr: SocketAddr, user: &str, pass: &str) -> String {
    let (code, body, cookie) = req_json(addr, "POST", "/api/auth/login", Some(json!({"username": user, "password": pass})), None, None);
    assert_eq!(code, 200, "login failed for {user}: {body}");
    cookie.expect("session cookie")
}

#[test]
fn standalone_rbac_all_seven_roles_and_password_change() {
    let (addr, data) = start_auth_server(true, None);

    // Public auth status works without auth; protected API fails closed with 401.
    let (code, status, _) = req_json(addr, "GET", "/api/auth/status", None, None, None);
    assert_eq!(code, 200);
    assert_eq!(status["enabled"], true);
    assert_eq!(status["authenticated"], false);
    assert_eq!(req_json(addr, "GET", "/api/state", None, None, None).0, 401);
    assert_eq!(req_json(addr, "POST", "/api/stop", None, None, None).0, 401);

    // Bootstrap admin signs in and creates users across all roles.
    let admin_cookie = login(addr, "admin", "AdminPass123!");
    for (u, roles, must_change) in [
        ("viewer", vec!["status"], false),
        ("auditor", vec!["status_secrets"], false),
        ("submitter", vec!["job_submit"], false),
        ("editor", vec!["job_edit"], false),
        ("op1", vec!["operator"], false),
        ("admin_only", vec!["admin"], false),
        ("first_login", vec!["status"], true),
    ] {
        let (c, b, _) = req_json(
            addr,
            "POST",
            "/api/auth/users",
            Some(json!({"username": u, "password": "Password123!", "roles": roles, "must_change_password": must_change})),
            Some(&admin_cookie),
            None,
        );
        assert_eq!(c, 201, "create {u}: {b}");
    }

    // Cannot delete last admin? (We created admin_only, so deleting admin_only works, then deleting admin fails with 409.)
    assert_eq!(req_json(addr, "DELETE", "/api/auth/users/admin_only", None, Some(&admin_cookie), None).0, 200);
    assert_eq!(req_json(addr, "DELETE", "/api/auth/users/admin", None, Some(&admin_cookie), None).0, 409);

    // Recreate admin_only to verify admin cannot fire laser without operator role.
    assert_eq!(
        req_json(addr, "POST", "/api/auth/users", Some(json!({"username": "admin_only", "password": "Password123!", "roles": ["admin"]})), Some(&admin_cookie), None).0,
        201
    );
    let admin_only_cookie = login(addr, "admin_only", "Password123!");
    assert_eq!(req_json(addr, "GET", "/api/auth/users", None, Some(&admin_only_cookie), None).0, 200);
    assert_eq!(req_json(addr, "POST", "/api/plan", Some(json!({"step": "talk"})), Some(&admin_only_cookie), None).0, 403);

    // Forced password change blocks API until password changed.
    let first_cookie = login(addr, "first_login", "Password123!");
    assert_eq!(req_json(addr, "GET", "/api/state", None, Some(&first_cookie), None).0, 403);
    assert_eq!(
        req_json(addr, "POST", "/api/auth/password", Some(json!({"current_password": "Password123!", "new_password": "NewPassword456!"})), Some(&first_cookie), None).0,
        200
    );
    assert_eq!(req_json(addr, "GET", "/api/state", None, Some(&first_cookie), None).0, 200);

    // status-only: redacted /api/state, denied /api/log, allowed /api/stop when AUTH_STOP_ANY_USER=true.
    let viewer_cookie = login(addr, "viewer", "Password123!");
    let (c, st, _) = req_json(addr, "GET", "/api/state", None, Some(&viewer_cookie), None);
    assert_eq!(c, 200);
    assert_eq!(st["redacted"], true);
    assert_eq!(req_json(addr, "GET", "/api/log", None, Some(&viewer_cookie), None).0, 403);
    assert_eq!(req_json(addr, "POST", "/api/stop", None, Some(&viewer_cookie), None).0, 200);

    // status_secrets: full unredacted state + log, denied mutations.
    let auditor_cookie = login(addr, "auditor", "Password123!");
    let (c, st, _) = req_json(addr, "GET", "/api/state", None, Some(&auditor_cookie), None);
    assert_eq!(c, 200);
    assert!(st.get("redacted").is_none());
    assert_eq!(req_json(addr, "GET", "/api/log", None, Some(&auditor_cookie), None).0, 200);
    assert_eq!(req_json(addr, "POST", "/api/plan", Some(json!({"step": "talk"})), Some(&auditor_cookie), None).0, 403);

    // job_submit vs job_edit boundaries.
    let submitter_cookie = login(addr, "submitter", "Password123!");
    assert_eq!(req_json(addr, "DELETE", "/api/jobs/review", None, Some(&submitter_cookie), None).0, 403);
    let editor_cookie = login(addr, "editor", "Password123!");
    assert_eq!(req_json(addr, "DELETE", "/api/jobs/review", None, Some(&editor_cookie), None).0, 200);
    assert_eq!(req_json(addr, "POST", "/api/plan", Some(json!({"step": "talk"})), Some(&editor_cookie), None).0, 403);

    // operator can plan/run/verdict and runs.jsonl records actor attribution; denied admin endpoints.
    let op_cookie = login(addr, "op1", "Password123!");
    assert_eq!(req_json(addr, "GET", "/api/auth/users", None, Some(&op_cookie), None).0, 403);
    let (c, planned, _) = req_json(addr, "POST", "/api/plan", Some(json!({"step": "talk"})), Some(&op_cookie), None);
    assert_eq!(c, 200, "plan: {planned}");
    let attempt_id = planned["id"].as_str().unwrap().to_owned();
    assert_eq!(req_json(addr, "POST", "/api/run", Some(json!({"attempt_id": attempt_id})), Some(&op_cookie), None).0, 202);
    // Wait briefly for sim run to finish.
    for _ in 0..40 {
        let (_, st, _) = req_json(addr, "GET", "/api/state", None, Some(&op_cookie), None);
        if st["running"] == false && !st["outcome"].is_null() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(req_json(addr, "POST", "/api/verdict", Some(json!({"id": attempt_id, "status": "ok"})), Some(&op_cookie), None).0, 200);
    let runs_log = std::fs::read_to_string(data.join("runs.jsonl")).unwrap();
    assert!(runs_log.contains("\"user\":\"op1\""), "actor missing in runs.jsonl: {runs_log}");

    // Service token with service_drain role.
    let (c, tok_resp, _) = req_json(
        addr,
        "POST",
        "/api/auth/tokens",
        Some(json!({"owner": "spare", "label": "spare-drain", "roles": ["service_drain"]})),
        Some(&admin_cookie),
        None,
    );
    assert_eq!(c, 201);
    let spare_tok = tok_resp["token"].as_str().unwrap();
    assert_eq!(req_json(addr, "POST", "/api/stop", None, None, Some(spare_tok)).0, 200);
    assert_eq!(req_json(addr, "POST", "/api/plan", Some(json!({"step": "talk"})), None, Some(spare_tok)).0, 403);

    let _ = std::fs::remove_dir_all(data);
}

#[test]
fn stop_policy_can_be_restricted_and_device_login_works_end_to_end() {
    let (addr, data) = start_auth_server(false, None);
    let admin_cookie = login(addr, "admin", "AdminPass123!");

    // Create status-only user and verify STOP is denied when AUTH_STOP_ANY_USER=false.
    assert_eq!(
        req_json(addr, "POST", "/api/auth/users", Some(json!({"username": "viewer", "password": "Password123!", "roles": ["status"]})), Some(&admin_cookie), None).0,
        201
    );
    let viewer_cookie = login(addr, "viewer", "Password123!");
    assert_eq!(req_json(addr, "POST", "/api/stop", None, Some(&viewer_cookie), None).0, 403);
    // Admin also holds operator from bootstrap, so STOP succeeds.
    assert_eq!(req_json(addr, "POST", "/api/stop", None, Some(&admin_cookie), None).0, 200);

    // Interactive CLI device-code login flow (az login style).
    let (c, start, _) = req_json(addr, "POST", "/api/auth/device/start", Some(json!({"label": "deck-cli"})), None, None);
    assert_eq!(c, 200);
    let device_code = start["device_code"].as_str().unwrap().to_owned();
    let user_code = start["user_code"].as_str().unwrap().to_owned();

    // Pending before approval.
    let (c, poll1, _) = req_json(addr, "POST", "/api/auth/device/poll", Some(json!({"device_code": device_code})), None, None);
    assert_eq!(c, 200);
    assert_eq!(poll1["status"], "pending");

    // Viewer tries to approve with escalated `admin` role -> intersected with viewer's roles -> rejected (403).
    assert_eq!(
        req_json(addr, "POST", "/api/auth/device/approve", Some(json!({"user_code": user_code, "approve": true, "roles": ["admin"]})), Some(&viewer_cookie), None).0,
        403
    );

    // Admin approves with job_submit role -> CLI poll receives token ONCE.
    let (c, app_resp, _) = req_json(
        addr,
        "POST",
        "/api/auth/device/approve",
        Some(json!({"user_code": user_code, "approve": true, "roles": ["job_submit"]})),
        Some(&admin_cookie),
        None,
    );
    assert_eq!(c, 200, "approve: {app_resp}");
    let token_id = app_resp["token_id"].as_str().unwrap().to_owned();

    let (c, poll2, _) = req_json(addr, "POST", "/api/auth/device/poll", Some(json!({"device_code": device_code})), None, None);
    assert_eq!(c, 200);
    assert_eq!(poll2["status"], "approved");
    let cli_token = poll2["token"].as_str().unwrap().to_owned();

    // Second poll fails (token handed out once only).
    assert_eq!(req_json(addr, "POST", "/api/auth/device/poll", Some(json!({"device_code": device_code})), None, None).0, 404);

    // CLI bearer token works on /api/auth/me and /api/templates, denied on /api/auth/users.
    let (c, me, _) = req_json(addr, "GET", "/api/auth/me", None, None, Some(&cli_token));
    assert_eq!(c, 200);
    assert_eq!(me["user"]["username"], "admin");
    assert_eq!(me["user"]["roles"], json!(["job_submit"]));
    assert_eq!(req_json(addr, "GET", "/api/auth/users", None, None, Some(&cli_token)).0, 403);

    // Revoking the personal token invalidates it immediately.
    assert_eq!(req_json(addr, "DELETE", &format!("/api/auth/my-tokens/{token_id}"), None, Some(&admin_cookie), None).0, 200);
    assert_eq!(req_json(addr, "GET", "/api/auth/me", None, None, Some(&cli_token)).0, 401);

    let _ = std::fs::remove_dir_all(data);
}

#[test]
fn oidc_pkce_rs256_and_local_break_glass_coexist() {
    use rsa::pkcs1v15::SigningKey;
    use rsa::signature::{RandomizedSigner, SignatureEncoding};
    use rsa::traits::PublicKeyParts;
    use rsa::RsaPrivateKey;
    use sha2::Sha256;

    // Generate a real 2048-bit RSA keypair for our mock OIDC IdP.
    let mut rng = rand::thread_rng();
    let priv_key = RsaPrivateKey::new(&mut rng, 2048).unwrap();
    let pub_key = priv_key.to_public_key();
    let n_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pub_key.n().to_bytes_be());
    let e_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pub_key.e().to_bytes_be());

    let idp_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let idp_addr = idp_server.server_addr().to_ip().unwrap();
    let issuer = format!("http://{idp_addr}");
    let issuer_bg = issuer.clone();

    let expected_nonce = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let expected_nonce_bg = expected_nonce.clone();
    let expected_challenge = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let expected_challenge_bg = expected_challenge.clone();

    let _idp_thread = std::thread::spawn(move || {
        let signing_key = SigningKey::<Sha256>::new(priv_key);
        for _ in 0..10 {
            let Ok(Some(mut req)) = idp_server.recv_timeout(Duration::from_secs(5)) else { break };
            let url = req.url().to_owned();
            if url == "/.well-known/openid-configuration" {
                let doc = json!({
                    "issuer": issuer_bg,
                    "authorization_endpoint": format!("{issuer_bg}/authorize"),
                    "token_endpoint": format!("{issuer_bg}/token"),
                    "jwks_uri": format!("{issuer_bg}/jwks.json"),
                });
                let _ = req.respond(tiny_http::Response::from_string(doc.to_string()).with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap()));
            } else if url == "/jwks.json" {
                let jwks = json!({"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256", "n": n_b64, "e": e_b64}]});
                let _ = req.respond(tiny_http::Response::from_string(jwks.to_string()).with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap()));
            } else if url == "/token" {
                let mut body = String::new();
                let _ = std::io::Read::read_to_string(req.as_reader(), &mut body);
                let verifier = app::auth::query_param(&body, "code_verifier").unwrap_or_default();
                assert_eq!(app::oidc::pkce_s256(&verifier), *expected_challenge_bg.lock().unwrap(), "PKCE S256 mismatch");
                let nonce = expected_nonce_bg.lock().unwrap().clone();
                let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 600;
                let hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","kid":"k1","typ":"JWT"}"#);
                let claims = json!({
                    "iss": issuer_bg,
                    "sub": "authentik-user-42",
                    "aud": "wainlux-test-client",
                    "exp": exp,
                    "nonce": nonce,
                    "preferred_username": "sean",
                    "groups": ["wainlux-operator"]
                });
                let pay = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
                let signing_input = format!("{hdr}.{pay}");
                let mut rng2 = rand::thread_rng();
                let sig = signing_key.sign_with_rng(&mut rng2, signing_input.as_bytes());
                let sig_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig.to_bytes());
                let id_token = format!("{signing_input}.{sig_b64}");
                let resp = json!({"access_token": "acc-1", "token_type": "Bearer", "id_token": id_token});
                let _ = req.respond(tiny_http::Response::from_string(resp.to_string()).with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap()));
            }
        }
    });

    let mut role_map = HashMap::new();
    role_map.insert("wainlux-operator".into(), vec![app::auth::Role::Operator, app::auth::Role::Status]);
    let oidc_cfg = app::oidc::OidcConfig {
        issuer_url: issuer,
        client_id: "wainlux-test-client".into(),
        client_secret: Some("test-secret".into()),
        redirect_uri: None,
        scopes: "openid profile groups".into(),
        role_claim: "groups".into(),
        role_map,
        display_name: "Authentik".into(),
    };
    let (addr, data) = start_auth_server(true, Some(oidc_cfg));

    // 1. OIDC login redirect carries state, nonce, and PKCE S256 challenge.
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(5)).build();
    let r1 = agent.get(&format!("http://{addr}/auth/oidc/login")).call().unwrap();
    assert_eq!(r1.status(), 302);
    let loc = r1.header("Location").unwrap();
    let query = loc.split_once('?').unwrap().1;
    let state = app::auth::query_param(query, "state").unwrap();
    *expected_nonce.lock().unwrap() = app::auth::query_param(query, "nonce").unwrap();
    *expected_challenge.lock().unwrap() = app::auth::query_param(query, "code_challenge").unwrap();

    // 2. Callback exchanges code, validates RS256 JWKS signature, sets session cookie.
    let r2 = agent.get(&format!("http://{addr}/auth/oidc/callback?code=authcode-99&state={state}")).call().unwrap();
    assert_eq!(r2.status(), 302);
    assert_eq!(r2.header("Location"), Some("/"));
    let sso_cookie = r2.header("Set-Cookie").unwrap().split(';').next().unwrap().to_owned();

    let (c, me, _) = req_json(addr, "GET", "/api/auth/me", None, Some(&sso_cookie), None);
    assert_eq!(c, 200);
    assert_eq!(me["user"]["username"], "sean");
    assert_eq!(me["user"]["source"], "oidc");
    assert_eq!(me["user"]["roles"], json!(["operator", "status"]));

    // 3. Local break-glass admin still works simultaneously alongside SSO.
    let local_cookie = login(addr, "admin", "AdminPass123!");
    let (c, local_me, _) = req_json(addr, "GET", "/api/auth/me", None, Some(&local_cookie), None);
    assert_eq!(c, 200);
    assert_eq!(local_me["user"]["source"], "local");

    let _ = std::fs::remove_dir_all(data);
}

#[test]
fn phone_upload_qr_hmac_token_flow() {
    let (addr, data) = start_auth_server(true, None);
    let attempt_id = "20261211-120000-001";
    let recording_id = "261211";

    // Seed a completed real attempt + sync_marker in runs.jsonl.
    let log_path = data.join("runs.jsonl");
    let lines = format!(
        "{}\n{}\n",
        json!({"event": "sync_marker", "attempt_id": attempt_id, "recording_id": recording_id, "at": 1}),
        json!({"event": "ran", "attempt": {"id": attempt_id, "mode": "real"}, "at": 2}),
    );
    std::fs::write(&log_path, lines).unwrap();

    // Mint an upload token using the same HMAC key persisted in DATA_DIR/auth/hmac.key.
    let mgr = app::auth::AuthManager::init(
        data.to_str().unwrap(),
        app::auth::AuthConfig {
            enabled: true,
            stop_any_user: true,
            bootstrap_admin_user: "admin".into(),
            bootstrap_admin_password: Some("AdminPass123!".into()),
            session_idle_secs: 3600,
            session_max_secs: 7200,
            cookie_secure: false,
            oidc: None,
        },
    )
    .unwrap();
    let valid_token = mgr.mint_upload_token(attempt_id);
    let other_attempt_token = mgr.mint_upload_token("20261211-120000-002");

    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).build();

    // 1. Unauthenticated phone GET without token -> 401.
    let err = agent.get(&format!("http://{addr}/audio-upload/{attempt_id}")).call().unwrap_err();
    assert_eq!(err.into_response().unwrap().status(), 401);

    // 2. Tampered token or token scoped to another attempt -> 401.
    let err = agent.get(&format!("http://{addr}/audio-upload/{attempt_id}?token=bad.sig")).call().unwrap_err();
    assert_eq!(err.into_response().unwrap().status(), 401);
    let err = agent.get(&format!("http://{addr}/audio-upload/{attempt_id}?token={other_attempt_token}")).call().unwrap_err();
    assert_eq!(err.into_response().unwrap().status(), 401);

    // 3. Valid HMAC upload token -> 200 HTML embedding uploadToken without any session cookie!
    let resp = agent.get(&format!("http://{addr}/audio-upload/{attempt_id}?token={valid_token}")).call().unwrap();
    assert_eq!(resp.status(), 200);
    let html = resp.into_string().unwrap();
    assert!(html.contains(&valid_token), "upload page must embed the scoped upload token");

    // 4. POST /api/audio-analyses with wrong/missing X-Upload-Token -> 401.
    let err = agent
        .post(&format!("http://{addr}/api/audio-analyses"))
        .set("Content-Type", "audio/wav")
        .set("X-Attempt-ID", attempt_id)
        .set("X-Upload-Token", &other_attempt_token)
        .send_bytes(b"RIFF")
        .unwrap_err();
    assert_eq!(err.into_response().unwrap().status(), 401);

    // 5. POST /api/audio-analyses with valid X-Upload-Token passes auth (reaches analyzer check -> 503).
    let err = agent
        .post(&format!("http://{addr}/api/audio-analyses"))
        .set("Content-Type", "audio/wav")
        .set("X-Attempt-ID", attempt_id)
        .set("X-Upload-Token", &valid_token)
        .send_bytes(b"RIFF")
        .unwrap_err();
    assert_eq!(err.into_response().unwrap().status(), 503);

    // 6. Operator can fetch QR SVG (200); status-only user cannot (403).
    let admin_cookie = login(addr, "admin", "AdminPass123!");
    let (c, _, _) = req_json(addr, "POST", "/api/auth/users", Some(json!({"username": "op1", "password": "OpPassword1!", "roles": ["operator"]})), Some(&admin_cookie), None);
    assert_eq!(c, 201);
    let (c, _, _) = req_json(addr, "POST", "/api/auth/users", Some(json!({"username": "st1", "password": "StPassword1!", "roles": ["status"]})), Some(&admin_cookie), None);
    assert_eq!(c, 201);
    let op_cookie = login(addr, "op1", "OpPassword1!");
    let st_cookie = login(addr, "st1", "StPassword1!");

    let qr_resp = agent.get(&format!("http://{addr}/api/audio-analyses/{attempt_id}/upload-qr.svg")).set("Cookie", &op_cookie).call().unwrap();
    assert_eq!(qr_resp.status(), 200);
    let qr_err = agent.get(&format!("http://{addr}/api/audio-analyses/{attempt_id}/upload-qr.svg")).set("Cookie", &st_cookie).call().unwrap_err();
    assert_eq!(qr_err.into_response().unwrap().status(), 403);

    let _ = std::fs::remove_dir_all(data);
}
