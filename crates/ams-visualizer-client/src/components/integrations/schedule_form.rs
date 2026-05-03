//! Schedule integration detail modal — read-only.
//!
//! AMS REST `PUT /agents/{id}/integrations/{int_id}` only accepts
//! `config_patch` for `kind=http` today. Schedule edits go through the
//! agent tools (`update_schedule` / `delete_schedule`) — see
//! `(private notes)`. The modal
//! shows the schedule's pre-filled fields with a hint to ask the agent
//! for changes. Removal still works (DELETE handles both detach and
//! hard-delete).

use dioxus::prelude::*;

use crate::components::shell::ModalBackdrop;
use crate::helpers::cron::human_readable_cron;
use crate::helpers::format::{format_local_datetime, relative_future, relative_time};
use crate::helpers::schedule::human_readable_schedule;
use crate::models::{Integration, IntegrationConfig, IntegrationsState, ScheduleConfig, ToastKind, ToastState};
use crate::net::api;

#[component]
pub fn ScheduleDetailModal(integration: Integration, on_close: EventHandler<()>) -> Element {
    let mut integrations = use_context::<Signal<IntegrationsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let cfg: ScheduleConfig = match &integration.config {
        IntegrationConfig::Schedule(c) => c.clone(),
        _ => {
            on_close.call(());
            return rsx! {};
        }
    };

    let is_oneshot = cfg.oneshot;

    let aid_remove = integration.agent_id.clone();
    let id_remove = integration.id.clone();
    let name_remove = integration.name.clone();
    let on_remove = move |_| {
        let confirmed = web_sys::window()
            .and_then(|w| {
                w.confirm_with_message(&format!(
                    "Remove schedule \u{201C}{name_remove}\u{201D}? This cannot be undone."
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
                    toasts.write().push(ToastKind::Success, "Schedule removed");
                    close.call(());
                }
                Err(e) => {
                    toasts.write().push(ToastKind::Error, format!("Remove failed: {e}"));
                }
            }
        });
    };

    let cron_str = cfg.cron.clone().unwrap_or_default();
    // Envelope-side next_fire_at is the documented shape; config-side is the
    // observed shape. Prefer envelope, fall back to config — either populates
    // the local-timezone renderer.
    let next_fire_at = integration.next_fire_at.or(cfg.next_fire_at);
    let last_fire_at = integration.last_fire_at.or(cfg.last_fire_at);
    let cron_human = if is_oneshot {
        None
    } else {
        human_readable_cron(&cron_str, next_fire_at)
    };

    rsx! {
        ModalBackdrop {
            on_close: move |_| on_close.call(()),
            backdrop_class: None,
            div {
                class: "bg-gray-900 border border-gray-700 rounded-lg shadow-xl w-[480px] max-h-[80vh] overflow-y-auto",
                onclick: move |evt| evt.stop_propagation(),

                div {
                    class: "flex items-center justify-between px-4 py-3 border-b border-gray-800",
                    div {
                        class: "flex items-center gap-2",
                        span {
                            class: "px-1.5 py-0.5 rounded text-[10px] uppercase bg-purple-900/40 text-purple-300",
                            if is_oneshot { "one-shot" } else { "recurring" }
                        }
                        div { class: "text-sm font-medium text-gray-100", "{integration.name}" }
                    }
                    button {
                        class: "text-gray-500 hover:text-gray-300 text-lg leading-none",
                        onclick: move |_| on_close.call(()),
                        "\u{00D7}"
                    }
                }

                div {
                    class: "px-4 py-3 space-y-3 text-xs text-gray-300",

                    // Friendly one-line headline first; raw cron/fire_at follow as
                    // small monospace lines for power users.
                    div {
                        class: "text-sm text-gray-100",
                        "{human_readable_schedule(&integration)}"
                    }

                    if !is_oneshot {
                        ScheduleField { label: "Schedule".to_string(),
                            div {
                                class: "text-gray-100",
                                if let Some(human) = cron_human.clone() {
                                    "{human}"
                                } else {
                                    span { class: "text-gray-400 italic", "Cron: {cron_str}" }
                                }
                            }
                            if cron_human.is_some() {
                                div { class: "text-[10px] text-gray-500 font-mono mt-0.5", "{cron_str}" }
                            }
                        }
                    }

                    if let Some(fire_at) = next_fire_at {
                        ScheduleField { label: "Next fire".to_string(),
                            div { class: "text-gray-100", "{format_local_datetime(fire_at as f64)}" }
                            div { class: "text-[10px] text-gray-500", "{relative_future(fire_at as f64)}" }
                        }
                    }

                    if let Some(last) = last_fire_at {
                        ScheduleField { label: "Last fire".to_string(),
                            div { class: "text-gray-400", "{relative_time(last as f64)}" }
                        }
                    }

                    ScheduleField { label: "Message".to_string(),
                        div {
                            class: "px-2 py-1.5 bg-gray-950 border border-gray-800 rounded text-gray-200 whitespace-pre-wrap break-words font-mono text-[11px]",
                            "{cfg.message}"
                        }
                    }

                    if !is_oneshot {
                        ScheduleField { label: "Status".to_string(),
                            if cfg.enabled.unwrap_or(true) {
                                span { class: "text-emerald-400", "active" }
                            } else {
                                span { class: "text-gray-500", "paused" }
                            }
                        }
                    }
                }

                div {
                    class: "px-4 py-2 border-t border-gray-800 bg-gray-950/50",
                    div {
                        class: "text-[10px] text-gray-500 leading-relaxed",
                        "To change this schedule, ask the agent — for example: \u{201C}Update this to fire daily at 10am instead.\u{201D} Direct edit isn't wired yet."
                    }
                }

                div {
                    class: "flex items-center justify-end gap-2 px-4 py-3 border-t border-gray-800",
                    button {
                        class: "text-[11px] px-3 py-1 text-gray-400 hover:text-gray-200",
                        onclick: move |_| on_close.call(()),
                        "Close"
                    }
                    button {
                        class: "text-[11px] px-3 py-1 bg-red-600 hover:bg-red-500 text-white rounded",
                        onclick: on_remove,
                        "Remove"
                    }
                }
            }
        }
    }
}

#[component]
fn ScheduleField(label: String, children: Element) -> Element {
    rsx! {
        div {
            div {
                class: "text-[10px] uppercase tracking-wider text-gray-500 font-semibold mb-0.5",
                "{label}"
            }
            {children}
        }
    }
}
