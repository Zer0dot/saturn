//! Shared lookup, patch and event for the `update_*` integration tools.

use super::integration_auth::integration_target_for_event;
use super::{ToolContext, ToolError};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use serde_json::{Map, Value};

/// Loads integration `id` and checks it is `kind`; `noun` names it in errors.
pub(super) async fn fetch(
    ctx: &ToolContext<'_>,
    id: &str,
    kind: &str,
    noun: &str,
) -> Result<db::Integration, ToolError> {
    let integration = db::get_integration(ctx.pool, id)
        .await?
        .ok_or_else(|| format!("{noun} '{id}' not found"))?;
    // Kinds share one id namespace; a mismatch must never fall through.
    if integration.kind != kind {
        let actual = &integration.kind;
        return Err(format!("Integration '{id}' is kind '{actual}', not '{kind}'").into());
    }
    Ok(integration)
}

/// Inserts each provided field into `obj`; returns their keys in order.
pub(super) fn apply_fields<const N: usize>(
    obj: &mut Map<String, Value>,
    fields: [(&str, Option<Value>); N],
) -> Vec<String> {
    let mut changed = Vec::new();
    for (key, value) in fields {
        if let Some(value) = value {
            obj.insert(key.into(), value);
            changed.push(key.into());
        }
    }
    changed
}

pub(super) async fn emit_updated(
    ctx: &ToolContext<'_>,
    integration: &db::Integration,
    fields_changed: &[String],
) {
    let target = integration_target_for_event(ctx.pool, ctx.agent_id, integration).await;
    events::emit(
        ctx.events,
        SystemEvent::integration_updated(
            &integration.id,
            target,
            &integration.kind,
            fields_changed,
            IntegrationActor::Agent(ctx.agent_id.to_string()),
        ),
    );
}

#[cfg(test)]
mod tests {
    use crate::db;
    use crate::tools::test_rig::{err, ok, Rig};
    use serde_json::{json, Value};

    async fn seed(rig: &Rig, kind: &str, creator: &str, config: Value) -> db::Integration {
        let config = config.to_string();
        let pool = &rig.pool;
        db::create_integration(
            pool,
            kind,
            kind,
            "seeded",
            &config,
            true,
            "self_only",
            "agent",
            creator,
        )
        .await
        .unwrap()
    }

    async fn stored(rig: &Rig, id: &str) -> (String, String, Option<i64>) {
        sqlx::query_as("SELECT title, config, next_fire_at FROM integrations WHERE id = ?")
            .bind(id)
            .fetch_one(&rig.pool)
            .await
            .unwrap()
    }

    /// The one `integration_updated` event emitted since `rx` subscribed.
    fn updated_event(
        rx: &mut tokio::sync::broadcast::Receiver<crate::events::SystemEvent>,
    ) -> Value {
        let mut found = Vec::new();
        while let Ok(event) = rx.try_recv() {
            let event = serde_json::to_value(&event).unwrap();
            if event["type"] == "integration_updated" {
                found.push(event);
            }
        }
        assert_eq!(found.len(), 1, "{found:?}");
        found.remove(0)
    }

