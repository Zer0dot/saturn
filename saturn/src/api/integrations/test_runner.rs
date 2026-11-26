// HTTP test runner — SSRF-hardened.

use super::helpers::{ensure_agent_exists, ensure_integration_belongs_to_agent};
use super::{HttpIntegrationConfig, TestRequest, TestResponse};
use crate::api::{db_error, error_response, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::time::Duration;

pub(super) async fn test_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    body: Option<Json<TestRequest>>,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }
    // The path agent selects which host grants apply — it must own the row.
    if let Err(resp) = ensure_integration_belongs_to_agent(&state, &agent_id, &int_id).await {
        return resp;
    }

    let _policy_guard =
        crate::tools::http_integration::private_artifact::lock_policy(&int_id).await;
    let row = match db::get_integration(&state.pool, &int_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(e) => return db_error(e),
    };

    if row.kind != "http" {
        return error_response(
            StatusCode::BAD_REQUEST,
            "unsupported_kind",
            "/test is only supported for HTTP integrations",
        );
    }

    let cfg: HttpIntegrationConfig = match serde_json::from_value(row.config.clone()) {
        Ok(c) => c,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_config",
                "HTTP integration config is malformed",
            );
        }
    };

    if cfg.response_mode == super::HttpResponseMode::PrivateArtifact {
        return error_response(StatusCode::BAD_REQUEST, "private_artifact_owner_context_required", "Private response integrations run only through the persistent owning agent, never /test previews");
    }
    let payload = body.map(|Json(b)| b).unwrap_or_default();
    let grants = crate::tools::ssrf_guard::agent_host_grants(&state.pool, &agent_id).await;
    let resp = run_http_test(&cfg, payload.payload, &grants).await;
    if !resp.ok {
        // Sanitize for broadcast: SSE reaches every subscriber, so never include
        // verbatim bodies/errors; body_preview stays in the direct response only.
        let category = resp
            .failure_category
            .clone()
            .unwrap_or_else(|| "other".to_string());
        events::emit(
            &state.events,
            SystemEvent::IntegrationTestFailed {
                id: row.id.clone(),
                agent_id: agent_id.clone(),
                kind: row.kind.clone(),
                reason: category,
            },
        );
        // 502 for any failure; detailed envelope (status, body_preview, category)
        // is the response body — SSE broadcast gets only the coarse category.
        return (StatusCode::BAD_GATEWAY, Json(resp)).into_response();
    }
    Json(resp).into_response()
}

// Forbidden-header policy lives in crate::tools::ssrf_guard next to the URL
// guard; write paths reject these headers, this runner strips them instead.
use crate::tools::ssrf_guard::is_forbidden_header;

/// Single HTTP request against an integration's config, for `POST /test`.
/// No template substitution (that's the injected-tool path from a turn).
///
/// SSRF mitigations: URL must be http/https; host resolution rejects any
/// private/loopback/link-local/multicast record; redirects disabled (blocks
/// a 302-to-127.0.0.1 bypass); Authorization/Cookie/Host/Proxy-* headers are
/// stripped from cfg.headers before the request goes out.
async fn run_http_test(
    cfg: &HttpIntegrationConfig,
    body_override: Option<serde_json::Value>,
    grants: &crate::tools::ssrf_guard::HostGrants,
) -> TestResponse {
    let addrs = match crate::tools::ssrf_guard::validate_url_resolving_async(&cfg.url, grants).await
    {
        Ok(a) => a,
        Err(reason) => {
            return TestResponse {
                ok: false,
                status: None,
                body_preview: None,
                error: Some(format!("URL rejected: {}", reason)),
                failure_category: Some("dns".to_string()),
            };
        }
    };

    // Pinned to the checked addresses — see `pin_resolution`.
    let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    let client = match crate::tools::ssrf_guard::pin_resolution(builder, &cfg.url, &addrs).build() {
        Ok(c) => c,
        Err(e) => {
            return TestResponse {
                ok: false,
                status: None,
                body_preview: None,
                error: Some(format!("client init failed: {}", e)),
                failure_category: Some("other".to_string()),
            };
        }
    };

    let req = match cfg.method.to_uppercase().as_str() {
        "GET" => client.get(&cfg.url),
        "POST" => client.post(&cfg.url),
        "PUT" => client.put(&cfg.url),
        "PATCH" => client.patch(&cfg.url),
        "DELETE" => client.delete(&cfg.url),
        other => {
            return TestResponse {
                ok: false,
                status: None,
                body_preview: None,
                error: Some(format!("Unsupported HTTP method: {}", other)),
                failure_category: Some("other".to_string()),
            };
        }
    };
    let mut req = req.timeout(Duration::from_secs(10));
    for (k, v) in &cfg.headers {
        if is_forbidden_header(k) {
            continue;
        }
        req = req.header(k, v);
    }
    if let Some(b) = body_override {
        req = req.json(&b);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            let preview = if body.len() > 512 {
                let boundary = body.floor_char_boundary(512);
                format!("{}…", &body[..boundary])
            } else {
                body
            };
            let ok = (200..400).contains(&status);
            let failure_category = if ok {
                None
            } else {
                Some(format!("http_status({})", status))
            };
            TestResponse {
                ok,
                status: Some(status),
                body_preview: Some(preview),
                error: None,
                failure_category,
            }
        }
        Err(e) => {
            let category = classify_reqwest_error(&e);
            TestResponse {
                ok: false,
                status: None,
                body_preview: None,
                error: Some(e.to_string()),
                failure_category: Some(category),
            }
        }
    }
}

/// Map a reqwest error to a coarse SSE-broadcast-safe category. Avoids
/// leaking upstream content (server hostnames, path snippets, peer cert
/// subjects, etc.) to all event subscribers.
fn classify_reqwest_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "timeout".into();
    }
    if e.is_connect() {
        // DNS and TCP failures both surface as reqwest connect errors; splitting
        // them risks leaking content via the source chain, so "dns" covers both.
        return "dns".into();
    }
    let s = format!("{:?}", e).to_ascii_lowercase();
    if s.contains("tls") || s.contains("certificate") {
        return "tls".into();
    }
    "other".into()
}
