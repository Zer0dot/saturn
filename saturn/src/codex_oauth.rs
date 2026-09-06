//! Codex (ChatGPT subscription) OAuth: PKCE login against `auth.openai.com`
//! and the token/model calls against the ChatGPT backend.
//!
//! The client id and the `localhost:1455` redirect are registered by OpenAI
//! and cannot be changed — the callback listener must own that exact port.
//!
//! Dispatch itself needs no custom headers: the backend accepts a plain
//! bearer access token, and rejects `stream: false`.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// OpenAI's public Codex client registration; not configurable.
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const ISSUER: &str = "https://auth.openai.com";

/// Where the flow talks to. Production values are the consts below; tests
/// point them at a local fake so the callback path can be driven end to end.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub issuer: String,
    pub base_url: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            issuer: ISSUER.to_string(),
            base_url: BASE_URL.to_string(),
        }
    }
}
/// Fixed by the client registration — the browser lands here after consent.
pub const REDIRECT_PORT: u16 = 1455;
pub const REDIRECT_PATH: &str = "/auth/callback";
const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const SCOPE: &str = "openid profile email offline_access";

/// genai `openai_resp` endpoint for the subscription backend. Trailing slash
/// is required: genai joins `responses` relative to it.
pub const BASE_URL: &str = "https://chatgpt.com/backend-api/codex/";
/// The model catalog is gated on this required query param; the value picks
/// which generation of slugs the backend will admit.
const MODELS_CLIENT_VERSION: &str = "1.0.0";

/// Serves as the catalog when the live fetch fails. Kept minimal on purpose:
/// a slug the account cannot use 400s at dispatch, not at login.
const FALLBACK_MODELS: &[&str] = &["gpt-5.5", "gpt-5.4", "gpt-5.4-mini"];

#[derive(Debug, thiserror::Error)]
pub enum CodexError {
    #[error("codex oauth http error: {0}")]
    Http(String),
    #[error("codex oauth rejected the request with status {status}")]
    Status { status: u16 },
    #[error("codex oauth response was not usable: {0}")]
    Malformed(String),
}

/// One PKCE login attempt; the verifier goes only to the token endpoint.
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

/// 32 random bytes, base64url-encoded — used for both the verifier and the
/// CSRF state nonce.
fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn new_state() -> String {
    random_token()
}

pub fn new_pkce() -> Pkce {
    let verifier = random_token();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Pkce {
        verifier,
        challenge,
    }
}

/// Consent URL the browser opens. `codex_cli_simplified_flow` keeps the
/// consent screen on the one-click path; `id_token_add_organizations` makes
/// the id_token carry the account id we need for the plan readout.
pub fn authorize_url(endpoints: &Endpoints, challenge: &str, state: &str) -> String {
    let params = [
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", REDIRECT_URI),
        ("scope", SCOPE),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("state", state),
    ];
    let query = params
        .iter()
        .map(|(k, v)| format!("{k}={}", urlencode(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{}/oauth/authorize?{query}", endpoints.issuer)
}

/// Percent-encode everything outside the unreserved set. Hand-rolled to keep
/// `url`'s serializer (which form-encodes spaces as `+`) out of the scopes.
fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Token-endpoint response. `refresh_token` is absent on some refresh
/// responses, in which case the caller keeps the token it already holds.
#[derive(Debug, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default = "default_expires_in")]
    pub expires_in: i64,
}

fn default_expires_in() -> i64 {
    3600
}

/// Identity claims lifted from the id_token; both are display-only.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AccountClaims {
    pub account_id: Option<String>,
    pub plan: Option<String>,
}

/// Reads the `https://api.openai.com/auth` claim out of an id_token payload.
/// The JWT is not verified — it arrived over TLS from the token endpoint and
/// nothing security-relevant hangs off these two fields.
pub fn parse_account_claims(id_token: &str) -> AccountClaims {
    let Some(payload) = id_token.split('.').nth(1) else {
        return AccountClaims::default();
    };
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(payload) else {
        return AccountClaims::default();
    };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return AccountClaims::default();
    };
    let auth = &json["https://api.openai.com/auth"];
    AccountClaims {
        account_id: auth["chatgpt_account_id"].as_str().map(str::to_string),
        plan: auth["chatgpt_plan_type"].as_str().map(str::to_string),
    }
}

