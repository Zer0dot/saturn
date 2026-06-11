//! `install_common_integration` agent tool.
//!
//! One-shots a catalog entry: spawns the MCP server (if the entry has
//! one), creates a paired watcher (if the entry has one), wires watcher
//! credential reuse to the MCP at install time, queues the right
//! ask_user callbacks. Eliminates the "guess the npm package name +
//! re-prompt for the same token in the watcher" double-friction that
//! manual `create_mcp_integration` + `create_watcher` produces.
//!
//! Forward-reference handling: the watcher's `credential_refs` are
//! written *immediately* with names pointing at MCP credentials that
//! don't exist yet (the user hasn't answered the ask_user). Watcher's
//! `next_fire_at` stays NULL during this window. When the MCP's last
//! credential lands (in `handle_callback_response`), the same code path
//! seeds `next_fire_at` for any pending watcher whose credential_refs
//! now all resolve.

use super::mcp_catalog::{
    find_by_slug, HttpCatalogPart, HttpCredentialStrategy, WatcherCatalogPart,
    WatcherCredentialStrategy,
};
use super::{ToolContext, ToolResult};
use crate::api::integrations::{
    CredentialRef, CredentialStatus, HttpIntegrationConfig, WatcherConfig,
};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("install_common_integration")
        .with_description(
            "Install a pre-vetted integration by slug. Looks up the catalog entry, spawns \
             the MCP server with verified args, creates the paired watcher (if applicable), \
             and wires credential reuse so the user is prompted once per credential. For \
             services with both halves (Telegram, Slack), get send + receive in one call. \
             \
             **Use this BEFORE `create_mcp_integration` for any service in the catalog.** \
             Catalog packages are verified; manual creation risks 404'ing on the package name.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "slug": {
                    "type": "string",
                    "description": "Catalog slug from list_common_integrations (e.g. 'telegram')."
                },
                "name_prefix": {
                    "type": "string",
                    "description": "Optional prefix for the installed integration names. Default: the slug. The MCP integration is named `<prefix>` and the watcher (if any) is named `<prefix>-watcher`."
                }
            },
            "required": ["slug"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let slug = match args.get("slug").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s,
        _ => return ToolResult::Error("Missing or empty 'slug'".into()),
    };
    let entry = match find_by_slug(slug) {
        Some(e) => e,
        None => {
            return ToolResult::Error(format!(
                "Catalog entry '{}' not found. Call `list_common_integrations` to see \
                 available slugs.",
                slug
            ))
        }
    };
    let name_prefix = args
        .get("name_prefix")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(slug);

    // Per-agent name uniqueness check up front for both halves so we
    // can reject before mutating any state.
    let existing = match db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await {
        Ok(v) => v,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    let mcp_name = name_prefix.to_string();
    let watcher_name = format!("{}-watcher", name_prefix);
    let http_name = format!("{}-tool", name_prefix);
    if entry.mcp.is_some()
        && existing
            .iter()
            .any(|i| i.kind == "mcp" && i.title == mcp_name)
    {
        return ToolResult::Error(format!(
            "You already have an MCP integration named '{}'. Pick a different `name_prefix` \
             or delete the existing one first.",
            mcp_name
        ));
    }
    if entry.watcher.is_some()
        && existing
            .iter()
            .any(|i| i.kind == "watcher" && i.title == watcher_name)
    {
        return ToolResult::Error(format!(
            "You already have a watcher named '{}'. Pick a different `name_prefix` or \
             delete the existing one first.",
            watcher_name
        ));
    }
    if entry.http_integration.is_some()
        && existing
            .iter()
            .any(|i| i.kind == "http" && i.title == http_name)
    {
        return ToolResult::Error(format!(
            "You already have an HTTP integration named '{}'. Pick a different \
             `name_prefix` or delete the existing one first.",
            http_name
        ));
    }

    // Validate watcher's reuse strategy against the entry's MCP half
    // (catalog-side test should already cover this, but defense in depth
    // — protects against operator-extended entries in v2).
    if let Some(watcher) = entry.watcher.as_ref() {
        if let WatcherCredentialStrategy::ReuseFromCompanionMcp { .. } =
            &watcher.credential_strategy
        {
            if entry.mcp.is_none() {
                return ToolResult::Error(format!(
                    "Catalog entry '{}' has watcher.credential_strategy = ReuseFromCompanionMcp \
                     but no MCP half. This is a catalog bug; report it.",
                    slug
                ));
            }
        }
    }

    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };

    // No catalog entry ships an MCP half today; the field is retained for
    // future entries (and cross-validation tests reference it) but no
    // install path is wired. `mcp_id` stays `None` so downstream halves
    // see the same shape they would post-MCP-install.
    let mcp_id: Option<String> = None;
    let mcp_callback_ids: Vec<String> = Vec::new();

    // -- Install watcher half (if present) --
    let mut watcher_id: Option<String> = None;
    let mut watcher_callback_ids: Vec<String> = Vec::new();
    if let Some(watcher_part) = entry.watcher.as_ref() {
        match install_watcher_half(
            ctx,
            &agent_title,
            &watcher_name,
            watcher_part,
            mcp_id.as_deref(),
        )
        .await
        {
            Ok((id, cb_ids, ready_now)) => {
                watcher_id = Some(id);
                watcher_callback_ids = cb_ids;
                let _ = ready_now;
            }
            Err(e) => {
                return ToolResult::Error(format!(
                    "MCP installed successfully ({}); watcher install failed: {}. \
                     Use list_common_integrations + install_common_integration again, or \
                     delete the MCP integration first.",
                    mcp_id.as_deref().unwrap_or("<none>"),
                    e
                ));
            }
        }
    }

    // -- Install HTTP integration half (if present) --
    // Runs after watcher so ReuseFromCompanionWatcher can resolve to the
    // just-created watcher's id. ReuseFromCompanionMcp resolves to the
    // MCP's id (installed earlier).
    let mut http_id: Option<String> = None;
    if let Some(http_part) = entry.http_integration.as_ref() {
        match install_http_half(
            ctx,
            &http_name,
            http_part,
            mcp_id.as_deref(),
            watcher_id.as_deref(),
        )
        .await
        {
            Ok(id) => http_id = Some(id),
            Err(e) => {
                return ToolResult::Error(format!(
                    "Earlier halves installed; HTTP integration install failed: {}. Delete \
                     the partial install (mcp_id={:?}, watcher_id={:?}) before retrying.",
                    e, mcp_id, watcher_id
                ));
            }
        }
    }

    info!(
        agent_id = %ctx.agent_id,
        slug = %slug,
        mcp_id = ?mcp_id,
        watcher_id = ?watcher_id,
        http_id = ?http_id,
        pending_callbacks = mcp_callback_ids.len() + watcher_callback_ids.len(),
        "install_common_integration: registered"
    );

    let pending = mcp_callback_ids.len() + watcher_callback_ids.len();
    let mut note = if pending > 0 {
        format!(
            "Catalog entry '{}' installed. Saturn has queued {} ask_user prompt(s) for required \
             credentials — end your turn now and the user will be prompted. Once answered, \
             the integration becomes fully live (MCP server starts / watcher polls / HTTP \
             integration becomes callable).",
            slug, pending
        )
    } else {
        format!(
            "Catalog entry '{}' installed and live (no credential prompts required).",
            slug
        )
    };
    // Append the entry's post-install instruction (a manual step the install
    // can't do for the user, e.g. Telegram's "message the bot to claim it").
    if let Some(extra) = entry.post_install_note.as_ref() {
        note.push_str("\n\n");
        note.push_str(extra);
    }

    let all_callback_ids: Vec<String> = mcp_callback_ids
        .iter()
        .chain(watcher_callback_ids.iter())
        .cloned()
        .collect();

    ToolResult::Success(json!({
        "status": if pending > 0 { "pending_credentials" } else { "registered" },
        "slug": slug,
        "mcp_integration_id": mcp_id,
        "watcher_integration_id": watcher_id,
        "http_integration_id": http_id,
        "pending_credential_callback_ids": all_callback_ids,
        "note": note,
    }))
}

