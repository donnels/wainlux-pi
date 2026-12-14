//! OIDC / Authentik Authorization Code + PKCE (S256) client with pure-Rust JWKS verification (RS256 & ES256).
//! All outbound calls use bounded 5-second timeouts so OIDC outages never block local break-glass sign-in or active burns.

use crate::auth::Role;
use crate::now;
use base64::Engine;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

const OIDC_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVERY_TTL_SECS: u64 = 3600;
const JWKS_REFRESH_COOLDOWN_SECS: u64 = 30;
const CLOCK_SKEW_SECS: u64 = 60;

#[derive(Clone, Debug)]
pub struct OidcConfig {
    pub issuer_url: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub redirect_uri: Option<String>,
    pub scopes: String,
    pub role_claim: String,
    pub role_map: HashMap<String, Vec<Role>>,
    pub display_name: String,
}

impl OidcConfig {
    pub fn from_env() -> Option<Self> {
        let issuer_url = std::env::var("OIDC_ISSUER_URL").ok()?.trim().trim_end_matches('/').to_owned();
        if issuer_url.is_empty() {
            return None;
        }
        let client_id = std::env::var("OIDC_CLIENT_ID").ok()?.trim().to_owned();
        if client_id.is_empty() {
            return None;
        }
        let client_secret = std::env::var("OIDC_CLIENT_SECRET").ok().filter(|v| !v.trim().is_empty());
        let redirect_uri = std::env::var("OIDC_REDIRECT_URI").ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        let scopes = std::env::var("OIDC_SCOPES")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "openid profile email groups".into());
        let role_claim = std::env::var("OIDC_ROLE_CLAIM")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "groups".into());
        let display_name = std::env::var("OIDC_DISPLAY_NAME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "SSO".into());
        let role_map_raw = std::env::var("OIDC_ROLE_MAP").unwrap_or_default();
        let role_map = parse_role_map(&role_map_raw);
        Some(Self {
            issuer_url,
            client_id,
            client_secret,
            redirect_uri,
            scopes,
            role_claim,
            role_map,
            display_name,
        })
    }
}

/// Parses `OIDC_ROLE_MAP` from either JSON (`{"group":["operator","status"]}`) or
/// semicolon-separated pairs (`group=operator,status;admins=admin,operator`).
pub fn parse_role_map(raw: &str) -> HashMap<String, Vec<Role>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return default_role_map();
    }
    let mut map = HashMap::new();
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            for (group, val) in obj {
                let mut roles = Vec::new();
                if let Some(arr) = val.as_array() {
                    for item in arr {
                        if let Some(role) = item.as_str().and_then(Role::parse) {
                            if !roles.contains(&role) {
                                roles.push(role);
                            }
                        }
                    }
                } else if let Some(s) = val.as_str() {
                    for part in s.split(',') {
                        if let Some(role) = Role::parse(part.trim()) {
                            if !roles.contains(&role) {
                                roles.push(role);
                            }
                        }
                    }
                }
                if !roles.is_empty() {
                    map.insert(group.to_ascii_lowercase(), roles);
                }
            }
            return map;
        }
    }
    for entry in trimmed.split(';') {
        let Some((group, rhs)) = entry.split_once('=') else { continue };
        let group = group.trim().to_ascii_lowercase();
        if group.is_empty() {
            continue;
        }
        let mut roles = Vec::new();
        for part in rhs.split(',') {
            if let Some(role) = Role::parse(part.trim()) {
                if !roles.contains(&role) {
                    roles.push(role);
                }
            }
        }
        if !roles.is_empty() {
            map.insert(group, roles);
        }
    }
    map
}

fn default_role_map() -> HashMap<String, Vec<Role>> {
    let mut map = HashMap::new();
    map.insert("wainlux-admin".into(), vec![Role::Admin, Role::Status]);
    map.insert("wainlux-operator".into(), vec![Role::Operator, Role::Status]);
    map.insert("wainlux-job-edit".into(), vec![Role::JobEdit, Role::Status]);
    map.insert("wainlux-job-submit".into(), vec![Role::JobSubmit]);
    map.insert("wainlux-status-secrets".into(), vec![Role::StatusSecrets, Role::Status]);
    map.insert("wainlux-status".into(), vec![Role::Status]);
    map
}

