use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::errors::report_api_error;
use crate::models::{
    AgentStatus, DraftsState, GraphState, NodePositions, ToastKind, ToastState, UiState,
};
use crate::net::api;

#[component]
pub fn CardHeader(
    title: String,
    status: AgentStatus,
    agent_id: String,
    compacting: bool,
    interrupted: bool,
    is_ephemeral: bool,
) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let mut positions = use_context::<Signal<NodePositions>>();
    let mut ui = use_context::<Signal<UiState>>();
    let ws_socket = use_context::<Signal<Option<web_sys::WebSocket>>>();
    let mut drafts = use_context::<Signal<DraftsState>>();
    let mut workstreams = use_context::<Signal<crate::models::WorkstreamState>>();
    let mut sim = use_context::<Signal<crate::models::SimState>>();
    let mut particles = use_context::<Signal<crate::models::ParticleState>>();
    let save_signals = crate::components::card::config::SaveSignals {
        graph,
        ui,
        positions,
        ws_socket,
        drafts,
    };

    // Status pill: tinted text + faint matching border + low-opacity bg.
    let (status_text_col, status_border_col, status_bg_col) = match status {
        AgentStatus::Idle => (
            "#ede4c8",
            "rgba(237,228,200,0.30)",
            "rgba(237,228,200,0.06)",
        ),
        AgentStatus::Executing => ("#e89a3c", "rgba(232,154,60,0.40)", "rgba(232,154,60,0.10)"),
        AgentStatus::Reconnecting => ("#d4a857", "rgba(212,168,87,0.45)", "rgba(212,168,87,0.12)"),
        AgentStatus::Errored => ("#ff9a3c", "rgba(255,154,60,0.50)", "rgba(255,154,60,0.12)"),
        AgentStatus::Terminated => (
            "#7c8699",
            "rgba(124,134,153,0.30)",
            "rgba(124,134,153,0.06)",
        ),
    };
    let status_label = status.label().to_uppercase();
    let status_style = format!(
        "color: {status_text_col}; border-color: {status_border_col}; background-color: {status_bg_col};"
    );
    let status_pill_class = if matches!(status, AgentStatus::Reconnecting) {
        "px-2 py-0.5 font-mono text-[10px] font-bold border animate-pulse"
    } else {
        "px-2 py-0.5 font-mono text-[10px] font-bold border"
    };

    let mut confirming_delete = use_signal(|| false);
    let mut stopping = use_signal(|| false);
    // Id-keyed set, not bool: instance reuse must neither show agent A's
    // spinner on agent B nor re-arm any agent whose POST is still in flight.
    let mut duplicating = use_signal(std::collections::HashSet::<String>::new);
    let restoring = use_signal(|| false);
    let mut toasts = use_context::<Signal<ToastState>>();

    // Inline name-editor state — the header is the canonical name editor.
    let mut editing_name = use_signal(|| false);
    let mut draft_name = use_signal(String::new);
    let mut did_consume_focus = use_signal(|| false);
    let mut avatar_modal = use_context::<Signal<crate::models::AvatarModalState>>();
    let mut current_header_agent = use_signal(String::new);
    // Reset edit state on agent switch (Dioxus reuses component instances);
    // also covers the panel re-key on a draft's first save.
    if *current_header_agent.read() != agent_id {
        current_header_agent.set(agent_id.clone());
        editing_name.set(false);
        did_consume_focus.set(false);
        // A DELETE? armed on the previous agent must not offer YES on this one.
        confirming_delete.set(false);
    }
    // One-shot focus request: `peek` (not `read`) avoids subscribing to
    // UiState churn; the flag is set in the same write that mounts us.
    let wants_name_focus = ui.peek().focus_name_edit.as_deref() == Some(agent_id.as_str());
    if !did_consume_focus() && wants_name_focus {
        did_consume_focus.set(true);
        draft_name.set(title.clone());
        editing_name.set(true);
        if let Ok(mut u) = ui.try_write() {
            u.focus_name_edit = None;
        }
        focus_and_select(format!("header-name-{agent_id}"));
    }

    let is_terminated = matches!(status, AgentStatus::Terminated);
    // Hide Stop on errored (Retry recovers) or ephemeral (would fail its spawn callback).
    let stop_visible = !is_terminated && !is_ephemeral && !matches!(status, AgentStatus::Errored);
    let dup_busy = duplicate_busy(&duplicating.read(), &agent_id);

    let delete_id = agent_id.clone();
    let restore_id = agent_id.clone();
    let is_local = is_local_draft(&agent_id);
    // Memo: GraphState churns on every message (edge counters); only an
    // avatar change should re-render the header. Reads the agent id through
    // `current_header_agent` (not a captured String) so instance reuse on
    // agent switch recomputes. Lineage/fork inheritance renders tinted.
    let avatar_memo = use_memo(move || {
        let id = current_header_agent.read().clone();
        graph.read().avatar_for(&id)
    });
    let avatar = avatar_memo();
    let avatar_tint = match &avatar {
        Some((_, true)) => format!("filter: {};", crate::helpers::color::INHERITED_AVATAR_TINT),
        _ => String::new(),
    };
    let avatar_initial = crate::helpers::avatar_crop::initial_for(&title);
    // Drafts aren't server-backed yet; PUT rejects terminated; forks are
    // transient (display-only mirror) — none get the editor.
    let avatar_editable = !is_local && !is_terminated && !is_ephemeral;
    let avatar_modal_agent_id = agent_id.clone();
    let stop_id = agent_id.clone();
    let ask_id = agent_id.clone();
    let dup_id = agent_id.clone();
    let name_field_id = agent_id.clone();
    let name_enter_id = agent_id.clone();
    let name_blur_id = agent_id.clone();
    let name_save_id = agent_id.clone();
    let pencil_id = agent_id.clone();
    let title_for_pencil = title.clone();

    rsx! {
        div {
            class: "px-4 py-3 border-b border-gray-700",

            div {
                class: "flex items-center justify-between gap-2 mb-1.5",
                div {
                    class: "flex items-center gap-2.5 min-w-0",
                    button {
                        class: "shrink-0 w-7 h-7 rounded-full overflow-hidden border border-gold/40 bg-gold/10 flex items-center justify-center hover:border-gold transition-colors disabled:cursor-default",
                        disabled: !avatar_editable,
                        title: if avatar_editable { "Set profile picture" } else { "" },
                        onclick: move |_| {
                            if avatar_editable {
                                avatar_modal.write().agent_id =
                                    Some(avatar_modal_agent_id.clone());
                            }
                        },
                        if let Some((ref path, _)) = avatar {
                            img {
                                src: "{crate::helpers::files::upload_url(path)}",
                                class: "w-full h-full object-cover",
                                style: "{avatar_tint}",
                                draggable: "false",
                            }
                        } else {
                            span {
                                class: "font-mono text-[11px] font-bold text-gold",
                                "{avatar_initial}"
                            }
                        }
                    }
                    if editing_name() {
                        input {
                            id: "header-name-{name_field_id}",
                            class: "min-w-0 flex-1 bg-gray-800 border border-gold/60 rounded px-2 py-0.5 text-[15px] text-cream font-semibold focus:outline-none",
                            style: "letter-spacing: 0.01em;",
                            r#type: "text",
                            value: "{draft_name}",
                            placeholder: "Agent name",
                            oninput: move |evt| draft_name.set(evt.value()),
                            onkeydown: move |evt| {
                                match evt.key() {
                                    Key::Enter => {
                                        evt.prevent_default();
                                        commit_name(editing_name, draft_name, save_signals, toasts, name_enter_id.clone());
                                    }
                                    Key::Escape => {
                                        evt.prevent_default();
                                        editing_name.set(false);
                                    }
                                    _ => {}
                                }
                            },
                            onblur: move |_| {
                                commit_name(editing_name, draft_name, save_signals, toasts, name_blur_id.clone());
                            },
                        }
                        // preventDefault on mousedown keeps focus so onblur can't fire
                        // first and remove this button mid-click.
                        button {
                            class: "shrink-0 font-mono text-[10px] font-bold px-2 py-1 border border-gold/50 text-gold hover:bg-gold/10 transition-colors",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
                            title: "Save name",
                            onmousedown: move |evt| evt.prevent_default(),
                            onclick: move |_| {
                                commit_name(editing_name, draft_name, save_signals, toasts, name_save_id.clone());
                            },
                            "SAVE"
                        }
                    } else {
                        h3 {
                            class: "text-[15px] text-cream font-semibold truncate",
                            style: "letter-spacing: 0.01em;",
                            "{title}"
                        }
                        button {
                            class: "shrink-0 text-mute hover:text-gold transition-colors",
                            title: "Rename agent",
                            onclick: move |_| {
                                draft_name.set(title_for_pencil.clone());
                                editing_name.set(true);
                                focus_and_select(format!("header-name-{pencil_id}"));
                            },
                            svg {
                                class: "w-3 h-3",
                                view_box: "0 0 20 20",
                                fill: "currentColor",
                                path { d: "M13.586 3.586a2 2 0 112.828 2.828l-8.5 8.5a1 1 0 01-.465.263l-3.5 1a.5.5 0 01-.618-.618l1-3.5a1 1 0 01.263-.465l8.5-8.5z" }
                            }
                        }
                    }
                }
                div {
                    class: "flex items-center gap-1.5 shrink-0",
                    span {
                        class: "{status_pill_class}",
                        style: "letter-spacing: 0.18em; border-radius: 2px; {status_style}",
                        "{status_label}"
                    }
                    // Mirrors M/Esc: drops agent-panel flag only, no deselect.
                    button {
                        class: "text-lg font-bold leading-none px-2.5 py-1.5 border border-gray-700 text-mute hover:text-cream transition-colors",
                        style: "border-radius: 2px;",
                        title: "Close (Esc)",
                        "aria-label": "Close agent panel",
                        onclick: move |_| {
                            ui.write().agent_panel_open = false;
                        },
                        "×"
                    }
                    // Badges always render; toggled via display:none (Dioxus VDOM quirk).
                    span {
                        class: "px-2 py-0.5 font-mono text-[10px] font-bold border",
                        style: if interrupted {
                            "letter-spacing: 0.18em; border-radius: 2px; color: #ff9a3c; border-color: rgba(255,154,60,0.5); background-color: rgba(255,154,60,0.12);"
                        } else { "display: none;" },
                        "INTERRUPTED"
                    }
                    span {
                        class: "px-2 py-0.5 font-mono text-[10px] font-bold border",
                        style: if compacting && !interrupted {
                            "letter-spacing: 0.18em; border-radius: 2px; color: #e89a3c; border-color: rgba(232,154,60,0.5); background-color: rgba(232,154,60,0.12);"
                        } else { "display: none;" },
                        "COMPACTING"
                    }
                }
            }

            div {
                class: "flex items-center justify-end gap-2",
                div {
                    // Wraps instead of clipping at larger panel font scales.
                    class: "flex flex-wrap items-center justify-end gap-1.5 min-w-0",
                    // Ephemeral forks are answer-only; POST /agents/{id}/ask rejects them.
                    if !is_terminated && !is_ephemeral {
                        button {
                            class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:text-gold hover:border-gold/50 transition-colors",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
                            title: "Switch to the ASKED tab — ask a one-off question; the target's history isn't touched.",
                            onclick: move |_| {
                                let mut u = ui.write();
                                u.card_mut(&ask_id).tab = Some("asked".to_string());
                                u.agent_panel_open = true;
                            },
                            "ASK"
                        }
                    }

                    // Non-destructive clone; no confirm. New node arrives via
                    // agent.spawned SSE — no optimistic insert.
                    if duplicate_visible(is_local, is_terminated, is_ephemeral) {
                        button {
                            class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:text-gold hover:border-gold/50 transition-colors disabled:opacity-60 disabled:cursor-not-allowed",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
                            disabled: dup_busy,
                            title: if dup_busy { "Duplicating…" } else { "Clone this agent — config, conversation, and attachments; fresh workspace" },
                            onclick: move |_| {
                                let id = dup_id.clone();
                                if duplicate_busy(&duplicating.read(), &id) { return; }
                                duplicating.write().insert(id.clone());
                                wasm_bindgen_futures::spawn_local(async move {
                                    let result = api::duplicate_agent(&id, None, None).await;
                                    // try_write: unmount drops signal; toasts stay safe.
                                    if let Ok(mut d) = duplicating.try_write() {
                                        d.remove(&id);
                                    }
                                    match result {
                                        Ok(agent) => {
                                            {
                                                let mut u = ui.write();
                                                // Don't yank focus if the user moved on mid-flight.
                                                if u.selected_node.as_deref() == Some(id.as_str()) {
                                                    u.selected_node = Some(agent.id);
                                                    u.agent_panel_open = true;
                                                }
                                            }
                                            toasts.write().push(ToastKind::Success, "Agent duplicated".to_string());
                                        }
                                        Err(e) => {
                                            toasts.write().push(
                                                ToastKind::Error,
                                                api::duplicate_error_message(&e),
                                            );
                                        }
                                    }
                                });
                            },
                            if dup_busy {
                                span { class: "inline-block animate-spin", "⟳" }
                            } else {
                                "DUPLICATE"
                            }
                        }
                    }

                    // Stop halts the turn only; single-click, no confirm (recoverable).
                    if stop_visible {
                        button {
                            class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:text-amber hover:border-amber/50 transition-colors disabled:opacity-60 disabled:cursor-not-allowed",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
                            disabled: stopping(),
                            title: if stopping() { "Stopping…" } else { "Halt current turn (agent stays alive, returns to idle)" },
                            onclick: move |_| {
                                if stopping() { return; }
                                stopping.set(true);
                                let id = stop_id.clone();
                                wasm_bindgen_futures::spawn_local(async move {
                                    let result = api::stop_agent(&id).await;
                                    // try_write: unmount drops signal; toasts stay safe.
                                    if let Ok(mut s) = stopping.try_write() {
                                        *s = false;
                                    }
                                    match result {
                                        Ok(resp) => {
                                            let msg = if !resp.was_executing {
                                                "Already idle".to_string()
                                            } else if resp.obligations_failed > 0 {
                                                format!(
                                                    "Stopped — {} pending callback{} failed",
                                                    resp.obligations_failed,
                                                    if resp.obligations_failed == 1 { "" } else { "s" },
                                                )
                                            } else {
                                                "Stopped".to_string()
                                            };
                                            toasts.write().push(ToastKind::Info, msg);
                                        }
                                        Err(e) => {
                                            report_api_error(&mut toasts, "Stop agent", e);
                                        }
                                    }
                                });
                            },
                            if stopping() {
                                span { class: "inline-block animate-spin", "⟳" }
                            } else {
                                "STOP"
                            }
                        }
                    }

                    // Delete: persisted agent terminates server-side (fails pending
                    // callbacks); local draft drops client-only.
                    if !is_terminated {
                        if confirming_delete() {
                            div {
                                class: "flex items-center gap-1",
                                span {
                                    class: "font-mono text-[10px] font-bold",
                                    style: "letter-spacing: 0.18em; color: #ff9a3c;",
                                    "DELETE?"
                                }
                                button {
                                    class: "font-mono text-[10px] font-bold px-2 py-1 text-bg",
                                    style: "letter-spacing: 0.18em; border-radius: 2px; background-color: #ff9a3c;",
                                    onclick: move |_| {
                                        let id = delete_id.clone();
                                        if is_local {
                                            // Local-only id; drop from client state only.
                                            graph.write().remove_node(&id);
                                            positions.write().positions.remove(&id);
                                            {
                                                let mut ui_w = ui.write();
                                                ui_w.cards.remove(&id);
                                                if ui_w.selected_node.as_deref() == Some(id.as_str()) {
                                                    ui_w.selected_node = None;
                                                }
                                            }
                                            let files = drafts.write().remove_agent(&id);
                                            crate::helpers::dom::revoke_object_urls(&files);
                                            return;
                                        }
                                        wasm_bindgen_futures::spawn_local(async move {
                                            if api::terminate_agent(&id).await.is_ok() {
                                                // Mirror the SSE "forced" echo locally so the
                                                // delete (and its burst) lands even under echo
                                                // lag; whichever side runs second no-ops.
                                                crate::trace!(
                                                    "[status] header-delete id={} (optimistic remove)",
                                                    id
                                                );
                                                let burst = graph.read().nodes.get(&id).map(|n| {
                                                    (
                                                        positions.read().xy(&id),
                                                        crate::helpers::color::burst_color(n),
                                                    )
                                                });
                                                // Bind before `if let` — body writes other signals.
                                                let ws = graph.write().remove_node(&id);
                                                if let Some(ws_id) = ws {
                                                    workstreams.write().decrement(&ws_id);
                                                }
                                                positions.write().positions.remove(&id);
                                                if let Some((Some((bx, by)), color)) = burst {
                                                    particles.write().spawn_burst(
                                                        bx,
                                                        by,
                                                        color,
                                                        js_sys::Date::now(),
                                                    );
                                                }
                                                sim.write().running = true;
                                                let mut ui_w = ui.write();
                                                if ui_w.selected_node.as_deref() == Some(id.as_str()) {
                                                    ui_w.selected_node = None;
                                                }
                                            }
                                        });
                                    },
                                    "YES"
                                }
                                button {
                                    class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:text-cream transition-colors",
                                    style: "letter-spacing: 0.18em; border-radius: 2px;",
                                    onclick: move |_| confirming_delete.set(false),
                                    "NO"
                                }
                            }
                        } else {
                            button {
                                class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:border-hot/50 transition-colors",
                                style: "letter-spacing: 0.18em; border-radius: 2px;",
                                onclick: move |_| confirming_delete.set(true),
                                "DELETE"
                            }
                        }
                    } else {
                        // Terminated agent: Delete is replaced by in-place Restore to idle.
                        button {
                            class: "font-mono text-[10px] font-bold px-2 py-1 border border-gold/50 text-gold hover:bg-gold/10 transition-colors disabled:opacity-60 disabled:cursor-not-allowed",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
                            disabled: restoring(),
                            title: "Bring this agent back to idle",
                            onclick: move |_| {
                                restore_agent_in_place(restore_id.clone(), toasts, restoring);
                            },
                            if restoring() {
                                span { class: "inline-block animate-spin", "⟳" }
                            } else {
                                "RESTORE"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Persist the edited name via `save_agent` (create for a local draft, else
/// update); empty names discarded. Guarded against blur-after-Enter double-save.
fn commit_name(
    mut editing_name: Signal<bool>,
    draft_name: Signal<String>,
    sig: crate::components::card::config::SaveSignals,
    mut toasts: Signal<ToastState>,
    id: String,
) {
    if !editing_name() {
        return;
    }
    editing_name.set(false);
    let name = draft_name.read().trim().to_string();
    // Empty edit → keep the existing title; don't persist a blank name.
    if name.is_empty() {
        return;
    }
    let mut graph = sig.graph;
    let mut ui = sig.ui;
    if let Some(node) = graph.write().nodes.get_mut(&id) {
        node.title = name;
    }
    wasm_bindgen_futures::spawn_local(async move {
        match crate::components::card::config::save_agent(sig, id).await {
            // Draft just created — focus the now-enabled chat composer.
            Ok(Some(new_id)) => {
                if let Ok(mut u) = ui.try_write() {
                    u.focus_composer = Some(new_id);
                }
            }
            // Rename of an existing agent — nothing to focus.
            Ok(None) => {}
            Err(msg) => {
                // Header may unmount on local→UUID re-key; toasts are app-lifetime-safe.
                toasts.write().push(ToastKind::Error, msg);
            }
        }
    });
}

/// Un-terminate in place; SSE drives the node to idle — no optimistic flip
/// (a lost response after server success would wrongly roll back a real
/// restore). `restoring` clears via `try_write` on error only; success unmounts it.
pub(crate) fn restore_agent_in_place(
    agent_id: String,
    mut toasts: Signal<ToastState>,
    mut restoring: Signal<bool>,
) {
    if restoring() {
        return;
    }
    restoring.set(true);
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(e) = api::restore_agent(&agent_id).await {
            if let Ok(mut r) = restoring.try_write() {
                *r = false;
            }
            report_api_error(&mut toasts, "Restore agent", e);
        }
    });
}

/// Client-only draft: a `local-N` placeholder id, never a server UUID —
/// deletion is a pure client-side drop, no server call.
fn is_local_draft(agent_id: &str) -> bool {
    agent_id.starts_with("local-")
}

/// Drafts have no server row; terminated agents get RESTORE; ephemeral forks
/// already have CONTINUE (and `/duplicate` rejects them).
fn duplicate_visible(is_local: bool, is_terminated: bool, is_ephemeral: bool) -> bool {
    !is_local && !is_terminated && !is_ephemeral
}

/// In-flight is keyed by agent id: a reused header instance must not show
/// another agent's spinner, nor re-arm any agent mid-flight.
fn duplicate_busy(in_flight: &std::collections::HashSet<String>, agent_id: &str) -> bool {
    in_flight.contains(agent_id)
}

/// rAF-deferred focus+select of an `<input>` by id (render precedes paint;
/// wait a frame). `preventScroll` avoids a scroll-shift + snap-back while
/// the drawer is mid-slide.
fn focus_and_select(input_id: String) {
    let cb = wasm_bindgen::closure::Closure::once(move || {
        if let Some(el) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(&input_id))
        {
            if let Ok(input) = el.dyn_into::<web_sys::HtmlInputElement>() {
                let opts = web_sys::FocusOptions::new();
                opts.set_prevent_scroll(true);
                let _ = input.focus_with_options(&opts);
                input.select();
            }
        }
    });
    if let Some(win) = web_sys::window() {
        let _ = win.request_animation_frame(cb.as_ref().unchecked_ref());
    }
    cb.forget();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_draft_id_routes_to_client_drop() {
        // local-N ids are unsaved drafts; DELETE drops them client-side only.
        assert!(is_local_draft("local-0"));
        assert!(is_local_draft("local-42"));
    }

    #[test]
    fn persisted_uuid_routes_to_server_terminate() {
        // A real UUID → DELETE hits POST /agents/{id}/terminate.
        assert!(!is_local_draft("abc-123-uuid"));
        assert!(!is_local_draft(""));
    }

    #[test]
    fn duplicate_only_offered_on_live_persistent_agents() {
        assert!(duplicate_visible(false, false, false));
        // Draft (no server row), terminated (RESTORE instead), fork (CONTINUE).
        assert!(!duplicate_visible(true, false, false));
        assert!(!duplicate_visible(false, true, false));
        assert!(!duplicate_visible(false, false, true));
    }

    #[test]
    fn duplicate_in_flight_is_scoped_per_agent() {
        // A stays disabled across switch-away-and-back (no double POST), B is
        // free while A flies, and duplicating B never re-arms in-flight A.
        let mut in_flight = std::collections::HashSet::new();
        in_flight.insert("agent-a".to_string());
        assert!(duplicate_busy(&in_flight, "agent-a"));
        assert!(!duplicate_busy(&in_flight, "agent-b"));
        in_flight.insert("agent-b".to_string());
        assert!(duplicate_busy(&in_flight, "agent-a"));
        in_flight.remove("agent-b");
        assert!(duplicate_busy(&in_flight, "agent-a"));
        in_flight.remove("agent-a");
        assert!(!duplicate_busy(&in_flight, "agent-a"));
    }
}
