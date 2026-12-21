//! LOADOUT tab: the agent's attached skills (read-only) above its
//! integrations. Attach/detach happens via agent tools, the skill scout, or
//! the REST surface — this panel only reflects it, live via
//! `SkillLoadoutRevision` bumps from `skill.attached`/`skill.detached`.

use dioxus::prelude::*;

use crate::components::card::integrations::IntegrationsView;
use crate::helpers::format::relative_time;
use crate::models::{AttachedSkillEntry, SkillLoadoutRevision};
use crate::net::api;

#[component]
pub fn LoadoutView(agent_id: String) -> Element {
    rsx! {
        div {
            class: "h-full flex flex-col min-h-0",
            AttachedSkillsSection { agent_id: agent_id.clone() }
            div {
                class: "flex-1 min-h-0 border-t border-gray-700/60",
                IntegrationsView { agent_id }
            }
        }
    }
}

/// Provenance chip colour: who pinned the skill (scout / self / user).
fn attached_by_color(by: &str) -> &'static str {
    match by {
        "scout" => "text-amber/80",
        "user" => "text-gold/80",
        _ => "text-mute",
    }
}

fn usage_line(s: &AttachedSkillEntry) -> String {
    match s.attachment_last_used_at {
        Some(ts) => format!("{}× · {}", s.use_count, relative_time(ts as f64)),
        None => "never used".to_string(),
    }
}

#[component]
fn AttachedSkillsSection(agent_id: String) -> Element {
    let rev = use_context::<Signal<SkillLoadoutRevision>>();

    // Component reuse on prop change: track the id in a signal the resource
    // reads, so switching agents refetches (a captured String wouldn't).
    let mut aid = use_signal(|| agent_id.clone());
    if *aid.read() != agent_id {
        aid.set(agent_id.clone());
    }

    let skills = use_resource(move || {
        let id = aid();
        let _rev = rev();
        async move { api::fetch_agent_skills(&id).await }
    });

    let body = skills.read();
    rsx! {
        div {
            class: "shrink-0 max-h-[45%] overflow-y-auto px-3 py-2 text-xs text-gray-200",
            div {
                class: "flex items-center justify-between mb-1.5 px-1",
                span {
                    class: "font-mono text-[10px] font-bold text-mute",
                    style: "letter-spacing: 0.18em;",
                    "SKILLS"
                }
            }
            match &*body {
                None => rsx! {
                    div { class: "py-2 text-center text-gray-500", "Loading skills…" }
                },
                Some(Err(e)) => rsx! {
                    div { class: "py-2 px-1 text-red-400", "Failed to load skills: {e}" }
                },
                Some(Ok(list)) if list.is_empty() => rsx! {
                    div {
                        class: "py-2 px-1 text-gray-500",
                        "No skills attached — the skill scout curates this loadout as the agent works."
                    }
                },
                Some(Ok(list)) => rsx! {
                    for s in list.iter() {
                        div {
                            key: "{s.name}",
                            class: "flex items-start justify-between gap-2 px-1 py-1.5 border-b border-gray-800/80 last:border-b-0",
                            div {
                                class: "min-w-0",
                                div { class: "font-mono text-cream truncate", "{s.name}" }
                                div { class: "text-gray-500 truncate", "{s.description}" }
                            }
                            div {
                                class: "shrink-0 flex flex-col items-end gap-0.5",
                                span {
                                    class: "text-[9px] font-mono uppercase tracking-wider {attached_by_color(&s.attached_by)}",
                                    "{s.attached_by}"
                                }
                                span { class: "text-[10px] text-gray-500", {usage_line(s)} }
                            }
                        }
                    }
                },
            }
        }
    }
}