#[derive(Clone, Debug, Deserialize)]
struct DiscoveryDoc {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct JwksDoc {
    keys: Vec<Jwk>,
}

#[derive(Clone, Debug, Deserialize)]
struct Jwk {
    kty: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default, rename = "use")]
    key_use: Option<String>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
    #[serde(default)]
    crv: Option<String>,
    #[serde(default)]
    x: Option<String>,
    #[serde(default)]
    y: Option<String>,
}

#[derive(Default)]
struct OidcCache {
    discovery: Option<(DiscoveryDoc, u64)>,
    jwks: Option<(JwksDoc, u64)>,
}

pub struct OidcClient {
    pub config: OidcConfig,
    cache: Mutex<OidcCache>,
}

#[derive(Clone, Debug)]
pub struct VerifiedOidcUser {
    pub username: String,
    pub subject: String,
    pub roles: Vec<Role>,
    pub groups: Vec<String>,
}

impl OidcClient {
    pub fn new(config: OidcConfig) -> Self {
        Self { config, cache: Mutex::new(OidcCache::default()) }
    }

    fn agent() -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout_connect(OIDC_TIMEOUT)
            .timeout_read(OIDC_TIMEOUT)
            .redirects(2)
            .build()
    }

    fn discovery(&self) -> Result<DiscoveryDoc, String> {
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((doc, fetched)) = &cache.discovery {
                if now().saturating_sub(*fetched) < DISCOVERY_TTL_SECS {
                    return Ok(doc.clone());
                }
            }
        }
        let url = format!("{}/.well-known/openid-configuration", self.config.issuer_url.trim_end_matches('/'));
        let resp = Self::agent()
            .get(&url)
            .call()
            .map_err(|e| format!("OIDC discovery failed ({url}): {e}"))?;
        let doc: DiscoveryDoc = resp.into_json().map_err(|e| format!("invalid OIDC discovery JSON: {e}"))?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.discovery = Some((doc.clone(), now()));
        Ok(doc)
    }

    fn jwks(&self, uri: &str, force_refresh: bool) -> Result<JwksDoc, String> {
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((doc, fetched)) = &cache.jwks {
                let age = now().saturating_sub(*fetched);
                if (!force_refresh && age < DISCOVERY_TTL_SECS) || (force_refresh && age < JWKS_REFRESH_COOLDOWN_SECS) {
                    return Ok(doc.clone());
                }
            }
        }
        let resp = Self::agent()
            .get(uri)
            .call()
            .map_err(|e| format!("OIDC JWKS fetch failed: {e}"))?;
        let doc: JwksDoc = resp.into_json().map_err(|e| format!("invalid OIDC JWKS JSON: {e}"))?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.jwks = Some((doc.clone(), now()));
        Ok(doc)
    }

    pub fn redirect_uri_for(&self, scheme: &str, host: &str) -> String {
        if let Some(uri) = &self.config.redirect_uri {
            return uri.clone();
        }
        format!("{scheme}://{host}/auth/oidc/callback")
    }

    pub fn authorization_url(&self, redirect_uri: &str, state: &str, nonce: &str, code_verifier: &str) -> Result<String, String> {
        let disc = self.discovery()?;
        let challenge = pkce_s256(code_verifier);
        let sep = if disc.authorization_endpoint.contains('?') { '&' } else { '?' };
        Ok(format!(
            "{}{sep}response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&nonce={}&code_challenge={}&code_challenge_method=S256",
            disc.authorization_endpoint,
            percent_encode(&self.config.client_id),
            percent_encode(redirect_uri),
            percent_encode(&self.config.scopes),
            percent_encode(state),
            percent_encode(nonce),
            percent_encode(&challenge),
        ))
    }

    pub fn exchange_and_verify(&self, code: &str, redirect_uri: &str, code_verifier: &str, expected_nonce: &str) -> Result<VerifiedOidcUser, String> {
        let disc = self.discovery()?;
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", &self.config.client_id),
            ("code_verifier", code_verifier),
        ];
        if let Some(secret) = self.config.client_secret.as_deref() {
            form.push(("client_secret", secret));
        }
        let resp = Self::agent()
            .post(&disc.token_endpoint)
            .send_form(&form)
            .map_err(|e| format!("OIDC token exchange failed: {e}"))?;
        let token_body: Value = resp.into_json().map_err(|e| format!("invalid OIDC token response: {e}"))?;
        let id_token = token_body["id_token"]
            .as_str()
            .ok_or("OIDC token response did not include an id_token")?;
        let claims = self.verify_id_token(&disc, id_token, expected_nonce)?;

        let subject = claims["sub"].as_str().ok_or("OIDC ID token missing sub")?.to_owned();
        let mut groups = extract_groups(&claims, &self.config.role_claim);
        let mut username = extract_username(&claims);

        if groups.is_empty() || username.is_none() {
            if let (Some(userinfo_url), Some(access_token)) = (disc.userinfo_endpoint.as_deref(), token_body["access_token"].as_str()) {
                if let Ok(resp) = Self::agent().get(userinfo_url).set("Authorization", &format!("Bearer {access_token}")).call() {
                    if let Ok(info) = resp.into_json::<Value>() {
                        if groups.is_empty() {
                            groups = extract_groups(&info, &self.config.role_claim);
                        }
                        if username.is_none() {
                            username = extract_username(&info);
                        }
                    }
                }
            }
        }

        let username = username.unwrap_or_else(|| subject.clone());
        let roles = self.map_groups(&groups);
        Ok(VerifiedOidcUser { username, subject, roles, groups })
    }

    fn map_groups(&self, groups: &[String]) -> Vec<Role> {
        let mut roles = Vec::new();
        for g in groups {
            if let Some(mapped) = self.config.role_map.get(&g.to_ascii_lowercase()) {
                for r in mapped {
                    if !roles.contains(r) {
                        roles.push(*r);
                    }
                }
            }
        }
        roles
    }

    fn verify_id_token(&self, disc: &DiscoveryDoc, jwt: &str, expected_nonce: &str) -> Result<Value, String> {
        let parts: Vec<&str> = jwt.split('.').collect();
        if parts.len() != 3 {
            return Err("malformed JWT".into());
        }
        let header_bytes = b64url_decode(parts[0])?;
        let payload_bytes = b64url_decode(parts[1])?;
        let sig_bytes = b64url_decode(parts[2])?;
        let header: Value = serde_json::from_slice(&header_bytes).map_err(|_| "invalid JWT header")?;
        let claims: Value = serde_json::from_slice(&payload_bytes).map_err(|_| "invalid JWT payload")?;

        let alg = header["alg"].as_str().ok_or("JWT missing alg")?;
        if alg != "RS256" && alg != "ES256" {
            return Err(format!("unsupported OIDC JWT alg '{alg}' (expected RS256 or ES256)"));
        }
        let kid = header["kid"].as_str();
        let signing_input = format!("{}.{}", parts[0], parts[1]);

        let mut jwks = self.jwks(&disc.jwks_uri, false)?;
        let mut verified = verify_against_jwks(&jwks, alg, kid, signing_input.as_bytes(), &sig_bytes)?;
        if !verified {
            jwks = self.jwks(&disc.jwks_uri, true)?;
            verified = verify_against_jwks(&jwks, alg, kid, signing_input.as_bytes(), &sig_bytes)?;
        }
        if !verified {
            return Err("OIDC ID token signature verification failed".into());
        }

        let expected_iss = disc.issuer.trim_end_matches('/');
        let token_iss = claims["iss"].as_str().unwrap_or("").trim_end_matches('/');
        if token_iss.is_empty() || token_iss != expected_iss {
            return Err(format!("OIDC issuer mismatch: got '{token_iss}', expected '{expected_iss}'"));
        }

        let aud_ok = match &claims["aud"] {
            Value::String(s) => s == &self.config.client_id,
            Value::Array(arr) => arr.iter().any(|v| v.as_str() == Some(self.config.client_id.as_str())),
            _ => false,
        };
        if !aud_ok {
            return Err("OIDC audience mismatch".into());
        }

        let exp = claims["exp"].as_u64().ok_or("OIDC ID token missing exp")?;
        let current = now();
        if current > exp.saturating_add(CLOCK_SKEW_SECS) {
            return Err("OIDC ID token is expired".into());
        }
        if let Some(nbf) = claims["nbf"].as_u64() {
            if current.saturating_add(CLOCK_SKEW_SECS) < nbf {
                return Err("OIDC ID token is not yet valid".into());
            }
        }

        let nonce = claims["nonce"].as_str().unwrap_or("");
        if nonce != expected_nonce {
            return Err("OIDC nonce mismatch".into());
        }

        Ok(claims)
    }
}

