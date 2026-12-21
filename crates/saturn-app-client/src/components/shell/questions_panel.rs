use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use super::question_answer::{
    focus_element, is_credential_purpose, submit_user_answer, BatchedQuestionForm,
    QuestionAnswerControls, QuestionText, UserAnswer,
};
use super::{tool_approval::ToolApprovalControls, QUESTIONS_PANEL_ANCHOR_ID};
use crate::helpers::dom::{add_listener, next_frame, ListenerHandle};
use crate::models::{
    AskUserState, CurrentUserState, PendingSendsState, ToastState, UiState, TOOL_APPROVAL_PURPOSE,
};

const PANEL_ID: &str = "questions-panel";

/// Focus the first card's answer control: a batch's live highlight first
/// (reopening must not reset it to slot 0), else the reply box or first
/// option. Scoped to one card so a later batch can't outrank it;
/// `.answer-option` excludes header chrome (Dismiss).
fn focus_first_answer() {
    let Some(panel) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(PANEL_ID))
    else {
        return;
    };
    let scope = panel
        .query_selector("[data-question-card]")
        .ok()
        .flatten()
        .unwrap_or(panel);
    let target = [
        "[data-batch-current=\"true\"]:not(:disabled)",
        "textarea:not(:disabled), input:not(:disabled), .answer-option:not(:disabled)",
    ]
    .into_iter()
    .find_map(|selector| scope.query_selector(selector).ok().flatten());
    focus_element(target);
}

/// Dropdown panel below the toolbar badge with pending `ask_user` reply UI.
///
/// Native `popover="auto"` (browser handles outside-click/Esc/top-layer):
/// `popovertarget` opens it, `ui.questions_panel_open` can only hide it, and
/// the `toggle` listener writes the signal back.
#[component]
pub fn QuestionsPanel() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let listener = use_hook(|| Rc::new(RefCell::new(None::<ListenerHandle>)));

    // A show branch would race light-dismiss (mousedown may desync signal from popover).
    use_effect(move || {
        if ui.read().questions_panel_open {
            return;
        }
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        let Some(elem) = doc.get_element_by_id(PANEL_ID) else {
            return;
        };
        if !elem.matches(":popover-open").unwrap_or(false) {
            return;
        }
        let _ = js_sys::Reflect::get(&elem, &"hidePopover".into())
            .and_then(|f| f.dyn_into::<js_sys::Function>())
            .and_then(|f| f.call0(&elem));
        // Restores focus to the anchor only on programmatic close; clicks already moved it.
        let focus_in_panel = doc
            .active_element()
            .is_some_and(|active| matches!(active.closest(&format!("#{PANEL_ID}")), Ok(Some(_))));
        if focus_in_panel {
            focus_element(doc.get_element_by_id(QUESTIONS_PANEL_ANCHOR_ID));
        }
    });

    // Deferred a frame so the popover element exists.
    use_hook({
        let listener = listener.clone();
        move || {
            next_frame(move || {
                let Some(elem) = web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| d.get_element_by_id(PANEL_ID))
                else {
                    return;
                };
                let handle = add_listener(&elem.into(), "toggle", move |evt| {
                    let new_state = js_sys::Reflect::get(&evt, &"newState".into())
                        .ok()
                        .and_then(|v| v.as_string())
                        .unwrap_or_default();
                    let open = new_state == "open";
                    if !open && new_state != "closed" {
                        return;
                    }
                    if ui.peek().questions_panel_open != open {
                        ui.write().questions_panel_open = open;
                    }
                    if open {
                        // After the popover paints, focus the first answer control.
                        next_frame(focus_first_answer);
                    }
                });
                *listener.borrow_mut() = Some(handle);
            });
        }
    });
    use_drop(move || {
        listener.borrow_mut().take();
    });

    // Same agent_panel_font_scale knob as AgentPanel; applied to an inner wrapper so
    // popover anchor/width math stays in unscaled pixels.
    let font_scale = ui.read().agent_panel_font_scale;

    rsx! {
        div {
            id: PANEL_ID,
            popover: "auto",
            class: "fixed top-14 right-4 z-50 shadow-2xl m-0 overflow-hidden",
            // bottom/left cleared: UA `inset:0` else left:0 beats right:1rem (top-left).
            style: "width: 400px; max-width: calc(100vw - 2rem); max-height: calc(100vh - 6rem); bottom: auto; left: auto; background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
            span { class: "brk tl" }
            span { class: "brk tr" }
            span { class: "brk bl" }
            span { class: "brk br" }

            QuestionsContent { font_scale }
        }
    }
}

