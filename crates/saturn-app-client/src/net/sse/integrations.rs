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

pub(super) fn handle_tier_models_updated(ctx: SseSignals, _tier: String, _model: Option<String>) {
    // Never trust the SSE payload's `model` field — it has been observed to
    // diverge from what Saturn actually persists. Refetch GET instead.
    //
    // Suppress the refetch entirely when a local POST is in flight: the
    // POST-success refetch is canonical, and a parallel SSE refetch can
    // overtake it and write a stale read-path response, silently reverting
    // the user's selection. The re-check after `.await` covers the case
    // where the user starts a new POST between the gate and the fetch.
    let SseSignals {
        mut tier_models, ..
    } = ctx;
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
    // Same gating as `handle_default_tier_updated` — refetch is canonical,
    // suppressed while a local POST is in flight.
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

/// `models.updated` fires alongside `provider_key.updated` whenever the
/// server-computed `dispatchable` set may have shifted. The payload's
/// `provider` field is just a hint — we re-fetch the whole list rather than
/// patching one entry, since the cost is small (one GET, <2KB) and the
/// invalidation is rare. Could be made surgical if it becomes a hot path.
pub(super) fn handle_models_updated(ctx: SseSignals) {
    let SseSignals {
        mut models_registry,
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
}