/// Bounded client: an unbounded call would pin the callback listener (and
/// port 1455) open, or stall the refresh loop's tick.
fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("reqwest client builds with static config")
}

async fn post_token(endpoints: &Endpoints, form: &[(&str, &str)]) -> Result<TokenSet, CodexError> {
    let resp = http_client()
        .post(format!("{}/oauth/token", endpoints.issuer))
        .form(form)
        .send()
        .await
        .map_err(|e| CodexError::Http(e.to_string()))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| CodexError::Http(e.to_string()))?;
    if !status.is_success() {
        return Err(CodexError::Status {
            status: status.as_u16(),
        });
    }
    serde_json::from_str(&body).map_err(|e| CodexError::Malformed(e.to_string()))
}

pub async fn exchange_code(
    endpoints: &Endpoints,
    code: &str,
    verifier: &str,
) -> Result<TokenSet, CodexError> {
    post_token(
        endpoints,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", REDIRECT_URI),
            ("client_id", CLIENT_ID),
            ("code_verifier", verifier),
        ],
    )
    .await
}

pub async fn refresh_tokens(
    endpoints: &Endpoints,
    refresh_token: &str,
) -> Result<TokenSet, CodexError> {
    post_token(
        endpoints,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", CLIENT_ID),
            ("scope", "openid profile email"),
        ],
    )
    .await
}

#[derive(Debug, Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    models: Vec<ModelEntry>,
}

#[derive(Debug, Deserialize)]
struct ModelEntry {
    slug: String,
}

/// Live model slugs for this account, deduplicated. `None` means the catalog
/// could not be read — callers with an existing catalog must keep it rather
/// than replace it with a guess.
pub async fn fetch_models(endpoints: &Endpoints, access_token: &str) -> Option<Vec<String>> {
    match fetch_models_inner(endpoints, access_token).await {
        Ok(models) if models.is_empty() => {
            tracing::warn!("codex model catalog was empty");
            None
        }
        Ok(models) if models.iter().any(|slug| !valid_model_slug(slug)) => {
            tracing::warn!("codex model catalog contained an invalid model id");
            None
        }
        Ok(models) => Some(dedup_preserving_order(models)),
        Err(e) => {
            tracing::warn!(error = %e, "codex model catalog fetch failed");
            None
        }
    }
}

fn valid_model_slug(slug: &str) -> bool {
    !slug.is_empty() && slug.trim() == slug && !slug.contains("::")
}

/// Seeds a first login when the catalog is unreadable, so a fetch outage can't
/// leave a fresh sign-in with zero usable models.
pub fn fallback_models() -> Vec<String> {
    FALLBACK_MODELS.iter().map(|s| s.to_string()).collect()
}

/// A repeated slug would violate `UNIQUE(provider_id, model_id)` and roll back
/// the whole sign-in, after the one-time auth code is already spent.
fn dedup_preserving_order(models: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    models
        .into_iter()
        .filter(|m| seen.insert(m.clone()))
        .collect()
}

