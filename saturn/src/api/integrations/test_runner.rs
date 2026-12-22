use super::helpers::{ensure_integration_belongs_to_agent, find};
use super::{HttpIntegrationConfig, TestRequest, TestResponse};
use crate::api::{ensure_agent_exists, ApiError, AppState};
use crate::events::{self, SystemEvent};
use crate::tools::ssrf_guard::{self, is_forbidden_header};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::time::Duration;

pub(super) async fn test_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    body: Option<Json<TestRequest>>,
) -> Result<Response, ApiError> {
    ensure_agent_exists(&state, &agent_id).await?;
    // The path agent selects which host grants apply — it must own the row.
    ensure_integration_belongs_to_agent(&state, &agent_id, &int_id).await?;

    let _policy_guard =
        crate::tools::http_integration::private_artifact::lock_policy(&int_id).await;
    let row = find(&state, &int_id).await?;
    if row.kind != "http" {
        return Err(ApiError::bad_request(
            "unsupported_kind",
            "/test is only supported for HTTP integrations",
        ));
    }
    let cfg: HttpIntegrationConfig = serde_json::from_value(row.config).map_err(|_| {
        ApiError::bad_request("invalid_config", "HTTP integration config is malformed")
    })?;
    if cfg.response_mode == super::HttpResponseMode::PrivateArtifact {
        return Err(ApiError::bad_request(
            "private_artifact_owner_context_required",
            "Private response integrations run only through the persistent owning agent, never /test previews",
        ));
    }
    let payload = body.map(|Json(b)| b).unwrap_or_default();
    let grants = ssrf_guard::agent_host_grants(&state.pool, &agent_id).await;
    let resp = run_http_test(&cfg, payload.payload, &grants).await;
    if resp.ok {
        return Ok(Json(resp).into_response());
    }
    // SSE reaches every subscriber: broadcast only the coarse category.
    let reason = resp
        .failure_category
        .clone()
        .unwrap_or_else(|| "other".into());
    events::emit(
        &state.events,
        SystemEvent::IntegrationTestFailed {
            id: row.id,
            agent_id,
            kind: row.kind,
            reason,
        },
    );
    Ok((StatusCode::BAD_GATEWAY, Json(resp)).into_response())
}

impl TestResponse {
    fn fail(category: &str, error: String) -> Self {
        Self {
            ok: false,
            status: None,
            body_preview: None,
            error: Some(error),
            failure_category: Some(category.into()),
        }
    }
}

/// One request with no template substitution. DNS is pinned to the checked
/// addresses, redirects are off, and forbidden headers are stripped.
async fn run_http_test(
    cfg: &HttpIntegrationConfig,
    body_override: Option<serde_json::Value>,
    grants: &ssrf_guard::HostGrants,
) -> TestResponse {
    let addrs = match ssrf_guard::validate_url_resolving_async(&cfg.url, grants).await {
        Ok(a) => a,
        Err(reason) => return TestResponse::fail("dns", format!("URL rejected: {}", reason)),
    };
    let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    let client = match ssrf_guard::pin_resolution(builder, &cfg.url, &addrs).build() {
        Ok(c) => c,
        Err(e) => return TestResponse::fail("other", format!("client init failed: {}", e)),
    };
    let method = cfg.method.to_uppercase();
    let method = match method.as_str() {
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" => method.parse().expect("known method"),
        other => return TestResponse::fail("other", format!("Unsupported HTTP method: {}", other)),
    };
    let mut req = client
        .request(method, &cfg.url)
        .timeout(Duration::from_secs(10));
    for (k, v) in &cfg.headers {
        if !is_forbidden_header(k) {
            req = req.header(k, v);
        }
    }
    if let Some(b) = body_override {
        req = req.json(&b);
    }
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(e) => return TestResponse::fail(classify_reqwest_error(&e), e.to_string()),
    };
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    let preview = if body.len() > 512 {
        format!("{}…", &body[..body.floor_char_boundary(512)])
    } else {
        body
    };
    let ok = (200..400).contains(&status);
    TestResponse {
        ok,
        status: Some(status),
        body_preview: Some(preview),
        error: None,
        failure_category: (!ok).then(|| format!("http_status({})", status)),
    }
}

/// Coarse, broadcast-safe category: no hostnames, paths or cert subjects.
fn classify_reqwest_error(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        return "timeout";
    }
    // DNS and TCP failures look alike; splitting them would read the source chain.
    if e.is_connect() {
        return "dns";
    }
    let s = format!("{:?}", e).to_ascii_lowercase();
    if s.contains("tls") || s.contains("certificate") {
        return "tls";
    }
    "other"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unsupported_method_fails_before_any_request() {
        let cfg: HttpIntegrationConfig = serde_json::from_value(serde_json::json!({
            "url": "http://1.1.1.1/",
            "method": "options",
            "body_schema": {},
            "auth_kind": "none",
            "credential_status": "n_a",
            "tool_name": "probe",
            "tool_description": "d",
        }))
        .unwrap();
        let resp = run_http_test(&cfg, None, &ssrf_guard::HostGrants::none()).await;
        assert!(!resp.ok);
        assert_eq!(resp.status, None);
        assert_eq!(resp.failure_category.as_deref(), Some("other"));
        let error = resp.error.as_deref();
        assert_eq!(error, Some("Unsupported HTTP method: OPTIONS"));
    }
}
