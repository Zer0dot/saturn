//! HTTP integration execution — derives tool definitions from integration
//! configs and executes HTTP requests when agents call injected tools.

use super::ToolResult;
use crate::credentials::{self, AuthKind, CredentialKey};
use crate::db::{self, Integration};
use genai::chat::Tool;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::time::Duration;

/// Derives a genai Tool from an integration config; `None` if no `tool_name`.
/// New configs use `body_schema` (augmented with URL placeholders); legacy
/// configs use `payload_template`, scanned for its placeholders.
pub fn derive_tool(node: &Integration) -> Option<Tool> {
    let tool_name = node.config.get("tool_name")?.as_str()?;
    let description = node
        .config
        .get("tool_description")
        .and_then(|v| v.as_str())
        .unwrap_or("Make an HTTP request");

    let url_str = node
        .config
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let url_placeholders = extract_placeholders(url_str);

    if let Some(body_schema) = node.config.get("body_schema") {
        let schema = augment_schema_with_url_placeholders(body_schema, &url_placeholders);
        return Some(
            Tool::new(tool_name)
                .with_description(description)
                .with_schema(schema),
        );
    }

    let template = node
        .config
        .get("payload_template")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mut all_placeholders = url_placeholders;
    for p in extract_placeholders(template) {
        if !all_placeholders.contains(&p) {
            all_placeholders.push(p);
        }
    }
    let schema = build_schema_from_placeholders(&all_placeholders);

    Some(
        Tool::new(tool_name)
            .with_description(description)
            .with_schema(schema),
    )
}

/// Merges URL placeholders into `body_schema` as required string properties.
fn augment_schema_with_url_placeholders(body_schema: &Value, url_placeholders: &[String]) -> Value {
    let mut schema = if body_schema.is_object() {
        body_schema.clone()
    } else {
        json!({ "type": "object", "properties": {}, "required": [] })
    };
    let obj = schema.as_object_mut().expect("schema is an object");
    obj.entry("type".to_string())
        .or_insert(Value::String("object".into()));
    let properties = obj
        .entry("properties".to_string())
        .or_insert_with(|| json!({}));
    if let Some(props) = properties.as_object_mut() {
        for ph in url_placeholders {
            props.entry(ph.clone()).or_insert(json!({
                "type": "string",
                "description": format!("URL placeholder: {{{{{}}}}}", ph),
            }));
        }
    }
    let required = obj
        .entry("required".to_string())
        .or_insert_with(|| json!([]));
    if let Some(arr) = required.as_array_mut() {
        for ph in url_placeholders {
            let already = arr.iter().any(|v| v.as_str() == Some(ph.as_str()));
            if !already {
                arr.push(Value::String(ph.clone()));
            }
        }
    }
    schema
}

