//! GitHub App authentication.
//!
//! Installation tokens are minted scoped to exactly the installed repos
//! (unlike OAuth's all-or-nothing `repo` scope), so agent `bash` can't reach
//! a repo outside the installation. Minted via a short-lived RS256 App JWT;
//! [`GithubTokenCache`] caches the ~1h token, re-minting near expiry, from
//! [`AppCreds`] resolved per call from the encrypted `github_app` DB row or
//! config/env.

use crate::config::GithubConfig;
use crate::credentials::CredentialKey;
use serde::Deserialize;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tokio::task::AbortHandle;

/// App identity + signing key this instance authenticates as; decrypted PEM
/// lives only here, redacted in `Debug`, never copied into `GithubConfig`.
#[derive(Clone)]
pub struct AppCreds {
    /// Numeric App id (the JWT `iss`), as a string for signing.
    pub app_id: String,
    /// App slug — install URL + `{slug}[bot]` commit identity.
    pub slug: String,
    /// App private key (PEM), decrypted.
    pub private_key_pem: String,
    /// REST API base (github.com or a test mock).
    pub api_base: String,
    /// github.com base (the install-URL host).
    pub github_base: String,
}

impl std::fmt::Debug for AppCreds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppCreds")
            .field("app_id", &self.app_id)
            .field("slug", &self.slug)
            .field("private_key_pem", &"[REDACTED]")
            .field("api_base", &self.api_base)
            .field("github_base", &self.github_base)
            .finish()
    }
}

/// Outcome of [`resolve_app_credentials`].
pub enum Resolve {
    /// Usable App credentials (from the DB registration or from config/env).
    Resolved(AppCreds),
    /// `github_app` row exists but its key won't decrypt. Hard stop — never
    /// falls back to config, which could mint tokens as a different App.
    Unreadable,
    /// No App provisioned anywhere — the feature is simply off.
    NotProvisioned,
}

/// Resolve App credentials: DB `github_app` row takes precedence over
/// config/env; an undecryptable row hard stops instead of falling back.
pub async fn resolve_app_credentials(
    pool: &SqlitePool,
    cfg: &GithubConfig,
    key: &CredentialKey,
) -> Resolve {
    match crate::db::get_github_app(pool).await {
        Ok(Some(app)) => match crate::credentials::decrypt(key, &app.enc_private_key) {
            Ok(pem) => Resolve::Resolved(AppCreds {
                app_id: app.app_id.to_string(),
                slug: app.slug,
                private_key_pem: pem,
                api_base: cfg.api_base.clone(),
                github_base: cfg.github_base.clone(),
            }),
            Err(_) => Resolve::Unreadable,
        },
        Ok(None) => match (&cfg.app_id, &cfg.app_slug, &cfg.private_key) {
            (Some(app_id), Some(slug), Some(pem)) => Resolve::Resolved(AppCreds {
                app_id: app_id.clone(),
                slug: slug.clone(),
                private_key_pem: pem.clone(),
                api_base: cfg.api_base.clone(),
                github_base: cfg.github_base.clone(),
            }),
            _ => Resolve::NotProvisioned,
        },
        // Fail closed: DB read error must not fall back to config (wrong App).
        Err(e) => {
            tracing::error!(error = %e, "failed to read github_app registration");
            Resolve::Unreadable
        }
    }
}

/// App captured from the manifest-conversion response; plaintext secrets live
/// here only until [`store_captured_app`] encrypts them for the DB.
pub struct CapturedApp {
    pub app_id: i64,
    pub slug: String,
    pub client_id: Option<String>,
    pub private_key_pem: String,
    pub client_secret: Option<String>,
    pub webhook_secret: Option<String>,
    pub owner_login: Option<String>,
}

/// Build the GitHub App manifest server-side, so permissions/URLs can't be
/// tampered client-side. Permissions are the canvas minimum (contents/PRs/
/// issues write + `metadata:read`); `hook_attributes` omitted — no webhooks.
pub fn build_app_manifest(install_callback_url: &str, app_url: &str) -> serde_json::Value {
    let redirect_url =
        install_callback_url.replace("/auth/github/callback", "/auth/github/app/callback");
    // Host+port for a human-readable App name; falls back if URL doesn't parse.
    let host = url::Url::parse(install_callback_url)
        .ok()
        .and_then(|u| {
            u.host_str().map(|h| match u.port() {
                Some(p) => format!("{h}:{p}"),
                None => h.to_string(),
            })
        })
        .unwrap_or_else(|| "self-hosted".to_string());
    serde_json::json!({
        "name": format!("Saturn ({host})"),
        "url": app_url,
        "redirect_url": redirect_url,
        "callback_urls": [install_callback_url],
        "setup_url": install_callback_url,
        "public": false,
        "default_permissions": {
            "contents": "write",
            "pull_requests": "write",
            "issues": "write",
            "metadata": "read"
        },
        "default_events": []
    })
}

#[derive(Deserialize)]
struct ConversionResp {
    id: i64,
    slug: String,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    webhook_secret: Option<String>,
    pem: String,
    #[serde(default)]
    owner: Option<ConversionOwner>,
}

#[derive(Deserialize)]
struct ConversionOwner {
    login: String,
}

/// Exchange a single-use manifest `code` for the new App's credentials.
/// `code` IS the auth — unauthenticated POST, no App JWT.
///
/// SECURITY: never log `code` or the response (carries the private key).
/// Errors surface HTTP status only — not `reqwest`'s error `Display` (embeds
/// the code in the URL) nor the response body.
pub async fn exchange_manifest_code(api_base: &str, code: &str) -> Result<CapturedApp, String> {
    let url = format!("{api_base}/app-manifests/{code}/conversions");
    let resp = reqwest::Client::new()
        .post(&url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "saturn")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| "manifest conversion request failed".to_string())?;
    if !resp.status().is_success() {
        return Err(format!("manifest conversion returned {}", resp.status()));
    }
    let parsed: ConversionResp = resp
        .json()
        .await
        .map_err(|_| "manifest conversion response decode failed".to_string())?;
    Ok(CapturedApp {
        app_id: parsed.id,
        slug: parsed.slug,
        client_id: parsed.client_id,
        private_key_pem: parsed.pem,
        client_secret: parsed.client_secret,
        webhook_secret: parsed.webhook_secret,
        owner_login: parsed.owner.map(|o| o.login),
    })
}

/// Encrypt and persist a captured App as this instance's registration;
/// `source` records provenance (e.g. `"manifest"`).
pub async fn store_captured_app(
    pool: &SqlitePool,
    key: &CredentialKey,
    captured: &CapturedApp,
    source: &str,
    connected_by_user_id: Option<&str>,
) -> Result<(), sqlx::Error> {
    let enc_private_key = crate::credentials::encrypt(key, &captured.private_key_pem);
    let enc_client_secret = captured
        .client_secret
        .as_deref()
        .map(|s| crate::credentials::encrypt(key, s));
    let enc_webhook_secret = captured
        .webhook_secret
        .as_deref()
        .map(|s| crate::credentials::encrypt(key, s));
    crate::db::save_github_app(
        pool,
        captured.app_id,
        &captured.slug,
        captured.client_id.as_deref(),
        &enc_private_key,
        enc_client_secret.as_deref(),
        enc_webhook_secret.as_deref(),
        Some(source),
        captured.owner_login.as_deref(),
        connected_by_user_id,
    )
    .await?;
    Ok(())
}

/// Resolved GitHub auth for the bash tool + system prompt: installation token
/// (or PAT) plus commit identity. `token` is redacted in `Debug`, never
/// serialized.
#[derive(Clone)]
pub struct GithubAuth {
    /// Installation access token (short-lived) or the PAT. Injected as `GH_TOKEN`.
    pub token: String,
    /// Account the credential acts on — the installed org/user (App) or the
    /// token owner (PAT). Shown to the agent.
    pub account_login: String,
    /// Git author/committer name: `"{app_slug}[bot]"` (App) or the token
    /// owner's login (PAT).
    pub bot_login: String,
    /// `noreply` commit email for the acting account.
    pub bot_email: String,
    /// Repos this agent can act on: `None` = full installation,
    /// `Some` = restricted set (canvas pool ∪ this agent's extras).
    /// Always `None` under PAT auth — a PAT can't be down-scoped.
    pub effective_repos: Option<Vec<String>>,
    /// True when `token` is a personal access token, not an App token.
    pub pat: bool,
}

impl std::fmt::Debug for GithubAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubAuth")
            .field("token", &"[REDACTED]")
            .field("account_login", &self.account_login)
            .field("bot_login", &self.bot_login)
            .field("bot_email", &self.bot_email)
            .field("effective_repos", &self.effective_repos)
            .field("pat", &self.pat)
            .finish()
    }
}

