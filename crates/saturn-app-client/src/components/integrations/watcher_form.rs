//! Watcher integration detail modal — read-only.
//!
//! `update_watcher` / `delete_watcher` agent tools own the lifecycle. Saturn
//! REST PUT only accepts `kind=http` config_patch. Removal still works
//! (DELETE handles both detach and hard-delete).

use dioxus::prelude::*;

use crate::components::integrations::{DetailField, DetailModal};
use crate::helpers::format::{relative_time, truncate_text};
use crate::helpers::watcher::humanize_interval;
use crate::models::{
    Integration, IntegrationConfig, IntegrationsState, ToastKind, ToastState, WatcherConfig,
};
use crate::net::api;

#[component]
pub fn WatcherDetailModal(integration: Integration, on_close: EventHandler<()>) -> Element {
    let mut integrations = use_context::<Signal<IntegrationsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let cfg: WatcherConfig = match &integration.config {
        IntegrationConfig::Watcher(c) => c.clone(),
        _ => {
            on_close.call(());
            return rsx! {};
        }
    };

    let aid_remove = integration.agent_id.clone();
    let id_remove = integration.id.clone();
    let name_remove = integration.name.clone();
    let on_remove = move |_| {
        let confirmed = web_sys::window()
            .and_then(|w| {
                w.confirm_with_message(&format!(
                    "Remove watcher \u{201C}{name_remove}\u{201D}? This cannot be undone."
                ))
                .ok()
            })
            .unwrap_or(false);
        if !confirmed {
            return;
        }
        let aid = aid_remove.clone();
        let id = id_remove.clone();
        let close = on_close;
        wasm_bindgen_futures::spawn_local(async move {
            match api::delete_integration(&aid, &id).await {
                Ok(()) => {
                    let mut s = integrations.write();
                    s.forget(&id);
                    s.invalidate_agent(&aid);
                    drop(s);
                    toasts.write().push(ToastKind::Success, "Watcher removed");
                    close.call(());
                }
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Remove failed: {e}"));
                }
            }
        });
    };

    // Status badge — derived from enabled + consecutive_errors. Mirrors the
    // wire-side derivation rule: idle (never polled) / enabled / errors / disabled.
    let (badge_text, badge_class) = if !cfg.enabled {
        ("paused", "bg-gray-800 text-gray-400")
    } else if cfg.consecutive_errors > 0 {
        ("errors", "bg-amber-900/40 text-amber-300")
    } else if cfg.last_polled_at.is_none() {
        ("idle", "bg-gray-800 text-gray-300")
    } else {
        ("enabled", "bg-emerald-900/40 text-emerald-300")
    };

    let cadence = humanize_interval(cfg.interval_seconds);
    let cadence_line = if cfg.timeout_seconds > 0 {
        format!("{cadence}, {}s timeout", cfg.timeout_seconds)
    } else {
        cadence
    };

    rsx! {
        DetailModal {
            title: integration.name.clone(),
            badge_text: badge_text.to_string(),
            badge_class: badge_class.to_string(),
            header_truncate: true,
            on_close: move |_| on_close.call(()),
            on_remove: on_remove,

            div {
                class: "px-4 py-3 space-y-3 text-xs text-gray-300",

                DetailField { label: "Cadence".to_string(),
                    div { class: "text-gray-100", "{cadence_line}" }
                }

                if let Some(last_poll) = cfg.last_polled_at {
                    DetailField { label: "Last poll".to_string(),
                        div { class: "text-gray-400", "{relative_time(last_poll as f64)}" }
                    }
                }

                if let Some(last_fire) = integration.last_fire_at {
                    DetailField { label: "Last fire".to_string(),
                        div { class: "text-gray-400", "{relative_time(last_fire as f64)}" }
                    }
                }

                if cfg.consecutive_errors > 0 {
                    DetailField { label: "Consecutive errors".to_string(),
                        span { class: "text-amber-300", "{cfg.consecutive_errors}" }
                    }
                }

                if !cfg.last_errors.is_empty() {
                    DetailField { label: format!("Recent errors ({})", cfg.last_errors.len()),
                        div {
                            class: "px-2 py-1.5 bg-red-900/10 border border-red-900/30 rounded space-y-1 max-h-32 overflow-y-auto",
                            for err in cfg.last_errors.iter() {
                                div {
                                    title: "{err}",
                                    class: "font-mono text-[10px] text-red-300/90 break-words",
                                    "{truncate_text(err, 120)}"
                                }
                            }
                        }
                    }
                }

                DetailField { label: "Poll command".to_string(),
                    pre {
                        class: "px-2 py-1.5 bg-gray-950 border border-gray-800 rounded text-gray-200 whitespace-pre-wrap break-words font-mono text-[11px] max-h-40 overflow-y-auto",
                        "{cfg.poll_command}"
                    }
                }

                DetailField { label: "On-fire message".to_string(),
                    pre {
                        class: "px-2 py-1.5 bg-gray-950 border border-gray-800 rounded text-gray-200 whitespace-pre-wrap break-words font-mono text-[11px] max-h-32 overflow-y-auto",
                        "{cfg.on_fire_message}"
                    }
                }

                if let Some(desc) = cfg.description.as_ref().filter(|d| !d.is_empty()) {
                    DetailField { label: "Description".to_string(),
                        div { class: "text-gray-300", "{desc}" }
                    }
                }

                if !cfg.credential_refs.is_empty() {
                    DetailField { label: "Credentials".to_string(),
                        div {
                            class: "space-y-0.5",
                            for cred in cfg.credential_refs.iter() {
                                div {
                                    class: "flex items-center gap-2 font-mono text-[10px]",
                                    span { class: "text-gray-200", "{cred.name}" }
                                    span { class: "text-gray-600", "\u{2190}" }
                                    span { class: "text-gray-500", "{cred.source_credential_name}" }
                                }
                            }
                        }
                    }
                }
            }

            div {
                class: "px-4 py-2 border-t border-gray-800 bg-gray-950/50",
                div {
                    class: "text-[10px] text-gray-500 leading-relaxed",
                    "To change this watcher, ask the agent — for example: \u{201C}Update the poll interval to 60s.\u{201D} Direct edit isn't wired yet."
                }
            }
        }
    }
}
