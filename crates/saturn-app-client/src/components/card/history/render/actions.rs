use dioxus::prelude::*;

use crate::components::card::history::items::fork_up_to_seq;
use crate::helpers::dom::revoke_object_urls;
use crate::models::{DraftsState, PendingFile, ToastKind, ToastState, UiState};
use crate::net::api;

/// Replace the composer draft with `text`; returns the dropped staged files
/// to revoke. `focus` requests composer focus (skip when the panel isn't
/// switching there).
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
/// Fork From, Edit (user messages only, confirm-gated), Copy.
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
    let fork_agent = agent_id;
    let fork_text = text;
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
                                        let removed = prefill_composer(
                                            &mut drafts.write(), &mut ui.write(), &aid, &t, true,
                                        );
                                        revoke_object_urls(&removed);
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
                                                let removed = prefill_composer(
                                                    &mut drafts.write(),
                                                    &mut ui.write(),
                                                    &copy.id,
                                                    &t,
                                                    switched,
                                                );
                                                revoke_object_urls(&removed);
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

fn icon(shape: Element) -> Element {
    rsx! {
        svg {
            class: "w-3 h-3",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            {shape}
        }
    }
}

fn fork_icon() -> Element {
    icon(rsx! {
        line { x1: "6", y1: "3", x2: "6", y2: "15" }
        circle { cx: "18", cy: "6", r: "3" }
        circle { cx: "6", cy: "18", r: "3" }
        path { d: "M18 9a9 9 0 0 1-9 9" }
    })
}

fn pencil_icon() -> Element {
    icon(rsx! {
        path { d: "M17 3a2.828 2.828 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5L17 3z" }
    })
}

fn copy_icon() -> Element {
    icon(rsx! {
        rect { x: "9", y: "9", width: "13", height: "13", rx: "2", ry: "2" }
        path { d: "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" }
    })
}

fn check_icon() -> Element {
    icon(rsx! {
        polyline { points: "20 6 9 17 4 12" }
    })
}

fn x_icon() -> Element {
    icon(rsx! {
        line { x1: "18", y1: "6", x2: "6", y2: "18" }
        line { x1: "6", y1: "6", x2: "18", y2: "18" }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provide_contexts() {
        use_context_provider(|| Signal::new(DraftsState::default()));
        use_context_provider(|| Signal::new(UiState::default()));
        use_context_provider(|| Signal::new(ToastState::default()));
    }

    // Never settle past `rebuild_in_place` — effects would hit web_sys off wasm.
    fn render_bubble(can_edit: bool, text: &str, seq: Option<i64>) -> String {
        #[component]
        fn Root(can_edit: bool, text: String, seq: Option<i64>) -> Element {
            provide_contexts();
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
        let text = text.to_string();
        let mut dom = VirtualDom::new_with_props(
            Root,
            RootProps {
                can_edit,
                text,
                seq,
            },
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    // Renders ActionRow directly with pre-set state, which SSR can't reach
    // through BubbleWithActions (no click events off-wasm).
    fn render_row(confirming: bool, copied: bool, align_end: bool) -> String {
        #[component]
        fn Root(confirming: bool, copied: bool, align_end: bool) -> Element {
            provide_contexts();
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
        let props = RootProps {
            confirming,
            copied,
            align_end,
        };
        let mut dom = VirtualDom::new_with_props(Root, props);
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    // Old-Saturn rows without seq have no anchor to fork or revert from;
    // reasoning-only / attachment-only entries have no text worth copying.
    #[test]
    fn actions_follow_editability_anchor_and_text() {
        let cases = [
            (true, "hello", Some(3), [true, true, true]),
            (false, "hello", Some(3), [true, false, true]),
            (false, "", Some(3), [true, false, false]),
            (false, "hello", None, [false, false, true]),
        ];
        for (can_edit, text, seq, shown) in cases {
            let html = render_bubble(can_edit, text, seq);
            for (label, shown) in ["Fork From", "Edit message", "Copy message"]
                .iter()
                .zip(shown)
            {
                assert_eq!(html.contains(label), shown, "{label}: {html}");
            }
            assert!(!html.contains("Reset conversation?"), "{html}");
        }
    }

    // The reveal mechanics live in two places: the named group on the wrapper
    // and the gated classes on the row — losing either kills hover reveal;
    // focus-within keeps the tabbable buttons from being invisible-but-active.
    #[test]
    fn actions_start_hidden_and_reveal_on_hover_or_focus() {
        let html = render_bubble(true, "hello", Some(3));
        for class in [
            "group/bubble",
            "opacity-0",
            "group-hover/bubble:opacity-100",
            "group-focus-within/bubble:opacity-100",
            "pointer-events-none",
            "group-hover/bubble:pointer-events-auto",
            "group-focus-within/bubble:pointer-events-auto",
        ] {
            assert!(html.contains(class), "{class}: {html}");
        }
    }

    // Confirming replaces the icons with the reset prompt, ✗ before ✓ so a
    // double-click on the pencil's slot cancels instead of confirming.
    #[test]
    fn confirm_state_shows_readable_prompt_with_cancel_before_confirm() {
        let html = render_row(true, false, false);
        assert!(html.contains("Reset conversation?"), "{html}");
        assert!(!html.contains("Fork From"), "{html}");
        let cancel = html.find("Cancel").expect("cancel button");
        let confirm = html.find("Confirm reset").expect("confirm button");
        assert!(cancel < confirm, "{html}");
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

    // The h-4 height token is mirrored by the streaming/pending spacers; their
    // tests pin those, this pins the row itself — change all three together.
    #[test]
    fn row_alignment_and_reserved_height() {
        let start = render_row(false, false, false);
        assert!(start.contains("justify-start"));
        assert!(start.contains("h-4"));
        assert!(render_row(false, false, true).contains("justify-end"));
    }

    #[test]
    fn prefill_replaces_draft_and_drops_staged_files() {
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
        let mut quiet_ui = UiState::default();
        prefill_composer(&mut drafts, &mut quiet_ui, "a2", "quiet text", false);
        assert_eq!(drafts.chat_text("a2"), "quiet text");
        assert!(quiet_ui.focus_composer.is_none());
    }
}
