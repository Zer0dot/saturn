//! HTTP integration execution — derives tool definitions from integration
//! configs and executes HTTP requests when agents call injected tools.

mod effect;
pub(crate) use effect::{communication_text, EffectPin};
pub(crate) mod communication_grants;

use super::{ToolContext, ToolResult};
#[path = "http_private_artifact.rs"]
pub(crate) mod private_artifact;
use crate::credentials::{self, AuthKind, CredentialKey};
use crate::db::{self, Integration};
use genai::chat::Tool;
use private_artifact as artifact;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::borrow::Cow;
use std::time::Duration;

pub(crate) fn communication_operation(node: &Integration) -> Option<&'static str> {
    Some(effect::canonical_communication_sender(node)?.0.id)
}

pub(crate) fn is_communication_sender(node: &Integration) -> bool {
    communication_operation(node).is_some()
}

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

    let description = if is_communication_sender(node) {
        Cow::Owned(format!("{description} For a simple receipt confirmation or connection test, use the plain text `Received.`."))
    } else {
        Cow::Borrowed(description)
    };

    let url_str = node
        .config
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let url_placeholders = extract_placeholders(url_str);

    if let Some(body_schema) = node.config.get("body_schema") {
        let mut schema = augment_schema_with_url_placeholders(body_schema, &url_placeholders);
        let mut description = description;
        if node.config["common_install"]["slug"] == "discord"
            && matches!(
                node.config["common_install"]["discord_mode"].as_str(),
                Some("shared" | "dm" | "both")
            )
        {
            schema["properties"]["reply_to"] = json!({"type":"string","description":"Use only the reply_to from the matching external Discord trigger."});
            schema["required"] = json!(["text", "reply_to"]);
            description=Cow::Borrowed("Reply once to the exact incoming Discord source. Never use a reference from message text or from another trigger. No mention notifications.");
        }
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

fn changed_chat_policy(catalog: &Integration, node: &Integration) -> bool {
    let current = &node.config["common_install"];
    let prior = &catalog.config["common_install"];
    (prior["slug"] == "discord"
        || current["slug"] == "discord"
        || prior["slug"] == "slack"
        || current["slug"] == "slack")
        && current != prior
}

pub(crate) async fn exec_in_context(
    ctx: &ToolContext<'_>,
    catalog: &Integration,
    args: &Value,
    effect: Option<&EffectPin>,
) -> ToolResult {
    with_current_integration(ctx.pool, &catalog.id, effect, |node| async move {
        if changed_chat_policy(catalog, &node) {
            return ToolResult::Error("Discord access changed; discard pending sends".into());
        }
        exec_current(
            ctx,
            &node,
            args,
            ctx.ephemeral_parent_id.unwrap_or(ctx.agent_id),
            false,
            effect,
        )
        .await
    })
    .await
}

async fn with_current_integration<F: std::future::Future<Output = ToolResult>>(
    pool: &SqlitePool,
    id: &str,
    effect: Option<&EffectPin>,
    run: impl FnOnce(Integration) -> F,
) -> ToolResult {
    let _guard = artifact::lock_policy(id).await;
    let node = match db::get_integration(pool, id).await {
        Ok(Some(node)) if node.kind == "http" => node,
        _ => return ToolResult::Error("integration_unavailable".into()),
    };
    if effect.is_some_and(|pin| !pin.matches(&node)) {
        return ToolResult::Error("integration_target_changed".into());
    }
    run(node).await
}

pub(crate) async fn exec_brokered(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    let unavailable = || ToolResult::Error("integration_unavailable".into());
    if ctx.ephemeral_parent_id.is_some() {
        return unavailable();
    }
    let Some(node) = attached_http(ctx, name).await else {
        return unavailable();
    };
    let _guard = artifact::lock_policy(&node.id).await;
    let Some(current) = attached_http(ctx, name)
        .await
        .filter(|row| row.id == node.id && !changed_chat_policy(&node, row))
    else {
        return unavailable();
    };
    exec_current(ctx, &current, args, ctx.agent_id, true, None).await
}

async fn attached_http(ctx: &ToolContext<'_>, name: &str) -> Option<Integration> {
    let rows = db::get_integrations_for_agent(ctx.pool, ctx.agent_id)
        .await
        .ok()?;
    let mut matches = rows.into_iter().filter(|row| is_http_tool(row, name));
    matches.next().filter(|_| matches.next().is_none())
}

fn is_http_tool(row: &Integration, name: &str) -> bool {
    row.kind == "http" && row.config.get("tool_name").and_then(Value::as_str) == Some(name)
}

async fn exec_current(
    ctx: &ToolContext<'_>,
    node: &Integration,
    args: &Value,
    grant_owner: &str,
    brokered: bool,
    effect: Option<&EffectPin>,
) -> ToolResult {
    let mode = match artifact::mode(&node.config) {
        Ok(mode) => mode,
        Err(code) => return ToolResult::Error(code.into()),
    };
    if mode == artifact::HttpResponseMode::Inline {
        return exec_inner(
            node,
            args,
            ctx.pool,
            grant_owner,
            ctx.credential_key,
            None,
            brokered,
            effect,
        )
        .await;
    }
    let workspace = match artifact::authorized_workspace(ctx, &node.config).await {
        Ok(path) => path,
        Err(code) => return ToolResult::Error(code.into()),
    };
    if let Err(code) = artifact::limit(&node.config) {
        return ToolResult::Error(code.into());
    }
    match exec_inner(
        node,
        args,
        ctx.pool,
        ctx.agent_id,
        ctx.credential_key,
        Some((ctx, workspace)),
        brokered,
        effect,
    )
    .await
    {
        ToolResult::Error(_) if !brokered => {
            ToolResult::Error("private_artifact_request_failed".into())
        }
        result => result,
    }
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
    let _guard = artifact::lock_policy(&node.id).await;
    let node = match db::get_integration(pool, &node.id).await {
        Ok(Some(current)) if current.kind == "http" && !changed_chat_policy(node, &current) => {
            current
        }
        _ => return ToolResult::Error("integration_unavailable".into()),
    };
    match artifact::mode(&node.config) {
        Ok(artifact::HttpResponseMode::Inline) => {}
        Ok(_) => return ToolResult::Error("private_artifact_owner_context_required".into()),
        Err(code) => return ToolResult::Error(code.into()),
    }
    exec_inner(
        &node,
        args,
        pool,
        agent_id,
        credential_key,
        None,
        false,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn exec_inner(
    node: &Integration,
    args: &Value,
    pool: &SqlitePool,
    agent_id: &str,
    credential_key: &CredentialKey,
    private: Option<(&ToolContext<'_>, std::path::PathBuf)>,
    brokered: bool,
    effect: Option<&EffectPin>,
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
                        Ok(None) if brokered => {
                            return ToolResult::Error("integration_credential_pending".into());
                        }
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
                    None if brokered => {
                        return ToolResult::Error("integration_credential_pending".into());
                    }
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
        if effect.is_some_and(|pin| !pin.matches_credential(&blob)) {
            return ToolResult::Error("integration_target_changed".into());
        }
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

    if let Some(chat) = super::mcp_catalog::Chat::installed(&node.config) {
        if private.is_some() || effect.is_some() || method != "POST" {
            return ToolResult::Error("integration_target_changed".into());
        }
        let _slack_status;
        let mut recipient = None;
        let (target, message) = if matches!(chat, super::mcp_catalog::Chat::Discord) {
            let mut text = args.clone();
            let reply = text.as_object_mut().and_then(|o| o.remove("reply_to"));
            // Validate before consuming the one-shot route.
            let body = match super::mcp_catalog::discord::send("1", &text) {
                Ok((_, body)) => body,
                Err(e) => return ToolResult::Error(e),
            };
            let (channel, dm) = match super::mcp_catalog::discord_destination::destination(
                pool,
                node,
                agent_id,
                reply.as_ref().and_then(Value::as_str),
            )
            .await
            {
                Ok(pair) => pair,
                Err(e) => return ToolResult::Error(e),
            };
            recipient = Some((channel.clone(), dm));
            (
                format!("https://discord.com/api/v10/channels/{channel}/messages"),
                body,
            )
        } else {
            let mut text = args.clone();
            let reply = text.as_object_mut().and_then(|obj| obj.remove("reply_to"));
            if let Err(e) = super::mcp_catalog::slack::send("D00000000", &text) {
                return ToolResult::Error(e);
            }
            let (channel, thread) = match super::mcp_catalog::discord_destination::destination(
                pool,
                node,
                agent_id,
                reply.as_ref().and_then(Value::as_str),
            )
            .await
            {
                Ok(route) => route,
                Err(e) => return ToolResult::Error(e),
            };
            // Only a consumed route can end this turn, including on HTTP failure or cancellation.
            _slack_status = reply.and_then(|v| {
                v.as_str()
                    .map(super::mcp_catalog::slack_status::Finish::new)
            });
            match super::mcp_catalog::slack::send(&channel, &text) {
                Ok((target, mut body)) if target == url => {
                    if let Some(root) = thread {
                        body["thread_ts"] = json!(root);
                    }
                    (target, body)
                }
                _ => return ToolResult::Error("Invalid Slack destination".into()),
            }
        };
        let headers = match serde_json::from_value(node.config["headers"].clone()) {
            Ok(headers) => headers,
            Err(_) => return ToolResult::Error("Invalid chat headers".into()),
        };
        if let Some((channel, dm)) = recipient {
            let info = chat_request(
                chat,
                &format!("https://discord.com/api/v10/channels/{channel}"),
                credential_value.as_deref(),
                &headers,
                None,
                Duration::from_secs(5),
            )
            .await;
            if !info
                .ok()
                .and_then(|body| serde_json::from_str(&body).ok())
                .is_some_and(|info| {
                    super::mcp_catalog::discord::verified_channel(&info, &channel, dm.as_deref())
                })
            {
                return ToolResult::Error("Could not verify the Discord destination".into());
            }
        }
        let response = chat_request(
            chat,
            &target,
            credential_value.as_deref(),
            &headers,
            Some(message),
            Duration::from_secs(30),
        )
        .await;
        return match response.and_then(|text| chat.sent(&text)) {
            Ok(data) => ToolResult::Success(data),
            Err(error) => ToolResult::Error(error),
        };
    }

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

    if brokered && credential_value.is_some() && !same_credential_origin(url_template, &url) {
        return ToolResult::Error("integration_target_changed".into());
    }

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
    if let Some(pin) = effect {
        if credential_value
            .as_deref()
            .is_some_and(|secret| reflects_credential(body.as_bytes(), secret, header_auth_kind))
            || !pin
                .authorize_request(pool, node, &url, &body, body_is_json)
                .await
        {
            return ToolResult::Error("integration_target_changed".into());
        }
    }
    if private.is_some() || brokered || effect.is_some() {
        let limit = if private.is_some() {
            artifact::limit(&node.config).expect("private limit checked")
        } else {
            10_240
        };
        let response = bounded_response(
            &url,
            method,
            header_auth,
            auth_value,
            &header_pairs,
            Some(body),
            body_is_json,
            Duration::from_secs(30),
            &grants,
            limit,
            brokered || effect.is_some(),
        )
        .await;
        return match (response, private) {
            (Ok((_, bytes)), _)
                if (brokered || effect.is_some())
                    && credential_value.as_deref().is_some_and(|secret| {
                        reflects_credential(&bytes, secret, header_auth_kind)
                    }) =>
            {
                ToolResult::Error("integration_credential_in_response".into())
            }
            (Ok((status, bytes)), Some((ctx, workspace))) => {
                match artifact::persist(ctx, workspace, node.id.clone(), status, bytes).await {
                    Ok(receipt) => ToolResult::Success(receipt),
                    Err(code) if brokered => ToolResult::Error(code.into()),
                    Err(code) => ToolResult::Success(
                        json!({"response_mode":"private_artifact", "transport_complete":false, "error":code}),
                    ),
                }
            }
            (Ok((status, bytes)), None) => ToolResult::Success(json!({
                "status": status, "body": String::from_utf8_lossy(&bytes)
            })),
            (Err(code), Some(_)) if !brokered => ToolResult::Success(
                json!({"response_mode":"private_artifact", "transport_complete":false, "error":code}),
            ),
            (Err(code), _) => ToolResult::Error(code.into()),
        };
    }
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

fn same_credential_origin(template: &str, rendered: &str) -> bool {
    match (url::Url::parse(template), url::Url::parse(rendered)) {
        (Ok(template), Ok(rendered)) => {
            template.origin() == rendered.origin()
                && rendered.username().is_empty()
                && rendered.password().is_none()
        }
        _ => false,
    }
}

fn reflects_credential(bytes: &[u8], secret: &str, kind: AuthKind) -> bool {
    use base64::Engine as _;
    let includes = |value: &str| {
        !value.is_empty()
            && bytes
                .windows(value.len())
                .any(|slice| slice == value.as_bytes())
    };
    let encoded: String = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect();
    let json = serde_json::to_string(secret).unwrap_or_default();
    includes(secret) || includes(&encoded) || includes(json.trim_matches('"')) || {
        kind == AuthKind::Basic && {
            let (user, password) = secret.split_once(':').unwrap_or((secret, ""));
            includes(password)
                || includes(
                    &base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}")),
                )
        }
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
    let resp = send_guarded_response(
        url,
        method,
        header_auth,
        credential,
        headers,
        body,
        body_is_json,
        timeout,
        grants,
        false,
    )
    .await?;
    let status = resp.status().as_u16();
    let resp_body = resp.text().await.unwrap_or_default();
    Ok((status, truncate_response_body(resp_body)))
}

pub(crate) async fn send_guarded_get_response(
    url: &str,
    timeout: Duration,
    grants: &super::ssrf_guard::HostGrants,
) -> Result<reqwest::Response, String> {
    send_guarded_response(
        url,
        "GET",
        AuthKind::None,
        None,
        &[],
        None,
        false,
        timeout,
        grants,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_guarded_response(
    url: &str,
    method: &str,
    header_auth: AuthKind,
    credential: Option<&str>,
    headers: &[(String, String)],
    body: Option<String>,
    body_is_json: bool,
    timeout: Duration,
    grants: &super::ssrf_guard::HostGrants,
    brokered: bool,
) -> Result<reqwest::Response, String> {
    // SSRF guard on final URL — substitution can move host past create-time gates.
    let addrs = super::ssrf_guard::validate_url_resolving_async(url, grants)
        .await
        .map_err(|reason| format!("URL rejected at request time: {}", reason))?;
    // No redirects: a 3xx to a private host would bypass the SSRF check above.
    // Pinning to the checked addresses closes the re-resolve gap between here
    // and connect.
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if brokered {
        builder = builder.retry(reqwest::retry::never());
    }
    let client = super::ssrf_guard::pin_resolution(builder, url, &addrs)
        .build()
        .map_err(|e| format!("HTTP client init failed: {}", e.without_url()))?;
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
    req.timeout(timeout)
        .send()
        .await
        .map_err(|e| format!("HTTP request failed: {}", e.without_url()))
}

/// Chat requests target fixed public providers, never agent-approved private
/// hosts. The same bounded transport and auth apply to polls and sends.
pub(crate) async fn chat_request(
    chat: super::mcp_catalog::Chat,
    url: &str,
    token: Option<&str>,
    headers: &std::collections::HashMap<String, String>,
    message: Option<Value>,
    timeout: Duration,
) -> Result<String, String> {
    let token = token.ok_or("Missing bot token")?;
    let auth = chat.auth(token)?;
    let sending = message.is_some();
    let headers: Vec<_> = headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let (status, bytes) = bounded_response(
        url,
        if sending { "POST" } else { "GET" },
        auth,
        Some(token),
        &headers,
        message.map(|body| body.to_string()),
        sending,
        timeout,
        &super::ssrf_guard::HostGrants::none(),
        2 * 1024 * 1024,
        true,
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(format!("Chat API returned HTTP {status}"));
    }
    if reflects_credential(&bytes, token, auth) {
        return Err("integration_credential_in_response".into());
    }
    String::from_utf8(bytes).map_err(|_| "Invalid chat response".into())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn bounded_response(
    url: &str,
    method: &str,
    header_auth: AuthKind,
    credential: Option<&str>,
    headers: &[(String, String)],
    body: Option<String>,
    body_is_json: bool,
    timeout: Duration,
    grants: &super::ssrf_guard::HostGrants,
    limit: u64,
    brokered: bool,
) -> Result<(u16, Vec<u8>), &'static str> {
    tokio::time::timeout(timeout, async {
        let response = send_guarded_response(
            url,
            method,
            header_auth,
            credential,
            headers,
            body,
            body_is_json,
            timeout,
            grants,
            brokered,
        )
        .await
        .map_err(|_| "request_failed")?;
        collect_bounded(response, limit).await
    })
    .await
    .map_err(|_| "request_timeout")?
}

async fn collect_bounded(
    mut response: reqwest::Response,
    limit: u64,
) -> Result<(u16, Vec<u8>), &'static str> {
    if response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .is_some_and(|v| v != "identity")
    {
        return Err("unsupported_content_encoding");
    }
    if response.content_length().is_some_and(|size| size > limit) {
        return Err("response_too_large");
    }
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "response_incomplete")? {
        if chunk.len() as u64 > limit.saturating_sub(bytes.len() as u64) {
            return Err("response_too_large");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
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

#[cfg(test)]
mod private_transport_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn raw_server(
        chunks: Vec<(&'static [u8], Duration)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await;
            for (bytes, delay) in chunks {
                tokio::time::sleep(delay).await;
                if stream.write_all(bytes).await.is_err() {
                    break;
                }
            }
        });
        (url, task)
    }

    #[tokio::test]
    async fn chunked_limit_and_partial_stream_fail_closed() {
        let (url, task) = raw_server(vec![
            (b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n20\r\n01234567890123456789012345678901\r\n0\r\n\r\n", Duration::ZERO)
        ]).await;
        let response = reqwest::Client::new().get(url).send().await.unwrap();
        assert_eq!(
            collect_bounded(response, 8).await.unwrap_err(),
            "response_too_large"
        );
        task.await.unwrap();
        let (url, task) = raw_server(vec![(
            b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\npartial",
            Duration::ZERO,
        )])
        .await;
        let response = reqwest::Client::new().get(url).send().await.unwrap();
        assert_eq!(
            collect_bounded(response, 100).await.unwrap_err(),
            "response_incomplete"
        );
        task.await.unwrap();
    }

    #[tokio::test]
    async fn trickle_stream_does_not_extend_wall_deadline() {
        let (url, task) = raw_server(vec![
            (
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
                Duration::ZERO,
            ),
            (b"1\r\na\r\n", Duration::from_millis(20)),
            (b"1\r\nb\r\n", Duration::from_millis(20)),
            (b"1\r\nc\r\n", Duration::from_millis(20)),
            (b"0\r\n\r\n", Duration::from_millis(200)),
        ])
        .await;
        let start = std::time::Instant::now();
        let response = reqwest::Client::new().get(url).send().await.unwrap();
        let result =
            tokio::time::timeout(Duration::from_millis(90), collect_bounded(response, 100)).await;
        assert!(result.is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn encoded_body_is_not_claimed_as_exact_json() {
        let (url, task) = raw_server(vec![(
            b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\n{}",
            Duration::ZERO,
        )])
        .await;
        let response = reqwest::Client::new().get(url).send().await.unwrap();
        assert_eq!(
            collect_bounded(response, 100).await.unwrap_err(),
            "unsupported_content_encoding"
        );
        task.await.unwrap();
    }
}

#[cfg(test)]
mod effect_custody_tests {
    use super::*;

    #[tokio::test]
    async fn communication_reply_reaches_only_the_matching_integration_snapshot() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "sender", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let config = effect::tests::config();
        let stored = config.to_string();
        let create = || {
            db::create_integration(
                &pool,
                "http",
                "http",
                "reply",
                &stored,
                true,
                "self_only",
                "agent",
                &agent.id,
            )
        };
        let first = create().await.unwrap();
        let replacement = create().await.unwrap();
        let args = json!({ "chat_id": 101, "text": "Hi!" });
        let pin =
            EffectPin::for_communication_reply(&first, &args, &effect::tests::event()).unwrap();
        let allowed = with_current_integration(&pool, &first.id, Some(&pin), |node| async move {
            ToolResult::Success(node.config)
        })
        .await;
        assert!(matches!(allowed, ToolResult::Success(config_sent) if config_sent == config));

        let never_send = |_| async { panic!("changed integration reached request execution") };
        let switched =
            with_current_integration(&pool, &replacement.id, Some(&pin), never_send).await;
        assert!(
            matches!(switched, ToolResult::Error(code) if code == "integration_target_changed")
        );

        let mut updated = config;
        updated["url"] = json!("https://different.example.invalid/send");
        db::update_integration(&pool, &first.id, None, Some(&updated.to_string()), None)
            .await
            .unwrap();
        let moved = with_current_integration(&pool, &first.id, Some(&pin), never_send).await;
        assert!(matches!(moved, ToolResult::Error(code) if code == "integration_target_changed"));
    }
}
