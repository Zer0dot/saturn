//! HTTP integration execution — derives tool definitions from integration
//! configs and executes HTTP requests when agents call injected tools.

use super::ToolResult;
use crate::credentials::{self, AuthKind, CredentialKey};
use crate::db::{self, Integration};
use genai::chat::Tool;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::time::Duration;

/// Derive a genai Tool definition from an HTTP integration's config.
///
/// Returns `None` if the config is missing `tool_name`.
///
/// Two config shapes coexist:
/// - **New** (`create_http_integration`, REST POST): `body_schema`
///   is a JSON Schema object. Used as the tool's input schema directly,
///   augmented with any `{{placeholder}}` names from the URL (added as
///   required string properties — URL templating still works).
/// - **Legacy** (`/effects` POST): `payload_template` is a string template
///   with `{{placeholder}}` substitutions. Schema is built by scanning the
///   URL + template for placeholders.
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

    // Prefer the new `body_schema` shape if present.
    if let Some(body_schema) = node.config.get("body_schema") {
        let schema = augment_schema_with_url_placeholders(body_schema, &url_placeholders);
        return Some(
            Tool::new(tool_name)
                .with_description(description)
                .with_schema(schema),
        );
    }

    // Legacy fallback: scan `payload_template` for placeholders.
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

/// Merge URL-template placeholders into a `body_schema` JSON Schema object,
/// adding any missing ones as required string properties. Returns the
/// augmented schema.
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

/// Execute an HTTP integration: render the template, make the request, return the response.
///
/// Auth model: when `auth_kind != "none"` and `node.credential_id` is `Some`,
/// Saturn loads the encrypted credential, decrypts it, and applies it via the
/// shared `credentials::apply_auth` helper. The decrypted plaintext lives only
/// on this function's stack — never returned, logged, or surfaced to the
/// agent. When `auth_kind != "none"` but `credential_id` is `None`, the
/// credential prompt is still pending — bail with a clear error so the agent
/// doesn't issue an unauthenticated call.
///
/// **\[SECURITY\]**
/// - Decrypted plaintext lives only on this stack frame (in
///   `credential_value`); it is never returned to the caller, logged, or
///   surfaced into the agent's tool response — exfiltration would defeat
///   the whole "Saturn substitutes, agent never sees" model.
/// - `credential_lookup_name` (name-based catalog credential reuse) wins
///   over the `credential_id` FK so a catalog-installed sibling can't fall
///   back to a stale FK row that pre-dates re-collection.
/// - `auth_kind = url_inline` substitutes `{{$credential}}` into the URL
///   *before* the request builder is constructed; no `Authorization`
///   header is added in that path, so URL-inline and header auth are
///   mutually exclusive at the wire level.
/// - The caller (catalog installer or REST POST) is trusted to ensure
///   the URL contains `{{$credential}}` whenever `auth_kind=url_inline`;
///   we double-check at request time to fail closed if that contract
///   ever drifts (otherwise the credential would silently never reach
///   the upstream server).
pub async fn exec(
    node: &Integration,
    args: &Value,
    pool: &SqlitePool,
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

    // Body shape depends on which config the integration was created with:
    // - `body_schema` present → body = JSON-serialized args (minus URL
    //   placeholders, which are consumed by URL templating).
    // - else → legacy `payload_template`, render as string template.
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

    // Resolve auth_kind. Unknown / missing values default to None — preserves
    // legacy /effects-created rows that have no auth_kind field.
    // `url_inline` is the variant where the credential is substituted into
    // the URL itself (Telegram bot API style) rather than added as a header.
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

    // Decrypt credential if needed. Plaintext lives only on this stack
    // frame — never returned, logged, or surfaced.
    //
    // Resolution is id-first, name-fallback:
    // - `credential_id` FK set → resolve by id (standard create path, and
    //   catalog rows once the startup backfill populates the FK).
    // - else `credential_lookup_name` set → resolve by name (catalog reuse
    //   before backfill; one credential row shared across siblings).
    // - else: bail with the standard "credential not yet collected" hint.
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
                // Name fallback: catalog-reuse rows whose FK isn't backfilled
                // yet, sharing one credential row across siblings by name.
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
                        // Reaching here means no credential is set at all: a
                        // set `credential_id` can't resolve to None because the
                        // FK constraint (foreign_keys=ON) blocks deleting a
                        // referenced credential, so it never dangles.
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

    // For UrlInline auth: substitute the decrypted credential into the
    // URL via the `{{$credential}}` placeholder. Done BEFORE we move
    // `url` into the request builder so the substituted-URL string lives
    // only as long as the request itself.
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

    // Collect config headers into owned pairs for the shared sender.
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

    // url_inline already carries the credential in the URL → no header auth
    // (apply_auth would be a no-op for AuthKind::None anyway).
    let (header_auth, auth_value) = if is_url_inline {
        (AuthKind::None, None)
    } else {
        (header_auth_kind, credential_value.as_deref())
    };

    match send_guarded_request(
        &url,
        method,
        header_auth,
        auth_value,
        &header_pairs,
        Some(body),
        body_is_json,
        Duration::from_secs(30),
    )
    .await
    {
        Ok((status, body)) => ToolResult::Success(json!({ "status": status, "body": body })),
        Err(e) => ToolResult::Error(format!("Integration '{}' {}", node.title, e)),
    }
}

/// Truncate an HTTP response body to 10 KiB at a UTF-8 char boundary, with a
/// byte-count marker so the agent can tell the body was clipped.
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

/// Perform one outbound HTTP request through the SSRF guard with redirects
/// disabled, returning `(status, truncated_body)`. The single chokepoint for
/// agent-controlled outbound HTTP — shared by the HTTP-integration tool
/// dispatch ([`exec`]) and the http_poll watcher so neither can drift from the
/// other's SSRF + no-redirect guarantees.
///
/// `url` must already have any `{{$credential}}` substitution applied — the
/// caller owns credential resolution; this fn validates the *final* URL. The
/// returned `Err` is a bare reason; callers prepend their own context.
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
) -> Result<(u16, String), String> {
    // SSRF guard on the fully-substituted URL: defense in depth past any
    // create-time gate, since credential/cursor substitution can move the host.
    if let Err(reason) = super::ssrf_guard::validate_url_for_ssrf(url) {
        return Err(format!("URL rejected at request time: {}", reason));
    }
    // Disable redirects: a 3xx from a public URL to a private destination would
    // otherwise silently bypass the validate-before-fire check above.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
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
    // Caller headers after auth so they can intentionally override
    // (Content-Type etc.). Forbidden headers are rejected at create/update
    // time; this runtime skip covers rows stored before that gate existed —
    // loud, so a legacy config relying on one fails visibly.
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
    // Attach a body for non-GET methods. body_is_json mode always sends (even
    // `{}`) so the server gets a valid body; template mode skips an empty body.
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

/// Build a JSON schema from placeholder names.
/// Each placeholder becomes a required string property.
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

/// Replace `{{key}}` placeholders in a template with values from the args object.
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