#[component]
fn QuestionsContent(font_scale: f64) -> Element {
    let ask_user = use_context::<Signal<AskUserState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let my_id = current_user
        .read()
        .user
        .as_ref()
        .map(|user| user.id.clone());
    let pending = ask_user.read().questions_for_user(my_id.as_deref());

    rsx! {
        div {
            style: "zoom: {font_scale};",
            div {
                class: "flex items-center justify-between px-3 py-2 border-b border-gray-700/50",
                div {
                    class: "flex items-center gap-2",
                    span { class: "w-1.5 h-1.5 bg-gold", style: "border-radius: 1px;" }
                    span {
                        class: "font-mono text-[10px] text-cream font-bold",
                        style: "letter-spacing: 0.22em;",
                        "PENDING · {pending.len()}"
                    }
                }
            }
            div {
                class: "overflow-y-auto p-2 flex flex-col gap-2",
                style: "max-height: calc(100vh - 8rem);",
                if pending.is_empty() {
                    div {
                        class: "text-gray-500 text-xs text-center py-6",
                        "No pending questions"
                    }
                }
                for question in pending.iter() {
                    QuestionCard {
                        key: "{question.callback_id}",
                        agent_id: question.agent_id.clone(),
                        agent_title: question.agent_title.clone(),
                        callback_id: question.callback_id.clone(),
                        question: question.question.clone(),
                        options: question.options.clone(),
                        sub_questions: question.sub_questions.clone(),
                        purpose: question.purpose.clone(),
                    }
                }
            }
        }
    }
}

