use super::*;
use crate::ui::markdown::render_markdown;
use crate::ui::{ActionButton, ButtonTone};
use dioxus::prelude::*;
use std::collections::HashMap;

#[derive(Default)]
pub struct QuestionNavigation {
    selected: HashMap<String, (String, usize)>,
    positions: HashMap<String, usize>,
}

impl QuestionNavigation {
    pub fn select(&mut self, conversation: String, request: String) {
        self.selected.insert(conversation, (request, 0));
    }

    fn active(&self, conversation: &str, ids: &[String], restored: Option<&String>) -> usize {
        if let Some(index) = restored.and_then(|id| ids.iter().position(|item| item == id)) {
            return index;
        }
        let Some((id, index)) = self.selected.get(conversation) else {
            return 0;
        };
        ids.iter().position(|item| item == id).unwrap_or({
            if *index < ids.len() {
                *index
            } else {
                0
            }
        })
    }
}

fn batch(entry: &TranscriptEntry) -> Option<&str> {
    match entry {
        TranscriptEntry::Request(request)
            if matches!(request.content, RequestContent::Questions(_))
                && !matches!(request.state, RequestState::Resolved { .. }) =>
        {
            Some(&request.id)
        }
        _ => None,
    }
}

pub(super) fn use_batches(
    display: &mut ConversationDisplay,
    mut navigation: Signal<QuestionNavigation>,
    minimized: &[MinimizedRequest],
    restored: Option<&String>,
) -> Option<(String, Element)> {
    let ids: Vec<_> = display
        .entries
        .iter()
        .filter_map(batch)
        .map(str::to_owned)
        .collect();
    let conversation = display.id.clone();
    let index = navigation.read().active(&conversation, &ids, restored);
    let active = ids.get(index).cloned();
    let rendered = use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(None)));
    let before = rendered.replace(active.clone());
    let focus = before
        .as_deref()
        .filter(|id| !minimized.iter().any(|r| r.id == *id))
        .map(super::focus::FocusSnapshot::within);
    use_effect(use_reactive(
        (&conversation, &active, &index),
        move |(conversation, active, index)| {
            if let Some(id) = active {
                if let Some(snapshot) = &focus {
                    snapshot.reveal(std::slice::from_ref(&id));
                }
                let selection = (id, index);
                if navigation.peek().selected.get(&conversation) != Some(&selection) {
                    navigation.write().selected.insert(conversation, selection);
                }
            } else if navigation.peek().selected.contains_key(&conversation) {
                navigation.write().selected.remove(&conversation);
            }
        },
    ));
    let active = active?;
    display
        .entries
        .retain(|entry| batch(entry).is_none_or(|id| id == active));
    if ids.len() < 2 {
        return None;
    }
    let count = ids.len();
    let switch = move |next: usize| {
        navigation
            .write()
            .selected
            .insert(conversation.clone(), (ids[next].clone(), next));
    };
    let mut previous = switch.clone();
    let mut next = switch;
    Some((
        active,
        rsx! {
            div { class: "cv-batch-nav",
                button { r#type: "button", aria_label: "Previous batch", disabled: index == 0,
                    onclick: move |_| previous(index.saturating_sub(1)), "‹" }
                span { "Batch {index + 1} of {count}" }
                button { r#type: "button", aria_label: "Next batch", disabled: index + 1 == count,
                    onclick: move |_| next((index + 1).min(count - 1)), "›" }
            }
        },
    ))
}

impl QuestionDisplay {
    pub(super) fn complete(&self) -> bool {
        !self.draft.trim().is_empty() && !self.withholds(&self.draft)
    }
}

fn next_open(questions: &[QuestionDisplay], current: usize) -> Option<usize> {
    (1..questions.len())
        .map(|offset| (current + offset) % questions.len())
        .find(|&i| !questions[i].complete())
}

fn answer_enter(next: Option<usize>, modifiers: Modifiers, repeat: bool, composing: bool) -> bool {
    answer_shortcut(
        modifiers.ctrl() || (next.is_some() && modifiers.is_empty()),
        modifiers.shift() || modifiers.alt() || modifiers.meta(),
        repeat,
        composing,
    )
}

