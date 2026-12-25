use dioxus::prelude::*;

use crate::helpers::hooks::set_if_mounted;
use crate::models::*;

use super::SseSignals;

pub(super) fn handle_integration_created(ctx: SseSignals, agent_id: String, id: Option<String>) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    let mut state = integrations.write();
    state.invalidate_agent(&agent_id);
    state.embeds.invalidate(id.as_deref(), Some(&agent_id));
}

pub(super) fn handle_integration_updated(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    let mut s = integrations.write();
    s.details.remove(&id);
    s.invalidate_agent(&agent_id);
    s.embeds.invalidate(Some(&id), None);
}

pub(super) fn handle_integration_detached(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    apply_integration_detached(&mut integrations.write(), &id, &agent_id);
}

fn apply_integration_detached(state: &mut IntegrationsState, id: &str, agent_id: &str) {
    if let Some(list) = state.summaries.get_mut(agent_id) {
        list.retain(|summary| summary.id != id);
    }
    // Detachment changes one membership, not the shared definition.
    state.invalidate_agent(agent_id);
    state.embeds.invalidate(Some(id), Some(agent_id));
}

pub(super) fn handle_integration_deleted(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    let mut s = integrations.write();
    s.forget(&id);
    s.invalidate_agent(&agent_id);
    s.embeds.invalidate(Some(&id), None);
}

pub(super) fn handle_trigger_fired(
    state: &mut IntegrationsState,
    agent_id: &str,
    kind: &str,
    integration_id: Option<&str>,
) {
    state.invalidate_agent(agent_id);
    // Watcher status changes are emitted after its poll write, not on delivery.
    if kind != "watcher" {
        state.embeds.invalidate(integration_id, None);
    }
}

pub(super) fn handle_integration_test_failed(ctx: SseSignals, reason: String) {
    let SseSignals { mut toasts, .. } = ctx;
    toasts.write().push(
        ToastKind::Error,
        format!("Integration test failed: {reason}"),
    );
}

pub(super) fn handle_dispatcher_paused(ctx: SseSignals, paused_since: u64) {
    let SseSignals { mut dispatcher, .. } = ctx;
    let mut d = dispatcher.write();
    d.paused = true;
    d.paused_since = Some(paused_since);
}

pub(super) fn handle_dispatcher_resumed(ctx: SseSignals) {
    let SseSignals { mut dispatcher, .. } = ctx;
    let mut d = dispatcher.write();
    d.paused = false;
    d.paused_since = None;
}

pub(super) fn handle_provider_key_updated(ctx: SseSignals, provider: String, kind: String) {
    let SseSignals {
        mut provider_keys, ..
    } = ctx;
    let value = kind == "set";
    provider_keys.write().summary.set(&provider, value);
}

/// Refetch a settings signal after an SSE update, suppressing stale writes: skip
/// if a local POST's refetch is already pending, and let `apply` recheck after
/// `.await` (a save started mid-fetch must still win). `apply` runs under
/// `try_write` since the component may be mid-render.
fn gated_refetch<S, T, Fut>(
    mut signal: Signal<S>,
    is_pending: impl Fn(&S) -> bool,
    fetch: Fut,
    apply: impl FnOnce(&mut S, T) + 'static,
) where
    S: 'static,
    Fut: std::future::Future<Output = Result<T, String>> + 'static,
{
    if is_pending(&signal.read()) {
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(fresh) = fetch.await {
            if let Ok(mut st) = signal.try_write() {
                apply(&mut st, fresh);
            }
        }
    });
}

pub(super) fn handle_tier_models_updated(ctx: SseSignals, event: &SseEvent) {
    let SseSignals {
        tier_models,
        mut toasts,
        ..
    } = ctx;
    // Surface heal re-points: a system-attributed change is never an echo of
    // this client's own settings POST, so the toast can't self-notify.
    if let Some(msg) = tier_heal_notice(event) {
        toasts.write().push(crate::models::ToastKind::Info, msg);
    }
    gated_refetch(
        tier_models,
        |s| s.tier_models_pending > 0,
        crate::net::api::fetch_tier_models(),
        |st, fresh| {
            if st.tier_models_pending == 0 {
                st.tiers = fresh;
            }
        },
    );
}