    #[tokio::test]
    async fn update_tools_refuse_outsiders_and_unknown_or_wrong_kind_ids() {
        let rig = Rig::empty().await;
        let alice = crate::test_support::agent(&rig.pool, "alice").await.id;
        let carol = crate::test_support::agent(&rig.pool, "carol").await.id;
        let schedule = json!({"cron": "0 0 9 * * *", "message": "m", "enabled": true});
        let schedule = seed(&rig, "schedule", &alice, schedule).await;
        let http = seed(
            &rig,
            "http",
            &alice,
            json!({"url": "https://example.test/"}),
        )
        .await;
        let watcher = seed(&rig, "watcher", &alice, json!({})).await;
        let rows = [
            (
                "update_schedule",
                json!({"enabled": false}),
                &schedule,
                &http,
                "schedule",
                "Schedule",
            ),
            (
                "update_http_integration",
                json!({"name": "n"}),
                &http,
                &watcher,
                "http",
                "HTTP integration",
            ),
            (
                "update_watcher",
                json!({"enabled": false}),
                &watcher,
                &schedule,
                "watcher",
                "Watcher",
            ),
        ];
        for (tool, mut args, own, wrong, expected_kind, noun) in rows {
            args["integration_id"] = json!("missing");
            let missing = err(rig.run(&alice, tool, args.clone()).await);
            assert_eq!(missing, format!("{noun} 'missing' not found"), "{tool}");

            let before = stored(&rig, &wrong.id).await;
            args["integration_id"] = json!(wrong.id);
            let denied = err(rig.run(&alice, tool, args.clone()).await);
            let expected = format!(
                "Integration '{}' is kind '{}', not '{expected_kind}'",
                wrong.id, wrong.kind
            );
            assert_eq!(denied, expected, "{tool}");
            assert_eq!(
                stored(&rig, &wrong.id).await,
                before,
                "{tool} wrote a foreign row"
            );

            let before = stored(&rig, &own.id).await;
            args["integration_id"] = json!(own.id);
            let denied = err(rig.run(&carol, tool, args).await);
            let expected = format!(
                "You are not authorized to mutate integration '{}': you are not the creator and \
                 not currently attached.",
                own.id
            );
            assert_eq!(denied, expected, "{tool}");
            assert_eq!(stored(&rig, &own.id).await, before, "{tool} by an outsider");
        }
    }

    #[tokio::test]
    async fn update_schedule_validates_authorizes_and_patches() {
        let rig = Rig::empty().await;
        let alice = crate::test_support::agent(&rig.pool, "alice").await.id;
        let bob = crate::test_support::agent(&rig.pool, "bob").await.id;
        let carol = crate::test_support::agent(&rig.pool, "carol").await.id;
        let config = json!({"cron": "0 0 9 * * *", "message": "m", "enabled": true});
        let id = seed(&rig, "schedule", &alice, config).await.id;
        db::create_agent_integration(&rig.pool, &bob, &id)
            .await
            .unwrap();
        let oneshot = json!({"oneshot": true, "fire_at": 4_000_000_000_i64, "message": "m"});
        let oneshot = seed(&rig, "schedule", &alice, oneshot).await.id;

        let missing_id = "Missing or empty 'integration_id'".to_string();
        let nothing = "Nothing to update: pass at least one of cron, message, enabled, ephemeral";
        let rows = [
            (&alice, json!({"enabled": true}), missing_id.clone()),
            (
                &alice,
                json!({"integration_id": "", "enabled": true}),
                missing_id,
            ),
            (
                &alice,
                json!({"integration_id": id, "cron": 5, "enabled": "no"}),
                nothing.into(),
            ),
            (
                &alice,
                json!({"integration_id": oneshot, "enabled": false}),
                format!(
                    "Schedule '{oneshot}' is one-shot — it fires once and is auto-deleted, so it \
                     can't be updated. Call delete_schedule then create_schedule to change it."
                ),
            ),
            (
                &carol,
                json!({"integration_id": id, "enabled": false}),
                format!(
                    "You are not authorized to mutate integration '{id}': you are not the \
                     creator and not currently attached."
                ),
            ),
        ];
        let before = stored(&rig, &id).await;
        for (agent, args, expected) in rows {
            let error = err(rig.run(agent, "update_schedule", args.clone()).await);
            assert_eq!(error, expected, "{args}");
        }
        let bad_cron = json!({"integration_id": id, "cron": "nope"});
        let error = err(rig.run(&alice, "update_schedule", bad_cron).await);
        assert!(error.starts_with("Invalid cron expression: "), "{error}");
        assert_eq!(stored(&rig, &id).await, before);

        let mut rx = rig.events.subscribe();
        let patch = json!({
            "integration_id": id, "ephemeral": true, "enabled": false,
            "message": "m2", "cron": "0 30 7 * * *",
        });
        let out = ok(rig.run(&bob, "update_schedule", patch).await);
        let fields = json!(["cron", "message", "enabled", "ephemeral"]);
        assert_eq!(out["status"], "updated");
        assert_eq!(out["integration_id"], id);
        assert_eq!(out["fields_changed"], fields);
        let (_, config, next_fire_at) = stored(&rig, &id).await;
        assert!(next_fire_at.is_some());
        assert_eq!(out["next_fire_at"], json!(next_fire_at));
        let config: Value = serde_json::from_str(&config).unwrap();
        let expected = json!({
            "cron": "0 30 7 * * *", "message": "m2", "enabled": false, "ephemeral": true,
        });
        assert_eq!(config, expected);
        let event = updated_event(&mut rx);
        assert_eq!(event["id"], id);
        assert_eq!(event["agent_id"], bob);
        assert_eq!(event["kind"], "schedule");
        assert_eq!(event["fields_changed"], fields);
        assert_eq!(event["by"], json!({"kind": "agent", "id": bob}));
    }

