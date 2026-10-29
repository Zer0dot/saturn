use dioxus::prelude::*;

use crate::components::card::history::items::fork_up_to_seq;
use crate::models::{DraftsState, PendingFile, ToastKind, ToastState, UiState};
use crate::net::api;

/// Replace the composer draft with `text`; `focus` requests composer focus
/// (skip when the panel isn't switching there). Staged files are dropped and
/// returned — the caller must revoke their object URLs.
fn prefill_composer(
    drafts: &mut DraftsState,
    ui: &mut UiState,
    agent_id: &str,
    text: &str,
    focus: bool,
) -> Vec<PendingFile> {
    let removed = drafts.clear_chat(agent_id);
    drafts.set_chat_text(agent_id, text.to_string());
    if focus {
        ui.focus_composer = Some(agent_id.to_string());
    }
    removed
}

/// Wraps a chat bubble with a hover-revealed action row underneath:
/// Fork From (stub), Edit (user messages only, confirm-gated), Copy.
#[component]
pub(in crate::components::card::history) fn BubbleWithActions(
    agent_id: String,
    text: String,
    seq: Option<i64>,
    is_user: bool,
    can_edit: bool,
    align_end: bool,
    children: Element,
) -> Element {
    let confirming = use_signal(|| false);
    let mut copied = use_signal(|| false);

    rsx! {
        div {
            class: "group/bubble",
            onmouseleave: move |_| {
                if copied() {
                    copied.set(false);
                }
            },
            {children}
            ActionRow {
                agent_id,
                text,
                seq,
                is_user,
                can_edit,
                align_end,
                confirming,
                copied,
            }
        }
    }
}

