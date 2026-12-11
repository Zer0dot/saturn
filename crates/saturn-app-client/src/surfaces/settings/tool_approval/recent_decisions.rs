use super::{decisions_summary, section, DecisionView, DecisionsView};
use crate::ui::Disclosure;
use dioxus::prelude::*;
use std::collections::HashSet;

/// Recent decisions fetched to reconcile overlapping updates.
pub const DECISIONS_LIMIT: u32 = 20;
const VISIBLE_LIMIT: usize = 5;

#[derive(Default)]
struct History {
    visible: Option<Vec<DecisionView>>,
    pending: Option<Vec<DecisionView>>,
    previous_ids: HashSet<String>,
    new_count: usize,
    count_is_lower_bound: bool,
}

impl History {
    fn receive(&mut self, rows: &[DecisionView], reading: bool) {
        let next: Vec<_> = rows.iter().take(VISIBLE_LIMIT).cloned().collect();
        let ids: HashSet<_> = rows
            .iter()
            .take(DECISIONS_LIMIT as usize)
            .map(|row| row.id.clone())
            .collect();
        if self.visible.is_none() || (!reading && self.pending.is_none()) {
            self.visible = Some(next);
            self.new_count = 0;
            self.count_is_lower_bound = false;
        } else {
            // A full window without overlap may have missed intervening arrivals.
            self.count_is_lower_bound |=
                ids.len() == DECISIONS_LIMIT as usize && ids.is_disjoint(&self.previous_ids);
            // A late completion can insert below the newest fetched decision.
            self.new_count = self
                .new_count
                .saturating_add(ids.difference(&self.previous_ids).count());
            let same_rows = self.visible.as_ref().is_some_and(|visible| {
                visible.iter().map(|r| &r.id).eq(next.iter().map(|r| &r.id))
            });
            self.pending = (!same_rows).then_some(next);
        }
        self.previous_ids = ids;
    }

    fn show_latest(&mut self) {
        if let Some(rows) = self.pending.take() {
            self.visible = Some(rows);
        }
        self.new_count = 0;
        self.count_is_lower_bound = false;
    }