/// Install the HTTP-integration half. Mirrors what
/// `create_http_integration::exec` would write but with
/// `credential_lookup_name` resolved at install time from the
/// catalog's `credential_strategy`. Returns the integration id.
async fn install_http_half(
    ctx: &ToolContext<'_>,
    http_name: &str,
    part: &HttpCatalogPart,
    mcp_id: Option<&str>,
    watcher_id: Option<&str>,
) -> Result<String, String> {
    // Tool-name collision check — same gate `create_http_integration` and
    // the REST POST path enforce. The catalog entry's `tool_name` is fixed
    // (e.g. `telegram_send_message`), so installing the same slug twice
    // under a different `name_prefix` would mint two integrations sharing
    // a tool name even though their *titles* differ. The agent's tool
    // list then carries duplicates; the LLM client (verified failure
    // mode: OpenAI 400 "function name X is duplicated") rejects every
    // turn → unrecoverable loop. Title-uniqueness check upstream catches
    // `telegram-tool` vs `telegram-tool` but not `telegram-tool` vs
    // `telegram2-tool`. This is the missing gate.
    super::validate_http_integration_tool_name(ctx.pool, ctx.agent_id, &part.tool_name)
        .await
        .map_err(|e| {
            format!(
                "{} (catalog slug already installed — delete the existing integration \
                 with `delete_integration` before reinstalling)",
                e
            )
        })?;

    // Resolve credential_lookup_name from the strategy.
    let credential_lookup_name: Option<String> = match &part.credential_strategy {
        HttpCredentialStrategy::None => None,
        HttpCredentialStrategy::ReuseFromCompanionMcp { mcp_env_var } => {
            let id = mcp_id.ok_or_else(|| {
                "ReuseFromCompanionMcp requires the MCP half to be installed first".to_string()
            })?;
            Some(format!("mcp:{}:{}", id, mcp_env_var))
        }
        HttpCredentialStrategy::ReuseFromCompanionWatcher { watcher_env_var } => {
            let id = watcher_id.ok_or_else(|| {
                "ReuseFromCompanionWatcher requires the watcher half to be installed first"
                    .to_string()
            })?;
            Some(format!("watcher:{}:{}", id, watcher_env_var))
        }
        HttpCredentialStrategy::Collect { .. } => {
            return Err(
                "HttpCredentialStrategy::Collect not yet supported in catalog installs — \
                 use ReuseFromCompanionWatcher / ReuseFromCompanionMcp for v1"
                    .to_string(),
            );
        }
    };

    let credential_status =
        if matches!(part.auth_kind, crate::api::integrations::HttpAuthKind::None) {
            CredentialStatus::NotApplicable
        } else if credential_lookup_name.is_some() {
            // The credential row's existence is asynchronous (sibling
            // ask_user pending). Mark Missing until the credential lands;
            // the post-credential-completion hook upgrades to Set.
            CredentialStatus::Missing
        } else {
            CredentialStatus::NotApplicable
        };

    let cfg = HttpIntegrationConfig {
        url: part.url.clone(),
        method: part.method.clone(),
        headers: part.headers.clone(),
        body_schema: part.body_schema.clone(),
        auth_kind: part.auth_kind,
        credential_status,
        tool_name: part.tool_name.clone(),
        tool_description: part.tool_description.clone(),
        credential_lookup_name,
    };
    let config_str =
        serde_json::to_string(&cfg).map_err(|e| format!("HTTP config serialize: {}", e))?;
    let integration = db::create_integration(
        ctx.pool,
        "http",
        "http",
        http_name,
        &config_str,
        true,
        "self_only",
        "agent",
        ctx.agent_id,
    )
    .await
    .map_err(|e| format!("Failed to create HTTP integration: {}", e))?;

    db::create_agent_integration(ctx.pool, ctx.agent_id, &integration.id)
        .await
        .map_err(|e| format!("Failed to attach HTTP integration: {}", e))?;

    events::emit(
        ctx.events,
        SystemEvent::IntegrationCreated {
            id: integration.id.clone(),
            agent_id: ctx.agent_id.to_string(),
            kind: "http".to_string(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );
    Ok(integration.id)
}

/// Install the watcher half. Returns `(integration_id, callback_ids,
/// ready_to_fire_now)`. `ready_to_fire_now` is true when the watcher
/// can poll immediately (no pending credentials) — caller logs but
/// doesn't act on it (the seed already happened in this fn).
async fn install_watcher_half(
    ctx: &ToolContext<'_>,
    agent_title: &str,
    watcher_name: &str,
    part: &WatcherCatalogPart,
    mcp_id: Option<&str>,
) -> Result<(String, Vec<String>, bool), String> {
    // Build credential_refs from the strategy. For ReuseFromCompanionMcp,
    // require mcp_id to be Some — install_mcp_half ran first so this
    // is the just-created MCP's id.
    let mut credential_refs: Vec<CredentialRef> = Vec::new();
    let mut collect_specs: Vec<&super::mcp_catalog::EnvCredentialSpec> = Vec::new();
    match &part.credential_strategy {
        WatcherCredentialStrategy::ReuseFromCompanionMcp { pairs } => {
            let id = mcp_id.ok_or_else(|| {
                "ReuseFromCompanionMcp requires the MCP half to be installed first".to_string()
            })?;
            for (watcher_var, mcp_var) in pairs {
                credential_refs.push(CredentialRef {
                    name: watcher_var.clone(),
                    // Forward reference: the credential doesn't exist yet
                    // (user hasn't answered MCP ask_user), so the id is
                    // unknown — resolution falls back to the name until the
                    // startup reconcile or a later re-link populates the id.
                    source_credential_id: None,
                    source_credential_name: format!("mcp:{}:{}", id, mcp_var),
                });
            }
        }
        WatcherCredentialStrategy::Collect { specs } => {
            for s in specs {
                collect_specs.push(s);
            }
        }
    }

    let cfg = WatcherConfig {
        poll_command: part.poll_command.clone(),
        interval_seconds: part.interval_seconds,
        on_fire_message: part.on_fire_message.clone(),
        timeout_seconds: part.timeout_seconds,
        description: Some(part.description.clone()),
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        credential_refs,
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: part.http_poll.clone().map(Box::new),
    };
    let config_str =
        serde_json::to_string(&cfg).map_err(|e| format!("Watcher config serialize: {}", e))?;
    let integration = db::create_integration(
        ctx.pool,
        "watcher",
        "watcher",
        watcher_name,
        &config_str,
        true,
        "self_only",
        "agent",
        ctx.agent_id,
    )
    .await
    .map_err(|e| format!("Failed to create watcher: {}", e))?;

    db::create_agent_integration(ctx.pool, ctx.agent_id, &integration.id)
        .await
        .map_err(|e| format!("Failed to attach watcher: {}", e))?;

    events::emit(
        ctx.events,
        SystemEvent::IntegrationCreated {
            id: integration.id.clone(),
            agent_id: ctx.agent_id.to_string(),
            kind: "watcher".to_string(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );

    // Spawn ask_user callbacks for any Collect-strategy credentials.
    let mut callback_ids = Vec::with_capacity(collect_specs.len());
    for spec in collect_specs {
        // Verb phrase differs from create_watcher's "wants to register
        // watcher"; pre-format the intro here so the shared helper can
        // stay wording-agnostic.
        let intro = format!(
            "Agent '{}' is installing watcher '{}' (catalog).",
            agent_title, watcher_name
        );
        let cb_id = super::create_watcher::spawn_watcher_credential_callback(
            ctx,
            &integration.id,
            agent_title,
            &intro,
            &spec.name,
            &spec.prompt,
            spec.where_to_get.as_deref(),
        )
        .await
        .map_err(|e| {
            format!(
                "Failed to create watcher-credential callback for {}: {}",
                spec.name, e
            )
        })?;
        callback_ids.push(cb_id);
    }

    // Decide whether to seed next_fire_at. Three cases:
    // 1. No credentials at all → seed now.
    // 2. Only ReuseFromCompanionMcp + companion MCP has zero env_credentials
    //    → companion's already complete, seed now.
    // 3. Anything else (companion MCP has pending callbacks OR Collect
    //    specs queued) → leave NULL; handle_callback_response seeds
    //    when the last dependency lands.
    let any_pending = !callback_ids.is_empty() || any_pending_dep_callbacks(ctx.pool, &cfg).await?;
    let ready_now = !any_pending;
    if ready_now {
        let now_secs = chrono::Utc::now().timestamp();
        db::set_integration_next_fire_at(ctx.pool, &integration.id, now_secs)
            .await
            .map_err(|e| format!("Failed to seed watcher next_fire_at: {}", e))?;
    }

    Ok((integration.id, callback_ids, ready_now))
}

/// Check whether any credential the watcher's `credential_refs` point at
/// is currently being collected via a pending callback. Used to decide
/// whether to seed `next_fire_at` at install time.
async fn any_pending_dep_callbacks(
    pool: &sqlx::SqlitePool,
    cfg: &WatcherConfig,
) -> Result<bool, String> {
    for cref in &cfg.credential_refs {
        // Source key shapes:
        //   mcp:<integration_id>:<env_var>
        //   watcher:<integration_id>:<env_var>
        // Strip the prefix to recover the integration_id and check for
        // pending callbacks against it. Either kind's pending callbacks
        // count as "credential not yet available."
        let parts: Vec<&str> = cref.source_credential_name.splitn(3, ':').collect();
        if parts.len() != 3 {
            continue; // malformed; let runtime handle
        }
        let kind = parts[0];
        let integration_id = parts[1];
        let count = match kind {
            "mcp" => db::count_pending_mcp_credential_callbacks(pool, integration_id)
                .await
                .map_err(|e| format!("DB error counting pending MCP callbacks: {}", e))?,
            "watcher" => db::count_pending_watcher_credential_callbacks(pool, integration_id)
                .await
                .map_err(|e| format!("DB error counting pending watcher callbacks: {}", e))?,
            _ => 0,
        };
        if count > 0 {
            return Ok(true);
        }
        // If no pending callbacks AND credential doesn't exist, that's
        // a hard failure — the install assumed the credential would be
        // collected but no one's collecting it. Defensive check.
        let exists = db::get_encrypted_credential_by_name(pool, &cref.source_credential_name)
            .await
            .map_err(|e| format!("DB error checking credential: {}", e))?
            .is_some();
        if !exists {
            return Ok(true); // not strictly "pending" but also not ready;
                             // safer to leave next_fire_at NULL than fire-and-fail
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    async fn test_pool() -> sqlx::SqlitePool {
        let options = SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("test pool");
        crate::db::run_migrations(&pool).await.expect("migrations");
        pool
    }

    /// Regression guard for the duplicate-tool-name install bug observed
    /// 2026-05-04: agent installed `telegram` slug, hit a credential
    /// snag, retried with `name_prefix="telegram2"`. The install_http_half
    /// path did NOT call `validate_http_integration_tool_name`, so the
    /// second install minted a second HTTP integration with a duplicate
    /// `tool_name="telegram_send_message"`. The agent's per-turn tool
    /// list then carried two functions of that name, OpenAI returned 400
    /// `function name X is duplicated`, and the agent was stuck in an
    /// unrecoverable error loop. Asserts the validation gate now fires
    /// inside `install_http_half`'s scope by exercising the same fn it
    /// calls, with a pre-existing same-tool_name HTTP integration in
    /// place.
    #[tokio::test]
    async fn install_http_validates_tool_name_collision() {
        let pool = test_pool().await;
        let agent =
            crate::db::create_agent(&pool, "agent-a", None, None, None, None, None, None, false)
                .await
                .expect("create agent");

        // Pre-existing HTTP integration with the catalog's tool_name.
        let cfg = crate::api::integrations::HttpIntegrationConfig {
            url: "https://example.com".into(),
            method: "POST".into(),
            headers: std::collections::HashMap::new(),
            body_schema: serde_json::json!({}),
            auth_kind: crate::api::integrations::HttpAuthKind::None,
            credential_status: crate::api::integrations::CredentialStatus::NotApplicable,
            tool_name: "telegram_send_message".into(),
            tool_description: "first install".into(),
            credential_lookup_name: None,
        };
        let cfg_str = serde_json::to_string(&cfg).expect("serialize");
        let existing = crate::db::create_integration(
            &pool,
            "http",
            "http",
            "telegram-tool",
            &cfg_str,
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .expect("create existing");
        crate::db::create_agent_integration(&pool, &agent.id, &existing.id)
            .await
            .expect("attach existing");

        // Now ask the validation gate whether a *second* integration
        // with the same tool_name (which is what `install_http_half`
        // would attempt under `name_prefix="telegram2"`) is allowed.
        // Per the catalog shape, telegram's HTTP `tool_name` is
        // catalog-fixed at "telegram_send_message" — a second install
        // can't sidestep this by changing `name_prefix` (which only
        // affects the integration *title*, not the tool_name).
        let result = super::super::validate_http_integration_tool_name(
            &pool,
            &agent.id,
            "telegram_send_message",
        )
        .await;

        assert!(
            result.is_err(),
            "validation must reject re-install of a tool_name already attached \
             to the agent; got Ok"
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("already have"),
            "error must clearly tell the agent the tool_name already exists so \
             they know to delete first; got: {}",
            err
        );

        // And confirm the validation passes for an unrelated tool_name —
        // this is what locks the assertion as actually exercising the
        // collision detection rather than returning Err for any input.
        let other_ok =
            super::super::validate_http_integration_tool_name(&pool, &agent.id, "some_other_tool")
                .await;
        assert!(
            other_ok.is_ok(),
            "validation must allow tool_names that don't collide; got: {:?}",
            other_ok
        );
    }

    /// Source-level guard that `exec` appends the catalog entry's
    /// `post_install_note` to the install note. Without it the agent never
    /// relays the entry's manual post-setup step (e.g. Telegram's "message
    /// the bot to claim it as the authorized user"), silently dropping a
    /// load-bearing instruction. A behavioral test would need a full
    /// ToolContext + DB to exercise `exec`'s note path; this source guard
    /// catches call-site removal far more cheaply.
    #[test]
    fn exec_appends_post_install_note() {
        let src = include_str!("install_common_integration.rs");
        let fn_start = src.find("pub async fn exec(").expect("exec must exist");
        let window = &src[fn_start..];
        assert!(
            window.contains("entry.post_install_note"),
            "exec must append entry.post_install_note to the install note so the \
             agent relays the entry's manual post-setup step to the user"
        );
    }

    /// Source-level guard ensuring `install_http_half` actually calls
    /// the validation fn before creating the HTTP integration. Without
    /// this, a future refactor could remove the call site (silently
    /// reintroducing the duplicate-tool-name bug) and the unit test
    /// above wouldn't catch it because it tests the validation fn
    /// directly. Reads its own source file at compile time.
    #[test]
    fn install_http_half_calls_tool_name_validation() {
        let src = include_str!("install_common_integration.rs");
        // Locate the install_http_half fn body. We don't pin to exact
        // formatting; just assert the validation call appears within a
        // reasonable window of the fn signature.
        let fn_start = src
            .find("async fn install_http_half(")
            .expect("install_http_half must exist");
        // Loose upper bound — fn body is well under 4KB; this catches
        // call-site removal regardless of where in the body the call
        // lives.
        let window_end = (fn_start + 4096).min(src.len());
        let window = &src[fn_start..window_end];
        assert!(
            window.contains("validate_http_integration_tool_name"),
            "install_http_half must call validate_http_integration_tool_name \
             before creating the HTTP integration — without it, two catalog \
             installs of the same slug under different name_prefix mint \
             integrations sharing a tool_name and the LLM returns 400 \
             'function name X is duplicated' every turn (unrecoverable loop)"
        );
    }
}