fn focus_control(id: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        if let Some(element) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(id))
            .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
        {
            let _ = element.focus();
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = id;
}

#[component]
pub(super) fn Questions(
    id: String,
    questions: Vec<QuestionDisplay>,
    state: RequestState,
    blocked: bool,
    mut navigation: Signal<QuestionNavigation>,
    on_intent: EventHandler<ConversationIntent>,
) -> Element {
    let index = navigation
        .read()
        .positions
        .get(&id)
        .copied()
        .unwrap_or_default()
        .min(questions.len().saturating_sub(1));
    let question = questions.get(index);
    let answered = matches!(state, RequestState::Resolved { .. });
    let count = questions.len();
    let next = next_open(&questions, index);
    let ready = !blocked && question.is_some_and(QuestionDisplay::complete);
    let select_id = id.clone();
    let select = use_callback(move |i| {
        navigation.write().positions.insert(select_id.clone(), i);
    });
    let submit_id = id.clone();
    let advance = use_callback(move |_| {
        if let Some(next) = next {
            select.call(next);
        } else {
            on_intent.call(ConversationIntent::SubmitAnswer(submit_id.clone()));
        }
    });
    let nav_id = id.clone();
    let navigate = use_callback(move |event: KeyboardEvent| {
        if count < 2 || !event.modifiers().is_empty() {
            return;
        }
        let i = match event.key() {
            Key::ArrowLeft => index.saturating_sub(1),
            Key::ArrowRight => (index + 1).min(count - 1),
            _ => return,
        };
        event.prevent_default();
        event.stop_propagation();
        select.call(i);
        focus_control(&format!("{nav_id}-tab-{i}"));
    });
    let focus = super::focus::FocusSnapshot::within(&id);
    let options = question.map_or(0, |q| q.options.len());
    let target = if options == 0 {
        format!("{id}-answer-{index}")
    } else {
        format!("{id}-option-{index}-0")
    };
    use_effect(use_reactive((&index,), move |_| {
        focus.reveal(std::slice::from_ref(&target))
    }));
    rsx! {
        if count > 1 {
            div { class: "cv-question-tabs", role: "group", aria_label: "Questions",
                onkeydown: move |event| navigate.call(event),
                for (i, item) in questions.iter().enumerate() {
                    button { key: "{i}", r#type: "button", id: "{id}-tab-{i}", aria_pressed: (index == i).to_string(),
                        aria_label: format!("Question {} of {count}: {}", i+1, crate::ui::markdown::markdown_to_plain(&item.prompt)),
                        class: if item.complete() || answered { "cv-complete" } else { "" },
                        onclick: move |_| select.call(i),
                        if item.complete() || answered { "✓" } else { "{i + 1}" }
                        span { "{crate::ui::markdown::markdown_to_plain(&item.prompt)}" }
                    }
                }
            }
        }
        for question in question.into_iter() {
            fieldset { key: "{id}-{index}", class: "cv-question", disabled: blocked,
                legend { class: "cv-sr-only", "{crate::ui::markdown::markdown_to_plain(&question.prompt)}" }
                div { class: "cv-request-markdown cv-question-prompt", {render_markdown(&question.prompt)} }
                if let RequestState::Resolved { answers, .. } = &state {
                    p { class: "cv-answer", "{answers.get(index).cloned().unwrap_or_default()}" }
                } else {
                    div { class: "cv-options", onkeydown: move |event| navigate.call(event),
                        for (oi, option) in question.options.iter().enumerate() {
                            div { class: "cv-option",
                                div { class: "cv-request-markdown cv-option-content", {render_markdown(option)} }
                                // A sibling selection target keeps Markdown links and code-copy
                                // controls out of a nested button and preserves the raw answer.
                                button { r#type: "button", class: "cv-option-select", id: "{id}-option-{index}-{oi}",
                                    aria_label: crate::ui::markdown::markdown_to_plain(option),
                                    aria_pressed: (question.draft == *option).to_string(),
                                    disabled: question.withholds(option),
                                    onkeydown: {
                                        let id = id.clone();
                                        move |event: KeyboardEvent| {
                                            if count < 2 || !event.modifiers().is_empty() { return; }
                                            let to = match event.key() {
                                                Key::ArrowUp => oi.saturating_sub(1),
                                                Key::ArrowDown => oi + 1,
                                                Key::Enter if event.is_auto_repeating() => { event.prevent_default(); return; }
                                                _ => return,
                                            };
                                            event.prevent_default(); event.stop_propagation();
                                            if to == options { focus_control(&format!("{id}-answer-{index}")); }
                                            else { focus_control(&format!("{id}-option-{index}-{to}")); }
                                        }
                                    },
                                    onclick: {
                                        let id = id.clone();
                                        let option = option.clone();
                                        move |_| {
                                            on_intent.call(ConversationIntent::AnswerDraft { request_id: id.clone(), question: index, text: option.clone() });
                                            if let Some(i) = next.filter(|_| !option.trim().is_empty()) { select.call(i); }
                                        }
                                    },
                                }
                            }
                        }
                    }
                    label { class: "cv-sr-only", r#for: format!("{id}-answer-{index}"), "Answer: {crate::ui::markdown::markdown_to_plain(&question.prompt)}" }
                    textarea { id: format!("{id}-answer-{index}"), class: "cv-input cv-answer-input", placeholder: "Your answer…", value: question.draft.clone(),
                        onkeydown: move |event: KeyboardEvent| {
                            let shortcut = answer_enter(
                                next, event.modifiers(),
                                event.is_auto_repeating(), event.is_composing(),
                            );
                            if event.key() == Key::Enter && shortcut {
                                event.prevent_default(); event.stop_propagation();
                                if ready { advance.call(()); }
                            }
                        },
                        oninput: {
                            let id = id.clone();
                            move |event| on_intent.call(ConversationIntent::AnswerDraft { request_id: id.clone(), question: index, text: event.value() })
                        }
                    }
                }
            }
        }
        if !answered && count > 0 {
            div { class: "cv-actions",
                ActionButton { label: if next.is_some() { "Next" } else if count > 1 { "Submit answers" } else { "Submit answer" }, tone: ButtonTone::Primary,
                    disabled: !ready,
                    busy: state == RequestState::Submitting,
                    onclick: move |_| advance.call(()) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(draft: &str) -> QuestionDisplay {
        QuestionDisplay {
            prompt: "Prompt".into(),
            options: vec![],
            draft: draft.into(),
            withheld: vec!["Denied".into()],
        }
    }

    #[test]
    fn plain_enter_advances_but_only_control_enter_can_submit_from_the_editor() {
        let questions = [question("First"), question("Second")];
        let next = next_open(&questions, 1);
        assert!(!answer_enter(next, Modifiers::empty(), false, false));
        assert!(answer_enter(next, Modifiers::CONTROL, false, false));
        assert!(answer_enter(Some(0), Modifiers::empty(), false, false));
    }

    #[test]
    fn next_skips_completed_answers_and_wraps_to_invalid_drafts() {
        let mut questions = [question(" Denied "), question("Choice"), question(" ")];
        assert_eq!(next_open(&questions, 0), Some(2));
        assert_eq!(next_open(&questions, 2), Some(0));
        questions[0] = question("custom");
        assert_eq!(next_open(&questions, 2), None);
    }

    #[test]
    fn batch_selection_survives_arrivals_and_is_scoped_to_the_conversation() {
        let mut navigation = QuestionNavigation::default();
        let ids: [String; 3] = ["first".into(), "second".into(), "new".into()];
        navigation.select("atlas".into(), ids[1].clone());
        assert_eq!(navigation.active("atlas", &ids, None), 1);
        assert_eq!(navigation.active("other", &ids, None), 0);
        assert_eq!(navigation.active("atlas", &ids, Some(&ids[2])), 2);
        navigation.selected.get_mut("atlas").unwrap().1 = 1;
        assert_eq!(
            navigation.active("atlas", &[ids[0].clone(), ids[2].clone()], None),
            1
        );
        assert_eq!(navigation.active("atlas", &ids[2..], None), 0);
    }
}