/// Explicit reset confirmation remains until confirm, cancel, or unmount.
#[component]
fn ActionRow(
    agent_id: String,
    text: String,
    seq: Option<i64>,
    is_user: bool,
    can_edit: bool,
    align_end: bool,
    confirming: Signal<bool>,
    copied: Signal<bool>,
) -> Element {
    let mut drafts = use_context::<Signal<DraftsState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut confirming = confirming;
    let mut copied = copied;
    let mut forking = use_signal(|| false);

    let justify = if align_end {
        "justify-end"
    } else {
        "justify-start"
    };
    let has_text = !text.is_empty();
    let copy_text = text.clone();
    let edit_agent = agent_id.clone();
    let edit_text = text.clone();
    let fork_agent = agent_id.clone();
    let fork_text = text.clone();
    let copy_class = if copied() {
        "text-good"
    } else {
        "hover:text-gray-200"
    };
    let copy_title = if copied() { "Copied" } else { "Copy message" };

    let reveal = if confirming() {
        "min-h-8 text-xs opacity-100 pointer-events-auto"
    } else {
        "h-4 text-[10px] opacity-0 group-hover/bubble:opacity-100 group-focus-within/bubble:opacity-100 pointer-events-none group-hover/bubble:pointer-events-auto group-focus-within/bubble:pointer-events-auto"
    };
    rsx! {
            div {
                onkeydown: move |event| if confirming() && event.key() == Key::Escape {
                    event.prevent_default();
                    event.stop_propagation();
                    confirming.set(false);
                },
                // focus-within reveal keeps the (tabbable) buttons visible to
                // keyboard users — never invisible-but-activatable.
                class: "flex {justify} flex-wrap items-center gap-2 px-1 text-gray-500 {reveal} transition-opacity",
                if confirming() {
                    span { class: "text-rose-400", "Reset conversation?" }
                    // ✗ before ✓ keeps ✗ in the pencil's slot on right-aligned
                    // rows, so an impatient double-click cancels, never confirms.
                    button {
                        class: "rounded px-2 py-1 hover:text-gray-200",
                        title: "Cancel",
                        onclick: move |_| confirming.set(false),
                        {x_icon()}
                    }
                    button {
                        class: "rounded px-2 py-1 text-rose-400 hover:text-rose-300",
                        title: "Confirm reset",
                        onclick: move |_| {
                            confirming.set(false);
                            let Some(anchor) = seq else { return };
                            let aid = edit_agent.clone();
                            let t = edit_text.clone();
                            // spawn_forever: the revert SSE unmounts this row
                            // mid-await; a scope-tied task would die pre-prefill.
                            dioxus::core::spawn_forever(async move {
                                match api::revert_agent(&aid, anchor).await {
                                    Ok(()) => {
                                        // Prefill only after the rewind landed.
                                        let removed = {
                                            let mut d = drafts.write();
                                            let mut u = ui.write();
                                            prefill_composer(&mut d, &mut u, &aid, &t, true)
                                        };
                                        crate::helpers::dom::revoke_object_urls(&removed);
                                    }
                                    Err(e) => {
                                        toasts
                                            .write()
                                            .push(ToastKind::Error, api::revert_error_message(&e));
                                    }
                                }
                            });
                        },
                        {check_icon()}
                    }
                } else {
                    if seq.is_some() {
                        button {
                            class: "flex items-center gap-1 hover:text-gray-200 disabled:opacity-50",
                            title: "Fork from this message",
                            disabled: forking(),
                            onclick: move |_| {
                                let Some(anchor) = seq else { return };
                                if forking() {
                                    return;
                                }
                                forking.set(true);
                                let src = fork_agent.clone();
                                let prefill = is_user.then(|| fork_text.clone());
                                dioxus::core::spawn_forever(async move {
                                    let result = api::duplicate_agent(
                                        &src,
                                        None,
                                        Some(fork_up_to_seq(anchor, is_user)),
                                    )
                                    .await;
                                    if let Ok(mut f) = forking.try_write() {
                                        *f = false;
                                    }
                                    match result {
                                        Ok(copy) => {
                                            let switched = {
                                                let mut u = ui.write();
                                                // Don't yank focus if the user moved on mid-flight.
                                                let on_src =
                                                    u.selected_node.as_deref() == Some(src.as_str());
                                                if on_src {
                                                    u.selected_node = Some(copy.id.clone());
                                                    u.agent_panel_open = true;
                                                }
                                                on_src
                                            };
                                            if let Some(t) = prefill {
                                                let removed = {
                                                    let mut d = drafts.write();
                                                    let mut u = ui.write();
                                                    prefill_composer(
                                                        &mut d, &mut u, &copy.id, &t, switched,
                                                    )
                                                };
                                                crate::helpers::dom::revoke_object_urls(&removed);
                                            }
                                            toasts.write().push(
                                                ToastKind::Success,
                                                "Forked from message".to_string(),
                                            );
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
                            {fork_icon()}
                            span { "Fork From" }
                        }
                    }
                    if can_edit {
                        button {
                            class: "hover:text-gray-200",
                            title: "Edit message",
                            onclick: move |_| confirming.set(true),
                            {pencil_icon()}
                        }
                    }
                    if has_text {
                        button {
                            class: "{copy_class}",
                            title: "{copy_title}",
                            onclick: move |_| {
                                let Some(w) = web_sys::window() else { return };
                                let nav = w.navigator();
                                // navigator.clipboard is absent on non-secure origins.
                                let probe = wasm_bindgen::JsValue::from_str("clipboard");
                                if !js_sys::Reflect::has(nav.as_ref(), &probe).unwrap_or(false) {
                                    return;
                                }
                                let fut = wasm_bindgen_futures::JsFuture::from(
                                    nav.clipboard().write_text(&copy_text),
                                );
                                spawn(async move {
                                    // try_write: the scope may be dropping by
                                    // the time the clipboard promise resolves.
                                    if fut.await.is_ok() {
                                        if let Ok(mut c) = copied.try_write() {
                                            *c = true;
                                        }
                                    }
                                });
                            },
                            if copied() {
                                {check_icon()}
                            } else {
                                {copy_icon()}
                            }
                        }
                    }
                }
            }
    }
}

fn fork_icon() -> Element {
    rsx! {
        svg {
            class: "w-3 h-3",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            line { x1: "6", y1: "3", x2: "6", y2: "15" }
            circle { cx: "18", cy: "6", r: "3" }
            circle { cx: "6", cy: "18", r: "3" }
            path { d: "M18 9a9 9 0 0 1-9 9" }
        }
    }
}

fn pencil_icon() -> Element {
    rsx! {
        svg {
            class: "w-3 h-3",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            path { d: "M17 3a2.828 2.828 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5L17 3z" }
        }
    }
}

fn copy_icon() -> Element {
    rsx! {
        svg {
            class: "w-3 h-3",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            rect { x: "9", y: "9", width: "13", height: "13", rx: "2", ry: "2" }
            path { d: "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" }
        }
    }
}

fn check_icon() -> Element {
    rsx! {
        svg {
            class: "w-3 h-3",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            polyline { points: "20 6 9 17 4 12" }
        }
    }
}

fn x_icon() -> Element {
    rsx! {
        svg {
            class: "w-3 h-3",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            line { x1: "18", y1: "6", x2: "6", y2: "18" }
            line { x1: "6", y1: "6", x2: "18", y2: "18" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Never settle past `rebuild_in_place` — effects would hit web_sys off wasm.
    fn render_with_seq(can_edit: bool, text: &str, seq: Option<i64>) -> String {
        #[component]
        fn Root(can_edit: bool, text: String, seq: Option<i64>) -> Element {
            use_context_provider(|| Signal::new(DraftsState::default()));
            use_context_provider(|| Signal::new(UiState::default()));
            use_context_provider(|| Signal::new(ToastState::default()));
            rsx! {
                BubbleWithActions {
                    agent_id: "a1".to_string(),
                    text,
                    seq,
                    is_user: can_edit,
                    can_edit,
                    align_end: false,
                    div { "bubble-content" }
                }
            }
        }
        let mut dom = VirtualDom::new_with_props(
            Root,
            RootProps {
                can_edit,
                text: text.to_string(),
                seq,
            },
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    fn render(can_edit: bool, text: &str) -> String {
        render_with_seq(can_edit, text, Some(3))
    }

    #[test]
    fn user_bubbles_offer_fork_edit_copy() {
        let html = render(true, "hello");
        assert!(html.contains("Fork From"), "{html}");
        assert!(html.contains("Edit message"), "{html}");
        assert!(html.contains("Copy message"), "{html}");
    }

    #[test]
    fn agent_bubbles_have_no_edit() {
        let html = render(false, "hello");
        assert!(!html.contains("Edit message"), "{html}");
        assert!(html.contains("Fork From"), "{html}");
        assert!(html.contains("Copy message"), "{html}");
    }

    // The reveal mechanics live in two places: the named group on the wrapper
    // and the gated classes on the row — losing either kills hover reveal.
    #[test]
    // focus-within keeps the tabbable buttons from being invisible-but-active.
    fn actions_start_hidden_and_reveal_on_hover_or_focus() {
        let html = render(true, "hello");
        assert!(html.contains("group/bubble"), "{html}");
        assert!(html.contains("opacity-0"), "{html}");
        assert!(html.contains("group-hover/bubble:opacity-100"), "{html}");
        assert!(
            html.contains("group-focus-within/bubble:opacity-100"),
            "{html}"
        );
        assert!(html.contains("pointer-events-none"), "{html}");
        assert!(
            html.contains("group-hover/bubble:pointer-events-auto"),
            "{html}"
        );
        assert!(
            html.contains("group-focus-within/bubble:pointer-events-auto"),
            "{html}"
        );
    }

    #[test]
    fn reset_confirm_absent_in_initial_render() {
        let html = render(true, "hello");
        assert!(!html.contains("Reset conversation?"), "{html}");
    }

    // Reasoning-only / attachment-only entries have no text worth copying.
    #[test]
    fn copy_hidden_when_message_has_no_text() {
        let html = render(false, "");
        assert!(!html.contains("Copy message"), "{html}");
        assert!(html.contains("Fork From"), "{html}");
    }

    // Old-Saturn rows without seq have no anchor to fork or revert from.
    #[test]
    fn fork_hidden_without_a_seq_anchor() {
        let html = render_with_seq(false, "hello", None);
        assert!(!html.contains("Fork From"), "{html}");
        assert!(html.contains("Copy message"), "{html}");
    }

    // Renders ActionRow directly with pre-set state, which SSR can't reach
    // through BubbleWithActions (no click events off-wasm).
    fn render_row(confirming: bool, copied: bool, align_end: bool) -> String {
        #[component]
        fn Root(confirming: bool, copied: bool, align_end: bool) -> Element {
            use_context_provider(|| Signal::new(DraftsState::default()));
            use_context_provider(|| Signal::new(UiState::default()));
            use_context_provider(|| Signal::new(ToastState::default()));
            let confirming = use_signal(move || confirming);
            let copied = use_signal(move || copied);
            rsx! {
                ActionRow {
                    agent_id: "a1".to_string(),
                    text: "hello".to_string(),
                    seq: Some(3),
                    is_user: true,
                    can_edit: true,
                    align_end,
                    confirming,
                    copied,
                }
            }
        }
        let mut dom = VirtualDom::new_with_props(
            Root,
            RootProps {
                confirming,
                copied,
                align_end,
            },
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    // Confirming replaces the icons with the reset prompt, ✗ before ✓ so a
    // double-click on the pencil's slot cancels instead of confirming.
    #[test]
    fn confirm_state_shows_prompt_with_cancel_before_confirm() {
        let html = render_row(true, false, false);
        assert!(html.contains("Reset conversation?"), "{html}");
        assert!(!html.contains("Fork From"), "{html}");
        let cancel = html.find("Cancel").expect("cancel button");
        let confirm = html.find("Confirm reset").expect("confirm button");
        assert!(cancel < confirm, "{html}");
    }

    #[test]
    fn reset_confirmation_is_readable_and_interactive_without_hover() {
        let html = render_row(true, false, false);
        assert!(html.contains("min-h-8 text-xs opacity-100 pointer-events-auto"));
        assert!(!html.contains("opacity-0"));
        assert!(!html.contains("pointer-events-none"));
        assert!(html.contains("rounded px-2 py-1"));
    }

    #[test]
    fn copied_state_swaps_copy_feedback() {
        let html = render_row(false, true, false);
        assert!(html.contains("Copied"), "{html}");
        assert!(html.contains("text-good"), "{html}");
        assert!(!html.contains("Copy message"), "{html}");
    }

    #[test]
    fn align_end_right_aligns_the_row() {
        assert!(render_row(false, false, true).contains("justify-end"));
        assert!(render_row(false, false, false).contains("justify-start"));
    }

    // The h-4 height token is mirrored by the streaming/pending spacers; their
    // tests pin those, this pins the row itself — change all three together.
    #[test]
    fn action_row_height_matches_the_reserved_spacers() {
        assert!(render_row(false, false, false).contains("h-4"));
    }

    #[test]
    fn prefill_replaces_draft_and_returns_staged_files_for_revocation() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a1", "in-progress draft".to_string());
        drafts.add_file(
            "a1",
            "f.png".to_string(),
            "image/png".to_string(),
            10,
            1.0,
            None,
        );
        let mut ui = UiState::default();
        let removed = prefill_composer(&mut drafts, &mut ui, "a1", "edited text", true);
        assert_eq!(drafts.chat_text("a1"), "edited text");
        assert!(drafts.chat.get("a1").unwrap().files.is_empty());
        assert_eq!(removed.len(), 1);
        assert_eq!(ui.focus_composer.as_deref(), Some("a1"));

        // focus=false: draft still lands, but no stale focus request is left.
        let mut ui2 = UiState::default();
        prefill_composer(&mut drafts, &mut ui2, "a2", "quiet text", false);
        assert_eq!(drafts.chat_text("a2"), "quiet text");
        assert!(ui2.focus_composer.is_none());
    }
}
