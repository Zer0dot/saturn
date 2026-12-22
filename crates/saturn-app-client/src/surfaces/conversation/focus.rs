//! Read focus before a controlled DOM patch; recover only if that patch removed
//! or disabled the focused control and the browser has fallen back to BODY.
//! No autofocus on mount, background resolution, or unrelated renders.
#[derive(Default)]
pub(super) struct ConversationFocusScope {
    current: Option<String>,
    epoch: u64,
}

impl ConversationFocusScope {
    pub fn key(&mut self, id: &str) -> String {
        if self.current.as_deref() != Some(id) {
            self.current = Some(id.into());
            self.epoch = self.epoch.wrapping_add(1);
        }
        format!("{id}:{}", self.epoch)
    }
}

#[derive(Clone, Default, PartialEq)]
pub(super) struct FocusSnapshot {
    active: Option<web_sys::HtmlElement>,
    scope: Option<FocusScope>,
}

#[derive(Clone, PartialEq)]
struct FocusScope {
    element: web_sys::Element,
    attribute: &'static str,
    identity: String,
}

impl FocusSnapshot {
    pub fn within(id: &str) -> Self {
        Self::within_scope(id, None)
    }

    pub fn within_scope(id: &str, owner_id: Option<&str>) -> Self {
        use wasm_bindgen::JsCast;
        let Some(container) = crate::dom::by_id(id) else {
            return Self::default();
        };
        let active = crate::dom::active()
            .filter(|active| container.contains(Some(active)))
            .and_then(|active| active.dyn_into().ok());
        let owner = if let Some(id) = owner_id {
            let Some(owner) = crate::dom::by_id(id) else {
                return Self::default();
            };
            owner
        } else {
            container
        };
        let scope_element = owner
            .closest("[data-conversation-id]")
            .ok()
            .flatten()
            .unwrap_or(owner);
        let attribute = if scope_element.has_attribute("data-conversation-id") {
            "data-conversation-focus-scope"
        } else {
            "id"
        };
        let scope = scope_element
            .get_attribute(attribute)
            .map(|identity| FocusScope {
                element: scope_element,
                attribute,
                identity,
            });
        Self { active, scope }
    }

    pub fn was_focused(&self) -> bool {
        self.active.is_some()
    }

    pub fn reveal(&self, targets: &[String]) {
        self.restore_focus(targets, None, false);
    }

    pub fn restore(&self, targets: &[String], outside_scope: Option<&str>) {
        self.restore_focus(targets, outside_scope, true);
    }

