use dioxus::prelude::*;

use crate::models::*;

use super::SseSignals;

pub(super) fn handle_integration_created(ctx: SseSignals, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    integrations.write().invalidate_agent(&agent_id);
}

pub(super) fn handle_integration_updated(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    let mut s = integrations.write();
    s.details.remove(&id);
    s.invalidate_agent(&agent_id);
}

pub(super) fn handle_integration_deleted(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    let mut s = integrations.write();
    s.forget(&id);
    s.invalidate_agent(&agent_id);
}

pub(super) fn handle_trigger_fired(ctx: SseSignals, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    integrations.write().invalidate_agent(&agent_id);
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

pub(super) fn handle_tier_models_updated(
    ctx: SseSignals,
    tier: String,
    model: Option<String>,
    set_by_user_id: String,
) {
    // Payload's `model` may be stale; always refetch. Skip if a POST already
    // has a refetch pending, and recheck after `.await` for started races.
    let SseSignals {
        mut tier_models,
        mut toasts,
        ..
    } = ctx;
    // Surface heal re-points: a system-attributed change is never an echo of
    // this client's own settings POST, so the toast can't self-notify.
    if let Some(msg) = tier_heal_notice(&tier, model.as_deref(), &set_by_user_id) {
        toasts.write().push(crate::models::ToastKind::Info, msg);
    }
    if tier_models.read().tier_models_pending > 0 {
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(fresh) = crate::net::api::fetch_tier_models().await {
            if let Ok(mut st) = tier_models.try_write() {
                if st.tier_models_pending == 0 {
                    st.tiers = fresh;
                }
            }
        }
    });
}

pub(super) fn handle_default_tier_updated(ctx: SseSignals, _tier: String) {
    // Same gating as `handle_tier_models_updated`.
    let SseSignals {
        mut tier_models, ..
    } = ctx;
    if tier_models.read().default_tier_pending > 0 {
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(fresh) = crate::net::api::fetch_default_tier().await {
            if let Ok(mut st) = tier_models.try_write() {
                if st.default_tier_pending == 0 {
                    st.default_tier = fresh;
                }
            }
        }
    });
}

pub(super) fn handle_reasoning_effort_updated(ctx: SseSignals, _value: String) {
    // Same gating as `handle_tier_models_updated`.
    let SseSignals {
        mut tier_models, ..
    } = ctx;
    if tier_models.read().default_reasoning_effort_pending > 0 {
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(fresh) = crate::net::api::fetch_default_reasoning_effort().await {
            if let Ok(mut st) = tier_models.try_write() {
                if st.default_reasoning_effort_pending == 0 {
                    st.default_reasoning_effort = fresh;
                }
            }
        }
    });
}

/// Refetch `GET /settings/model-context`; gated like `handle_tier_models_updated`.
fn refetch_model_context(mut model_context: Signal<ModelContextState>) {
    if model_context.read().pending > 0 {
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(fresh) = crate::net::api::fetch_model_context().await {
            if let Ok(mut st) = model_context.try_write() {
                apply_model_context_refetch(&mut st, fresh);
            }
        }
    });
}

pub(super) fn handle_model_context_updated(ctx: SseSignals) {
    let SseSignals { model_context, .. } = ctx;
    refetch_model_context(model_context);
}

/// Payload carries `selected` but not post-delete config-fallback state, so
/// the GET is authoritative. Skip while a local mutation's refetch is pending.
pub(super) fn handle_web_search_updated(ctx: SseSignals) {
    let SseSignals { mut web_search, .. } = ctx;
    if web_search.read().pending > 0 {
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(fresh) = crate::net::api::fetch_web_search().await {
            if let Ok(mut st) = web_search.try_write() {
                st.status = fresh;
                st.loaded = true;
            }
        }
    });
}

/// Toast copy for a tier-heal re-point. `None` for user-attributed changes
/// (the settings UI already reflects those) or a model-less payload.
fn tier_heal_notice(tier: &str, model: Option<&str>, set_by_user_id: &str) -> Option<String> {
    if set_by_user_id != "system" {
        return None;
    }
    let model = model?;
    Some(format!(
        "{tier} tier auto-switched to {model} — its previous model can no longer dispatch"
    ))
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
mod tier_heal_notice_tests {
    use super::tier_heal_notice;

    #[test]
    fn system_repoint_toasts_with_tier_and_model() {
        let msg = tier_heal_notice("normal", Some("openai::glm-5"), "system").unwrap();
        assert!(msg.contains("normal"));
        assert!(msg.contains("openai::glm-5"));
    }

    #[test]
    fn user_attributed_change_is_silent() {
        // Direct POST/DELETE echoes carry the acting user's id, never "system".
        assert_eq!(tier_heal_notice("cheap", Some("kimi"), "u1"), None);
        assert_eq!(tier_heal_notice("cheap", Some("kimi"), ""), None);
    }

    #[test]
    fn model_less_payload_is_silent() {
        assert_eq!(tier_heal_notice("cheap", None, "system"), None);
    }
}
