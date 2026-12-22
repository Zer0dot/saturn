use super::views::emit;
use super::*;
use dioxus::prelude::*;

#[component]
pub(super) fn InlineAsk(
    display: AskExchangeDisplay,
    conversation_id: String,
    on_intent: EventHandler<ConversationIntent>,
    #[props(default)] on_copy: Option<EventHandler<MessageCopyRequest>>,
    #[props(default)] copy_feedback: Option<MessageCopyFeedback>,
) -> Element {
    let id = display.exchange_id.clone();
    let scroll_id = format!("ask-card-{id}");
    let draft_id = id.clone();
    let submit_id = id.clone();
    let key_id = id.clone();
    let pending = display.pending();
    let mut following = use_signal(|| true);
    let mut refocus = use_signal(|| false);
    use_effect(use_reactive((&id, &display.turns), move |(id, _)| {
        if *following.peek() {
            if let Some(element) = dom::element::<web_sys::Element>(&format!("ask-card-{id}")) {
                element.set_scroll_top(element.scroll_height());
            }
        }
    }));
    use_effect(use_reactive(
        (
            &id,
            &display.busy,
            &pending,
            &display.continuing,
            &display.collapsed,
        ),
        move |(id, busy, pending, continuing, collapsed)| {
            if busy || pending || !continuing || collapsed || !*refocus.peek() {
                return;
            }
            refocus.set(false);
            let Some(document) = dom::document() else {
                return;
            };
            let input_id = format!("ask-followup-{id}");
            let safe = document.active_element().is_none_or(|active| {
                active.tag_name() == "BODY"
                    || active.id() == input_id
                    || active.id() == format!("ask-send-{id}")
            });
            if let Some(input) = dom::element::<web_sys::HtmlElement>(&input_id).filter(|_| safe) {
                let options = web_sys::FocusOptions::new();
                options.set_prevent_scroll(true);
                let _ = input.focus_with_options(&options);
            }
        },
    ));
    let ready = display.can_continue();
    let submit = ready && !display.draft.trim().is_empty();
    let latest_answer = display.turns.iter().rev().find_map(|turn| {
        turn.answer.as_ref().map(|answer| MessageCopyRequest {
            conversation_id: conversation_id.clone(),
            message_id: format!("ask-answer-{}", turn.callback_id),
            text: answer.clone(),
        })
    });
    let copy_phase = latest_answer
        .as_ref()
        .map(|request| request.phase(copy_feedback.as_ref()));
    rsx! {
        article { class: if display.collapsed { "cv-inline-ask cv-ask-collapsed" } else { "cv-inline-ask" },
            id: format!("ask-card-{id}"), tabindex: "-1", "data-exchange-id": id.clone(),
            onscroll: move |_| {
                if let Some(element) = dom::element::<web_sys::Element>(&scroll_id) {
                    following.set(element.scroll_height() - element.scroll_top() - element.client_height() < 24);
                }
            },
            div { class: "cv-inline-ask-head",
                strong { "Ask {display.respondent}" }
                button { r#type: "button", class: "cv-ask-collapse", aria_expanded: !display.collapsed,
                    aria_label: if display.collapsed { "Expand side question" } else { "Minimize side question" },
                    onclick: emit(on_intent, ConversationIntent::ToggleAsk, &id),
                    span { class: if display.collapsed { "" } else { "cv-ask-chevron-open" }, aria_hidden: true, "›" }
                }
            }
            if !display.collapsed {
                div { class: "cv-ask-note", "Side question · not added to {display.respondent}’s context" }
                div { class: "cv-ask-exchanges",
                    for turn in &display.turns {
                        div { key: "{turn.callback_id}", class: "cv-ask-exchange", "data-callback-id": turn.callback_id.clone(),
                            div { class: "cv-ask-question", "{turn.question}" }
                            if let Some(answer) = &turn.answer {
                                div { class: "cv-ask-answer cv-ask-markdown", {crate::ui::markdown::render_markdown(answer)} }
                            } else if let Some(failure) = &turn.failure {
                                div { class: "cv-ask-failure", role: "alert", "{failure}" }
                            } else {
                                div { class: "cv-ask-pending", role: "status", "Getting a separate answer… {display.respondent}’s current task is unaffected." }
                            }
                        }
                    }
                }
                if let Some(error) = &display.error {
                    div { class: "cv-ask-failure", role: "alert", "{error}" }
                    button { r#type: "button", class: "cv-ask-quiet", disabled: display.busy,
                        onclick: emit(on_intent, ConversationIntent::RefreshAsk, &id), "Refresh Ask"
                    }
                }
                div { class: "cv-ask-actions cv-ask-result-actions",
                    if let (Some(request), Some(on_copy)) = (latest_answer, on_copy) {
                        button { r#type: "button", class: "cv-ask-quiet", onclick: move |_| on_copy.call(request.clone()),
                            if copy_phase == Some(MessageCopyPhase::Copied) { "Copied" } else { "Copy answer" }
                        }
                    }
                    if let Some(promoted) = &display.promoted {
                        button { r#type: "button", class: "cv-ask-quiet cv-ask-continued-link",
                            onclick: emit(on_intent, ConversationIntent::OpenAskPromotion, &promoted.id), "Continued as {promoted.title} ↗" }
                    } else if !pending {
                        button { r#type: "button", class: "cv-ask-quiet cv-ask-continue", disabled: !ready,
                            onclick: emit(on_intent, ConversationIntent::ContinueAsk, &id), "Continue in new agent" }
                        if !display.continuing {
                            button { r#type: "button", class: "cv-ask-quiet cv-ask-continue", disabled: !ready,
                                onclick: emit(on_intent, ConversationIntent::ContinueAskHere, &id), "Continue here" }
                        }
                    }
                    button { r#type: "button", class: "cv-ask-quiet cv-ask-new", onclick: move |_| on_intent.call(ConversationIntent::NewAsk), "New question" }
                }
                if copy_phase == Some(MessageCopyPhase::Failed) { p { class: "cv-ask-note", role: "alert", "Copy failed. Select the answer text to copy." } }
                if display.promoted.is_some() {
                    div { class: "cv-ask-note", "Same-level agent created · conversation retained · fresh workspace." br {} "{display.respondent}’s conversation remains untouched." }
                } else if display.continuing {
                    div { class: "cv-ask-followup",
                        div { class: "cv-ask-proposal", "Multi-turn side questions remain separate from {display.respondent}’s context." }
                        textarea { id: format!("ask-followup-{id}"), aria_label: "Follow-up side question", placeholder: "Ask a follow-up…",
                            value: display.draft, disabled: !ready,
                            onmounted: move |event| async move { let _ = event.set_focus(true).await; },
                            oninput: move |event| on_intent.call(ConversationIntent::AskFollowupDraft { exchange_id: draft_id.clone(), text: event.value() }),
                            onkeydown: move |event| {
                                if event.key() == Key::Enter && !event.modifiers().shift() && !event.is_composing() {
                                    event.prevent_default();
                                    event.stop_propagation();
                                    if submit { refocus.set(true); on_intent.call(ConversationIntent::SubmitAskFollowup(key_id.clone())); }
                                }
                            },
                        }
                        div { class: "cv-ask-actions",
                            span { class: "cv-ask-key", "Enter to send · Shift+Enter for a new line" }
                            button { id: format!("ask-send-{id}"), r#type: "button", class: "cv-ask-submit", disabled: !submit,
                                onclick: move |_| { refocus.set(true); on_intent.call(ConversationIntent::SubmitAskFollowup(submit_id.clone())); }, "Send →" }
                        }
                    }
                }
            }
        }
    }
}