pub(super) fn handle_default_tier_updated(ctx: SseSignals, _tier: String) {
    gated_refetch(
        ctx.tier_models,
        |s| s.default_tier_pending > 0,
        crate::net::api::fetch_default_tier(),
        |st, fresh| {
            if st.default_tier_pending == 0 {
                st.default_tier = fresh;
            }
        },
    );
}

pub(super) fn handle_reasoning_effort_updated(ctx: SseSignals, _value: String) {
    gated_refetch(
        ctx.tier_models,
        |s| s.default_reasoning_effort_pending > 0,
        crate::net::api::fetch_default_reasoning_effort(),
        |st, fresh| {
            if st.default_reasoning_effort_pending == 0 {
                st.default_reasoning_effort = fresh;
            }
        },
    );
}

fn refetch_model_context(model_context: Signal<ModelContextState>) {
    gated_refetch(
        model_context,
        |s| s.pending > 0,
        crate::net::api::fetch_model_context(),
        |st, fresh| {
            apply_model_context_refetch(st, fresh);
        },
    );
}

pub(super) fn handle_model_context_updated(ctx: SseSignals) {
    refetch_model_context(ctx.model_context);
}

/// Payload carries `selected` but not post-delete config-fallback state, so
/// the GET is authoritative. Skip while a local mutation's refetch is pending.
pub(super) fn handle_web_search_updated(ctx: SseSignals) {
    gated_refetch(
        ctx.web_search,
        |s| s.pending > 0,
        crate::net::api::fetch_web_search(),
        |st, fresh| {
            st.status = fresh;
            st.loaded = true;
        },
    );
}

/// Toast copy for a tier-heal re-point. `None` for user-attributed changes
/// (the settings UI already reflects those) or a model-less payload.
fn tier_heal_notice(event: &SseEvent) -> Option<String> {
    let SseEvent::TierModelsUpdated {
        tier,
        model: Some(model),
        provider_name,
        from_sign_in,
        set_by_user_id,
    } = event
    else {
        return None;
    };
    if set_by_user_id != "system" {
        return None;
    }
    let provider = provider_name.as_deref();
    let on = provider.map_or(String::new(), |name| format!(" on {name}"));
    let why = if *from_sign_in {
        let key = provider.map_or("an API key".into(), |name| format!("your {name} API key"));
        format!("it now bills {key}, not your ChatGPT sign-in")
    } else {
        "its previous model can no longer dispatch".into()
    };
    Some(format!("{tier} tier auto-switched to {model}{on} — {why}"))
}

/// Start an authoritative status read. A monotonic ticket makes this the only
/// writer if a pre-disconnect/poll request completes later.
pub(super) fn refetch_codex_status(
    status: Signal<Option<CodexStatus>>,
    mut revision: Signal<CodexStatusRequestRevision>,
) {
    let ticket = revision.write().begin();
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(next) = crate::net::api::fetch_codex_status().await {
            let current = revision
                .try_read()
                .map(|r| r.is_current(ticket))
                .unwrap_or(false);
            if current {
                set_if_mounted(status, next);
            }
        }
    });
}

/// `*.auth_invalidated`: the background refresh loop latched needs-relogin.
/// Fail the shared status closed at once, then refetch to reconcile the rest.
pub(super) fn handle_codex_auth_invalidated(mut ctx: SseSignals) {
    let status = ctx.codex_status;
    let current = status.try_read().map(|s| s.clone()).unwrap_or(None);
    let closed = status_after_auth_invalidation(current);
    if closed.is_some() {
        set_if_mounted(status, closed);
        ctx.toasts.write().push(
            ToastKind::Info,
            "ChatGPT sign-in expired — reconnect Codex from Settings.".to_string(),
        );
    }
    refetch_codex_status(status, ctx.codex_status_revision);
}