fn verify_against_jwks(jwks: &JwksDoc, alg: &str, kid: Option<&str>, message: &[u8], sig: &[u8]) -> Result<bool, String> {
    let candidates: Vec<&Jwk> = jwks
        .keys
        .iter()
        .filter(|k| k.key_use.as_deref().is_none_or(|u| u == "sig"))
        .filter(|k| kid.is_none_or(|wanted| k.kid.as_deref() == Some(wanted)))
        .filter(|k| k.alg.as_deref().is_none_or(|a| a == alg))
        .collect();
    for jwk in candidates {
        if verify_single_jwk(jwk, alg, message, sig)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn verify_single_jwk(jwk: &Jwk, alg: &str, message: &[u8], sig: &[u8]) -> Result<bool, String> {
    match (alg, jwk.kty.as_str()) {
        ("RS256", "RSA") => {
            use rsa::pkcs1v15::{Signature, VerifyingKey};
            use rsa::signature::Verifier;
            use rsa::{BigUint, RsaPublicKey};
            let (Some(n_b64), Some(e_b64)) = (&jwk.n, &jwk.e) else { return Ok(false) };
            let n = BigUint::from_bytes_be(&b64url_decode(n_b64)?);
            let e = BigUint::from_bytes_be(&b64url_decode(e_b64)?);
            let pub_key = RsaPublicKey::new(n, e).map_err(|err| format!("invalid RSA JWK: {err}"))?;
            let verifying_key = VerifyingKey::<Sha256>::new(pub_key);
            let Ok(signature) = Signature::try_from(sig) else { return Ok(false) };
            Ok(verifying_key.verify(message, &signature).is_ok())
        }
        ("ES256", "EC") if jwk.crv.as_deref() == Some("P-256") => {
            use p256::ecdsa::{signature::Verifier, Signature, VerifyingKey};
            use p256::EncodedPoint;
            let (Some(x_b64), Some(y_b64)) = (&jwk.x, &jwk.y) else { return Ok(false) };
            let x = b64url_decode(x_b64)?;
            let y = b64url_decode(y_b64)?;
            if x.len() != 32 || y.len() != 32 {
                return Ok(false);
            }
            let mut uncompressed = Vec::with_capacity(65);
            uncompressed.push(0x04);
            uncompressed.extend_from_slice(&x);
            uncompressed.extend_from_slice(&y);
            let point = EncodedPoint::from_bytes(&uncompressed).map_err(|_| "invalid P-256 JWK point")?;
            let Ok(verifying_key) = VerifyingKey::from_encoded_point(&point) else { return Ok(false) };
            let Ok(signature) = Signature::from_slice(sig) else { return Ok(false) };
            Ok(verifying_key.verify(message, &signature).is_ok())
        }
        _ => Ok(false),
    }
}

fn extract_username(claims: &Value) -> Option<String> {
    for key in ["preferred_username", "nickname", "email", "name"] {
        if let Some(v) = claims[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(v.to_owned());
        }
    }
    None
}

fn extract_groups(claims: &Value, claim_name: &str) -> Vec<String> {
    match &claims[claim_name] {
        Value::Array(arr) => arr.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
        Value::String(s) => s.split(|c: char| c == ',' || c.is_whitespace()).filter(|v| !v.is_empty()).map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

pub fn pkce_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

pub fn b64url_decode(input: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(input)
        .map_err(|_| "invalid base64url encoding".into())
}

pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