    fn latest_label(&self) -> String {
        match (self.new_count, self.count_is_lower_bound) {
            (0, _) => "Show latest".into(),
            (count, true) => format!("{count}+ new"),
            (count, false) => format!("{count} new"),
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn document() -> Option<web_sys::Document> {
    web_sys::window()?.document()
}

#[cfg(target_arch = "wasm32")]
fn is_reading(id: &str, viewport_id: &str) -> bool {
    let Some(doc) = document() else { return false };
    let Some(disclosure) = doc.get_element_by_id(id) else {
        return false;
    };
    if !disclosure.has_attribute("open")
        || doc
            .active_element()
            .is_some_and(|active| disclosure.contains(Some(&active)))
    {
        return true;
    }
    let Some(viewport) = doc.get_element_by_id(viewport_id) else {
        return false;
    };
    viewport.scroll_top() > 0
        || doc.get_selection().ok().flatten().is_some_and(|selection| {
            !selection.is_collapsed()
                && (viewport.contains(selection.anchor_node().as_ref())
                    || viewport.contains(selection.focus_node().as_ref())
                    || selection
                        .contains_node_with_allow_partial_containment(&viewport, true)
                        .unwrap_or(false))
        })
}

#[cfg(not(target_arch = "wasm32"))]
fn is_reading(_: &str, _: &str) -> bool {
    false
}

#[cfg(target_arch = "wasm32")]
fn reveal_top(viewport_id: &str, action_id: &str) {
    use wasm_bindgen::JsCast;
    let Some(doc) = document() else { return };
    let Some(viewport) = doc.get_element_by_id(viewport_id) else {
        return;
    };
    viewport.set_scroll_top(0);
    if doc
        .active_element()
        .is_some_and(|element| element.id() == action_id || viewport.contains(Some(&element)))
    {
        if let Ok(viewport) = viewport.dyn_into::<web_sys::HtmlElement>() {
            let options = web_sys::FocusOptions::new();
            options.set_prevent_scroll(true);
            let _ = viewport.focus_with_options(&options);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn reveal_top(_: &str, _: &str) {}

#[component]
pub fn RecentDecisions(id: String, state: DecisionsView, on_refresh: EventHandler<()>) -> Element {
    let mut history = use_signal(|| {
        let mut history = History::default();
        if let DecisionsView::Ready(rows) = &state {
            history.receive(rows, false);
        }
        history
    });
    let viewport_id = format!("{id}-viewport");
    let action_id = format!("{id}-new");
    let feed_id = id.clone();
    let feed_viewport = viewport_id.clone();
    use_effect(use_reactive((&state,), move |(state,)| {
        if let DecisionsView::Ready(rows) = state {
            let reading = is_reading(&feed_id, &feed_viewport);
            history.write().receive(&rows, reading);
        }
    }));

    let view = history.read();
    let rows = view.visible.as_deref().unwrap_or_default();
    let summary = match (&state, &view.visible) {
        (DecisionsView::Loading, None) => "Loading…".into(),
        (DecisionsView::Failed, None) => "Unavailable".into(),
        _ => decisions_summary(rows.len(), rows.iter().filter(|row| row.blocked).count()),
    };
    let latest_label = view.pending.as_ref().map(|_| view.latest_label());
    let scroll_target = viewport_id.clone();
    let action_target = action_id.clone();
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-tool-approval.css") }
        Disclosure { id, storage_key: section::DECISIONS, title: "Recent decisions", summary, default_open: true,
            div { class: "ta-decisions",
                div { class: "ta-decisions-actions",
                    button { class: "ui-button ta-decisions-button", r#type: "button", onclick: move |_| on_refresh.call(()), "Refresh decisions" }
                    div { class: "ta-decisions-new", aria_live: "polite",
                        if let Some(label) = latest_label {
                            button { id: action_id, class: "ui-button ta-decisions-button", r#type: "button",
                                onclick: move |_| {
                                    reveal_top(&scroll_target, &action_target);
                                    history.write().show_latest();
                                },
                                "{label}"
                            }
                        }
                    }
                }
                div { id: viewport_id, class: "ta-decisions-viewport", role: "region", aria_label: "Decision history", tabindex: "0",
                    if !rows.is_empty() {
                        ul { class: "ta-decisions-list", role: "list",
                            for row in rows {
                                li { key: "{row.id}", tabindex: "0", "data-decision-id": "{row.id}",
                                    "data-decision": if row.blocked { "block" } else { "allow" },
                                    div { class: "ta-decision-meta",
                                        strong { if row.blocked { "Blocked" } else { "Allowed" } }
                                        code { "{row.tool}" }
                                        span { class: "ta-decision-detail", "{row.detail}" }
                                    }
                                    p { code { "{row.summary}" } }
                                    p { class: "ta-decision-detail", "{row.reason}" }
                                }
                            }
                        }
                    } else if view.visible.is_some() {
                        p { class: "ta-decision-detail", "No decisions yet." }
                    } else if matches!(state, DecisionsView::Loading) {
                        p { role: "status", "Loading decisions…" }
                    }
                }
                if matches!(state, DecisionsView::Failed) {
                    p { class: "ta-decisions-error", role: "alert", "Could not load decisions." }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(newest: u32, count: u32) -> Vec<DecisionView> {
        (0..count)
            .map(|i| DecisionView {
                id: (newest - i).to_string(),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn decision_history_follows_newest_at_rest() {
        let mut history = History::default();
        history.receive(&rows(20, 20), false);
        assert_eq!(history.visible.as_ref(), Some(&rows(20, 5)));
        history.receive(&rows(22, 20), false);
        assert_eq!(history.visible.as_ref(), Some(&rows(22, 5)));
        assert!(history.pending.is_none());
    }

    #[test]
    fn reading_freezes_five_rows_past_eviction_until_latest_is_requested() {
        let mut history = History::default();
        history.receive(&rows(20, 20), false);
        history.receive(&rows(23, 20), true);
        history.receive(&rows(23, 20), true);
        history.receive(&rows(39, 20), false);
        history.receive(&rows(43, 20), false);
        assert_eq!(history.visible.as_ref(), Some(&rows(20, 5)));
        assert_eq!(history.new_count, 23);
        assert_eq!(history.pending.as_ref(), Some(&rows(43, 5)));
        history.show_latest();
        assert_eq!(history.visible.as_ref(), Some(&rows(43, 5)));
        assert!(history.pending.is_none());
        assert_eq!(history.new_count, 0);
    }

    #[test]
    fn a_full_nonoverlapping_window_reports_a_lower_bound_until_revealed() {
        let mut history = History::default();
        history.receive(&rows(20, 20), false);
        history.receive(&rows(45, 20), true);
        assert_eq!(history.latest_label(), "20+ new");
        assert_eq!(history.visible.as_ref(), Some(&rows(20, 5)));
        history.receive(&rows(47, 20), true);
        assert_eq!(history.latest_label(), "22+ new");

        history.show_latest();
        history.receive(&rows(48, 20), true);
        assert_eq!(history.latest_label(), "1 new");
    }

    #[test]
    fn late_decisions_below_the_newest_are_counted_once_while_reading() {
        let mut history = History::default();
        let original = rows(20, 20);
        history.receive(&original, false);

        let mut refreshed = original.clone();
        refreshed.insert(2, rows(21, 1).remove(0));
        refreshed.truncate(20);
        history.receive(&refreshed, true);
        history.receive(&refreshed, true);
        assert_eq!(history.new_count, 1);

        refreshed.insert(4, rows(22, 1).remove(0));
        refreshed.truncate(20);
        history.receive(&refreshed, false);
        assert_eq!(history.new_count, 2);
        assert_eq!(history.visible.as_deref(), Some(&original[..5]));

        history.show_latest();
        assert_eq!(history.visible.as_deref(), Some(&refreshed[..5]));
        assert_eq!(history.new_count, 0);
    }

    #[test]
    fn an_unchanged_refresh_does_not_interrupt_reading() {
        let mut history = History::default();
        history.receive(&rows(20, 20), false);
        let mut refresh = rows(20, 20);
        refresh[0].detail = "different relative time".into();
        history.receive(&refresh, true);
        assert_eq!(history.visible.as_ref(), Some(&rows(20, 5)));
        assert!(history.pending.is_none());
        assert_eq!(history.new_count, 0);
    }
}