/// `models.updated` fires when the server-computed `dispatchable` set may have
/// shifted; the payload's `provider` is only a hint, so re-fetch the whole list.
/// A discovery refresh also reseeds the model-context `discovered` map without
/// a settings write, so that payload is refetched too.
pub(super) fn handle_models_updated(ctx: SseSignals) {
    let SseSignals {
        mut models_registry,
        model_context,
        ..
    } = ctx;
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(models) = crate::net::api::fetch_models().await {
            if let Ok(mut st) = models_registry.try_write() {
                st.models = models;
                st.loaded = true;
            }
        }
    });
    refetch_model_context(model_context);
}

#[cfg(test)]
mod trigger_tests {
    use super::*;

    #[test]
    fn webhook_and_schedule_fires_invalidate_embeds_beyond_the_delivery_target() {
        let mut state = IntegrationsState::default();
        for (kind, id, expected) in [
            ("webhook", "hook", 1),
            ("schedule", "timer", 2),
            ("watcher", "poll", 2),
        ] {
            handle_trigger_fired(&mut state, "delivery-fork", kind, Some(id));
            assert_eq!(state.embeds.revision, expected, "{kind}");
        }
        assert_eq!(state.invalidations["delivery-fork"], 3);
        assert!(!state.embeds.row_is_current("hook", "viewer", 0));
        assert!(!state.embeds.row_is_current("timer", "viewer", 0));
        assert!(state.embeds.row_is_current("poll", "viewer", 0));
        assert!(state.embeds.row_is_current("mcp", "viewer", 0));
    }
}

#[cfg(test)]
mod integration_detached_tests {
    use super::*;

    fn summary(id: &str) -> IntegrationSummary {
        IntegrationSummary {
            id: id.to_string(),
            agent_id: "creator".to_string(),
            kind: IntegrationKind::Webhook,
            name: id.to_string(),
            scope: IntegrationScope::Shared,
            created_by: None,
            created_by_agent: Some("creator".to_string()),
            created_at: 0,
            status: "ready".to_string(),
            next_run_at: None,
            enabled: None,
        }
    }

    #[test]
    fn detach_only_removes_the_target_membership_and_invalidates_that_agent() {
        let mut state = IntegrationsState::default();
        state.put_summaries(
            "target".to_string(),
            vec![summary("shared"), summary("keep")],
        );
        state.put_summaries("other".to_string(), vec![summary("shared")]);
        state.put_detail(Integration {
            id: "shared".to_string(),
            agent_id: "creator".to_string(),
            kind: IntegrationKind::Webhook,
            name: "shared".to_string(),
            scope: IntegrationScope::Shared,
            created_by: None,
            created_by_agent: Some("creator".to_string()),
            created_at: 0,
            config: IntegrationConfig::Webhook(WebhookConfig {
                context_prefix: None,
                url: "https://example.invalid/webhook".to_string(),
                last_received_at: None,
            }),
            next_fire_at: None,
            last_fire_at: None,
        });
        state.invalidations.insert("target".to_string(), 4);
        state.invalidations.insert("other".to_string(), 9);
        let before = state.clone();

        apply_integration_detached(&mut state, "shared", "target");

        assert_eq!(state.summaries["target"], vec![summary("keep")]);
        assert_eq!(state.summaries["other"], before.summaries["other"]);
        assert_eq!(
            state.details, before.details,
            "shared definition is retained"
        );
        let mut expected_invalidations = before.invalidations;
        expected_invalidations.insert("target".to_string(), 5);
        assert_eq!(state.invalidations, expected_invalidations);
    }

    #[test]
    fn detach_before_a_summary_load_still_invalidates_without_seeding_a_cache() {
        let mut state = IntegrationsState::default();
        state.put_summaries("other".to_string(), vec![summary("shared")]);
        let before = state.clone();

        apply_integration_detached(&mut state, "shared", "not-loaded");
        apply_integration_detached(&mut state, "shared", "not-loaded");

        assert_eq!(state.summaries, before.summaries);
        assert_eq!(state.details, before.details);
        assert_eq!(state.invalidations.len(), 1);
        assert_eq!(state.invalidations["not-loaded"], 2);
    }
}

