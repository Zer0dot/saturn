use dioxus::prelude::*;
use std::collections::BTreeMap;

use crate::models::{HostGrantEntry, HostGrantsRevision, ToastKind, ToastState};
use crate::net::api;

/// Which agents can reach hosts on the user's private network. Grants are
/// minted only by approving an agent's `request_private_host` ask; this is the
/// audit and retire surface. Revoking takes effect on the agent's next
/// request — the runtime reads grants per request, with no cache.
#[component]
pub fn HostGrantsSection() -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let sse_rev = use_context::<Signal<HostGrantsRevision>>();
    let mut reload = use_signal(|| 0u32);
    let mut revoking = use_signal(|| Option::<(String, String)>::None);

    let grants = use_resource(move || async move {
        // Re-runs on our own revoke and on any `host_grant.*` event, so an
        // approval landing while this panel is open shows up.
        let _ = reload();
        let _ = sse_rev.read().0;
        api::fetch_host_grants().await
    });

    let rows: Vec<HostGrantEntry> = match &*grants.read_unchecked() {
        Some(Ok(v)) => v.clone(),
        _ => Vec::new(),
    };
    let loading = grants.read_unchecked().is_none();
    let failed = matches!(&*grants.read_unchecked(), Some(Err(_)));

    // Group by host so the reader sees one entry per network resource, with
    // every agent that can reach it underneath.
    let mut by_host: BTreeMap<String, Vec<HostGrantEntry>> = BTreeMap::new();
    for row in rows {
        by_host.entry(row.host.clone()).or_default().push(row);
    }

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Network access"
            }
            if loading {
                p { class: "text-[11px] text-mute", "Loading…" }
            } else if failed {
                p { class: "text-[11px] text-rose-400", "Could not load network access." }
            } else if by_host.is_empty() {
                p {
                    class: "text-[11px] text-mute leading-relaxed",
                    "No agent can reach private hosts. Agents ask for access when they need it, \
                     and it appears here once you approve."
                }
            } else {
                p {
                    class: "text-[11px] text-mute leading-relaxed",
                    "Agents you approved to reach hosts on your private network."
                }
                div {
                    class: "flex flex-col gap-3",
                    for (host, entries) in by_host {
                        HostGroup {
                            key: "{host}",
                            host: host.clone(),
                            entries: entries.clone(),
                            busy: revoking(),
                            on_revoke: move |(agent_id, agent_title): (String, String)| {
                                let host = host.clone();
                                revoking.set(Some((agent_id.clone(), host.clone())));
                                spawn(async move {
                                    let res = api::revoke_host_grant(&agent_id, &host).await;
                                    match res {
                                        Ok(()) => {
                                            toasts.write().push(
                                                ToastKind::Success,
                                                format!("{agent_title} can no longer reach {host}"),
                                            );
                                            reload += 1;
                                        }
                                        Err(e) => {
                                            toasts
                                                .write()
                                                .push(ToastKind::Error, format!("Revoke failed: {e}"));
                                        }
                                    }
                                    // Storage may be gone if the modal closed mid-request.
                                    if let Ok(mut b) = revoking.try_write() {
                                        *b = None;
                                    }
                                });
                            },
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn HostGroup(
    host: String,
    entries: Vec<HostGrantEntry>,
    busy: Option<(String, String)>,
    on_revoke: EventHandler<(String, String)>,
) -> Element {
    // One host resolves to the same addresses for every agent that holds it.
    let addrs = {
        let mut a: Vec<&str> = entries.iter().map(|e| e.ip.as_str()).collect();
        a.sort_unstable();
        a.dedup();
        a.join(", ")
    };
    // Same agent can appear once per approved address; collapse to one row.
    let mut agents: Vec<(String, String, i64)> = Vec::new();
    for e in &entries {
        if !agents.iter().any(|(id, _, _)| id == &e.agent_id) {
            agents.push((e.agent_id.clone(), e.agent_title.clone(), e.granted_at));
        }
    }

    rsx! {
        div {
            class: "flex flex-col gap-1",
            div {
                class: "flex items-baseline justify-between gap-2",
                span { class: "text-xs text-cream font-mono", "{host}" }
                span { class: "text-[10px] text-mute font-mono", "{addrs}" }
            }
            for (agent_id, agent_title, granted_at) in agents {
                GrantRow {
                    key: "{agent_id}",
                    agent_id: agent_id.clone(),
                    agent_title: agent_title.clone(),
                    granted_at,
                    busy: busy
                        .as_ref()
                        .is_some_and(|(a, h)| a == &agent_id && h == &host),
                    on_revoke: move |_| on_revoke.call((agent_id.clone(), agent_title.clone())),
                }
            }
        }
    }
}

#[component]
fn GrantRow(
    agent_id: String,
    agent_title: String,
    granted_at: i64,
    busy: bool,
    on_revoke: EventHandler,
) -> Element {
    let _ = agent_id;
    rsx! {
        div {
            class: "flex items-center justify-between gap-2 pl-3",
            div {
                class: "flex items-baseline gap-2 min-w-0",
                span { class: "text-[11px] text-cream truncate", "{agent_title}" }
                span { class: "text-[10px] text-mute", "{approved_on(granted_at)}" }
            }
            button {
                class: "text-[10px] font-mono uppercase tracking-wider text-rose-400 hover:text-rose-300 disabled:opacity-50",
                disabled: busy,
                onclick: move |_| on_revoke.call(()),
                if busy { "Revoking…" } else { "Revoke" }
            }
        }
    }
}

/// `granted_at` is a Unix second; render it as a plain local date.
fn approved_on(ts: i64) -> String {
    let date = js_sys::Date::new(&((ts as f64) * 1000.0).into());
    let s = date.to_locale_date_string("default", &js_sys::Object::new());
    format!("approved {}", s.as_string().unwrap_or_default())
}