/// Metadata returned by `GET /app/installations/{id}`, captured at connect time.
#[derive(Debug, Clone)]
pub struct InstallationMeta {
    pub account_login: String,
    pub account_type: Option<String>,
    pub app_slug: String,
    pub repository_selection: Option<String>,
    /// `{app_slug}[bot]` account id, used to build the `noreply` commit email.
    pub bot_user_id: Option<i64>,
}

/// Current epoch seconds; isolated so tests can inject `now`.
pub(crate) fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(serde::Serialize)]
struct AppClaims {
    iat: i64,
    exp: i64,
    iss: String,
}

/// Mint a short-lived RS256 App JWT. `iat` is backdated 60s for clock skew;
/// `exp` is 9 minutes out (GitHub rejects > 10).
pub fn mk_app_jwt(app_id: &str, private_key_pem: &str, now: i64) -> Result<String, String> {
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    let claims = AppClaims {
        iat: now - 60,
        exp: now + 540,
        iss: app_id.to_string(),
    };
    let key = EncodingKey::from_rsa_pem(private_key_pem.as_bytes())
        .map_err(|e| format!("invalid GitHub App private key: {e}"))?;
    encode(&Header::new(Algorithm::RS256), &claims, &key)
        .map_err(|e| format!("failed to sign App JWT: {e}"))
}

/// GitHub-minus-local clock offset (secs), learned from `Date` response
/// headers. A drifted host clock (e.g. a microVM after host sleep) makes
/// GitHub 401 every JWT while all other TLS traffic still works; minting
/// time claims on GitHub's clock instead of ours absorbs that.
static GITHUB_CLOCK_OFFSET_SECS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);

/// Local `now` shifted onto GitHub's clock for JWT time claims and
/// token-expiry comparisons.
fn github_now(now: i64) -> i64 {
    now + GITHUB_CLOCK_OFFSET_SECS.load(std::sync::atomic::Ordering::Relaxed)
}

/// GitHub-minus-local offset from a response's `Date` header, if parseable.
fn server_date_offset(headers: &reqwest::header::HeaderMap, local_now: i64) -> Option<i64> {
    let date = headers.get(reqwest::header::DATE)?.to_str().ok()?;
    let server = chrono::DateTime::parse_from_rfc2822(date).ok()?;
    Some(server.timestamp() - local_now)
}

/// Store the offset observed on a 401; true when it moved enough (>30s) that
/// re-minting the JWT on the corrected clock could flip the verdict.
fn learn_clock_offset(headers: &reqwest::header::HeaderMap, local_now: i64) -> bool {
    let Some(offset) = server_date_offset(headers, local_now) else {
        return false;
    };
    let prev = GITHUB_CLOCK_OFFSET_SECS.swap(offset, std::sync::atomic::Ordering::Relaxed);
    if (offset - prev).abs() > 30 {
        tracing::warn!(
            offset_secs = offset,
            "GitHub clock offset detected (skewed local clock?); re-minting App JWT on GitHub's clock"
        );
        return true;
    }
    false
}

/// Send a JWT-authed request; on a 401 that a `Date`-derived clock correction
/// could explain, retry once with a JWT minted on GitHub's clock. A genuine
/// 401 (App deleted / key revoked) still comes back as 401.
async fn send_jwt_authed<F>(
    creds: &AppCreds,
    now: i64,
    build: F,
) -> Result<reqwest::Response, String>
where
    F: Fn(&str) -> reqwest::RequestBuilder,
{
    let jwt = mk_app_jwt(&creds.app_id, &creds.private_key_pem, github_now(now))?;
    let resp = build(&jwt)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    if resp.status().as_u16() != 401 || !learn_clock_offset(resp.headers(), now) {
        return Ok(resp);
    }
    let jwt = mk_app_jwt(&creds.app_id, &creds.private_key_pem, github_now(now))?;
    build(&jwt)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))
}

#[derive(Deserialize)]
struct InstallationTokenResp {
    token: String,
    /// RFC3339, e.g. `2026-06-17T01:00:00Z`.
    expires_at: String,
}

/// Mint error for a scope GitHub refuses (a repository outside the installation).
pub(crate) const SCOPE_REJECTED: &str = "token mint rejected the repository scope";

/// Whether a mint failed on its repository scope rather than auth or transport.
pub(crate) fn is_scope_rejection(error: &str) -> bool {
    error.starts_with(SCOPE_REJECTED)
}

/// Mint an installation access token, restricted to `repository_ids` when
/// `Some` (numeric ids, so a rename can't drop a repo from scope), full
/// installation when `None`. Returns `(token, expires_at_epoch_secs)`.
pub async fn mint_installation_token(
    creds: &AppCreds,
    installation_id: i64,
    repository_ids: Option<&[i64]>,
    now: i64,
) -> Result<(String, i64), String> {
    let url = format!(
        "{}/app/installations/{}/access_tokens",
        creds.api_base, installation_id
    );
    let mut body = serde_json::Map::new();
    if let Some(ids) = repository_ids {
        body.insert("repository_ids".into(), serde_json::json!(ids));
    }

    let resp = send_jwt_authed(creds, now, |jwt| {
        reqwest::Client::new()
            .post(&url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "saturn")
            .bearer_auth(jwt)
            .json(&body)
            .timeout(Duration::from_secs(15))
    })
    .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if repository_ids.is_some() && status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
            return Err(format!("{SCOPE_REJECTED}: {text}"));
        }
        return Err(format!("token mint returned {status}: {text}"));
    }

    let parsed: InstallationTokenResp = resp
        .json()
        .await
        .map_err(|e| format!("decode failed: {e}"))?;
    let expires_at = parse_rfc3339_secs(&parsed.expires_at)?;
    Ok((parsed.token, expires_at))
}

#[derive(Deserialize)]
struct InstallationResp {
    account: InstallationAccount,
    app_slug: String,
    #[serde(default)]
    repository_selection: Option<String>,
}

#[derive(Deserialize)]
struct InstallationAccount {
    login: String,
    #[serde(rename = "type", default)]
    account_type: Option<String>,
}

#[derive(Deserialize)]
struct BotUser {
    id: i64,
}

/// Fetch installation metadata + the `{slug}[bot]` account id at connect time,
/// keeping the per-turn auth resolver free of extra GitHub calls.
pub async fn fetch_installation(
    creds: &AppCreds,
    installation_id: i64,
    now: i64,
) -> Result<InstallationMeta, String> {
    let url = format!("{}/app/installations/{}", creds.api_base, installation_id);
    let resp = send_jwt_authed(creds, now, |jwt| {
        reqwest::Client::new()
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "saturn")
            .bearer_auth(jwt)
            .timeout(Duration::from_secs(15))
    })
    .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("installation fetch returned {status}: {text}"));
    }
    let inst: InstallationResp = resp
        .json()
        .await
        .map_err(|e| format!("decode failed: {e}"))?;

    // Best-effort: failure falls back to a slug-only email, not a failed connect.
    let jwt = mk_app_jwt(&creds.app_id, &creds.private_key_pem, github_now(now))?;
    let bot_login = format!("{}[bot]", inst.app_slug);
    let bot_user_id = fetch_bot_user_id(creds, &jwt, &bot_login).await;

    Ok(InstallationMeta {
        account_login: inst.account.login,
        account_type: inst.account.account_type,
        app_slug: inst.app_slug,
        repository_selection: inst.repository_selection,
        bot_user_id,
    })
}

async fn fetch_bot_user_id(creds: &AppCreds, jwt: &str, bot_login: &str) -> Option<i64> {
    let url = format!("{}/users/{}", creds.api_base, bot_login);
    let resp = reqwest::Client::new()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "saturn")
        .bearer_auth(jwt)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<BotUser>().await.ok().map(|u| u.id)
}

/// Parse an RFC3339 timestamp to epoch seconds.
fn parse_rfc3339_secs(s: &str) -> Result<i64, String> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.timestamp())
        .map_err(|e| format!("invalid expires_at {s:?}: {e}"))
}

#[derive(Clone)]
struct CachedToken {
    token: String,
    expires_at: i64,
}

type MintResult = Result<CachedToken, String>;
type MintFuture = Pin<Box<dyn Future<Output = MintResult> + Send>>;
type TokenMinter = dyn Fn(AppCreds, i64, Vec<i64>, i64) -> MintFuture + Send + Sync;

struct MintFlight {
    outcome: Mutex<Option<MintResult>>,
    settled: Notify,
    // Incremented while the cache lock is held, so a zero-waiter cleanup
    // cannot race a new joiner into waiting on an aborted flight.
    waiters: AtomicUsize,
    aborted: AtomicBool,
    mint_abort: StdMutex<Option<AbortHandle>>,
}

struct FlightWaiterGuard {
    cache: GithubTokenCache,
    key: String,
    flight: Arc<MintFlight>,
}

impl Drop for FlightWaiterGuard {
    fn drop(&mut self) {
        if self.flight.waiters.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }

