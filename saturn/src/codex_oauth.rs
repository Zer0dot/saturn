//! Codex (ChatGPT subscription) OAuth: PKCE login against `auth.openai.com`
//! and the token/model calls against the ChatGPT backend. The client id and
//! `localhost:1455` redirect are registered by OpenAI, so the callback
//! listener must own that exact port. The backend takes the access token as a
//! bearer, with [`ACCOUNT_HEADER`] beside it, and rejects `stream: false`.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::Deserialize;

/// OpenAI's public Codex client registration; not configurable.
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const ISSUER: &str = "https://auth.openai.com";

/// Where the flow talks to; tests point it at a local fake.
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

/// Selects the account that a request to [`BASE_URL`] is for.
pub const ACCOUNT_HEADER: &str = "chatgpt-account-id";

pub fn is_endpoint(endpoint: &str) -> bool {
    endpoint.trim_end_matches('/') == BASE_URL.trim_end_matches('/')
}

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

/// Identity claims lifted from the id_token. `plan` is display-only;
/// `account_id` is sent with every request, and decides which private reasoning
/// one may carry.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AccountClaims {
    pub account_id: Option<String>,
    pub plan: Option<String>,
}

/// Reads the `https://api.openai.com/auth` claim of an id_token. Its signature
/// is not verified: it arrived over TLS from the token endpoint.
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

/// Bounded: an unbounded call would pin the callback listener (and port
/// 1455) open, or stall the refresh loop's tick. No redirects: they would take
/// the account header and the tokens in a request's body to another host.
fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("reqwest client builds with static config")
}

async fn send_json<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, CodexError> {
    let http = |e: reqwest::Error| CodexError::Http(e.to_string());
    let resp = request.send().await.map_err(http)?;
    let status = resp.status();
    let body = resp.text().await.map_err(http)?;
    if !status.is_success() {
        return Err(CodexError::Status {
            status: status.as_u16(),
        });
    }
    serde_json::from_str(&body).map_err(|e| CodexError::Malformed(e.to_string()))
}

async fn post_token(endpoints: &Endpoints, form: &[(&str, &str)]) -> Result<TokenSet, CodexError> {
    let request = http_client().post(format!("{}/oauth/token", endpoints.issuer));
    send_json(request.form(form)).await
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
/// than replace it with a guess. `account` counts where `tokens` name none.
pub async fn fetch_models(
    endpoints: &Endpoints,
    tokens: &TokenSet,
    account: Option<&str>,
) -> Option<Vec<String>> {
    match fetch_models_inner(endpoints, tokens, account).await {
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
    tokens: &TokenSet,
    account: Option<&str>,
) -> Result<Vec<String>, CodexError> {
    let url = format!(
        "{}models?client_version={MODELS_CLIENT_VERSION}",
        endpoints.base_url
    );
    let mut request = http_client().get(url).bearer_auth(&tokens.access_token);
    let named = tokens.id_token.as_deref().map(parse_account_claims);
    let named = named.and_then(|claims| claims.account_id);
    if let Some(account) = named.as_deref().or(account) {
        request = request.header(ACCOUNT_HEADER, account);
    }
    let parsed: ModelsResponse = send_json(request).await?;
    Ok(parsed.models.into_iter().map(|m| m.slug).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_url_carries_the_registered_redirect_pkce_and_percent_scopes() {
        let url = authorize_url(&Endpoints::default(), "chal", "st4te");
        assert!(url.starts_with("https://auth.openai.com/oauth/authorize?"));
        for part in [
            &format!("client_id={CLIENT_ID}"),
            "code_challenge=chal",
            "code_challenge_method=S256",
            "state=st4te",
            "redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback",
            "scope=openid%20profile%20email%20offline_access",
        ] {
            assert!(url.contains(part), "{part} missing from {url}");
        }
        assert!(
            !url.contains('+'),
            "form-encoding would break the scope list"
        );
    }

    #[test]
    fn account_claims_read_the_openai_auth_namespace_and_tolerate_garbage() {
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
        let not_an_object = format!("a.{}.c", URL_SAFE_NO_PAD.encode("[]"));
        for garbage in ["not-a-jwt", "a.!!!.c", &not_an_object] {
            assert_eq!(parse_account_claims(garbage), AccountClaims::default());
        }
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
    fn provider_status_errors_render_only_the_status() {
        assert_eq!(
            CodexError::Status { status: 429 }.to_string(),
            "codex oauth rejected the request with status 429"
        );
    }

    #[tokio::test]
    async fn a_redirect_takes_neither_tokens_nor_account_elsewhere() {
        use wiremock::{matchers::any, Mock, MockServer, ResponseTemplate};
        let (home, elsewhere) = (MockServer::start().await, MockServer::start().await);
        let away = ResponseTemplate::new(307).insert_header("location", elsewhere.uri());
        let answer = Mock::given(any()).respond_with(away);
        answer.expect(2).mount(&home).await;
        let endpoints = Endpoints {
            issuer: home.uri(),
            base_url: format!("{}/", home.uri()),
        };
        let tokens: TokenSet = serde_json::from_str(r#"{"access_token":"a"}"#).unwrap();
        let models = fetch_models(&endpoints, &tokens, Some("acct-1")).await;
        assert_eq!(models, None);
        let refreshed = refresh_tokens(&endpoints, "rt-1").await;
        assert!(matches!(refreshed, Err(CodexError::Status { status: 307 })));
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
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
