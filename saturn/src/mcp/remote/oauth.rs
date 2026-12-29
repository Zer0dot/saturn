//! OAuth 2.1 for remote MCP servers (MCP authorization spec): protected
//! resource + authorization server discovery, dynamic client registration,
//! PKCE, code exchange, refresh and revocation. Every request runs on the
//! integration's guarded client; tokens live only in the encrypted record.

mod setup;
pub(crate) use setup::{ClientInput, Setup};

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Weak};

use async_trait::async_trait;
use oauth2::{
    AuthorizationCode, ClientId, ClientSecret, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
    TokenUrl,
};
use reqwest013 as reqwest;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, OAuthClientConfig, OAuthTokenResponse,
    StateStore, StoredAuthorizationState, StoredCredentials,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Executor, Sqlite, SqlitePool};
use subtle::ConstantTimeEq;

use super::net::{self, Reach, RequestFailed};
use crate::credentials::{self, CredentialKey};
use crate::db;
use crate::tools::Args as _;

/// How long an authorization link stays redeemable.
pub const STATE_TTL_SECS: i64 = 600;
const CLIENT_NAME: &str = "Saturn";
const MAX_METADATA_BYTES: usize = 256 * 1024;
const MAX_TOKEN_BYTES: usize = 64 * 1024;
const REFRESH_BUFFER_SECS: u64 = 30;

/// Everything Saturn keeps for one integration's OAuth grant; persisted only
/// encrypted, never returned by the API or shown to an agent.
#[derive(Serialize, Deserialize)]
pub struct OAuthRecord {
    #[serde(default)]
    attempt: String,
    pub metadata: AuthorizationMetadata,
    /// The authorization server this grant is bound to (RFC 8414 issuer).
    pub issuer: String,
    /// The MCP server URL; its outbound policy governs revocation too.
    #[serde(default)]
    pub server: String,
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    pub redirect_uri: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub credentials: Option<StoredCredentials>,
}

impl std::fmt::Debug for OAuthRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthRecord")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("redirect_uri", &self.redirect_uri)
            .field(
                "credentials",
                &self.credentials.as_ref().map(|_| "[REDACTED]"),
            )
            .finish_non_exhaustive()
    }
}

pub(crate) fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

struct Stored {
    record: OAuthRecord,
    version: i64,
}

async fn load(
    pool: &SqlitePool,
    key: &CredentialKey,
    integration_id: &str,
) -> Result<Option<Stored>, String> {
    let Some((blob, version)) = db::get_mcp_oauth_record(pool, integration_id)
        .await
        .map_err(|e| format!("OAuth record unreadable: {e}"))?
    else {
        return Ok(None);
    };
    Ok(Some(Stored {
        record: decode_record(key, &blob)?,
        version,
    }))
}

fn decode_record(key: &CredentialKey, blob: &[u8]) -> Result<OAuthRecord, String> {
    let plain = credentials::decrypt(key, blob).map_err(|e| format!("OAuth record: {e}"))?;
    serde_json::from_str(&plain).map_err(|e| format!("OAuth record corrupt: {e}"))
}

/// Compare-and-swap write; false when another writer changed it first.
async fn save<'e>(
    executor: impl Executor<'e, Database = Sqlite>,
    key: &CredentialKey,
    integration_id: &str,
    record: &OAuthRecord,
    expected: Option<i64>,
) -> Result<bool, String> {
    let plain = serde_json::to_string(record).map_err(|e| e.to_string())?;
    let blob = credentials::encrypt(key, &plain);
    db::put_mcp_oauth_record(executor, integration_id, &blob, expected)
        .await
        .map_err(|e| format!("OAuth record write failed: {e}"))
}

type GrantLocks = std::sync::Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>;
static GRANT_LOCKS: LazyLock<GrantLocks> = LazyLock::new(Default::default);

