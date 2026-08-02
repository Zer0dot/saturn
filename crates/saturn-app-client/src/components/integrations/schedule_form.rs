//! Schedule integration detail modal — read-only.
//!
//! PUT config_patch only supports `kind=http`; schedule edits go through
//! the agent tools (`update_schedule` / `delete_schedule`) — the modal just
//! shows fields with a hint to ask the agent. Removal still works via DELETE.

use dioxus::prelude::*;

use crate::components::integrations::{DetailField, DetailModal};
use crate::helpers::cron::human_readable_cron;
use crate::helpers::format::{format_local_datetime, relative_future, relative_time};
use crate::helpers::schedule::human_readable_schedule;
use crate::models::{Integration, IntegrationConfig, ScheduleConfig};

#[component]
pub fn ScheduleDetailModal(integration: Integration, on_close: EventHandler<()>) -> Element {
    let cfg: ScheduleConfig = match &integration.config {
        IntegrationConfig::Schedule(c) => c.clone(),
        _ => {
            on_close.call(());
            return rsx! {};
        }
    };

    let is_oneshot = cfg.oneshot;

    let cron_str = cfg.cron.clone().unwrap_or_default();
    // Envelope next_fire_at is the documented shape, config's is observed in
    // practice; prefer envelope, fall back to config.
    let next_fire_at = integration.next_fire_at.or(cfg.next_fire_at);
    let last_fire_at = integration.last_fire_at.or(cfg.last_fire_at);
    let cron_human = if is_oneshot {
        None
    } else {
        human_readable_cron(&cron_str, next_fire_at)
    };

    rsx! {
        DetailModal {
            title: integration.name.clone(),
            badge_text: if is_oneshot { "one-shot".to_string() } else { "recurring".to_string() },
            badge_class: "bg-purple-900/40 text-purple-300".to_string(),
            header_truncate: false,
            agent_id: integration.agent_id.clone(),
            integration_id: integration.id.clone(),
            remove_noun: "schedule".to_string(),
            removed_toast: "Schedule removed".to_string(),
            on_close: move |_| on_close.call(()),

            div {
                class: "px-4 py-3 space-y-3 text-xs text-gray-300",

                div {
                    class: "text-sm text-gray-100",
                    "{human_readable_schedule(&integration)}"
                }

                if !is_oneshot {
                    DetailField { label: "Schedule".to_string(),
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
                    DetailField { label: "Next fire".to_string(),
                        div { class: "text-gray-100", "{format_local_datetime(fire_at as f64)}" }
                        div { class: "text-[10px] text-gray-500", "{relative_future(fire_at as f64)}" }
                    }
                }

                if let Some(last) = last_fire_at {
                    DetailField { label: "Last fire".to_string(),
                        div { class: "text-gray-400", "{relative_time(last as f64)}" }
                    }
                }

                DetailField { label: "Message".to_string(),
                    div {
                        class: "px-2 py-1.5 bg-gray-950 border border-gray-800 rounded text-gray-200 whitespace-pre-wrap break-words font-mono text-[11px]",
                        "{cfg.message}"
                    }
                }

                if !is_oneshot {
                    DetailField { label: "Status".to_string(),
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
        }
    }
}