        // The final waiter owns cancellation only while this exact flight is
        // still current. A concurrent join increments under this same lock;
        // it either keeps the live flight or creates a new one after removal.
        #[cfg(test)]
        self.cache.pause_final_waiter_cleanup();
        let mut state = self.cache.inner.lock().expect("token cache mutex poisoned");
        if state
            .flights
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.flight))
            && self.flight.waiters.load(Ordering::SeqCst) == 0
        {
            state.flights.remove(&self.key);
            self.flight.aborted.store(true, Ordering::SeqCst);
            if let Some(abort) = self
                .flight
                .mint_abort
                .lock()
                .expect("mint abort mutex poisoned")
                .as_ref()
            {
                abort.abort();
            }
        }
    }
}

impl MintFlight {
    fn new() -> Self {
        Self {
            outcome: Mutex::new(None),
            settled: Notify::new(),
            waiters: AtomicUsize::new(0),
            aborted: AtomicBool::new(false),
            mint_abort: StdMutex::new(None),
        }
    }

    fn attach_abort(&self, abort: AbortHandle) {
        *self.mint_abort.lock().expect("mint abort mutex poisoned") = Some(abort);
    }

    async fn wait(&self) -> MintResult {
        loop {
            let notified = self.settled.notified();
            if let Some(outcome) = self.outcome.lock().await.clone() {
                return outcome;
            }
            notified.await;
        }
    }
}

/// Stable repo-set cache key: `"ALL"` for empty, else sorted deduped ids.
fn normalize_repository_ids(repository_ids: &[i64]) -> Vec<i64> {
    let mut ids = repository_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn repos_key(repository_ids: &[i64]) -> String {
    let repository_ids = normalize_repository_ids(repository_ids);
    if repository_ids.is_empty() {
        "ALL".to_string()
    } else {
        repository_ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

fn token_key(installation_id: i64, repository_ids: &[i64]) -> String {
    format!("{installation_id}:{}", repos_key(repository_ids))
}

#[derive(Default)]
struct TokenCacheState {
    tokens: HashMap<String, CachedToken>,
    flights: HashMap<String, Arc<MintFlight>>,
}

/// Process-lifetime App-token cache with outcome-bearing per-scope flights.
#[derive(Clone)]
pub struct GithubTokenCache {
    inner: Arc<StdMutex<TokenCacheState>>,
    minter: Arc<TokenMinter>,
    #[cfg(test)]
    final_waiter_hook: Arc<StdMutex<Option<Arc<FinalWaiterHook>>>>,
}

#[cfg(test)]
struct FinalWaiterHook {
    decremented: std::sync::mpsc::SyncSender<()>,
    resume: StdMutex<std::sync::mpsc::Receiver<()>>,
}

impl Default for GithubTokenCache {
    fn default() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(TokenCacheState::default())),
            minter: Arc::new(|creds, installation_id, repository_ids, now| {
                Box::pin(async move {
                    let scope = (!repository_ids.is_empty()).then_some(repository_ids.as_slice());
                    let (token, expires_at) =
                        mint_installation_token(&creds, installation_id, scope, now).await?;
                    Ok(CachedToken { token, expires_at })
                })
            }),
            #[cfg(test)]
            final_waiter_hook: Arc::new(StdMutex::new(None)),
        }
    }
}

impl GithubTokenCache {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn with_test_minter<F, Fut>(minter: F) -> Self
    where
        F: Fn(AppCreds, i64, Vec<i64>, i64) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(String, i64), String>> + Send + 'static,
    {
        Self {
            inner: Arc::new(StdMutex::new(TokenCacheState::default())),
            minter: Arc::new(move |creds, installation_id, repository_ids, now| {
                let future = minter(creds, installation_id, repository_ids, now);
                Box::pin(async move {
                    future
                        .await
                        .map(|(token, expires_at)| CachedToken { token, expires_at })
                })
            }),
            final_waiter_hook: Arc::new(StdMutex::new(None)),
        }
    }

    #[cfg(test)]
    fn set_final_waiter_hook(&self, hook: Option<Arc<FinalWaiterHook>>) {
        *self
            .final_waiter_hook
            .lock()
            .expect("final waiter hook mutex poisoned") = hook;
    }

    #[cfg(test)]
    fn pause_final_waiter_cleanup(&self) {
        let hook = self
            .final_waiter_hook
            .lock()
            .expect("final waiter hook mutex poisoned")
            .clone();
        if let Some(hook) = hook {
            hook.decremented
                .send(())
                .expect("test must await decrement");
            hook.resume
                .lock()
                .expect("final waiter resume mutex poisoned")
                .recv()
                .expect("test must release final waiter cleanup");
        }
    }

    #[cfg(test)]
    async fn test_waiter_count(&self, installation_id: i64, repository_ids: &[i64]) -> usize {
        let ids = normalize_repository_ids(repository_ids);
        let key = token_key(installation_id, &ids);
        let state = self.inner.lock().expect("token cache mutex poisoned");
        state
            .flights
            .get(&key)
            .map_or(0, |flight| flight.waiters.load(Ordering::SeqCst))
    }

    #[cfg(test)]
    async fn test_has_flight(&self, installation_id: i64, repository_ids: &[i64]) -> bool {
        let key = token_key(installation_id, &normalize_repository_ids(repository_ids));
        self.inner
            .lock()
            .expect("token cache mutex poisoned")
            .flights
            .contains_key(&key)
    }

    #[cfg(test)]
    async fn test_cached_token(
        &self,
        installation_id: i64,
        repository_ids: &[i64],
    ) -> Option<String> {
        let key = token_key(installation_id, &normalize_repository_ids(repository_ids));
        self.inner
            .lock()
            .expect("token cache mutex poisoned")
            .tokens
            .get(&key)
            .map(|token| token.token.clone())
    }

    async fn valid_token(&self, key: &str, gh_now: i64) -> Option<String> {
        let state = self.inner.lock().expect("token cache mutex poisoned");
        state
            .tokens
            .get(key)
            .and_then(|cached| (cached.expires_at - gh_now > 60).then(|| cached.token.clone()))
    }

    async fn complete_flight(&self, key: String, flight: Arc<MintFlight>, outcome: MintResult) {
        *flight.outcome.lock().await = Some(outcome.clone());
        {
            let mut state = self.inner.lock().expect("token cache mutex poisoned");
            // A cancelled final waiter removes its flight before aborting the
            // detached task. Never cache a result after that ownership loss.
            if !flight.aborted.load(Ordering::SeqCst) {
                if let Ok(token) = &outcome {
                    state
                        .tokens
                        .retain(|_, cached| cached.expires_at - github_now(now_secs()) > 60);
                    state.tokens.insert(key.clone(), token.clone());
                }
            }
            if state
                .flights
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, &flight))
            {
                state.flights.remove(&key);
            }
        }
        flight.settled.notify_waiters();
    }

    /// Return a valid token for one installation and normalized repository scope.
    /// Contemporaneous callers share success or failure even if the leader cancels.
    pub async fn get_or_mint(
        &self,
        creds: &AppCreds,
        installation_id: i64,
        repository_ids: &[i64],
    ) -> Result<String, String> {
        let now = now_secs();
        let gh_now = github_now(now);
        let repository_ids = normalize_repository_ids(repository_ids);
        let key = token_key(installation_id, &repository_ids);
        if let Some(token) = self.valid_token(&key, gh_now).await {
            return Ok(token);
        }

        let (flight, leader) = {
            let mut state = self.inner.lock().expect("token cache mutex poisoned");
            if let Some(cached) = state.tokens.get(&key) {
                if cached.expires_at - gh_now > 60 {
                    return Ok(cached.token.clone());
                }
            }
            let selected = match state.flights.get(&key) {
                Some(flight) => (flight.clone(), false),
                None => {
                    let flight = Arc::new(MintFlight::new());
                    state.flights.insert(key.clone(), flight.clone());
                    (flight, true)
                }
            };
            // Acquire before releasing the state-selection critical section:
            // final-waiter cleanup and joins then cannot orphan a newcomer.
            selected.0.waiters.fetch_add(1, Ordering::SeqCst);
            selected
        };
        let waiter = FlightWaiterGuard {
            cache: self.clone(),
            key: key.clone(),
            flight: flight.clone(),
        };

        if leader {
            let cache = self.clone();
            let creds = creds.clone();
            let key = key.clone();
            let flight_for_task = flight.clone();
            let minter = self.minter.clone();
            let handle = tokio::spawn(async move {
                let outcome = minter(creds, installation_id, repository_ids, now).await;
                cache.complete_flight(key, flight_for_task, outcome).await;
            });
            flight.attach_abort(handle.abort_handle());
        }

        let outcome = flight.wait().await;
        drop(waiter);
        outcome.map(|cached| cached.token)
    }
}