#[cfg(test)]
mod tier_heal_notice_tests {
    use super::*;

    fn notice(fields: serde_json::Value) -> Option<String> {
        let mut event = serde_json::json!({"type": "settings_tier_models_updated",
            "tier": "normal", "model": "glm-5", "set_by_user_id": "system"});
        let fields = fields.as_object().unwrap().clone();
        event.as_object_mut().unwrap().extend(fields);
        tier_heal_notice(&serde_json::from_value(event).unwrap())
    }

    #[test]
    fn a_heal_names_the_provider_and_the_key_that_replaces_a_sign_in() {
        for (fields, expected) in [
            (
                serde_json::json!({}),
                "normal tier auto-switched to glm-5 — its previous model can no longer dispatch",
            ),
            (
                serde_json::json!({"provider_name": "OpenAI"}),
                "normal tier auto-switched to glm-5 on OpenAI \
                 — its previous model can no longer dispatch",
            ),
            (
                serde_json::json!({"provider_name": "OpenAI", "from_sign_in": true}),
                "normal tier auto-switched to glm-5 on OpenAI \
                 — it now bills your OpenAI API key, not your ChatGPT sign-in",
            ),
            (
                serde_json::json!({"from_sign_in": true}),
                "normal tier auto-switched to glm-5 \
                 — it now bills an API key, not your ChatGPT sign-in",
            ),
        ] {
            assert_eq!(notice(fields).as_deref(), Some(expected));
        }
    }

    #[test]
    fn a_user_change_or_a_payload_without_a_model_is_silent() {
        // Direct POST/DELETE echoes carry the acting user's id, never "system".
        for silent in [
            serde_json::json!({"set_by_user_id": "u1"}),
            serde_json::json!({"set_by_user_id": ""}),
            serde_json::json!({"model": null}),
        ] {
            assert_eq!(notice(silent), None);
        }
    }
}

fn authorization_toast(name: &str, inline: bool) -> Option<String> {
    (!inline).then(|| {
        format!(
            "“{name}” needs you to sign in. Open it from its agent card or Settings → \
         Integrations and click Authorize."
        )
    })
}

pub(super) fn handle_integration_authorization_required(
    ctx: SseSignals,
    id: String,
    agent_id: String,
    integration_name: String,
    inline: bool,
) {
    let SseSignals {
        mut integrations,
        mut toasts,
        ..
    } = ctx;
    {
        let mut s = integrations.write();
        s.details.remove(&id);
        s.invalidate_agent(&agent_id);
        s.embeds.invalidate(Some(&id), None);
    }
    if let Some(message) = authorization_toast(&integration_name, inline) {
        toasts.write().push(ToastKind::Info, message);
    }
}

#[cfg(test)]
mod authorization_tests {
    use super::*;

    #[test]
    fn authoritative_inline_authorization_outcomes_do_not_also_toast() {
        let event: SseEvent = serde_json::from_str(
            r#"{"type":"integration_authorization_required","id":"i1","agent_id":"a1","integration_name":"linear","inline":true}"#,
        ).unwrap();
        let SseEvent::IntegrationAuthorizationRequired {
            integration_name,
            inline,
            ..
        } = event
        else {
            panic!("expected the authorization event");
        };
        assert_eq!(authorization_toast(&integration_name, inline), None);
    }

    #[test]
    fn the_authorization_event_parses_and_names_the_integration() {
        let event: SseEvent = serde_json::from_str(
            r#"{"type":"integration_authorization_required","id":"i1","agent_id":"a1","integration_name":"linear"}"#,
        )
        .unwrap();
        assert!(matches!(
            event,
            SseEvent::IntegrationAuthorizationRequired { ref integration_name, inline: false, .. }
                if integration_name == "linear"
        ));
        let toast = authorization_toast("linear", false).unwrap();
        assert!(
            toast.contains("linear") && toast.contains("Authorize"),
            "{toast}"
        );
    }
}