    #[tokio::test]
    async fn update_http_integration_reports_fields_and_keeps_untouched_config() {
        let rig = Rig::empty().await;
        let alice = crate::test_support::agent(&rig.pool, "alice").await.id;
        let config = json!({
            "url": "https://example.test/api", "method": "POST", "headers": {},
            "body_schema": {}, "auth_kind": "none", "tool_name": "seed_tool",
            "tool_description": "d",
        });
        let id = seed(&rig, "http", &alice, config).await.id;
        db::create_agent_integration(&rig.pool, &alice, &id)
            .await
            .unwrap();
        let (_, original, _) = stored(&rig, &id).await;

        let mut rx = rig.events.subscribe();
        let rename = json!({"integration_id": id, "name": "renamed"});
        let out = ok(rig.run(&alice, "update_http_integration", rename).await);
        assert_eq!(out["fields_changed"], json!(["name"]));
        assert_eq!(stored(&rig, &id).await, ("renamed".into(), original, None));
        let event = updated_event(&mut rx);
        assert_eq!(event["kind"], "http");
        assert_eq!(event["fields_changed"], json!(["name"]));
        assert_eq!(event["by"], json!({"kind": "agent", "id": alice}));

        let everything = json!({
            "integration_id": id, "name": "again", "max_response_bytes": 1024,
            "response_mode": "inline", "tool_description": "new", "tool_name": "next_tool",
            "body_schema": {"type": "object"}, "headers": {"X-Trace": "1"}, "method": "put",
            "url": "https://93.184.216.34/v2",
        });
        let out = ok(rig.run(&alice, "update_http_integration", everything).await);
        let fields = json!([
            "url",
            "method",
            "headers",
            "body_schema",
            "tool_name",
            "tool_description",
            "response_mode",
            "max_response_bytes",
            "name",
        ]);
        assert_eq!(out["fields_changed"], fields);
        assert_eq!(updated_event(&mut rx)["fields_changed"], fields);
        let (title, config, _) = stored(&rig, &id).await;
        let config: Value = serde_json::from_str(&config).unwrap();
        assert_eq!(title, "again");
        let expected = json!({
            "url": "https://93.184.216.34/v2", "method": "PUT", "headers": {"X-Trace": "1"},
            "body_schema": {"type": "object"}, "auth_kind": "none", "tool_name": "next_tool",
            "tool_description": "new", "response_mode": "inline", "max_response_bytes": 1024,
        });
        assert_eq!(config, expected);
    }

    #[tokio::test]
    async fn only_the_watcher_creator_may_request_access_changes() {
        let rig = Rig::empty().await;
        let alice = crate::test_support::agent(&rig.pool, "alice").await.id;
        let bob = crate::test_support::agent(&rig.pool, "bob").await.id;
        let config = json!({
            "poll_command": "true", "interval_seconds": 60, "on_fire_message": "m",
            "timeout_seconds": 5, "enabled": true,
            "common_install": {"slug": "slack", "prefix": "slack"},
        });
        let id = seed(&rig, "watcher", &alice, config).await.id;
        db::create_agent_integration(&rig.pool, &bob, &id)
            .await
            .unwrap();
        let before = stored(&rig, &id).await;
        let args = json!({"integration_id": id, "allowed_user_ids": ["U1"]});
        let denied = err(rig.run(&bob, "update_watcher", args).await);
        assert_eq!(
            denied,
            "Only the watcher creator can request access changes."
        );
        assert_eq!(stored(&rig, &id).await, before);
    }
}