/// A repository the App is installed on — the universe the canvas pool draws from.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoInfo {
    pub id: i64,
    pub full_name: String,
}

#[derive(Deserialize)]
struct InstallationReposPage {
    repositories: Vec<RepoEntry>,
}

#[derive(Deserialize)]
struct RepoEntry {
    id: i64,
    full_name: String,
}

/// List every repository the App is installed on, paging 100/page. Mints its
/// own full-scope token (bypassing the shared cache, so a settings-page
/// listing can't evict the agents' pool-scoped token).
pub async fn list_installation_repositories(
    creds: &AppCreds,
    installation_id: i64,
    now: i64,
) -> Result<Vec<RepoInfo>, String> {
    let (token, _) = mint_installation_token(creds, installation_id, None, now).await?;
    let client = reqwest::Client::new();
    let mut out = Vec::new();
    // 50-page cap guards runaway pagination; `truncated` flags a silent cutoff.
    let mut truncated = true;
    for page in 1..=50 {
        let url = format!(
            "{}/installation/repositories?per_page=100&page={}",
            creds.api_base, page
        );
        let resp = client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "saturn")
            .bearer_auth(&token)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("repo list returned {status}: {text}"));
        }
        let parsed: InstallationReposPage = resp
            .json()
            .await
            .map_err(|e| format!("decode failed: {e}"))?;
        let n = parsed.repositories.len();
        out.extend(parsed.repositories.into_iter().map(|r| RepoInfo {
            id: r.id,
            full_name: r.full_name,
        }));
        if n < 100 {
            truncated = false;
            break;
        }
    }
    if truncated {
        tracing::warn!(
            count = out.len(),
            "GitHub installation has more repositories than the {}-repo listing cap; \
             some repos are omitted from the pool picker",
            out.len()
        );
    }
    Ok(out)
}

/// The authenticated App from `GET /app`.
#[derive(Debug, Clone)]
pub struct AppInfo {
    pub slug: String,
    pub owner_login: Option<String>,
}

/// Outcome of the JWT-authed `GET /app` liveness probe.
#[derive(Debug)]
pub enum AppProbe {
    /// 2xx — the App exists on GitHub; carries fresh identity.
    Live(AppInfo),
    /// Definitive 401/404 — App deleted (or its key revoked) on GitHub.
    Gone,
    /// Transport error, rate limit, 5xx, or decode failure — act on nothing.
    Indeterminate(String),
}

#[derive(Deserialize)]
struct AppResp {
    slug: String,
    #[serde(default)]
    owner: Option<AppOwner>,
}

#[derive(Deserialize)]
struct AppOwner {
    login: String,
}

/// Probe `GET /app` with the App JWT. Only 401/404 map to `Gone` — every
/// other failure is `Indeterminate` so callers never act on a transient error.
pub async fn fetch_app(creds: &AppCreds, now: i64) -> AppProbe {
    let resp = send_jwt_authed(creds, now, |jwt| {
        reqwest::Client::new()
            .get(format!("{}/app", creds.api_base))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "saturn")
            .bearer_auth(jwt)
            .timeout(Duration::from_secs(10))
    })
    .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return AppProbe::Indeterminate(e),
    };
    let status = resp.status();
    if matches!(status.as_u16(), 401 | 404) {
        return AppProbe::Gone;
    }
    if !status.is_success() {
        return AppProbe::Indeterminate(format!("app fetch returned {status}"));
    }
    match resp.json::<AppResp>().await {
        Ok(a) => AppProbe::Live(AppInfo {
            slug: a.slug,
            owner_login: a.owner.map(|o| o.login),
        }),
        Err(e) => AppProbe::Indeterminate(format!("decode failed: {e}")),
    }
}

/// Token owner from `GET /user`, captured when a PAT is saved or probed.
#[derive(Debug, Clone, PartialEq)]
pub struct PatIdentity {
    pub login: String,
    pub user_id: Option<i64>,
}

/// Outcome of the PAT-authed `GET /user` probe.
#[derive(Debug)]
pub enum PatProbe {
    /// 2xx — the token works; carries fresh owner identity.
    Valid(PatIdentity),
    /// Definitive 401 — token expired, revoked, or wrong.
    Invalid,
    /// Transport error, rate limit, 5xx, or decode failure — act on nothing.
    Indeterminate(String),
}

#[derive(Deserialize)]
struct PatUserResp {
    login: String,
    #[serde(default)]
    id: Option<i64>,
}

/// Probe `GET /user` with a PAT. Only 401 maps to `Invalid` — every other
/// failure is `Indeterminate` so callers never act on a transient error.
/// SECURITY: the token is never logged; errors carry status only.
pub async fn fetch_pat_user(api_base: &str, token: &str) -> PatProbe {
    let resp = reqwest::Client::new()
        .get(format!("{api_base}/user"))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "saturn")
        .bearer_auth(token)
        .timeout(Duration::from_secs(10))
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(_) => return PatProbe::Indeterminate("user probe request failed".to_string()),
    };
    let status = resp.status();
    if status.as_u16() == 401 {
        return PatProbe::Invalid;
    }
    if !status.is_success() {
        return PatProbe::Indeterminate(format!("user probe returned {status}"));
    }
    match resp.json::<PatUserResp>().await {
        Ok(u) => PatProbe::Valid(PatIdentity {
            login: u.login,
            user_id: u.id,
        }),
        Err(e) => PatProbe::Indeterminate(format!("decode failed: {e}")),
    }
}

/// One row of `GET /app/installations`.
#[derive(Debug, Clone, PartialEq)]
pub struct InstallationSummary {
    pub installation_id: i64,
    pub account_login: String,
    pub account_type: Option<String>,
    pub repository_selection: Option<String>,
    /// `suspended_at` non-null on GitHub.
    pub suspended: bool,
}

#[derive(Deserialize)]
struct InstallationListEntry {
    id: i64,
    account: InstallationAccount,
    #[serde(default)]
    repository_selection: Option<String>,
    #[serde(default)]
    suspended_at: Option<String>,
}

/// List every installation of the App (JWT-authed), paging 100/page with a
/// 10-page cap — the GitHub-side truth reconcile converges the local row to.
pub async fn list_app_installations(
    creds: &AppCreds,
    now: i64,
) -> Result<Vec<InstallationSummary>, String> {
    let mut out = Vec::new();
    for page in 1..=10 {
        let url = format!(
            "{}/app/installations?per_page=100&page={}",
            creds.api_base, page
        );
        let resp = send_jwt_authed(creds, now, |jwt| {
            reqwest::Client::new()
                .get(&url)
                .header("Accept", "application/vnd.github+json")
                .header("User-Agent", "saturn")
                .bearer_auth(jwt)
                .timeout(Duration::from_secs(10))
        })
        .await?;
        if !resp.status().is_success() {
            return Err(format!("installation list returned {}", resp.status()));
        }
        let parsed: Vec<InstallationListEntry> = resp
            .json()
            .await
            .map_err(|e| format!("decode failed: {e}"))?;
        let n = parsed.len();
        out.extend(parsed.into_iter().map(|i| InstallationSummary {
            installation_id: i.id,
            account_login: i.account.login,
            account_type: i.account.account_type,
            repository_selection: i.repository_selection,
            suspended: i.suspended_at.is_some(),
        }));
        if n < 100 {
            break;
        }
    }
    Ok(out)
}

/// Uninstall the App from an account: `DELETE /app/installations/{id}`.
/// 404 counts as success — the installation is already gone on GitHub.
pub async fn delete_installation(
    creds: &AppCreds,
    installation_id: i64,
    now: i64,
) -> Result<(), String> {
    let resp = send_jwt_authed(creds, now, |jwt| {
        reqwest::Client::new()
            .delete(format!(
                "{}/app/installations/{}",
                creds.api_base, installation_id
            ))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "saturn")
            .bearer_auth(jwt)
            .timeout(Duration::from_secs(10))
    })
    .await?;
    let status = resp.status();
    if status.is_success() || status.as_u16() == 404 {
        return Ok(());
    }
    Err(format!("installation delete returned {status}"))
}