/// One lock per integration: grant writes and refreshes never interleave, so
/// a rotated refresh token is never presented twice.
fn grant_lock(integration_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = GRANT_LOCKS.lock().unwrap_or_else(|p| p.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(integration_id).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(integration_id.to_string(), Arc::downgrade(&lock));
    lock
}

fn store_error(e: String) -> AuthError {
    AuthError::InternalError(e)
}

/// The PKCE verifier and its unique grant attempt, encrypted together.
#[derive(Serialize, Deserialize)]
struct Pending {
    #[serde(default)]
    attempt: String,
    state: StoredAuthorizationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inline: Option<InlineContext>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct InlineContext {
    pub user_id: String,
    pub agent_id: String,
    pub canvas_id: String,
    pub server: String,
}

/// rmcp state store that persists the PKCE verifier bound to one browser nonce.
struct DbStateStore {
    pool: SqlitePool,
    key: CredentialKey,
    integration_id: String,
    nonce_hash: String,
    inline: Option<InlineContext>,
}

#[async_trait]
impl StateStore for DbStateStore {
    async fn save(&self, csrf: &str, state: StoredAuthorizationState) -> Result<(), AuthError> {
        let pending = Pending {
            attempt: self.nonce_hash.clone(),
            state,
            inline: self.inline.clone(),
        };
        let plain = serde_json::to_string(&pending).map_err(|e| store_error(e.to_string()))?;
        db::insert_mcp_oauth_state(
            &self.pool,
            &digest(csrf),
            &self.integration_id,
            &self.nonce_hash,
            &credentials::encrypt(&self.key, &plain),
            chrono::Utc::now().timestamp() + STATE_TTL_SECS,
        )
        .await
        .map_err(|e| store_error(e.to_string()))
    }

    async fn load(&self, _csrf: &str) -> Result<Option<StoredAuthorizationState>, AuthError> {
        Ok(None)
    }

    async fn delete(&self, csrf: &str) -> Result<(), AuthError> {
        db::take_mcp_oauth_state(&self.pool, &digest(csrf))
            .await
            .map(|_| ())
            .map_err(|e| store_error(e.to_string()))
    }
}

async fn fetch_json(
    client: &reqwest::Client,
    url: &str,
    reach: Reach,
) -> Result<Option<serde_json::Value>, String> {
    net::check_url(url, reach)?;
    let response = client
        .get(url)
        .header("Accept", "application/json")
        .header("MCP-Protocol-Version", "2025-06-18")
        .send()
        .await
        .map_err(|e| format!("GET {url}: {}", RequestFailed::from(e)))?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let bytes = net::capped_bytes(response, MAX_METADATA_BYTES)
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    Ok(serde_json::from_slice(&bytes).ok())
}

fn quoted_param(header: &str, name: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find(name) {
        let at = from + found;
        let before_ok = at == 0 || matches!(lower.as_bytes()[at - 1], b' ' | b',');
        let rest = header[at + name.len()..].trim_start();
        if before_ok {
            if let Some(rest) = rest.strip_prefix('=') {
                let rest = rest.trim_start();
                return Some(match rest.strip_prefix('"') {
                    Some(q) => q.split('"').next().unwrap_or("").to_string(),
                    None => rest.split([',', ' ']).next().unwrap_or("").to_string(),
                });
            }
        }
        from = at + name.len();
    }
    None
}

fn well_known(base: &url::Url, suffix: &str, insert_path: bool) -> String {
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    let path = base.path().trim_matches('/');
    let full = if insert_path && !path.is_empty() {
        format!("/.well-known/{suffix}/{path}")
    } else {
        format!("/.well-known/{suffix}")
    };
    url.set_path(&full);
    url.to_string()
}

/// What the server's 401 challenge says: metadata location and scopes.
struct Challenge {
    resource_metadata: Option<String>,
    scope: Option<String>,
}

async fn challenge(client: &reqwest::Client, server: &url::Url) -> Challenge {
    let body = serde_json::json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")}}
    });
    let header = client
        .post(server.as_str())
        .header("Accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await
        .ok()
        .filter(|r| r.status() == reqwest::StatusCode::UNAUTHORIZED)
        .and_then(|r| {
            r.headers()
                .get(reqwest::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        })
        .unwrap_or_default();
    Challenge {
        resource_metadata: quoted_param(&header, "resource_metadata"),
        scope: quoted_param(&header, "scope").filter(|s| !s.is_empty()),
    }
}

/// Authorization server metadata for `issuer` (RFC 8414, then OIDC).
async fn server_metadata(
    client: &reqwest::Client,
    issuer: &url::Url,
    reach: Reach,
) -> Result<Option<AuthorizationMetadata>, String> {
    let mut candidates = vec![
        well_known(issuer, "oauth-authorization-server", true),
        well_known(issuer, "openid-configuration", true),
    ];
    let path = issuer.path().trim_matches('/');
    if !path.is_empty() {
        let mut appended = issuer.clone();
        appended.set_path(&format!("/{path}/.well-known/openid-configuration"));
        candidates.push(appended.to_string());
        candidates.push(well_known(issuer, "oauth-authorization-server", false));
    }
    candidates.dedup();
    for candidate in candidates {
        if let Some(value) = fetch_json(client, &candidate, reach).await? {
            if let Ok(meta) = serde_json::from_value::<AuthorizationMetadata>(value) {
                return Ok(Some(meta));
            }
        }
    }
    Ok(None)
}

fn trimmed(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// RFC 9728 §3.3: the metadata must describe this server — same origin, and
/// a resource path the server URL lives under.
fn resource_matches(resource: &str, server: &url::Url) -> bool {
    let Ok(resource) = url::Url::parse(resource) else {
        return false;
    };
    let base = resource.path().trim_end_matches('/');
    let path = server.path().trim_end_matches('/');
    resource.origin() == server.origin()
        && resource.query().is_none()
        && (path == base || path.starts_with(&format!("{base}/")))
}

/// A discovered authorization server, bound to its issuer.
pub struct Discovered {
    pub metadata: AuthorizationMetadata,
    pub issuer: String,
    pub scopes: Vec<String>,
}

/// Discovers the authorization server for `server` and the scopes to request.
pub async fn discover(
    client: &reqwest::Client,
    server: &url::Url,
    reach: Reach,
) -> Result<Discovered, String> {
    let hint = challenge(client, server).await;
    let mut prm_urls: Vec<String> = hint.resource_metadata.into_iter().collect();
    prm_urls.push(well_known(server, "oauth-protected-resource", true));
    prm_urls.push(well_known(server, "oauth-protected-resource", false));
    prm_urls.dedup();
    let mut scopes: Vec<String> = hint
        .scope
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();
    let mut resource_checked = false;
    let mut issuers = Vec::new();
    for prm in prm_urls {
        let Some(doc) = fetch_json(client, &prm, reach).await? else {
            continue;
        };
        let resource = doc.get("resource").and_then(|v| v.as_str()).unwrap_or("");
        if !resource_matches(resource, server) {
            return Err(format!(
                "protected resource metadata names {resource:?}, not this server"
            ));
        }
        resource_checked = true;
        if scopes.is_empty() {
            if let Some(list) = doc.get("scopes_supported") {
                scopes = serde_json::from_value(list.clone())
                    .map_err(|_| "Invalid OAuth scope list in resource metadata")?;
            }
        }
        if let Some(list) = doc.get("authorization_servers").and_then(|v| v.as_array()) {
            issuers.extend(list.iter().filter_map(|s| s.as_str().map(str::to_string)));
        }
        break;
    }
    if issuers.is_empty() {
        issuers.push(server.origin().ascii_serialization());
    }
    for issuer in issuers {
        let issuer_url = net::check_url(&issuer, reach)?;
        if let Some(mut metadata) = server_metadata(client, &issuer_url, reach).await? {
            let declared = metadata.issuer.as_deref().map(trimmed);
            if declared != Some(trimmed(&issuer)) {
                return Err(format!(
                    "authorization server metadata claims issuer {declared:?}, expected {issuer}"
                ));
            }
            if metadata.registration_endpoint.is_none() && scopes.is_empty() && !resource_checked {
                return Err("Could not verify the MCP server’s OAuth permissions".into());
            }
            validate_metadata(&metadata, &issuer, reach)?;
            prune_revocation(&mut metadata, &issuer_url, reach);
            return Ok(Discovered {
                metadata,
                issuer,
                scopes,
            });
        }
    }
    Err("the MCP server advertises no OAuth authorization server metadata".into())
}

fn revocation_endpoint(meta: &AuthorizationMetadata) -> Option<&str> {
    meta.additional_fields
        .get("revocation_endpoint")
        .and_then(|v| v.as_str())
}

/// Whether the authorization server promises RFC 9207 `iss` on callbacks.
fn sends_iss(meta: &AuthorizationMetadata) -> bool {
    meta.additional_fields
        .get("authorization_response_iss_parameter_supported")
        .and_then(|v| v.as_bool())
        == Some(true)
}

/// Every endpoint must pass the outbound policy, and the server must offer
/// PKCE S256. Endpoints may leave the issuer's origin only when the server
/// promises `iss`, which the callback then requires (mix-up defence).
fn validate_metadata(
    meta: &AuthorizationMetadata,
    issuer: &str,
    reach: Reach,
) -> Result<(), String> {
    let issuer = url::Url::parse(issuer).map_err(|e| format!("issuer {issuer}: {e}"))?;
    let endpoints = [
        Some(meta.authorization_endpoint.as_str()),
        Some(meta.token_endpoint.as_str()),
        meta.registration_endpoint.as_deref(),
    ];
    for endpoint in endpoints.into_iter().flatten() {
        let url = net::check_url(endpoint, reach)?;
        if url.origin() != issuer.origin() && !sends_iss(meta) {
            return Err(format!(
                "endpoint {endpoint} is not on the issuer's origin {issuer} and the \
                 authorization server does not send `iss` (RFC 9207)"
            ));
        }
    }
    let s256 = meta
        .code_challenge_methods_supported
        .as_ref()
        .is_some_and(|methods| methods.iter().any(|m| m == "S256"));
    if !s256 {
        return Err("the authorization server does not advertise PKCE S256".into());
    }
    Ok(())
}

/// Drops a revocation endpoint off the issuer's origin or outside the
/// outbound policy; revocation is best effort.
fn prune_revocation(meta: &mut AuthorizationMetadata, issuer: &url::Url, reach: Reach) {
    let keep = revocation_endpoint(meta).is_some_and(|endpoint| {
        net::check_url(endpoint, reach).is_ok_and(|url| url.origin() == issuer.origin())
    });
    if !keep {
        meta.additional_fields.remove("revocation_endpoint");
    }
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
}

/// A started authorization: where to send the browser, the nonce the
/// callback must present back, and which hosts the user is trusting.
pub struct Started {
    pub authorization_url: String,
    pub nonce: String,
    pub authorization_server: String,
    pub server: String,
}

/// RFC 7591 dynamic registration of a public client on the guarded client,
/// with the response size-capped.
async fn register_client(
    client: &reqwest::Client,
    endpoint: &str,
    redirect_uri: &str,
    scopes: &[String],
    reach: Reach,
) -> Result<(String, Option<String>), String> {
    #[derive(Deserialize)]
    struct Registered {
        client_id: String,
        #[serde(default)]
        client_secret: Option<String>,
    }
    net::check_url(endpoint, reach)?;
    let mut body = serde_json::json!({
        "client_name": CLIENT_NAME,
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    if !scopes.is_empty() {
        body["scope"] = serde_json::json!(scopes.join(" "));
    }
    let response = client
        .post(endpoint)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| format!("client registration failed: {}", RequestFailed::from(e)))?;
    let status = response.status();
    let bytes = net::capped_bytes(response, MAX_METADATA_BYTES)
        .await
        .map_err(|e| format!("client registration failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("client registration failed: HTTP {status}"));
    }
    let registered: Registered = serde_json::from_slice(&bytes)
        .map_err(|_| "client registration failed: unreadable response".to_string())?;
    Ok((registered.client_id, registered.client_secret))
}

pub(crate) enum Start {
    Ready(Started),
    Setup(Setup),
}

/// Re-discover on submission before accepting a client for this server.
pub(crate) async fn start(
    pool: &SqlitePool,
    key: &CredentialKey,
    integration_id: &str,
    server_url: &str,
    redirect_uri: &str,
    inline: Option<InlineContext>,
    input: Option<ClientInput>,
) -> Result<Start, String> {
    let server = url::Url::parse(server_url).map_err(|e| e.to_string())?;
    let reach = Reach::for_server(&server);
    net::check_url(server_url, reach)?;
    let client = net::client(reach)?;
    let mut found = discover(&client, &server, reach).await?;

    let lock = grant_lock(integration_id);
    let _held = lock.lock().await;
    if server_url_from_db(pool, integration_id).await? != server {
        return Err("OAuth server changed; restart setup".into());
    }
    let mut previous = load(pool, key, integration_id).await?;
    let reusable = previous.as_ref().map(|s| &s.record).filter(|r| {
        r.server == server_url
            && r.issuer == found.issuer
            && r.metadata.registration_endpoint == found.metadata.registration_endpoint
            && r.redirect_uri == redirect_uri
            && r.metadata.token_endpoint == found.metadata.token_endpoint
            && r.metadata.authorization_endpoint == found.metadata.authorization_endpoint
    });

    let (client_id, client_secret) = if let Some(endpoint) = &found.metadata.registration_endpoint {
        if input.is_some() {
            return Err("OAuth registration changed; restart setup".into());
        }
        match reusable {
            Some(r) => (r.client_id.clone(), r.client_secret.clone()),
            None => register_client(&client, endpoint, redirect_uri, &found.scopes, reach).await?,
        }
    } else {
        if found.scopes.is_empty()
            && previous
                .as_ref()
                .is_some_and(|old| !old.record.scopes.is_empty())
        {
            return Err("Previously selected OAuth scopes are no longer advertised".into());
        }
        let setup = Setup::new(&found, server_url, redirect_uri, reusable)?;
        let Some(input) = input else {
            return Ok(Start::Setup(setup));
        };
        let (id, secret, scopes) = setup.select(input, reusable)?;
        found.scopes = scopes;
        (id, secret)
    };
    let kept = reusable.is_some_and(|r| {
        r.client_id == client_id && r.client_secret == client_secret && r.scopes == found.scopes
    });

    let mut manager = AuthorizationManager::new(server_url)
        .await
        .map_err(|e| e.to_string())?;
    manager.with_client(client).map_err(|e| e.to_string())?;
    manager.set_metadata(found.metadata.clone());
    let config =
        OAuthClientConfig::new(client_id.clone(), redirect_uri).with_scopes(found.scopes.clone());
    manager
        .configure_client(config)
        .map_err(|e| e.to_string())?;

    let nonce = hex::encode(rand::random::<[u8; 32]>());
    manager.set_state_store(DbStateStore {
        pool: pool.clone(),
        key: key.clone(),
        integration_id: integration_id.to_string(),
        nonce_hash: digest(&nonce),
        inline,
    });
    let scope_refs: Vec<&str> = found.scopes.iter().map(String::as_str).collect();
    let authorization_url = manager
        .get_authorization_url(&scope_refs)
        .await
        .map_err(|e| e.to_string())?;
    let mut authorization_url = net::check_url(&authorization_url, reach)?;
    setup::offline_access(&mut authorization_url, &found.issuer);
    let version = previous.as_ref().map(|s| s.version);
    let record = OAuthRecord {
        attempt: digest(&nonce),
        metadata: found.metadata,
        issuer: found.issuer,
        server: server_url.to_string(),
        client_id,
        client_secret,
        redirect_uri: redirect_uri.to_string(),
        scopes: found.scopes,
        credentials: previous
            .as_mut()
            .filter(|_| kept)
            .and_then(|s| s.record.credentials.take()),
    };
    if !save(pool, key, integration_id, &record, version).await? {
        return Err("authorization changed concurrently; try again".into());
    }
    if let Some(old) = previous.filter(|_| !kept) {
        if let Err(e) = revoke(&old.record).await {
            tracing::warn!(integration_id, error = %e, "mcp oauth: revocation failed");
        }
    }
    Ok(Start::Ready(Started {
        authorization_server: host_of(&record.metadata.authorization_endpoint),
        server: host_of(server_url),
        authorization_url: authorization_url.to_string(),
        nonce,
    }))
}

/// A stale desktop link must not replace a newer browser nonce.
pub(crate) async fn current_attempt(
    pool: &SqlitePool,
    key: &CredentialKey,
    integration: &str,
    nonce: &str,
) -> bool {
    matches!(load(pool, key, integration).await, Ok(Some(stored)) if stored.record.attempt == digest(nonce))
}

/// Why a callback was refused; never carries secrets.
#[derive(Debug, thiserror::Error)]
pub enum CallbackError {
    #[error("unknown or already-used authorization state")]
    UnknownState,
    #[error("authorization link expired; start again")]
    Expired,
    #[error("authorization was started from a different browser")]
    NonceMismatch,
    #[error("the response came from a different authorization server")]
    IssuerMismatch,
    #[error("the authorization settings changed since this link was made; start again")]
    Superseded,
    #[error("authorization is no longer available for this viewer or agent; start again")]
    InlineContextChanged,
    #[error("{0}")]
    Exchange(String),
}

/// The pending state for `state`, checked for expiry and the browser nonce
/// but not yet consumed — a foreign browser cannot burn someone's link.
async fn verified_state(
    pool: &SqlitePool,
    key: &CredentialKey,
    state: &str,
    nonce_for: impl Fn(&str) -> Option<String>,
) -> Result<(String, String, Pending), CallbackError> {
    let hash = digest(state);
    let pending = db::peek_mcp_oauth_state(pool, &hash)
        .await
        .map_err(|e| CallbackError::Exchange(e.to_string()))?
        .ok_or(CallbackError::UnknownState)?;
    if pending.expires_at <= chrono::Utc::now().timestamp() {
        let _ = db::take_mcp_oauth_state(pool, &hash).await;
        return Err(CallbackError::Expired);
    }
    let nonce = nonce_for(&pending.integration_id);
    let presented = digest(nonce.as_deref().unwrap_or_default());
    if nonce.is_none() || !bool::from(presented.as_bytes().ct_eq(pending.nonce_hash.as_bytes())) {
        return Err(CallbackError::NonceMismatch);
    }
    let context = credentials::decrypt(key, &pending.encrypted_verifier)
        .ok()
        .and_then(|plain| serde_json::from_str(&plain).ok())
        .ok_or_else(|| CallbackError::Exchange("authorization state unreadable".into()))?;
    Ok((hash, pending.integration_id, context))
}

/// Drops a declined authorization's state, only for the browser that began it.
pub(crate) async fn cancel<F: Future<Output = bool>>(
    pool: &SqlitePool,
    key: &CredentialKey,
    state: &str,
    nonce_for: impl Fn(&str) -> Option<String>,
    inline_allowed: impl Fn(String, InlineContext) -> F,
) -> Result<(), CallbackError> {
    let (hash, integration_id, pending) = verified_state(pool, key, state, nonce_for).await?;
    if let Some(inline) = &pending.inline {
        if !inline_allowed(integration_id.clone(), inline.clone()).await {
            return Err(CallbackError::InlineContextChanged);
        }
    }
    let _ = db::take_mcp_oauth_state(pool, &hash).await;
    Ok(())
}

/// RFC 9207: a returned `iss` must name the bound issuer, and must be present
/// when the authorization server says it sends one.
fn check_issuer(record: &OAuthRecord, iss: Option<&str>) -> Result<(), CallbackError> {
    match iss {
        Some(iss) if trimmed(iss) == trimmed(&record.issuer) => Ok(()),
        Some(_) => Err(CallbackError::IssuerMismatch),
        None if sends_iss(&record.metadata) => Err(CallbackError::IssuerMismatch),
        None => Ok(()),
    }
}

/// Redeems a callback: verifies the browser nonce, consumes the state (single
/// use), checks the issuer, then exchanges the code with the PKCE verifier.
/// Returns the integration the grant belongs to.
pub(crate) async fn complete<F: Future<Output = bool>>(
    pool: &SqlitePool,
    key: &CredentialKey,
    state: &str,
    code: &str,
    iss: Option<&str>,
    nonce_for: impl Fn(&str) -> Option<String>,
    inline_allowed: impl Fn(String, InlineContext) -> F,
) -> Result<String, CallbackError> {
    let (hash, integration_id, pending_auth) = verified_state(pool, key, state, nonce_for).await?;
    let lock = grant_lock(&integration_id);
    let _held = lock.lock().await;
    if let Some(inline) = &pending_auth.inline {
        if !inline_allowed(integration_id.clone(), inline.clone()).await {
            return Err(CallbackError::InlineContextChanged);
        }
    }
    db::take_mcp_oauth_state(pool, &hash)
        .await
        .map_err(|e| CallbackError::Exchange(e.to_string()))?
        .ok_or(CallbackError::UnknownState)?;
    let stored = load(pool, key, &integration_id)
        .await
        .map_err(CallbackError::Exchange)?
        .ok_or_else(|| CallbackError::Exchange("no authorization in progress".into()))?;
    let mut record = stored.record;
    // Even a replacement with the same client ID supersedes older links.
    if record.attempt.is_empty() || pending_auth.attempt != record.attempt {
        return Err(CallbackError::Superseded);
    }
    check_issuer(&record, iss)?;
    let server = server_url_from_db(pool, &integration_id)
        .await
        .map_err(CallbackError::Exchange)?;
    if url::Url::parse(&record.server).ok().as_ref() != Some(&server) {
        return Err(CallbackError::Superseded);
    }
    if let Some(inline) = &pending_auth.inline {
        if url::Url::parse(&inline.server).ok().as_ref() != Some(&server) {
            return Err(CallbackError::Superseded);
        }
    }
    let reach = Reach::for_server(&server);
    validate_metadata(&record.metadata, &record.issuer, reach).map_err(CallbackError::Exchange)?;
    let http = net::client(reach).map_err(CallbackError::Exchange)?;

    let token: OAuthTokenResponse = exchange_client(&record)
        .map_err(CallbackError::Exchange)?
        .exchange_code(AuthorizationCode::new(code.to_string()))
        .set_pkce_verifier(PkceCodeVerifier::new(
            pending_auth.state.pkce_verifier.clone(),
        ))
        .add_extra_param("resource", server.to_string())
        .request_async(&GuardedOAuthClient(http))
        .await
        .map_err(|e| {
            CallbackError::Exchange(format!("token exchange failed: {}", exchange_error(&e)))
        })?;
    if let Some(inline) = &pending_auth.inline {
        if !inline_allowed(integration_id.clone(), inline.clone()).await {
            return Err(CallbackError::InlineContextChanged);
        }
    }
    let granted = token
        .scopes()
        .map(|s| s.iter().map(|s| s.to_string()).collect())
        .unwrap_or_else(|| record.scopes.clone());
    if record.metadata.registration_endpoint.is_none()
        && !record.scopes.is_empty()
        && !setup::valid_selection(&record.scopes, &granted)
    {
        return Err(CallbackError::Exchange(
            "Provider returned unexpected OAuth scopes".into(),
        ));
    }
    record.credentials = Some(StoredCredentials::new(
        record.client_id.clone(),
        Some(token),
        granted,
        Some(now_secs()),
    ));
    store_completed_grant(
        pool,
        key,
        &integration_id,
        &record,
        stored.version,
        pending_auth.inline.as_ref(),
    )
    .await?;
    Ok(integration_id)
}

async fn store_completed_grant(
    pool: &SqlitePool,
    key: &CredentialKey,
    integration_id: &str,
    record: &OAuthRecord,
    version: i64,
    inline: Option<&InlineContext>,
) -> Result<(), CallbackError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(callback_db_error)?;
    if let Some(inline) = inline {
        // The write barrier also serializes membership changes in the user store.
        if db::user_store::is_attached(&mut *tx)
            .await
            .map_err(callback_db_error)?
            && !db::may_use_canvas(&mut *tx, &inline.canvas_id, &inline.user_id)
                .await
                .map_err(callback_db_error)?
        {
            return Err(CallbackError::InlineContextChanged);
        }
        if !super::waiters::inline_agent_can_authorize(
            &mut *tx,
            integration_id,
            &inline.agent_id,
            &inline.server,
        )
        .await
        .map_err(callback_db_error)?
        {
            return Err(CallbackError::InlineContextChanged);
        }
        super::waiters::record(&mut tx, &inline.agent_id, integration_id)
            .await
            .map_err(callback_db_error)?;
        // Startup replays connecting rows if we exit before the callback reconnects.
        db::set_mcp_status(&mut *tx, integration_id, super::status::CONNECTING, None)
            .await
            .map_err(callback_db_error)?;
    }
    if !save(&mut *tx, key, integration_id, record, Some(version))
        .await
        .map_err(CallbackError::Exchange)?
    {
        return Err(CallbackError::Exchange(
            "authorization changed concurrently; start again".into(),
        ));
    }
    tx.commit().await.map_err(callback_db_error)?;
    Ok(())
}

fn callback_db_error(error: sqlx::Error) -> CallbackError {
    tracing::warn!(%error, "mcp oauth: could not finalize grant");
    CallbackError::Exchange("could not store authorization".into())
}

fn now_secs() -> u64 {
    chrono::Utc::now().timestamp().max(0) as u64
}

struct GuardedOAuthClient(reqwest::Client);

impl<'c> oauth2::AsyncHttpClient<'c> for GuardedOAuthClient {
    type Error = RequestFailed;
    type Future = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<oauth2::HttpResponse, Self::Error>> + Send + 'c,
        >,
    >;

    fn call(&'c self, request: oauth2::HttpRequest) -> Self::Future {
        Box::pin(async move {
            let response = self.0.execute(request.try_into()?).await?;
            let mut builder = oauth2::http::Response::builder().status(response.status());
            for (name, value) in response.headers() {
                builder = builder.header(name, value);
            }
            let body = net::capped_bytes(response, MAX_TOKEN_BYTES)
                .await
                .map_err(|_| RequestFailed("body"))?;
            builder.body(body).map_err(|_| RequestFailed("body"))
        })
    }
}

type ExchangeClient = oauth2::Client<
    oauth2::basic::BasicErrorResponse,
    OAuthTokenResponse,
    oauth2::basic::BasicTokenIntrospectionResponse,
    oauth2::StandardRevocableToken,
    oauth2::basic::BasicRevocationErrorResponse,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointSet,
>;

fn secret_post_only(meta: &AuthorizationMetadata) -> bool {
    meta.additional_fields
        .get("token_endpoint_auth_methods_supported")
        .and_then(|v| v.as_array())
        .is_some_and(|methods| {
            let has = |m: &str| methods.iter().any(|v| v.as_str() == Some(m));
            has("client_secret_post") && !has("client_secret_basic")
        })
}

fn exchange_client(record: &OAuthRecord) -> Result<ExchangeClient, String> {
    let mut client: ExchangeClient = oauth2::Client::new(ClientId::new(record.client_id.clone()))
        .set_token_uri(
            TokenUrl::new(record.metadata.token_endpoint.clone()).map_err(|e| e.to_string())?,
        );
    client = client.set_redirect_uri(
        RedirectUrl::new(record.redirect_uri.clone()).map_err(|e| e.to_string())?,
    );
    if let Some(secret) = &record.client_secret {
        client = client.set_client_secret(ClientSecret::new(secret.clone()));
        if secret_post_only(&record.metadata) {
            client = client.set_auth_type(oauth2::AuthType::RequestBody);
        }
    }
    Ok(client)
}

fn exchange_error<T: oauth2::ErrorResponse>(
    e: &oauth2::RequestTokenError<RequestFailed, T>,
) -> String {
    match e {
        oauth2::RequestTokenError::ServerResponse(r) => serde_json::to_value(r)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
            .filter(|code| refusal_needs_user(code))
            .unwrap_or_else(|| "server error".into()),
        oauth2::RequestTokenError::Request(e) => e.to_string(),
        oauth2::RequestTokenError::Other(_) => "request failed".into(),
        oauth2::RequestTokenError::Parse(_, _) => "unparseable token response".into(),
    }
}

async fn server_url_from_db(pool: &SqlitePool, integration_id: &str) -> Result<url::Url, String> {
    let row = db::get_integration(pool, integration_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "integration no longer exists".to_string())?;
    if !super::is_oauth_remote(&row) {
        return Err("integration no longer uses OAuth".into());
    }
    let raw = row
        .config
        .opt_str("server_target")
        .ok_or_else(|| "integration has no server URL".to_string())?;
    url::Url::parse(raw).map_err(|e| e.to_string())
}

/// Token-endpoint errors (RFC 6749 §5.2) only a new authorization fixes;
/// others, such as `temporarily_unavailable`, are retried.
fn refusal_needs_user(error: &str) -> bool {
    matches!(
        error,
        "invalid_grant" | "invalid_client" | "unauthorized_client" | "invalid_scope"
    )
}

/// Why no access token is available.
#[derive(Debug)]
pub enum GrantError {
    /// Only a new user authorization can fix it.
    Reauthorize,
    /// Worth retrying later (network, storage).
    Transient(String),
}

/// The access token if it is not about to expire.
fn usable_token(record: &OAuthRecord) -> Option<String> {
    let creds = record.credentials.as_ref()?;
    let token = creds.token_response.as_ref()?;
    if let (Some(expires_in), Some(received)) = (token.expires_in(), creds.token_received_at) {
        let age = now_secs().saturating_sub(received);
        if expires_in.as_secs().saturating_sub(age) < REFRESH_BUFFER_SECS {
            return None;
        }
    }
    Some(token.access_token().secret().clone())
}

/// Live access to one integration's stored grant.
pub struct Grant {
    pool: SqlitePool,
    key: CredentialKey,
    integration_id: String,
    server: url::Url,
    http: reqwest::Client,
}

impl Grant {
    /// The stored grant, or `None` before the user has authorized.
    pub async fn load(
        pool: &SqlitePool,
        key: &CredentialKey,
        integration_id: &str,
        server_url: &str,
    ) -> Result<Option<Grant>, String> {
        let Some(stored) = load(pool, key, integration_id).await? else {
            return Ok(None);
        };
        let has_token = stored
            .record
            .credentials
            .as_ref()
            .is_some_and(|c| c.token_response.is_some());
        if !has_token || stored.record.server != server_url {
            return Ok(None);
        }
        let server = url::Url::parse(server_url).map_err(|e| e.to_string())?;
        let reach = Reach::for_server(&server);
        validate_metadata(&stored.record.metadata, &stored.record.issuer, reach)?;
        Ok(Some(Grant {
            pool: pool.clone(),
            key: key.clone(),
            integration_id: integration_id.to_string(),
            server,
            http: net::client(reach)?,
        }))
    }

    async fn read(&self) -> Result<Stored, GrantError> {
        load(&self.pool, &self.key, &self.integration_id)
            .await
            .map_err(GrantError::Transient)?
            .filter(|s| url::Url::parse(&s.record.server).ok().as_ref() == Some(&self.server))
            .ok_or(GrantError::Reauthorize)
    }

    /// The secrets of the stored grant, by what they are; none if unreadable.
    pub async fn secrets(&self) -> Vec<(&'static str, String)> {
        let Ok(Stored { record, .. }) = self.read().await else {
            return Vec::new();
        };
        let tokens = record.credentials.and_then(|c| c.token_response);
        let refresh = tokens.as_ref().and_then(|t| t.refresh_token());
        let secrets = [
            ("client secret", record.client_secret),
            ("refresh token", refresh.map(|t| t.secret().clone())),
            (
                "access token",
                tokens.as_ref().map(|t| t.access_token().secret().clone()),
            ),
        ];
        let known = |(name, value): (_, Option<String>)| Some((name, value?));
        secrets.into_iter().filter_map(known).collect()
    }

    /// A usable access token, refreshing first when it is about to expire.
    pub async fn access_token(&self) -> Result<String, GrantError> {
        match usable_token(&self.read().await?.record) {
            Some(token) => Ok(token),
            None => self.refresh(None).await,
        }
    }

    /// A token other than `rejected`, refreshing unless another caller
    /// already did.
    pub async fn refresh_after(&self, rejected: &str) -> Result<String, GrantError> {
        self.refresh(Some(rejected)).await
    }

    async fn refresh(&self, rejected: Option<&str>) -> Result<String, GrantError> {
        let lock = grant_lock(&self.integration_id);
        let _held = lock.lock().await;
        let stored = self.read().await?;
        if let Some(current) = usable_token(&stored.record) {
            if rejected != Some(current.as_str()) {
                return Ok(current);
            }
        }
        let creds = stored
            .record
            .credentials
            .as_ref()
            .ok_or(GrantError::Reauthorize)?;
        let refresh = creds
            .token_response
            .as_ref()
            .and_then(|t| t.refresh_token())
            .cloned()
            .ok_or(GrantError::Reauthorize)?;
        let scopes = creds.granted_scopes.clone();
        let client = exchange_client(&stored.record).map_err(GrantError::Transient)?;
        let mut request = client
            .exchange_refresh_token(&refresh)
            .add_extra_param("resource", self.server.to_string());
        for scope in &scopes {
            request = request.add_scope(Scope::new(scope.clone()));
        }
        let mut fresh: OAuthTokenResponse = match request
            .request_async(&GuardedOAuthClient(self.http.clone()))
            .await
        {
            Ok(token) => token,
            Err(e @ oauth2::RequestTokenError::ServerResponse(_))
                if refusal_needs_user(&exchange_error(&e)) =>
            {
                return Err(GrantError::Reauthorize)
            }
            Err(e) => {
                return Err(GrantError::Transient(format!(
                    "token refresh failed: {}",
                    exchange_error(&e)
                )))
            }
        };
        if fresh.refresh_token().is_none() {
            fresh.set_refresh_token(Some(refresh));
        }
        let access = fresh.access_token().secret().clone();
        let granted = fresh
            .scopes()
            .map(|s| s.iter().map(|s| s.to_string()).collect())
            .unwrap_or(scopes);
        if stored.record.metadata.registration_endpoint.is_none()
            && !creds.granted_scopes.is_empty()
            && !setup::valid_selection(&creds.granted_scopes, &granted)
        {
            return Err(GrantError::Reauthorize);
        }
        let mut record = stored.record;
        record.credentials = Some(StoredCredentials::new(
            record.client_id.clone(),
            Some(fresh),
            granted,
            Some(now_secs()),
        ));
        let saved = save(
            &self.pool,
            &self.key,
            &self.integration_id,
            &record,
            Some(stored.version),
        )
        .await
        .map_err(GrantError::Transient)?;
        if saved {
            return Ok(access);
        }
        usable_token(&self.read().await?.record).ok_or(GrantError::Reauthorize)
    }
}

/// Deletes the grant and, best effort, revokes its tokens (RFC 7009).
pub async fn forget(pool: &SqlitePool, key: &CredentialKey, integration_id: &str) {
    let blob = match db::take_mcp_oauth_record(pool, integration_id).await {
        Ok(Some(blob)) => blob,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(integration_id, error = %e, "mcp oauth: record delete failed");
            return;
        }
    };
    let Ok(record) = decode_record(key, &blob) else {
        return;
    };
    if let Err(e) = revoke(&record).await {
        tracing::warn!(integration_id, error = %e, "mcp oauth: revocation failed");
    }
}

/// Revokes and drops grants left behind by integrations deleted elsewhere.
pub async fn sweep_orphans(pool: &SqlitePool, key: &CredentialKey) {
    for id in db::orphan_mcp_oauth_ids(pool).await.unwrap_or_default() {
        forget(pool, key, &id).await;
    }
}

async fn revoke(record: &OAuthRecord) -> Result<(), String> {
    let Some(endpoint) = revocation_endpoint(&record.metadata) else {
        return Ok(());
    };
    let Some(token) = record
        .credentials
        .as_ref()
        .and_then(|c| c.token_response.as_ref())
    else {
        return Ok(());
    };
    let url = url::Url::parse(endpoint).map_err(|e| e.to_string())?;
    let reach = url::Url::parse(&record.server)
        .map(|server| Reach::for_server(&server))
        .unwrap_or(Reach { loopback: false });
    net::check_url(endpoint, reach)?;
    let http = net::client(reach)?;
    let mut tokens = vec![(
        oauth2::TokenResponse::access_token(token).secret().clone(),
        "access_token",
    )];
    if let Some(refresh) = oauth2::TokenResponse::refresh_token(token) {
        tokens.insert(0, (refresh.secret().clone(), "refresh_token"));
    }
    // Manual client secrets are bound to the confirmed token endpoint only.
    let secret = record
        .client_secret
        .as_ref()
        .filter(|_| record.metadata.registration_endpoint.is_some());
    for (value, hint) in tokens {
        let body = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            form.append_pair("token", &value)
                .append_pair("token_type_hint", hint);
            if secret.is_none() {
                form.append_pair("client_id", &record.client_id);
            }
            form.finish()
        };
        let mut request = http
            .post(url.as_str())
            .timeout(std::time::Duration::from_secs(10))
            .header("Content-Type", "application/x-www-form-urlencoded");
        if let Some(secret) = secret {
            request = request.basic_auth(&record.client_id, Some(secret));
        }
        let response = request
            .body(body)
            .send()
            .await
            .map_err(|e| RequestFailed::from(e).to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "revocation endpoint answered {}",
                response.status()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> OAuthRecord {
        OAuthRecord {
            attempt: String::new(),
            metadata: Default::default(),
            issuer: "https://as.example".into(),
            server: "https://mcp.example/mcp".into(),
            client_id: "client".into(),
            client_secret: None,
            redirect_uri: "http://localhost/cb".into(),
            scopes: vec![],
            credentials: None,
        }
    }

    fn tokens(token: serde_json::Value) -> Option<StoredCredentials> {
        let token = serde_json::from_value(token).unwrap();
        Some(StoredCredentials::new(
            "client".into(),
            Some(token),
            vec![],
            None,
        ))
    }

    #[tokio::test]
    async fn grant_commit_refuses_a_canvas_retired_after_context_validation() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::config::DatabaseConfig {
            path: dir.path().join("canvas.db").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let store = dir.path().join("users.db");
        let pool = db::user_store::open(&config, store.to_str(), db::DEFAULT_CANVAS_ID)
            .await
            .unwrap();
        let viewer = db::create_user(&pool, "viewer").await.unwrap();
        let canvas = db::create_canvas(&pool, "Shared", &viewer.id)
            .await
            .unwrap();
        let agent = db::create_agent(&pool, db::NewAgent::new("Agent"))
            .await
            .unwrap();
        let server = "https://mcp.example/mcp";
        let config = serde_json::json!({"server_target": server, "server_kind": "http", "auth": "oauth", "status": "needs_authorization"}).to_string();
        let row = db::create_attached_integration(
            &pool,
            &db::NewAttachedIntegration::by_agent("mcp", "Tools", &config, &agent.id),
        )
        .await
        .unwrap();
        let key = CredentialKey::from_secret("disposable-fixture-key");
        let mut record = record();
        assert!(save(&pool, &key, &row.id, &record, None).await.unwrap());
        let original = db::get_mcp_oauth_record(&pool, &row.id)
            .await
            .unwrap()
            .unwrap();
        let inline = InlineContext {
            user_id: viewer.id,
            agent_id: agent.id,
            canvas_id: canvas.id,
            server: server.into(),
        };
        assert!(
            db::may_use_canvas(&pool, &inline.canvas_id, &inline.user_id)
                .await
                .unwrap()
        );
        assert!(db::retire_canvas(&pool, &inline.canvas_id, &inline.user_id)
            .await
            .unwrap());
        record.credentials =
            tokens(serde_json::json!({"token_type": "bearer", "access_token": "fixture"}));
        let result =
            store_completed_grant(&pool, &key, &row.id, &record, original.1, Some(&inline)).await;
        assert!(matches!(result, Err(CallbackError::InlineContextChanged)));
        assert_eq!(
            db::get_mcp_oauth_record(&pool, &row.id).await.unwrap(),
            Some(original)
        );
        let waiters: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mcp_authorization_waiters")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(waiters, 0);
    }

    #[tokio::test]
    async fn a_refusal_that_echoes_the_request_shows_no_secret() {
        use super::super::{Auth, RemoteClient};
        use wiremock::{matchers, Mock, MockServer, Request, ResponseTemplate};
        const SECRETS: [&str; 4] = ["at/s3cret", "rt+s3cret", "cs s3cret", "url/s3cret"];
        let server = MockServer::start().await;
        let echo = |request: &Request| {
            let token = request.headers["authorization"].to_str().unwrap();
            let [_, refresh, client, url] = SECRETS;
            let text = format!("got {token}, know {refresh} {client} {url} at%2Fs3cret");
            match request.url.path() {
                "/text" => ResponseTemplate::new(500).set_body_string(text),
                "/json" => ResponseTemplate::new(403).set_body_raw(
                    serde_json::json!({"seen": {"h": [text]}})
                        .to_string()
                        .replace('/', "\\/"),
                    "application/json",
                ),
                _ => ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "error": {"code": -1, "message": text}
                })),
            }
        };
        Mock::given(matchers::any())
            .respond_with(echo)
            .mount(&server)
            .await;
        let [access, refresh, client_secret, url] = SECRETS;
        let pool = crate::test_support::pool().await;
        let key = CredentialKey::from_secret("disposable-fixture-key");
        let grant = Grant {
            pool: pool.clone(),
            key: key.clone(),
            integration_id: "i".into(),
            server: url::Url::parse(&server.uri()).unwrap(),
            http: reqwest::Client::new(),
        };
        let record = OAuthRecord {
            server: server.uri(),
            client_secret: Some(client_secret.into()),
            credentials: tokens(serde_json::json!({
                "token_type": "bearer", "access_token": "a newer one", "refresh_token": refresh
            })),
            ..record()
        };
        assert!(save(&pool, &key, "i", &record, None).await.unwrap());
        for (auth, known) in [
            (Auth::Grant(grant), &SECRETS[..]),
            (Auth::Bearer(access.into()), &[access, url]),
        ] {
            let client = RemoteClient {
                http: reqwest::Client::new(),
                stream_http: reqwest::Client::new(),
                auth: Arc::new(auth),
                needs_auth: Default::default(),
                url_secrets: Arc::new(HashMap::from([("KEY".into(), url.into())])),
                sent: Default::default(),
            };
            for path in ["text", "json", "rpc"] {
                let uri = format!("{}/{path}", server.uri());
                let ping = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
                let ping = serde_json::from_value(ping).unwrap();
                let headers = HashMap::new();
                let sent = client.post_once(&uri, &ping, None, Some(access), &headers);
                let shown = match sent.await {
                    Err(error) => error.to_string(),
                    Ok(answer) => format!("{answer:?}"),
                };
                assert!(
                    shown.contains("got Bearer {credential:sent token}"),
                    "{shown}"
                );
                for secret in known.iter().chain([&"at%2Fs3cret"]) {
                    assert!(!shown.contains(secret), "{path}: {shown}");
                }
            }
        }
    }

    #[tokio::test]
    async fn only_a_401_on_the_refreshed_token_flags_the_grant() {
        use wiremock::{matchers, Mock, MockServer, ResponseTemplate};
        let issuer = MockServer::start().await;
        let fresh = serde_json::json!({
            "access_token": "fresh", "token_type": "Bearer", "expires_in": 3600
        });
        Mock::given(matchers::path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fresh))
            .mount(&issuer)
            .await;
        let pool = crate::test_support::pool().await;
        let key = CredentialKey::from_secret("disposable-fixture-key");
        let token = serde_json::json!({
            "token_type": "bearer", "access_token": "stale", "refresh_token": "r"
        });
        let mut record = OAuthRecord {
            issuer: issuer.uri(),
            server: format!("{}/mcp", issuer.uri()),
            credentials: tokens(token),
            ..record()
        };
        record.metadata.authorization_endpoint = format!("{}/authorize", issuer.uri());
        record.metadata.token_endpoint = format!("{}/token", issuer.uri());
        record.metadata.code_challenge_methods_supported = Some(vec!["S256".into()]);
        assert!(save(&pool, &key, "i", &record, None).await.unwrap());
        let grant = Grant::load(&pool, &key, "i", &record.server).await;
        let client = super::super::RemoteClient {
            http: reqwest::Client::new(),
            stream_http: reqwest::Client::new(),
            auth: Arc::new(super::super::Auth::Grant(grant.unwrap().unwrap())),
            needs_auth: Default::default(),
            url_secrets: Default::default(),
            sent: Default::default(),
        };
        let flagged = || client.needs_auth.load(std::sync::atomic::Ordering::SeqCst);
        let seen = std::sync::Mutex::new(Vec::new());
        let attempt = |accepted: Option<&'static str>| {
            let seen = &seen;
            move |token: Option<String>| {
                let ok = token.as_deref() == accepted;
                seen.lock().unwrap().push(token.unwrap());
                async move {
                    match ok {
                        true => Ok(()),
                        false => Err(super::super::server_error("HTTP 401 Unauthorized")),
                    }
                }
            }
        };
        assert!(client.with_auth(attempt(Some("fresh"))).await.is_ok());
        assert_eq!(*seen.lock().unwrap(), ["stale", "fresh"]);
        assert!(!flagged());
        seen.lock().unwrap().clear();
        let denied = client.with_auth(attempt(None)).await;
        assert!(matches!(&denied, Err(e) if super::super::unauthorized(e)));
        assert_eq!(*seen.lock().unwrap(), ["fresh", "fresh"]);
        assert!(flagged());
    }

    #[tokio::test]
    async fn a_failed_token_request_names_only_the_step() {
        let (_closed, base) = crate::test_support::closed_port();
        let mut record = record();
        record.metadata.token_endpoint = format!("{base}/token?key=s3cret");
        let refresh = oauth2::RefreshToken::new("r".into());
        let sent = exchange_client(&record)
            .unwrap()
            .exchange_refresh_token(&refresh)
            .request_async(&GuardedOAuthClient(reqwest::Client::new()))
            .await;
        let error = exchange_error(&sent.unwrap_err());
        assert_eq!(error, "request failed (connection_refused)");
    }

    #[test]
    fn challenge_params_parse_quoted_and_bare_values() {
        let h = r#"Bearer error="invalid_token", resource_metadata="https://a.example/.well-known/oauth-protected-resource", scope="read write""#;
        assert_eq!(
            quoted_param(h, "resource_metadata").as_deref(),
            Some("https://a.example/.well-known/oauth-protected-resource")
        );
        assert_eq!(quoted_param(h, "scope").as_deref(), Some("read write"));
        assert_eq!(
            quoted_param("Bearer scope=read", "scope").as_deref(),
            Some("read")
        );
        assert_eq!(quoted_param("Bearer", "scope"), None);
    }

    #[test]
    fn well_known_inserts_the_resource_path() {
        let base = url::Url::parse("https://a.example/v1/mcp?x=1").unwrap();
        assert_eq!(
            well_known(&base, "oauth-protected-resource", true),
            "https://a.example/.well-known/oauth-protected-resource/v1/mcp"
        );
        assert_eq!(
            well_known(&base, "oauth-protected-resource", false),
            "https://a.example/.well-known/oauth-protected-resource"
        );
    }

    #[test]
    fn record_debug_never_prints_tokens() {
        let token = serde_json::json!({"token_type": "bearer", "access_token": "secret-access"});
        let record = OAuthRecord {
            client_secret: Some("secret-client".into()),
            credentials: tokens(token),
            ..record()
        };
        let shown = format!("{record:?}");
        assert!(!shown.contains("secret-access") && !shown.contains("secret-client"));
    }

    #[test]
    fn protected_resource_metadata_must_name_this_server() {
        let server = url::Url::parse("https://mcp.example/v1/mcp").unwrap();
        for good in [
            "https://mcp.example/v1/mcp",
            "https://mcp.example/v1/mcp/",
            "https://mcp.example",
            "https://mcp.example/v1",
        ] {
            assert!(resource_matches(good, &server), "{good}");
        }
        for bad in [
            "https://evil.example/v1/mcp",
            "http://mcp.example/v1/mcp",
            "https://mcp.example/v1/mc",
            "https://mcp.example/other",
            "https://mcp.example/v1/mcp?x=1",
            "",
        ] {
            assert!(!resource_matches(bad, &server), "{bad}");
        }
    }

    #[test]
    fn callback_iss_is_checked_against_the_bound_issuer() {
        let mut record = record();
        assert!(check_issuer(&record, None).is_ok());
        assert!(check_issuer(&record, Some("https://as.example/")).is_ok());
        assert!(check_issuer(&record, Some("https://evil.example")).is_err());
        record.metadata.additional_fields.insert(
            "authorization_response_iss_parameter_supported".into(),
            serde_json::json!(true),
        );
        assert!(check_issuer(&record, None).is_err());
    }
}