/// Executes an HTTP integration: render, request, return the response.
/// Auth: applies credential when `auth_kind != "none"`; else bails (ask_user pending).
///
/// **\[SECURITY\]**
/// - Decrypted plaintext never leaves this stack frame (never returned/logged/shown).
/// - `credential_lookup_name` wins over `credential_id` FK; no stale fallback.
/// - `url_inline` puts the credential in the URL, not a header; exclusive with header auth.
/// - `auth_kind=url_inline` requires `{{$credential}}` in the URL; checked at request time.
pub async fn exec(
    node: &Integration,
    args: &Value,
    pool: &SqlitePool,
    agent_id: &str,
    credential_key: &CredentialKey,
) -> ToolResult {
    let url_template = match node.config.get("url").and_then(|v| v.as_str()) {
        Some(u) => u,
        None => return ToolResult::Error("Effect config missing 'url'".into()),
    };
    let url = render_template(url_template, args);
    let method = node
        .config
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("POST");
    let url_placeholders = extract_placeholders(url_template);

    // body_schema: JSON args minus URL placeholders; else legacy payload_template string.
    let (body, body_is_json) = if node.config.get("body_schema").is_some() {
        let mut body_args = serde_json::Map::new();
        if let Some(obj) = args.as_object() {
            for (k, v) in obj {
                if !url_placeholders.iter().any(|p| p == k) {
                    body_args.insert(k.clone(), v.clone());
                }
            }
        }
        let serialized = serde_json::to_string(&body_args).unwrap_or_else(|_| "{}".into());
        (serialized, true)
    } else {
        let template = node
            .config
            .get("payload_template")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        (render_template(template, args), false)
    };

    // Missing/unknown auth_kind defaults to None (legacy rows lack the field).
    let auth_kind_str = node
        .config
        .get("auth_kind")
        .and_then(|v| v.as_str())
        .unwrap_or("none");
    let is_url_inline = auth_kind_str == "url_inline";
    let header_auth_kind = match auth_kind_str {
        "bearer" => AuthKind::Bearer,
        "bot" => AuthKind::Bot,
        "api_key" => AuthKind::ApiKey,
        "basic" => AuthKind::Basic,
        _ => AuthKind::None,
    };
    let needs_credential = is_url_inline || header_auth_kind != AuthKind::None;

    // Resolution order: credential_id FK, then credential_lookup_name, else bail.
    let credential_value: Option<String> = if needs_credential {
        let by_id: Option<Vec<u8>> = match node.credential_id.as_deref() {
            Some(cred_id) => match db::get_credential(pool, cred_id).await {
                Ok(c) => c.map(|c| c.encrypted_value),
                Err(e) => return ToolResult::Error(format!("Failed to load credential: {}", e)),
            },
            None => None,
        };
        let blob: Vec<u8> = match by_id {
            Some(b) => b,
            None => {
                let lookup_name = node
                    .config
                    .get("credential_lookup_name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                match lookup_name {
                    Some(name) => match db::get_encrypted_credential_by_name(pool, name).await {
                        Ok(Some(b)) => b,
                        Ok(None) => {
                            return ToolResult::Error(format!(
                                "Integration '{}' references credential '{}' (catalog reuse), but \
                                 it doesn't exist yet. The sibling integration's ask_user is still \
                                 pending; once the user answers this tool will be ready.",
                                node.title, name
                            ));
                        }
                        Err(e) => {
                            return ToolResult::Error(format!(
                                "Failed to look up shared credential: {}",
                                e
                            ))
                        }
                    },
                    None => {
                        // No credential set: FK blocks a dangling credential_id.
                        return ToolResult::Error(format!(
                            "Integration '{}' requires auth but no credential is set yet. \
                             The user has been prompted; once they answer this tool will be ready.",
                            node.title
                        ));
                    }
                }
            }
        };
        match credentials::decrypt(credential_key, &blob) {
            Ok(plaintext) => Some(plaintext),
            Err(e) => {
                return ToolResult::Error(format!(
                    "Failed to decrypt credential for integration '{}': {}",
                    node.title, e
                ));
            }
        }
    } else {
        None
    };

    // Substitutes credential into the URL just before the request (short-lived plaintext).
    let url = if is_url_inline {
        let Some(plain) = credential_value.as_deref() else {
            return ToolResult::Error(format!(
                "Integration '{}' is auth_kind=url_inline but no credential resolved",
                node.title
            ));
        };
        if !url.contains("{{$credential}}") {
            return ToolResult::Error(format!(
                "Integration '{}' is auth_kind=url_inline but URL has no `{{{{$credential}}}}` \
                 placeholder; Saturn has nowhere to substitute the credential.",
                node.title
            ));
        }
        url.replace("{{$credential}}", plain)
    } else {
        url
    };

    let header_pairs: Vec<(String, String)> = node
        .config
        .get("headers")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();

    // url_inline already carries the credential in the URL — no header auth needed.
    let (header_auth, auth_value) = if is_url_inline {
        (AuthKind::None, None)
    } else {
        (header_auth_kind, credential_value.as_deref())
    };

    let grants = super::ssrf_guard::agent_host_grants(pool, agent_id).await;
    match send_guarded_request(
        &url,
        method,
        header_auth,
        auth_value,
        &header_pairs,
        Some(body),
        body_is_json,
        Duration::from_secs(30),
        &grants,
    )
    .await
    {
        Ok((status, body)) => ToolResult::Success(json!({ "status": status, "body": body })),
        Err(e) => ToolResult::Error(format!("Integration '{}' {}", node.title, e)),
    }
}

/// Truncates response body to 10 KiB at a UTF-8 boundary, adds a byte marker.
fn truncate_response_body(body: String) -> String {
    if body.len() > 10_240 {
        let boundary = body.floor_char_boundary(10_240);
        format!(
            "{}... (truncated, {} bytes total)",
            &body[..boundary],
            body.len()
        )
    } else {
        body
    }
}