/// Unit-test fixtures shared with `github_reconcile` tests.
#[cfg(test)]
pub(crate) mod test_support {
    /// Serializes tests touching the process-global GitHub clock offset.
    pub(crate) fn clock_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        &LOCK
    }

    pub(crate) fn set_clock_offset(secs: i64) {
        super::GITHUB_CLOCK_OFFSET_SECS.store(secs, std::sync::atomic::Ordering::Relaxed);
    }

    // Throwaway 2048-bit RSA key, generated solely for these tests.
    pub(crate) const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----\n\
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDAN+c2EN/RD7Vg\n\
JTY3bmzDbqPewwYAtQ2WrGIGN3Ie4iucoDaP8U27nrl1xLYyOIcx6DjTMnna0O4R\n\
VZ5eS7dFRHG+z0NPJnLV39XgoiFvbSuUaUOagic7JD4DkGPGFA4Oz9XFyCEDpZlp\n\
ntQJ8KgbPQk0nFZN4r4+oMNnqXbPvjZM7NqTT5h00rAb86/XJJ1NjtRTtZoATd83\n\
4zBGyUsjhcGeaERYywUKvFLb8iEiASTME0f1GYuOiWgQ/xqsqSvVsLnGTHjlifnT\n\
1Myeq0TsK8wm/i3PwMQEuxW5RFJYuQUv6JFXWkyZoYO4rJLH7gSzTt312YGcTxwe\n\
mgSNGsoFAgMBAAECggEALOLhEzcNjPxmFnWaG4elzl1f1v0jwbaF3dGTcnAwLhYS\n\
qRigpSxsQovmMyIkicW5jGX2HxuCaR6w+UtNGCgGPB6nkS9FQI5x8o+6miJCPIr5\n\
ykZqiwIptx3XfW2SXwb/4WWXPgBl9TwOfyOf0FJqbzHpnGeFn9p7IpTYDLT+EbSp\n\
xl65rI6R9VIk7EKV8UEINRQfNOcLUJDWcbtfg9dEhPq7C+LJkTnbhn/npfpLwt7e\n\
VPI19Z4b4/lBi1u5kkNJh2ttuhSloVJ/rwEblCFZhWsB2cCikFIPGy0Ag7XJcRkL\n\
THlvsLzBSBuEVh6pNSxt9ZyhAKiUZLT3RScJ1fQ1YQKBgQDjmQpBd38FeA8ar6qr\n\
36+yd9mAPLljITrSDyqkVq3hVODOkBzqbSmGgf12KZwCySr2GKLqDwA4jJv9bk7t\n\
h0DtXWw0ZKEolLDk0I6R5ouhPFZHxzQ7wwATrS8wuCJdmsBtSgDltv0TfUpTK/y5\n\
MxhjU9PQ5Sfvau5EINcGIXiEPwKBgQDYNJzgYWXPRpCPbX9xosPY7zIcq7CaChhr\n\
ukm4x/soB6orBCkAdfHXYq7Vo7elJwLbzUHh2XOg200BpHk6KRKrOJ6hZE5QFQcZ\n\
iZ4bUUQ2PeBebFOTSdTnykvdxCN5x25IUOH68jA5ss8nJ5oMXorn3NPudyyaIjvX\n\
sCx2PaHQuwKBgQCvJsCIvzBmgg2FqPi8SmmI+8jLcm/tBM6ih392dypbRZm3/Znz\n\
Is0ZMYJgZAcm8a95Ml51p9OwsSz+rNxa2YKy6PlznJmVhFBZ1tJRH84G6Esx8/CT\n\
qS6u9dFiOeJgjM5XjOMB5X//dqUzOp/D2rmC/yj8Es5X5r+0eF1h33JCuwKBgD7w\n\
IfLXp5GNUyvNjloALc8K4qWh/Uj6Q12o3ykhXiWrBYh8L4toyjwPCCI9BIrZLmXZ\n\
/KHIcXaUIHin7npV1o9tbhBBaOK7HFP80b/WCmtX2+bg1ft8dLP9GdS28jTTL3Fx\n\
yjcJJazGNrOJPbj4FKumhzNWEe/Uo2MIcAkDrAVdAoGBANtkjivp8Qq2hlxYumo0\n\
1LgNWdTnc7eROgAJlen/PJGCBHQWJw0GM6AOVMlSP6UN/V9fI7uA1d0zD0PIYXOG\n\
cnkYwYoKT1EJ2jDdBuNm2ZVl7gVYkf1Da4ayo/9U4XGDAmrlrtIZhZxe0QbINosE\n\
X008IIZD51/mmlfr6+6FKQeB\n\
-----END PRIVATE KEY-----";
}

#[cfg(test)]
mod tests {
    use super::test_support::TEST_KEY;
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cfg_for(mock_uri: &str) -> AppCreds {
        AppCreds {
            app_id: "123456".into(),
            slug: "saturn-app".into(),
            private_key_pem: TEST_KEY.into(),
            api_base: mock_uri.to_string(),
            github_base: "https://github.com".into(),
        }
    }

    fn decode_segment(seg: &str) -> serde_json::Value {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(seg)
            .expect("base64url");
        serde_json::from_slice(&bytes).expect("json")
    }

    #[test]
    fn app_jwt_has_rs256_header_and_expected_claims() {
        let jwt = mk_app_jwt("123456", TEST_KEY, 1_000_000).expect("jwt");
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3, "JWT must be header.payload.signature");

        let header = decode_segment(parts[0]);
        assert_eq!(header["alg"], "RS256");

