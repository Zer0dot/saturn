use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::errors::report_api_error;
use crate::models::{AgentStatus, GraphState, NodePositions, ToastKind, ToastState, UiState};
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

    // Saturn status pill — color-tinted text + faint matching border + low-op
    // bg. Replaces the previous full-saturation bg with white text (which
    // looked illegible with the cream `idle` color after the Phase 2 palette
    // shift — `bg: cream + text: white` had ~1.0:1 contrast).
    let (status_text_col, status_border_col, status_bg_col) = match status {
        AgentStatus::Idle => (
            "#ede4c8",
            "rgba(237,228,200,0.30)",
            "rgba(237,228,200,0.06)",
        ),
        AgentStatus::Executing => ("#e89a3c", "rgba(232,154,60,0.40)", "rgba(232,154,60,0.10)"),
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

    let mut confirming_delete = use_signal(|| false);
    let mut stopping = use_signal(|| false);
    let restoring = use_signal(|| false);
    let mut toasts = use_context::<Signal<ToastState>>();

    // Inline name-editor state — the header is the canonical name editor; the
    // Config tab's Name field was removed in favor of this.
    let mut editing_name = use_signal(|| false);
    let mut draft_name = use_signal(String::new);
    let mut did_consume_focus = use_signal(|| false);
    let mut current_header_agent = use_signal(String::new);
    // Reset edit state on agent switch (component reuse). The panel also
    // re-keys on a draft's first save — tracking explicitly keeps a stale
    // editor from carrying across either transition.
    if *current_header_agent.read() != agent_id {
        current_header_agent.set(agent_id.clone());
        editing_name.set(false);
        did_consume_focus.set(false);
    }
    // Consume a one-shot placement focus request: open the inline name editor
    // focused so a freshly-placed draft lands on Chat with the cursor in the
    // name. `peek` (not `read`) so the header doesn't subscribe to all of
    // UiState's churn; the flag is set in the same write that mounts us.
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
    // Errored agents are halted but recoverable via the Retry banner — Stop
    // would just toast "Already idle" since `was_executing` is false; hide it
    // so the user reaches for Retry instead. Ephemeral forks are one-turn
    // answer-only; Stop on a fork would fail its spawn callback unexpectedly.
    let stop_visible = !is_terminated && !is_ephemeral && !matches!(status, AgentStatus::Errored);

    let delete_id = agent_id.clone();
    let restore_id = agent_id.clone();
    let is_local = is_local_draft(&agent_id);
    let stop_id = agent_id.clone();
    let ask_id = agent_id.clone();
    let name_field_id = agent_id.clone();
    let name_enter_id = agent_id.clone();
    let name_blur_id = agent_id.clone();
    let name_save_id = agent_id.clone();
    let pencil_id = agent_id.clone();
    let title_for_pencil = title.clone();

    rsx! {
        div {
            class: "px-4 py-3 border-b border-gray-700",

            // Row 1 — avatar + agent title + status pill on the right.
            div {
                class: "flex items-center justify-between gap-2 mb-1.5",
                div {
                    class: "flex items-center gap-2.5 min-w-0",
                    // Cream avatar dot — Saturn brief: 28px circle next to name.
                    span {
                        class: "shrink-0 inline-block w-2.5 h-2.5 bg-cream",
                        style: "border-radius: 50%;",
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
                                        commit_name(editing_name, draft_name, graph, ui, toasts, name_enter_id.clone());
                                    }
                                    Key::Escape => {
                                        evt.prevent_default();
                                        editing_name.set(false);
                                    }
                                    _ => {}
                                }
                            },
                            onblur: move |_| {
                                commit_name(editing_name, draft_name, graph, ui, toasts, name_blur_id.clone());
                            },
                        }
                        // Click-target for the mouse-inclined — same path as
                        // Enter. `onmousedown` preventDefault keeps the input
                        // focused so its `onblur` doesn't commit first and yank
                        // this button out of the DOM mid-click.
                        button {
                            class: "shrink-0 font-mono text-[10px] font-bold px-2 py-1 border border-gold/50 text-gold hover:bg-gold/10 transition-colors",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
                            title: "Save name",
                            onmousedown: move |evt| evt.prevent_default(),
                            onclick: move |_| {
                                commit_name(editing_name, draft_name, graph, ui, toasts, name_save_id.clone());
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
                    // Saturn status pill.
                    span {
                        class: "px-2 py-0.5 font-mono text-[10px] font-bold border",
                        style: "letter-spacing: 0.18em; border-radius: 2px; {status_style}",
                        "{status_label}"
                    }
                    // Visible close affordance — non-technical users can't be
                    // expected to know the M/Esc hotkey. Mirrors the hotkey
                    // close: just drops the agent-panel flag, no deselect.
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
                    // Interrupted / compacting badges — Saturn pills, always
                    // rendered with display:none toggling (Dioxus 0.7 VDOM
                    // workaround per existing comments).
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

            // Row 2 — ask/delete actions.
            div {
                class: "flex items-center justify-end gap-2",
                div {
                    class: "flex items-center gap-1.5 shrink-0",
                    // Ephemeral forks are answer-only — POST /agents/{id}/ask
                    // rejects them. Hide the affordance.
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

                    // Stop button — halts current turn without terminating.
                    // Hidden on terminated / errored / ephemeral agents (see
                    // `stop_visible` above for why). Single-click (no confirm)
                    // — unlike terminate, stop is recoverable. Saturn-styled
                    // to match the ASK button's mono-caps ghost voice.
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
                                    // `try_write` instead of `.set()`: if the
                                    // CardHeader unmounted while the await was
                                    // pending (user closed the agent panel
                                    // via M, terminated the agent, etc.) the
                                    // signal storage is gone and `.set()` would
                                    // panic. Toast still fires either way —
                                    // it's wired to an app-lifetime context.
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

                    // Delete button — unified destructive action. For a persisted
                    // agent it terminates server-side (failing pending callbacks);
                    // for a never-saved `local-` draft it just drops the node from
                    // client state, since no server agent exists yet.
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
                                            // Never persisted — drop the draft from
                                            // client state only (the reverse of
                                            // `replace_node_id`'s save-time insert);
                                            // no server call, the id isn't a real agent.
                                            graph.write().nodes.remove(&id);
                                            positions.write().positions.remove(&id);
                                            let mut ui_w = ui.write();
                                            ui_w.cards.remove(&id);
                                            if ui_w.selected_node.as_deref() == Some(id.as_str()) {
                                                ui_w.selected_node = None;
                                            }
                                            return;
                                        }
                                        wasm_bindgen_futures::spawn_local(async move {
                                            if api::terminate_agent(&id).await.is_ok() {
                                                let mut g = graph.write();
                                                if let Some(node) = g.nodes.get_mut(&id) {
                                                    let prev = node.status.label();
                                                    node.status = AgentStatus::Terminated;
                                                    node.error_message = None;
                                                    crate::trace!(
                                                        "[status] header-delete id={} {} -> terminated (optimistic)",
                                                        id,
                                                        prev
                                                    );
                                                }
                                                drop(g);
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
                        // In-session terminated agent (still in the graph): the
                        // destructive Delete is replaced by an in-place Restore
                        // that un-terminates back to idle without re-placement.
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

/// Persist the inline-edited name. Reads the draft, writes it to the graph
/// node, then routes through [`config::save_agent`] (create for a local draft,
/// update otherwise). Empty drafts are discarded without a call. Guarded so a
/// blur firing right after Enter doesn't double-save.
fn commit_name(
    mut editing_name: Signal<bool>,
    draft_name: Signal<String>,
    mut graph: Signal<GraphState>,
    mut ui: Signal<UiState>,
    mut toasts: Signal<ToastState>,
    id: String,
) {
    if !editing_name() {
        return;
    }
    editing_name.set(false);
    let name = draft_name.read().trim().to_string();
    // Empty edit (e.g. a never-named draft blurred away) → keep the existing
    // title; don't persist a blank name.
    if name.is_empty() {
        return;
    }
    if let Some(node) = graph.write().nodes.get_mut(&id) {
        node.title = name;
    }
    wasm_bindgen_futures::spawn_local(async move {
        match crate::components::card::config::save_agent(graph, ui, id).await {
            // A draft was just created — focus the now-enabled chat composer so
            // the user can start typing immediately after naming it.
            Ok(Some(new_id)) => {
                if let Ok(mut u) = ui.try_write() {
                    u.focus_composer = Some(new_id);
                }
            }
            // Rename of an existing agent — nothing to focus.
            Ok(None) => {}
            Err(msg) => {
                // The header may have unmounted on a local→UUID re-key; the
                // toast context is app-lifetime, so this is safe regardless.
                toasts.write().push(ToastKind::Error, msg);
            }
        }
    });
}

/// Un-terminate an in-session agent in place. Posts the restore and lets the
/// resulting `agent.restored` / `status_changed{idle}` SSE drive the node back
/// to idle — no optimistic local flip. Mirrors the errored-Retry path: an
/// optimistic-then-rollback flow could clobber a server-side success when the
/// response is lost after the server already restored (the SSE still arrives,
/// sets the node idle, then the error branch would roll it back to terminated —
/// a non-self-correcting divergence). The node keeps its canvas position, so no
/// re-placement is needed. `restoring` guards a double-click and is cleared via
/// `try_write` (and only on error) since the control may unmount mid-request;
/// on success the SSE-driven idle flip unmounts the restore control itself.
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

/// A client-only draft (created by clicking **+**, not yet saved). Its id is a
/// `local-N` placeholder, never a server UUID — deleting it is a pure
/// client-side drop with no server call.
fn is_local_draft(agent_id: &str) -> bool {
    agent_id.starts_with("local-")
}

/// rAF-deferred focus + select-all of an `<input>` by id. Render runs before
/// browser paint, so focusing must wait a frame for the element to mount.
///
/// Focus with `preventScroll` so the browser doesn't scroll-into-view: on a
/// fresh-drop placement the name input lives in the drawer while it's still
/// mid-slide (parked off the right edge), and a default `focus()` would scroll
/// the overflow-hidden root to reveal it — shifting the whole screen left, then
/// snapping back as the slide completes and the overflow clears.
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
        // `local-N` ids are unsaved drafts → DELETE drops them client-side, no
        // server call.
        assert!(is_local_draft("local-0"));
        assert!(is_local_draft("local-42"));
    }

    #[test]
    fn persisted_uuid_routes_to_server_terminate() {
        // A real UUID → DELETE hits POST /agents/{id}/terminate.
        assert!(!is_local_draft("abc-123-uuid"));
        assert!(!is_local_draft(""));
    }
}