/// Chokepoint for agent-controlled outbound HTTP (SSRF guard, no redirects).
/// `url` must already be fully substituted — this validates the *final* URL.
#[allow(clippy::too_many_arguments)]
pub async fn send_guarded_request(
    url: &str,
    method: &str,
    header_auth: AuthKind,
    credential: Option<&str>,
    headers: &[(String, String)],
    body: Option<String>,
    body_is_json: bool,
    timeout: Duration,
    grants: &super::ssrf_guard::HostGrants,
) -> Result<(u16, String), String> {
    // SSRF guard on final URL — substitution can move host past create-time gates.
    let addrs = super::ssrf_guard::validate_url_resolving(url, grants)
        .map_err(|reason| format!("URL rejected at request time: {}", reason))?;
    // No redirects: a 3xx to a private host would bypass the SSRF check above.
    // Pinning to the checked addresses closes the re-resolve gap between here
    // and connect.
    let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    let client = super::ssrf_guard::pin_resolution(builder, url, &addrs)
        .build()
        .map_err(|e| format!("HTTP client init failed: {}", e))?;
    let mut req = match method.to_uppercase().as_str() {
        "GET" => client.get(url),
        "POST" => client.post(url),
        "PUT" => client.put(url),
        "PATCH" => client.patch(url),
        "DELETE" => client.delete(url),
        other => return Err(format!("Unsupported HTTP method: {}", other)),
    };
    // Header-based auth — no-op for AuthKind::None / url-inline.
    req = credentials::apply_auth(req, header_auth, credential);
    // Caller headers apply after auth (can override); forbidden headers still blocked here.
    let mut caller_set_content_type = false;
    for (key, value) in headers {
        if super::ssrf_guard::is_forbidden_header(key) {
            tracing::warn!(
                header = %key,
                "skipping forbidden header from stored integration config"
            );
            continue;
        }
        if key.eq_ignore_ascii_case("content-type") {
            caller_set_content_type = true;
        }
        req = req.header(key, value);
    }
    // Non-GET: body_is_json always sends (even `{}`); template mode skips empty body.
    if method.to_uppercase() != "GET" {
        let should_send = body_is_json || body.as_deref().is_some_and(|b| !b.is_empty());
        if should_send {
            if body_is_json && !caller_set_content_type {
                req = req.header("Content-Type", "application/json");
            }
            req = req.body(body.unwrap_or_default());
        }
    }
    match req.timeout(timeout).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let resp_body = resp.text().await.unwrap_or_default();
            Ok((status, truncate_response_body(resp_body)))
        }
        Err(e) => Err(format!("HTTP request failed: {}", e)),
    }
}

/// Extract `{{key}}` placeholder names from a template string.
fn extract_placeholders(template: &str) -> Vec<String> {
    let mut placeholders = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let after_open = &rest[start + 2..];
        if let Some(end) = after_open.find("}}") {
            let key = after_open[..end].trim();
            if !key.is_empty()
                && key.chars().all(|c| c.is_alphanumeric() || c == '_')
                && !placeholders.contains(&key.to_string())
            {
                placeholders.push(key.to_string());
            }
            rest = &after_open[end + 2..];
        } else {
            break;
        }
    }
    placeholders
}

/// Build a JSON schema where each placeholder is a required string property.
fn build_schema_from_placeholders(placeholders: &[String]) -> Value {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();

    for key in placeholders {
        properties.insert(
            key.clone(),
            json!({
                "type": "string",
                "description": format!("Value for {}", key)
            }),
        );
        required.push(json!(key));
    }

    json!({
        "type": "object",
        "properties": properties,
        "required": required,
    })
}

/// Replaces `{{key}}` placeholders in a template with values from args.
fn render_template(template: &str, args: &Value) -> String {
    let mut result = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        result.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        if let Some(end) = after_open.find("}}") {
            let key = after_open[..end].trim();
            match args.get(key) {
                Some(Value::String(s)) => result.push_str(s),
                Some(other) => result.push_str(&other.to_string()),
                None => {
                    result.push_str("{{");
                    result.push_str(key);
                    result.push_str("}}");
                }
            }
            rest = &after_open[end + 2..];
        } else {
            result.push_str("{{");
            rest = after_open;
        }
    }
    result.push_str(rest);
    result
}