        let claims = decode_segment(parts[1]);
        assert_eq!(claims["iss"], "123456");
        // iat backdated 60s for clock skew; exp 9 minutes out (< GitHub's 10 max).
        assert_eq!(claims["iat"].as_i64().unwrap(), 1_000_000 - 60);
        assert_eq!(claims["exp"].as_i64().unwrap(), 1_000_000 + 540);
    }

    #[test]
    fn app_jwt_rejects_garbage_key() {
        assert!(mk_app_jwt("1", "not a pem", 0).is_err());
    }

    fn http_date(ts: i64) -> String {
        chrono::DateTime::from_timestamp(ts, 0)
            .unwrap()
            .to_rfc2822()
    }

    #[test]
    fn server_date_offset_is_github_minus_local() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::DATE,
            http_date(1_700_000_600).parse().unwrap(),
        );
        assert_eq!(server_date_offset(&headers, 1_700_000_000), Some(600));
        assert_eq!(
            server_date_offset(&reqwest::header::HeaderMap::new(), 0),
            None
        );
    }

    #[tokio::test]
    async fn skewed_clock_401_retries_on_github_time() {
        let _serial = test_support::clock_lock().lock().await;
        test_support::set_clock_offset(0);
        let now = 1_700_000_000;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(
                ResponseTemplate::new(401).insert_header("date", http_date(now + 600).as_str()),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "slug": "saturn-app",
                "owner": { "login": "acme" },
            })))
            .mount(&server)
            .await;

        let probe = fetch_app(&cfg_for(&server.uri()), now).await;
        assert!(matches!(probe, AppProbe::Live(_)), "got {probe:?}");

        // Retry JWT must carry time claims on GitHub's clock (now + 600).
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 2);
        let auth = reqs[1]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap();
        let claims = decode_segment(
            auth.strip_prefix("Bearer ")
                .expect("bearer prefix")
                .split('.')
                .nth(1)
                .unwrap(),
        );
        assert_eq!(claims["iat"].as_i64().unwrap(), now + 600 - 60);
        assert_eq!(claims["exp"].as_i64().unwrap(), now + 600 + 540);
        test_support::set_clock_offset(0);
    }

    #[tokio::test]
    async fn unskewed_401_is_not_retried() {
        let _serial = test_support::clock_lock().lock().await;
        test_support::set_clock_offset(0);
        let now = 1_700_000_000;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(401).insert_header("date", http_date(now).as_str()))
            .mount(&server)
            .await;
        let probe = fetch_app(&cfg_for(&server.uri()), now).await;
        assert!(matches!(probe, AppProbe::Gone), "got {probe:?}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn token_mint_retries_through_clock_skew() {
        let _serial = test_support::clock_lock().lock().await;
        test_support::set_clock_offset(0);
        let now = 1_700_000_000;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/42/access_tokens"))
            .respond_with(
                ResponseTemplate::new(401).insert_header("date", http_date(now + 600).as_str()),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/app/installations/42/access_tokens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": "ghs_after_skew",
                "expires_at": "2026-06-17T01:00:00Z",
            })))
            .mount(&server)
            .await;
        let (token, _) = mint_installation_token(&cfg_for(&server.uri()), 42, None, now)
            .await
            .expect("mint");
        assert_eq!(token, "ghs_after_skew");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        test_support::set_clock_offset(0);
    }

    #[tokio::test]
    async fn mint_sends_app_jwt_and_parses_expiry() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/42/access_tokens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": "ghs_minted",
                "expires_at": "2026-06-17T01:00:00Z",
            })))
            .mount(&server)
            .await;

        let cfg = cfg_for(&server.uri());
        let (token, expires_at) = mint_installation_token(&cfg, 42, None, 1_000_000)
            .await
            .expect("mint");
        assert_eq!(token, "ghs_minted");
        // 2026-06-17T01:00:00Z == 1781658000
        assert_eq!(expires_at, 1_781_658_000);

        let reqs = server.received_requests().await.unwrap();
        let auth = reqs[0]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap();
        let jwt = auth.strip_prefix("Bearer ").expect("bearer prefix");
        let claims = decode_segment(jwt.split('.').nth(1).unwrap());
        assert_eq!(claims["iss"], "123456");
    }

    #[tokio::test]
    async fn mint_scopes_to_repository_ids_when_given() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app/installations/42/access_tokens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": "ghs_scoped",
                "expires_at": "2026-06-17T01:00:00Z",
            })))
            .mount(&server)
            .await;

        let cfg = cfg_for(&server.uri());
        let ids = vec![555_i64, 777];
        mint_installation_token(&cfg, 42, Some(&ids), 1_000_000)
            .await
            .expect("mint");

        let reqs = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(body["repository_ids"], serde_json::json!([555, 777]));
        // Full-installation field must be absent when scoping.
        assert!(body.get("repositories").is_none());
    }

    #[test]
    fn repos_key_is_order_independent_and_dedups() {
        assert_eq!(repos_key(&[]), "ALL");
        assert_eq!(repos_key(&[3, 1, 2]), repos_key(&[2, 3, 1]));
        assert_eq!(repos_key(&[5, 5, 1]), "1,5");
    }

    #[tokio::test]
    async fn mint_surfaces_http_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;
        let cfg = cfg_for(&server.uri());
        let err = mint_installation_token(&cfg, 42, None, 1_000_000)
            .await
            .unwrap_err();
        assert!(err.contains("404"), "error should carry status: {err}");
    }

    #[tokio::test]
    async fn fetch_installation_parses_account_and_bot_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app/installations/42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "account": { "login": "acme", "type": "Organization" },
                "app_slug": "saturn-app",
                "repository_selection": "selected",
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/users/saturn-app[bot]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 99887766,
            })))
            .mount(&server)
            .await;

        let cfg = cfg_for(&server.uri());
        let meta = fetch_installation(&cfg, 42, 1_000_000)
            .await
            .expect("fetch");
        assert_eq!(meta.account_login, "acme");
        assert_eq!(meta.account_type.as_deref(), Some("Organization"));
        assert_eq!(meta.app_slug, "saturn-app");
        assert_eq!(meta.repository_selection.as_deref(), Some("selected"));
        assert_eq!(meta.bot_user_id, Some(99887766));
    }

    #[tokio::test]
    async fn cache_reuses_token_within_ttl_but_remints_when_stale() {
        // Far-future expiry: second call must hit the cache (1 mint total).
        let fresh = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": "ghs_fresh",
                "expires_at": "2099-01-01T00:00:00Z",
            })))
            .mount(&fresh)
            .await;
        let cfg = cfg_for(&fresh.uri());
        let cache = GithubTokenCache::new();
        assert_eq!(cache.get_or_mint(&cfg, 7, &[]).await.unwrap(), "ghs_fresh");
        assert_eq!(cache.get_or_mint(&cfg, 7, &[]).await.unwrap(), "ghs_fresh");
        assert_eq!(fresh.received_requests().await.unwrap().len(), 1);

        // A different installation id forces a re-mint even though one is cached.
        assert_eq!(cache.get_or_mint(&cfg, 8, &[]).await.unwrap(), "ghs_fresh");
        assert_eq!(fresh.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn cache_remints_when_repo_scope_changes() {
        let fresh = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": "ghs_pool",
                "expires_at": "2099-01-01T00:00:00Z",
            })))
            .mount(&fresh)
            .await;
        let cfg = cfg_for(&fresh.uri());
        let cache = GithubTokenCache::new();
        // Pool [1,2] caches; same pool (reordered) reuses; a different pool re-mints.
        cache.get_or_mint(&cfg, 7, &[1, 2]).await.unwrap();
        cache.get_or_mint(&cfg, 7, &[2, 1]).await.unwrap();
        assert_eq!(fresh.received_requests().await.unwrap().len(), 1);
        cache.get_or_mint(&cfg, 7, &[1, 2, 3]).await.unwrap();
        assert_eq!(fresh.received_requests().await.unwrap().len(), 2);
        // Widening back to the full installation also re-mints.
        cache.get_or_mint(&cfg, 7, &[]).await.unwrap();
        assert_eq!(fresh.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn cache_remints_when_token_near_expiry() {
        // Already-expired token: every call must re-mint (no caching benefit).
        let stale = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": "ghs_stale",
                "expires_at": "2000-01-01T00:00:00Z",
            })))
            .mount(&stale)
            .await;
        let cfg = cfg_for(&stale.uri());
        let cache = GithubTokenCache::new();
        cache.get_or_mint(&cfg, 7, &[]).await.unwrap();
        cache.get_or_mint(&cfg, 7, &[]).await.unwrap();
        assert_eq!(stale.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn list_repositories_pages_and_parses() {
        let server = MockServer::start().await;
        // Token mint (full scope) for the listing call.
        Mock::given(method("POST"))
            .and(path("/app/installations/42/access_tokens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": "ghs_list",
                "expires_at": "2099-01-01T00:00:00Z",
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/installation/repositories"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total_count": 2,
                "repositories": [
                    { "id": 11, "full_name": "acme/alpha" },
                    { "id": 22, "full_name": "acme/beta" },
                ],
            })))
            .mount(&server)
            .await;

        let cfg = cfg_for(&server.uri());
        let repos = list_installation_repositories(&cfg, 42, 1_000_000)
            .await
            .expect("list");
        assert_eq!(
            repos,
            vec![
                RepoInfo {
                    id: 11,
                    full_name: "acme/alpha".into()
                },
                RepoInfo {
                    id: 22,
                    full_name: "acme/beta".into()
                },
            ]
        );
    }

    async fn empty_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let cfg = crate::config::DatabaseConfig {
            path: path.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let pool = crate::create_pool(&cfg).await.unwrap();
        crate::run_migrations(&pool).await.unwrap();
        (dir, pool)
    }

    fn cred_key() -> CredentialKey {
        CredentialKey::from_secret("unit-test-credential-key-32-bytes-minimum")
    }

    /// A GithubConfig carrying config/env App credentials (the fallback source).
    fn config_with_app() -> GithubConfig {
        GithubConfig {
            app_id: Some("999".into()),
            app_slug: Some("config-app".into()),
            private_key: Some(TEST_KEY.into()),
            callback_url: Some("http://localhost/cb".into()),
            post_auth_redirect: Some("http://localhost/".into()),
            github_base: "https://github.com".into(),
            api_base: "https://api.github.com".into(),
            ..Default::default()
        }
    }

    fn bare_config() -> GithubConfig {
        GithubConfig {
            app_id: None,
            app_slug: None,
            private_key: None,
            callback_url: None,
            post_auth_redirect: None,
            github_base: "https://github.com".into(),
            api_base: "https://api.github.com".into(),
            ..Default::default()
        }
    }

    fn captured(app_id: i64, slug: &str) -> CapturedApp {
        CapturedApp {
            app_id,
            slug: slug.into(),
            client_id: Some("Iv1.abc".into()),
            private_key_pem: TEST_KEY.into(),
            client_secret: Some("client-secret".into()),
            webhook_secret: Some("webhook-secret".into()),
            owner_login: Some("octocat".into()),
        }
    }

    #[test]
    fn manifest_has_minimal_write_permissions_and_app_callback_redirect() {
        let m = build_app_manifest(
            "https://saturn.example.com/api/v1/auth/github/callback",
            "https://saturn.example.com/",
        );
        // Redirect is the sibling app/callback; install callback fills the rest.
        assert_eq!(
            m["redirect_url"],
            "https://saturn.example.com/api/v1/auth/github/app/callback"
        );
        assert_eq!(
            m["callback_urls"][0],
            "https://saturn.example.com/api/v1/auth/github/callback"
        );
        assert_eq!(
            m["setup_url"],
            "https://saturn.example.com/api/v1/auth/github/callback"
        );
        assert_eq!(m["url"], "https://saturn.example.com/");
        assert_eq!(m["public"], false);
        assert_eq!(m["default_permissions"]["contents"], "write");
        assert_eq!(m["default_permissions"]["pull_requests"], "write");
        assert_eq!(m["default_permissions"]["issues"], "write");
        assert_eq!(m["default_permissions"]["metadata"], "read");
        // No inbound webhooks — the object is omitted entirely.
        assert!(m.get("hook_attributes").is_none());
        assert_eq!(m["name"], "Saturn (saturn.example.com)");
    }

    #[test]
    fn manifest_name_includes_explicit_port() {
        let m = build_app_manifest(
            "http://localhost:9000/api/v1/auth/github/callback",
            "http://localhost:9000/",
        );
        assert_eq!(m["name"], "Saturn (localhost:9000)");
        assert_eq!(
            m["redirect_url"],
            "http://localhost:9000/api/v1/auth/github/app/callback"
        );
    }

    #[tokio::test]
    async fn exchange_manifest_code_parses_app_credentials() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/app-manifests/codeabc/conversions"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": 4082501,
                "slug": "saturn-acme",
                "client_id": "Iv1.abc",
                "client_secret": "cs_xyz",
                "webhook_secret": "wh_xyz",
                "pem": TEST_KEY,
                "owner": { "login": "acme-org" },
            })))
            .mount(&server)
            .await;
        let app = exchange_manifest_code(&server.uri(), "codeabc")
            .await
            .expect("exchange");
        assert_eq!(app.app_id, 4082501);
        assert_eq!(app.slug, "saturn-acme");
        assert_eq!(app.private_key_pem, TEST_KEY);
        assert_eq!(app.client_secret.as_deref(), Some("cs_xyz"));
        assert_eq!(app.webhook_secret.as_deref(), Some("wh_xyz"));
        assert_eq!(app.owner_login.as_deref(), Some("acme-org"));
    }

    #[tokio::test]
    async fn exchange_manifest_code_error_is_status_only_no_leak() {
        let server = MockServer::start().await;
        // Body echoes the code + a fake secret; the returned Err must contain neither.
        Mock::given(method("POST"))
            .and(path("/app-manifests/supersecretcode/conversions"))
            .respond_with(
                ResponseTemplate::new(422)
                    .set_body_string("{\"msg\":\"supersecretcode leaked ghs_pem_xxx\"}"),
            )
            .mount(&server)
            .await;
        // Match, not unwrap_err: CapturedApp deliberately lacks Debug (plaintext PEM).
        let err = match exchange_manifest_code(&server.uri(), "supersecretcode").await {
            Err(e) => e,
            Ok(_) => panic!("expected conversion error"),
        };
        assert!(err.contains("422"), "status should be present: {err}");
        assert!(
            !err.contains("supersecretcode"),
            "code must not leak: {err}"
        );
        assert!(!err.contains("ghs_pem_xxx"), "body must not leak: {err}");
    }

    #[tokio::test]
    async fn resolve_not_provisioned_when_nothing_set() {
        let (_d, pool) = empty_pool().await;
        let r = resolve_app_credentials(&pool, &bare_config(), &cred_key()).await;
        assert!(matches!(r, Resolve::NotProvisioned));
    }

    #[tokio::test]
    async fn resolve_falls_back_to_config_when_no_row() {
        let (_d, pool) = empty_pool().await;
        match resolve_app_credentials(&pool, &config_with_app(), &cred_key()).await {
            Resolve::Resolved(c) => {
                assert_eq!(c.app_id, "999");
                assert_eq!(c.slug, "config-app");
                assert_eq!(c.private_key_pem, TEST_KEY);
                // Base URLs ride in from the config.
                assert_eq!(c.api_base, "https://api.github.com");
                assert_eq!(c.github_base, "https://github.com");
            }
            _ => panic!("expected Resolved from config"),
        }
    }

    #[tokio::test]
    async fn resolve_prefers_db_row_over_config() {
        let (_d, pool) = empty_pool().await;
        let key = cred_key();
        store_captured_app(
            &pool,
            &key,
            &captured(4082501, "manifest-app"),
            "manifest",
            None,
        )
        .await
        .unwrap();
        // Config is also populated, but the stored registration must win.
        match resolve_app_credentials(&pool, &config_with_app(), &key).await {
            Resolve::Resolved(c) => {
                assert_eq!(c.app_id, "4082501");
                assert_eq!(c.slug, "manifest-app");
                assert_eq!(c.private_key_pem, TEST_KEY);
            }
            _ => panic!("expected Resolved from DB row"),
        }
    }

    #[tokio::test]
    async fn store_captured_app_encrypts_every_secret_round_trip() {
        let (_d, pool) = empty_pool().await;
        let key = cred_key();
        store_captured_app(&pool, &key, &captured(7, "app"), "manifest", None)
            .await
            .unwrap();
        let row = crate::db::get_github_app(&pool)
            .await
            .unwrap()
            .expect("registration row");
        // All three secrets decrypt back to the captured plaintext.
        assert_eq!(
            crate::credentials::decrypt(&key, &row.enc_private_key).unwrap(),
            TEST_KEY
        );
        assert_eq!(
            crate::credentials::decrypt(&key, row.enc_client_secret.as_ref().unwrap()).unwrap(),
            "client-secret"
        );
        assert_eq!(
            crate::credentials::decrypt(&key, row.enc_webhook_secret.as_ref().unwrap()).unwrap(),
            "webhook-secret"
        );
        // ...and are stored as ciphertext at rest, never plaintext.
        assert_ne!(row.enc_client_secret.as_deref().unwrap(), b"client-secret");
        assert_ne!(
            row.enc_webhook_secret.as_deref().unwrap(),
            b"webhook-secret"
        );
        // Provenance round-trips through the db ops.
        assert_eq!(row.app_id, 7);
        assert_eq!(row.source.as_deref(), Some("manifest"));
        assert_eq!(row.owner_login.as_deref(), Some("octocat"));
        assert_eq!(row.client_id.as_deref(), Some("Iv1.abc"));
    }

    #[tokio::test]
    async fn resolve_unreadable_on_key_mismatch_never_falls_back() {
        let (_d, pool) = empty_pool().await;
        store_captured_app(&pool, &cred_key(), &captured(1, "s"), "manifest", None)
            .await
            .unwrap();
        // Wrong key: must hard-stop as Unreadable, not fall back to the config App.
        let other = CredentialKey::from_secret("a-totally-different-credential-key-here");
        let r = resolve_app_credentials(&pool, &config_with_app(), &other).await;
        assert!(
            matches!(r, Resolve::Unreadable),
            "wrong key must hard-stop, not fall back to config"
        );
    }

    #[tokio::test]
    async fn fetch_app_200_is_live_with_owner() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "slug": "saturn-app",
                "owner": {"login": "acme-org"}
            })))
            .mount(&server)
            .await;
        match fetch_app(&cfg_for(&server.uri()), 1_000_000).await {
            AppProbe::Live(info) => {
                assert_eq!(info.slug, "saturn-app");
                assert_eq!(info.owner_login.as_deref(), Some("acme-org"));
            }
            other => panic!("expected Live, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fetch_app_401_and_404_are_gone_500_and_transport_are_not() {
        for gone_status in [401u16, 404] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/app"))
                .respond_with(ResponseTemplate::new(gone_status))
                .mount(&server)
                .await;
            let probe = fetch_app(&cfg_for(&server.uri()), 1_000_000).await;
            assert!(
                matches!(probe, AppProbe::Gone),
                "{gone_status} must be Gone"
            );
        }
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let probe = fetch_app(&cfg_for(&server.uri()), 1_000_000).await;
        assert!(
            matches!(probe, AppProbe::Indeterminate(_)),
            "5xx must be Indeterminate, never Gone"
        );
        // Unroutable host: transport error, likewise never Gone.
        let probe = fetch_app(&cfg_for("http://127.0.0.1:1"), 1_000_000).await;
        assert!(matches!(probe, AppProbe::Indeterminate(_)));
    }

    #[tokio::test]
    async fn list_app_installations_maps_fields_and_suspension() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app/installations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 11,
                    "account": {"login": "octocat", "type": "User"},
                    "repository_selection": "selected"
                },
                {
                    "id": 22,
                    "account": {"login": "acme-org", "type": "Organization"},
                    "repository_selection": "all",
                    "suspended_at": "2026-07-01T00:00:00Z"
                }
            ])))
            .mount(&server)
            .await;
        let list = list_app_installations(&cfg_for(&server.uri()), 1_000_000)
            .await
            .expect("list");
        assert_eq!(
            list,
            vec![
                InstallationSummary {
                    installation_id: 11,
                    account_login: "octocat".into(),
                    account_type: Some("User".into()),
                    repository_selection: Some("selected".into()),
                    suspended: false,
                },
                InstallationSummary {
                    installation_id: 22,
                    account_login: "acme-org".into(),
                    account_type: Some("Organization".into()),
                    repository_selection: Some("all".into()),
                    suspended: true,
                },
            ]
        );
    }

    #[tokio::test]
    async fn list_app_installations_paginates_past_full_pages() {
        use wiremock::matchers::query_param;
        let server = MockServer::start().await;
        let full_page: Vec<serde_json::Value> = (0..100)
            .map(|i| {
                serde_json::json!({
                    "id": i,
                    "account": {"login": format!("acct-{i}"), "type": "User"}
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/app/installations"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(full_page))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/app/installations"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 100, "account": {"login": "tail", "type": "User"}}
            ])))
            .mount(&server)
            .await;
        let list = list_app_installations(&cfg_for(&server.uri()), 1_000_000)
            .await
            .expect("list");
        assert_eq!(list.len(), 101);
        assert_eq!(list[100].account_login, "tail");
    }

    #[tokio::test]
    async fn delete_installation_204_and_404_succeed_500_fails() {
        for (status, ok) in [(204u16, true), (404, true), (500, false)] {
            let server = MockServer::start().await;
            Mock::given(method("DELETE"))
                .and(path("/app/installations/42"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let r = delete_installation(&cfg_for(&server.uri()), 42, 1_000_000).await;
            assert_eq!(r.is_ok(), ok, "status {status}");
        }
    }

    #[tokio::test]
    async fn cache_does_not_serialize_mints_for_distinct_scopes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Barrier;

        let calls = Arc::new(AtomicUsize::new(0));
        let both_entered = Arc::new(Barrier::new(3));
        let cache = GithubTokenCache::with_test_minter({
            let calls = calls.clone();
            let both_entered = both_entered.clone();
            move |_, _, scope, _| {
                let calls = calls.clone();
                let both_entered = both_entered.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    both_entered.wait().await;
                    Ok((format!("token-{}", scope[0]), i64::MAX))
                }
            }
        });
        let cfg = cfg_for("http://unused");
        let a = tokio::spawn({
            let cache = cache.clone();
            let cfg = cfg.clone();
            async move { cache.get_or_mint(&cfg, 7, &[1]).await }
        });
        let b = tokio::spawn({
            let cache = cache.clone();
            let cfg = cfg.clone();
            async move { cache.get_or_mint(&cfg, 7, &[2]).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), both_entered.wait())
            .await
            .expect("distinct scopes must enter their mints concurrently");
        assert_eq!(a.await.unwrap().unwrap(), "token-1");
        assert_eq!(b.await.unwrap().unwrap(), "token-2");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    async fn wait_for_waiters(cache: &GithubTokenCache, expected: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if cache.test_waiter_count(7, &[1, 2]).await == expected {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("bounded wait for mint waiters");
    }

    struct DropSignal(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn last_waiter_cancellation_reaps_mint_without_late_cache_and_allows_retry() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::sync::Barrier;

        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Barrier::new(2));
        let cancelled = Arc::new(AtomicBool::new(false));
        let cache = GithubTokenCache::with_test_minter({
            let calls = calls.clone();
            let entered = entered.clone();
            let cancelled = cancelled.clone();
            move |_, _, _, _| {
                let calls = calls.clone();
                let entered = entered.clone();
                let cancelled = cancelled.clone();
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        let _drop_signal = DropSignal(cancelled);
                        entered.wait().await;
                        std::future::pending::<Result<(String, i64), String>>().await
                    } else {
                        Ok(("retry-token".into(), i64::MAX))
                    }
                }
            }
        });
        let creds = cfg_for("http://unused");
        let waiter = tokio::spawn({
            let cache = cache.clone();
            let creds = creds.clone();
            async move { cache.get_or_mint(&creds, 7, &[1, 2]).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), entered.wait())
            .await
            .expect("mint entered deterministic barrier");
        wait_for_waiters(&cache, 1).await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !cancelled.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("last waiter must cancel and reap detached mint");
        assert!(!cache.test_has_flight(7, &[1, 2]).await);
        assert_eq!(cache.test_cached_token(7, &[1, 2]).await, None);
        assert_eq!(
            cache.get_or_mint(&creds, 7, &[2, 1]).await.unwrap(),
            "retry-token"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            cache.test_cached_token(7, &[1, 2]).await.as_deref(),
            Some("retry-token")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn renewed_waiter_after_final_decrement_keeps_shared_mint_alive() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc::sync_channel;
        use tokio::sync::{Barrier, Semaphore};

        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Semaphore::new(0));
        let cache = GithubTokenCache::with_test_minter({
            let calls = calls.clone();
            let entered = entered.clone();
            let release = release.clone();
            move |_, _, _, _| {
                let calls = calls.clone();
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    entered.wait().await;
                    release.acquire().await.unwrap().forget();
                    Ok(("shared-token".to_string(), i64::MAX))
                }
            }
        });
        let creds = cfg_for("http://unused");
        let leader = tokio::spawn({
            let cache = cache.clone();
            let creds = creds.clone();
            async move { cache.get_or_mint(&creds, 7, &[1, 2]).await }
        });
        entered.wait().await;

        let (decremented_tx, decremented_rx) = sync_channel(1);
        let (resume_tx, resume_rx) = sync_channel(1);
        cache.set_final_waiter_hook(Some(Arc::new(FinalWaiterHook {
            decremented: decremented_tx,
            resume: StdMutex::new(resume_rx),
        })));
        leader.abort();
        decremented_rx
            .recv()
            .expect("final decrement must pause before cache cleanup");

        let follower = tokio::spawn({
            let cache = cache.clone();
            let creds = creds.clone();
            async move { cache.get_or_mint(&creds, 7, &[2, 1]).await }
        });
        wait_for_waiters(&cache, 1).await;
        cache.set_final_waiter_hook(None);
        resume_tx.send(()).expect("release final cleanup");
        assert!(leader.await.unwrap_err().is_cancelled());

        release.add_permits(1);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), follower)
                .await
                .expect("renewed waiter must not hang")
                .unwrap()
                .unwrap(),
            "shared-token"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn same_scope_failed_http_flight_is_shared_then_later_call_retries() {
        use axum::extract::State;
        use axum::http::StatusCode;
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use axum::Router;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex as StdMutex;
        use tokio::sync::{Barrier, Semaphore};

        #[derive(Clone)]
        struct MintServer {
            calls: Arc<AtomicUsize>,
            bodies: Arc<StdMutex<Vec<serde_json::Value>>>,
            entered: Arc<Barrier>,
            release: Arc<Semaphore>,
        }

        async fn mint(
            State(state): State<MintServer>,
            axum::Json(body): axum::Json<serde_json::Value>,
        ) -> Response {
            state.bodies.lock().unwrap().push(body);
            let call = state.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                state.entered.wait().await;
                state.release.acquire().await.unwrap().forget();
                return (StatusCode::INTERNAL_SERVER_ERROR, "mint failed").into_response();
            }
            axum::Json(serde_json::json!({
                "token": "retry-token",
                "expires_at": "2099-01-01T00:00:00Z"
            }))
            .into_response()
        }

        let state = MintServer {
            calls: Arc::new(AtomicUsize::new(0)),
            bodies: Arc::new(StdMutex::new(Vec::new())),
            entered: Arc::new(Barrier::new(2)),
            release: Arc::new(Semaphore::new(0)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/app/installations/7/access_tokens", post(mint))
            .with_state(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let cache = GithubTokenCache::new();
        let creds = cfg_for(&format!("http://{address}"));
        let first = tokio::spawn({
            let cache = cache.clone();
            let creds = creds.clone();
            async move { cache.get_or_mint(&creds, 7, &[2, 1]).await }
        });
        state.entered.wait().await;
        let second = tokio::spawn({
            let cache = cache.clone();
            let creds = creds.clone();
            async move { cache.get_or_mint(&creds, 7, &[1, 2]).await }
        });
        wait_for_waiters(&cache, 2).await;
        state.release.add_permits(1);
        let first_error = first.await.unwrap().unwrap_err();
        let second_error = second.await.unwrap().unwrap_err();
        assert_eq!(first_error, second_error);
        assert!(first_error.contains("500"));
        assert_eq!(state.calls.load(Ordering::SeqCst), 1);

        assert_eq!(
            cache.get_or_mint(&creds, 7, &[1, 2]).await.unwrap(),
            "retry-token"
        );
        assert_eq!(state.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            *state.bodies.lock().unwrap(),
            vec![
                serde_json::json!({"repository_ids": [1, 2]}),
                serde_json::json!({"repository_ids": [1, 2]}),
            ]
        );
        server.abort();
    }

    #[tokio::test]
    async fn cancelling_leading_waiter_does_not_cancel_shared_mint() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::{Barrier, Semaphore};

        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Semaphore::new(0));
        let cache = GithubTokenCache::with_test_minter({
            let calls = calls.clone();
            let entered = entered.clone();
            let release = release.clone();
            move |_, _, _, _| {
                let calls = calls.clone();
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    entered.wait().await;
                    release.acquire().await.unwrap().forget();
                    Ok(("shared-token".to_string(), i64::MAX))
                }
            }
        });
        let creds = cfg_for("http://unused");
        let leader = tokio::spawn({
            let cache = cache.clone();
            let creds = creds.clone();
            async move { cache.get_or_mint(&creds, 7, &[1, 2]).await }
        });
        entered.wait().await;
        let follower = tokio::spawn({
            let cache = cache.clone();
            let creds = creds.clone();
            async move { cache.get_or_mint(&creds, 7, &[2, 1]).await }
        });
        wait_for_waiters(&cache, 2).await;
        leader.abort();
        assert!(leader.await.unwrap_err().is_cancelled());
        wait_for_waiters(&cache, 1).await;
        release.add_permits(1);
        assert_eq!(follower.await.unwrap().unwrap(), "shared-token");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
