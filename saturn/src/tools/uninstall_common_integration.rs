//! `uninstall_common_integration` — atomic teardown of a catalog install:
//! deletes every half sharing a `name_prefix` in one transaction and reaps
//! their credentials (refcount-safe), so no half strands a shared credential.

use super::{Args, ToolContext, ToolOut};
use crate::db;
use crate::events::IntegrationActor;
use crate::tools::integration_auth::{teardown_deleted_integration, TeardownHandles};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("uninstall_common_integration")
        .with_description(
            "Remove your catalog-installed integration (remote MCP or watcher + tool) at \
             once, cleaning up the shared credential. Pass the `name_prefix` it was installed \
             under (the default was the slug, e.g. `telegram`). Prefer this over deleting \
             halves one by one.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name_prefix": {
                    "type": "string",
                    "description": "Prefix the integration was installed under (default = slug, e.g. `telegram`). Halves are titled `<prefix>`, `<prefix>-watcher`, `<prefix>-tool`."
                }
            },
            "required": ["name_prefix"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let name_prefix = args.nonempty_str("name_prefix")?;

    let lock = super::dispatch::file_lock(&format!("common-install:{}", ctx.agent_id));
    let _install = lock.lock().await;
    // Authz boundary: only integrations attached to the caller are visible.
    let attached = db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await?;
    let halves = installed_rows(&attached, name_prefix, ctx.agent_id);
    let catalog = |row: &&db::Integration| row.config.get("common_install").is_some();
    if halves.iter().any(catalog) && !halves.iter().all(catalog) {
        return Err(
            "Ambiguous catalog prefix; remove the conflicting integrations individually".into(),
        );
    }
    if halves.is_empty() {
        return Err(format!("No attached catalog install by you under '{name_prefix}'.").into());
    }

    let ids: Vec<String> = halves.iter().map(|i| i.id.clone()).collect();
    db::delete_integrations_atomic(ctx.pool, &ids)
        .await
        .map_err(|e| format!("DB error during uninstall: {}", e))?;

    // Dismiss unanswered secret prompts; a stale card must not solicit a token
    // after the user has already uninstalled the provider.
    for id in &ids {
        let callbacks: Vec<String> = match sqlx::query_scalar(
            "SELECT id FROM callbacks WHERE purpose_ref = ? AND status = 'pending' AND purpose IN ('watcher_credential','mcp_credential')"
        ).bind(id).fetch_all(ctx.pool).await {
            Ok(ids) => ids,
            Err(error) => { tracing::warn!(%error,"could not find pending catalog credentials"); continue; }
        };
        for callback in callbacks {
            let reason = "Integration uninstalled";
            if matches!(
                db::fail_callback(ctx.pool, &callback, reason).await,
                Ok(true)
            ) {
                crate::events::emit(
                    ctx.events,
                    crate::events::SystemEvent::CallbackFailed {
                        id: callback,
                        reason: reason.into(),
                    },
                );
            }
        }
    }
    // All halves are deleted first, so a credential they share is unreferenced.
    let handles = TeardownHandles::from_tool(ctx);
    for h in &halves {
        teardown_deleted_integration(
            &handles,
            h,
            ctx.agent_id.to_string(),
            IntegrationActor::Agent(ctx.agent_id.to_string()),
            true,
        )
        .await;
    }

    let removed: Vec<Value> = halves
        .iter()
        .map(|h| json!({ "id": h.id, "kind": h.kind, "title": h.title }))
        .collect();
    Ok(json!({
        "status": "uninstalled",
        "name_prefix": name_prefix,
        "removed": removed,
    }))
}

// Telegram predates common_install. Match customized legacy pollers only via
// a matching sender's credential reference, never by title alone.
pub(super) fn installed_rows<'a>(
    attached: &'a [db::Integration],
    prefix: &str,
    agent: &str,
) -> Vec<&'a db::Integration> {
    let watcher_title = format!("{prefix}-watcher");
    let sender_title = format!("{prefix}-tool");
    let ours =
        |row: &&db::Integration| row.created_by_kind == "agent" && row.created_by_id == agent;
    let sender_id = |row: &'a db::Integration| {
        if row.kind != "http"
            || row.title != sender_title
            || row.config.get("common_install").is_some()
            || row.config["url"] != super::mcp_catalog::communication::SEND_URL
        {
            return None;
        }
        row.config["credential_lookup_name"]
            .as_str()?
            .strip_prefix("watcher:")?
            .strip_suffix(":TELEGRAM_BOT_TOKEN")
    };
    let legacy_ids: Vec<_> = attached.iter().filter(ours).filter_map(sender_id).collect();
    attached
        .iter()
        .filter(ours)
        .filter(|row| {
            if let Some(install) = row.config.get("common_install") {
                return install["prefix"] == prefix;
            }
            sender_id(row).is_some()
                || (row.kind == "watcher"
                    && row.title == watcher_title
                    && (row.config["catalog_origin"]["slug"] == "telegram"
                        || legacy_ids.contains(&row.id.as_str())))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::db;
    use crate::test_support;
    use crate::tools::test_rig::{err, Rig};
    use serde_json::json;

    #[tokio::test]
    async fn a_prefix_shared_by_catalog_and_manual_rows_is_left_alone() {
        let rig = Rig::empty().await;
        let alice = test_support::agent(&rig.pool, "alice").await.id;
        for (kind, title, config) in [
            (
                "http",
                "tg-tool",
                json!({"common_install": {"slug": "telegram", "prefix": "tg"}}),
            ),
            (
                "watcher",
                "tg-watcher",
                json!({"catalog_origin": {"slug": "telegram"}}),
            ),
        ] {
            let config = config.to_string();
            let row = db::create_integration(
                &rig.pool,
                kind,
                kind,
                title,
                &config,
                true,
                "self_only",
                "agent",
                &alice,
            )
            .await
            .unwrap();
            db::create_agent_integration(&rig.pool, &alice, &row.id)
                .await
                .unwrap();
        }
        let args = json!({"name_prefix": "tg"});
        assert_eq!(
            err(rig.run(&alice, "uninstall_common_integration", args).await),
            "Ambiguous catalog prefix; remove the conflicting integrations individually"
        );
        let rows = db::get_integrations_for_agent(&rig.pool, &alice).await;
        assert_eq!(rows.unwrap().len(), 2);
    }
}