async fn fetch_models_inner(
    endpoints: &Endpoints,
    access_token: &str,
) -> Result<Vec<String>, CodexError> {
    let url = format!(
        "{}models?client_version={MODELS_CLIENT_VERSION}",
        endpoints.base_url
    );
    let resp = http_client()
        .get(url)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|e| CodexError::Http(e.to_string()))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| CodexError::Http(e.to_string()))?;
    if !status.is_success() {
        return Err(CodexError::Status {
            status: status.as_u16(),
        });
    }
    let parsed: ModelsResponse =
        serde_json::from_str(&body).map_err(|e| CodexError::Malformed(e.to_string()))?;
    Ok(parsed.models.into_iter().map(|m| m.slug).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_the_sha256_of_the_verifier() {
        let pkce = new_pkce();
        let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(pkce.verifier.as_bytes()));
        assert_eq!(pkce.challenge, expected);
        assert_ne!(pkce.verifier, pkce.challenge);
    }

    #[test]
    fn pkce_verifiers_do_not_repeat() {
        assert_ne!(new_pkce().verifier, new_pkce().verifier);
        assert_ne!(new_state(), new_state());
    }

    #[test]
    fn authorize_url_carries_the_registered_redirect_and_pkce_method() {
        let url = authorize_url(&Endpoints::default(), "chal", "st4te");
        assert!(url.starts_with("https://auth.openai.com/oauth/authorize?"));
        assert!(url.contains(&format!("client_id={CLIENT_ID}")));
        assert!(url.contains("code_challenge=chal"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=st4te"));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"));
    }

    #[test]
    fn authorize_url_encodes_scope_spaces_as_percent_twenty() {
        let url = authorize_url(&Endpoints::default(), "c", "s");
        assert!(url.contains("scope=openid%20profile%20email%20offline_access"));
        assert!(
            !url.contains('+'),
            "form-encoding would break the scope list"
        );
    }

    #[test]
    fn account_claims_read_the_openai_auth_namespace() {
        let payload = serde_json::json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acc-1",
                "chatgpt_plan_type": "plus"
            }
        });
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let claims = parse_account_claims(&format!("header.{encoded}.sig"));
        assert_eq!(claims.account_id.as_deref(), Some("acc-1"));
        assert_eq!(claims.plan.as_deref(), Some("plus"));
    }

    #[test]
    fn account_claims_tolerate_a_garbage_id_token() {
        assert_eq!(parse_account_claims("not-a-jwt"), AccountClaims::default());
        assert_eq!(parse_account_claims("a.!!!.c"), AccountClaims::default());
        assert_eq!(
            parse_account_claims(&format!("a.{}.c", URL_SAFE_NO_PAD.encode("[]"))),
            AccountClaims::default()
        );
    }

    #[test]
    fn base_url_ends_in_a_slash_so_genai_joins_responses() {
        assert!(BASE_URL.ends_with('/'));
        assert_eq!(
            reqwest::Url::parse(BASE_URL)
                .unwrap()
                .join("responses")
                .unwrap()
                .as_str(),
            "https://chatgpt.com/backend-api/codex/responses"
        );
    }

    #[test]
    fn token_set_defaults_expiry_when_the_provider_omits_it() {
        let set: TokenSet = serde_json::from_str(r#"{"access_token":"a"}"#).unwrap();
        assert_eq!(set.expires_in, 3600);
        assert!(set.refresh_token.is_none());
    }

    #[test]
    fn provider_status_errors_do_not_expose_response_bodies() {
        let error = CodexError::Status { status: 429 };
        let rendered = error.to_string();
        assert!(rendered.contains("429"));
        assert!(!rendered.contains("secret-provider-payload"));
    }

    #[test]
    fn model_slug_validation_matches_the_custom_provider_namespace_boundary() {
        for valid in ["gpt-5.5", "gpt 5", "gpt:5"] {
            assert!(valid_model_slug(valid), "{valid:?}");
        }
        for invalid in ["", " ", "\t", " gpt-5.5", "gpt-5.5 ", "::", "gpt::5"] {
            assert!(!valid_model_slug(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn duplicate_slugs_collapse_so_the_unique_index_holds() {
        let models = vec!["a".to_string(), "b".to_string(), "a".to_string()];
        assert_eq!(dedup_preserving_order(models), vec!["a", "b"]);
    }
}