#[component]
fn QuestionCard(
    agent_id: String,
    agent_title: String,
    callback_id: String,
    question: String,
    options: Vec<String>,
    sub_questions: Vec<crate::models::SubQuestion>,
    purpose: Option<String>,
) -> Element {
    let ask_user = use_context::<Signal<AskUserState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let toasts = use_context::<Signal<ToastState>>();
    let pending_sends = use_context::<Signal<PendingSendsState>>();
    let sending = use_signal(|| false);

    let is_approval = purpose.as_deref() == Some(TOOL_APPROVAL_PURPOSE);
    let is_credential = is_credential_purpose(&purpose);
    let is_batch = sub_questions.len() > 1;

    let aid_focus = agent_id.clone();
    let on_focus = move |_| {
        ui.write().selected_node = Some(aid_focus.clone());
    };

    rsx! {
        div {
            class: "bg-gray-800/80 border border-gray-700/50 rounded-lg p-3",
            // Scope marker for the panel's open-focus lookup.
            "data-question-card": "1",

            div {
                class: "flex items-center gap-2 mb-2 pb-2 border-b border-gray-700/50",
                // Amber matches canvas question ring; purple-* remaps to sky otherwise.
                span { class: "text-amber text-xs", "?" }
                span {
                    class: "text-amber font-medium text-xs cursor-pointer hover:text-gold transition-colors",
                    onclick: on_focus,
                    "{agent_title}"
                }
                span { class: "text-gray-500 text-[10px]",
                    if is_approval {
                        "requests tool approval"
                    } else if is_credential {
                        "asks for a credential"
                    } else if is_batch {
                        "asks {sub_questions.len()} questions"
                    } else {
                        "asks"
                    }
                }
                if is_credential {
                    // Signals the input will be masked before the user pastes.
                    span {
                        class: "text-amber text-xs",
                        title: "Credential ask — input will be masked",
                        "\u{1F512}"
                    }
                }
                if !is_approval {
                    button {
                        class: "ml-auto text-gray-500 hover:text-gray-200 text-sm leading-none px-1 cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed",
                        title: "Dismiss (sends \"User declined to answer.\")",
                        disabled: sending(),
                        onclick: {
                            let agent_id = agent_id.clone();
                            let callback_id = callback_id.clone();
                            move |_| submit_user_answer(
                                ask_user,
                                pending_sends,
                                toasts,
                                sending,
                                agent_id.clone(),
                                callback_id.clone(),
                                is_credential,
                                UserAnswer::Decline,
                            )
                        },
                        "\u{00D7}"
                    }
                }
            }

            if is_approval {
                ToolApprovalControls { callback_id, preview: question }
            } else {
                // Single-question body; batches use the grouped form below instead.
                if !is_batch {
                    QuestionText {
                        text: question.clone(),
                        class: "text-gray-200 text-xs mb-3 break-words",
                    }
                }

                if is_batch {
                    BatchedQuestionForm {
                        agent_id: agent_id.clone(),
                        callback_id: callback_id.clone(),
                        sub_questions: sub_questions.clone(),
                        sending,
                    }
                } else {
                    QuestionAnswerControls {
                        agent_id: agent_id.clone(),
                        callback_id: callback_id.clone(),
                        options: options.clone(),
                        is_credential,
                        sending,
                        purpose: purpose.clone(),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{PendingQuestion, User};

    /// The contexts `App` provides, signed in as `user`.
    fn provide(user: &str, pending: Vec<PendingQuestion>) {
        use_context_provider(|| {
            let mut state = AskUserState::default();
            state.pending = pending;
            Signal::new(state)
        });
        use_context_provider(|| Signal::new(PendingSendsState::default()));
        use_context_provider(|| Signal::new(ToastState::default()));
        use_context_provider(|| Signal::new(UiState::default()));
        use_context_provider(|| {
            Signal::new(CurrentUserState {
                user: Some(User {
                    id: user.into(),
                    display_name: user.into(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        });
    }

    fn ask(user: &str, question: &str, option: &str) -> PendingQuestion {
        PendingQuestion {
            agent_id: format!("agent-{user}"),
            agent_title: format!("{user} Agent"),
            callback_id: format!("{user}-callback"),
            question: question.into(),
            options: vec![option.into()],
            sub_questions: vec![],
            target_user: Some(user.into()),
            purpose: None,
            created_at: 1.0,
        }
    }

    fn render(root: fn() -> Element) -> String {
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn session_switch_panel_hides_old_users_ask_and_renders_new_users_ask() {
        let html = render(|| {
            provide(
                "alice",
                vec![
                    ask("alice", "Alice secret question", "Alice only"),
                    ask("alice", "Alice question", "Alice option"),
                ],
            );
            rsx! { QuestionsContent { font_scale: 1.0 } }
        });
        assert!(!html.contains("Alice secret question"), "{html}");
        assert!(!html.contains("Alice only"), "{html}");
        assert!(html.contains("PENDING · 1"), "{html}");
        assert_eq!(html.matches("Alice question").count(), 1, "{html}");
        assert_eq!(html.matches("Alice option").count(), 1, "{html}");
    }

    #[test]
    fn targeted_notification_renders_question_and_selectable_options_once() {
        let html = render(|| {
            provide("alice", vec![]);
            rsx! {
                QuestionCard {
                    agent_id: "agent-1".to_string(),
                    agent_title: "Atlas".to_string(),
                    callback_id: "callback-1".to_string(),
                    question: "Which color?".to_string(),
                    options: vec!["Gold".to_string(), "Blue".to_string()],
                    sub_questions: vec![],
                    purpose: None,
                }
            }
        });
        assert_eq!(html.matches("Which color?").count(), 1, "{html}");
        assert_eq!(html.matches("Gold").count(), 1, "{html}");
        assert_eq!(html.matches("Blue").count(), 1, "{html}");
        assert_eq!(html.matches("answer-option").count(), 3, "{html}");
        assert!(!html.contains("is being asked"), "{html}");
    }
}
