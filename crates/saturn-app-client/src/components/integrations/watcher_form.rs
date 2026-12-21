//! Watcher integration detail modal.
//!
//! `update_watcher`/`delete_watcher` agent tools own the lifecycle; REST PUT
//! only accepts `kind=http` config_patch. Removal still works via DELETE.

use dioxus::prelude::*;

use super::{slack::SlackPairing, DetailField, DetailModal};
use crate::helpers::format::{relative_time, truncate_text};
use crate::helpers::watcher::humanize_interval;
use crate::models::{Integration, IntegrationConfig, WatcherConfig};

#[component]
pub fn WatcherDetailModal(integration: Integration, on_close: EventHandler<()>) -> Element {
    let cfg: WatcherConfig = match &integration.config {
        IntegrationConfig::Watcher(c) => c.clone(),
        _ => {
            on_close.call(());
            return rsx! {};
        }
    };

    // Mirrors wire-side status derivation: paused > errors > idle > enabled.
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
            badge_text,
            badge_class,
            header_truncate: true,
            agent_id: integration.agent_id.clone(),
            integration_id: integration.id.clone(),
            noun: "watcher",
            removed_toast: "Watcher removed",
            hint: "To change this watcher, ask the agent — for example: \u{201C}Update the poll interval to 60s.\u{201D} Direct edit isn't wired yet.",
            on_close: move |_| on_close.call(()),

            div {
                class: "px-4 py-3 space-y-3 text-xs text-gray-300",

                if cfg.common_install.as_ref().is_some_and(|install| install.slug == "slack") {
                    DetailField { label: "Slack pairing",
                        SlackPairing {
                            key: "{integration.agent_id}:{integration.id}",
                            agent_id: integration.agent_id.clone(),
                            integration_id: integration.id.clone(),
                        }
                    }
                }

                DetailField { label: "Cadence",
                    div { class: "text-gray-100", "{cadence_line}" }
                }

                if let Some(last_poll) = cfg.last_polled_at {
                    DetailField { label: "Last poll",
                        div { class: "text-gray-400", "{relative_time(last_poll as f64)}" }
                    }
                }

                if let Some(last_fire) = integration.last_fire_at {
                    DetailField { label: "Last fire",
                        div { class: "text-gray-400", "{relative_time(last_fire as f64)}" }
                    }
                }

                if cfg.consecutive_errors > 0 {
                    DetailField { label: "Consecutive errors",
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

                DetailField { label: "Poll command",
                    pre {
                        class: "px-2 py-1.5 bg-gray-950 border border-gray-800 rounded text-gray-200 whitespace-pre-wrap break-words font-mono text-[11px] max-h-40 overflow-y-auto",
                        "{cfg.poll_command}"
                    }
                }

                DetailField { label: "On-fire message",
                    pre {
                        class: "px-2 py-1.5 bg-gray-950 border border-gray-800 rounded text-gray-200 whitespace-pre-wrap break-words font-mono text-[11px] max-h-32 overflow-y-auto",
                        "{cfg.on_fire_message}"
                    }
                }

                if let Some(desc) = cfg.description.as_ref().filter(|d| !d.is_empty()) {
                    DetailField { label: "Description",
                        div { class: "text-gray-300", "{desc}" }
                    }
                }

                if !cfg.credential_refs.is_empty() {
                    DetailField { label: "Credentials",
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{IntegrationsState, ToastState};
    use serde_json::json;

    fn render(config: serde_json::Value) -> String {
        let detail: Integration = serde_json::from_value(json!({
            "id": "watcher", "agent_id": "agent", "kind": "watcher", "name": "slack-watcher",
            "scope": "self_only", "created_at": 0, "config": config
        }))
        .unwrap();
        let mut dom = VirtualDom::new_with_props(
            |integration: Integration| {
                use_context_provider(|| Signal::new(IntegrationsState::default()));
                use_context_provider(|| Signal::new(ToastState::default()));
                rsx! { WatcherDetailModal { integration, on_close: |_| {} } }
            },
            detail,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn slack_pairing_uses_install_metadata_not_the_watcher_name() {
        let button = "Generate pairing code";
        assert!(
            render(json!({"kind":"watcher", "common_install":{"slug":"slack"}})).contains(button)
        );
        assert!(
            !render(json!({"kind":"watcher", "common_install":{"slug":"discord"}}))
                .contains(button)
        );
        assert!(!render(json!({"kind":"watcher"})).contains(button));
    }

    #[test]
    fn detail_footer_hint_sits_between_the_body_and_the_actions() {
        let html = render(json!({"kind":"watcher"}));
        let at = |needle: &str| html.find(needle).unwrap_or_else(|| panic!("{needle}"));
        let hint = at("To change this watcher, ask the agent");
        assert!(at("On-fire message") < hint);
        assert!(hint < at(">Remove<"));
        assert!(html.contains("shrink-0 px-1.5 py-0.5 rounded text-[10px] uppercase"));
    }
}