    fn restore_focus(&self, targets: &[String], outside_scope: Option<&str>, prevent_scroll: bool) {
        let (Some(active), Some(scope)) = (&self.active, &self.scope) else {
            return;
        };
        let current = scope.element.get_attribute(scope.attribute);
        let removed_or_disabled =
            !active.is_connected() || active.matches(":disabled").unwrap_or(false);
        let body_active = crate::dom::active().is_some_and(|element| element.tag_name() == "BODY");
        if !may_restore(
            scope.element.is_connected(),
            current.as_deref(),
            &scope.identity,
            removed_or_disabled,
            body_active,
        ) {
            return;
        }
        let options = web_sys::FocusOptions::new();
        options.set_prevent_scroll(prevent_scroll);
        for id in targets {
            let Some(target) = crate::dom::element::<web_sys::HtmlElement>(id) else {
                continue;
            };
            let in_scope = scope.element.contains(Some(&target));
            if (!in_scope && outside_scope != Some(id.as_str()))
                || target.matches(":disabled").unwrap_or(false)
            {
                continue;
            }
            let _ = target.focus_with_options(&options);
            if crate::dom::active().is_some_and(|element| target.is_same_node(Some(&element))) {
                break;
            }
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub(super) struct QueueFocus {
    before: Vec<String>,
    focused: Option<String>,
    snapshot: FocusSnapshot,
}

impl QueueFocus {
    pub fn capture(queue_id: &str) -> Self {
        use wasm_bindgen::JsCast;
        let Some(queue) = crate::dom::by_id(queue_id) else {
            return Self::default();
        };
        let active = crate::dom::active();
        let mut capture = Self {
            snapshot: FocusSnapshot::within(queue_id),
            ..Self::default()
        };
        let Ok(rows) = queue.query_selector_all("[data-queue-id]") else {
            return capture;
        };
        for index in 0..rows.length() {
            let Some(row) = rows
                .item(index)
                .and_then(|node| node.dyn_into::<web_sys::Element>().ok())
            else {
                continue;
            };
            if let Some(id) = row.get_attribute("data-queue-id") {
                if active
                    .as_ref()
                    .is_some_and(|active| row.contains(Some(active)))
                {
                    capture.focused = Some(id.clone());
                }
                capture.before.push(id);
            }
        }
        capture
    }

    pub fn restore(&self, after: &[String], queue_id: &str, history_id: &str) {
        let successor = self
            .focused
            .as_ref()
            .and_then(|focused| queue_successor(&self.before, after, focused));
        let mut targets = Vec::new();
        if let Some(successor) = successor {
            targets.push(format!("{queue_id}-{successor}"));
        }
        targets.push(history_id.into());
        self.snapshot.restore(&targets, None);
    }
}

/// Recover only in the same live scope, after the patch lost focus to BODY.
fn may_restore(
    connected: bool,
    current: Option<&str>,
    expected: &str,
    removed_or_disabled: bool,
    body_active: bool,
) -> bool {
    connected && current == Some(expected) && removed_or_disabled && body_active
}

fn queue_successor<'a>(before: &[String], after: &'a [String], focused: &str) -> Option<&'a str> {
    if let Some(id) = after.iter().find(|id| id.as_str() == focused) {
        return Some(id);
    }
    let index = before.iter().position(|id| id == focused)?;
    before[index + 1..]
        .iter()
        .chain(before[..index].iter().rev())
        .find_map(|id| {
            after
                .iter()
                .find(|candidate| *candidate == id)
                .map(String::as_str)
        })
        .or_else(|| after.first().map(String::as_str))
}

#[derive(Default)]
pub(super) struct QueueAnnouncement {
    previous: Option<(String, Vec<String>)>,
}

impl QueueAnnouncement {
    pub fn update(&mut self, conversation_id: &str, after: &[String]) -> Option<String> {
        let message = self.previous.as_ref().and_then(|(id, before)| {
            if id != conversation_id {
                return Some(String::new());
            }
            let removed = before.iter().filter(|id| !after.contains(id)).count();
            match removed {
                0 => None,
                1 => Some(format!(
                    "Queued message removed from queue. {} remaining.",
                    after.len()
                )),
                _ => Some(format!(
                    "{removed} queued messages removed from queue. {} remaining.",
                    after.len()
                )),
            }
        });
        self.previous = Some((conversation_id.into(), after.into()));
        message
    }
}

/// Snapshot a native disclosure before an append changes its body structure.
pub(super) fn activity_open(id: &str) -> bool {
    crate::dom::element::<web_sys::Element>(id).is_some_and(|element| element.has_attribute("open"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|id| (*id).into()).collect()
    }

    #[test]
    fn queue_removal_prefers_next_then_previous_then_none() {
        let before = ids(&["first", "middle", "last"]);
        assert_eq!(
            queue_successor(&before, &ids(&["middle", "last"]), "first"),
            Some("middle")
        );
        assert_eq!(
            queue_successor(&before, &ids(&["first", "last"]), "middle"),
            Some("last")
        );
        assert_eq!(
            queue_successor(&before, &ids(&["first", "middle"]), "last"),
            Some("middle")
        );
        assert_eq!(queue_successor(&before, &[], "first"), None);
        assert_eq!(queue_successor(&before, &before, "middle"), Some("middle"));
    }

    #[test]
    fn navigation_invalidates_old_focus_even_if_the_dom_scope_is_reused() {
        let mut scope = ConversationFocusScope::default();
        let first_a = scope.key("agent-a");
        assert_eq!(
            scope.key("agent-a"),
            first_a,
            "ordinary renders retain scope"
        );
        let _ = scope.key("agent-b");
        let returned_a = scope.key("agent-a");
        assert_ne!(
            first_a, returned_a,
            "returning to the same agent cannot revive an old focus token"
        );
        assert!(!may_restore(true, Some(&returned_a), &first_a, true, true));
    }

    #[test]
    fn focus_recovers_only_in_the_same_live_scope_after_losing_to_body() {
        let a = Some("agent-a");
        let cases = [
            (true, a, true, true, true),
            (true, Some("agent-b"), true, true, false),
            (false, a, true, true, false),
            (true, None, true, true, false),
            (true, a, false, true, false),
            (true, a, true, false, false),
            (true, a, false, false, false),
        ];
        for (connected, current, lost, body, expected) in cases {
            assert_eq!(
                may_restore(connected, current, "agent-a", lost, body),
                expected,
                "connected={connected} current={current:?} lost={lost} body={body}"
            );
        }
    }

    #[test]
    fn announcement_tracks_real_queue_removals_not_drafts_appends_or_navigation() {
        let mut state = QueueAnnouncement::default();
        assert_eq!(state.update("a", &ids(&["first", "second"])), None);
        assert_eq!(state.update("a", &ids(&["first", "second", "third"])), None);
        assert_eq!(
            state.update("a", &ids(&["second", "third"])),
            Some("Queued message removed from queue. 2 remaining.".into())
        );
        assert_eq!(state.update("a", &ids(&["second", "third"])), None);
        assert_eq!(state.update("b", &[]), Some(String::new()));
        assert_eq!(state.update("a", &[]), Some(String::new()));
    }
}
