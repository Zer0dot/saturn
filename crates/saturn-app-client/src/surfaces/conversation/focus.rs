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
    #[cfg(target_arch = "wasm32")]
    active: Option<web_sys::HtmlElement>,
    #[cfg(target_arch = "wasm32")]
    scope: Option<FocusScope>,
}

#[cfg(target_arch = "wasm32")]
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
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::JsCast;
            let Some(document) = document() else {
                return Self::default();
            };
            let Some(container) = document.get_element_by_id(id) else {
                return Self::default();
            };
            let active = document
                .active_element()
                .filter(|active| container.contains(Some(active)))
                .and_then(|active| active.dyn_into().ok());
            let owner = if let Some(id) = owner_id {
                let Some(owner) = document.get_element_by_id(id) else {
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
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (id, owner_id);
            Self::default()
        }
    }

    pub fn was_focused(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        return self.active.is_some();
        #[cfg(not(target_arch = "wasm32"))]
        false
    }

    pub fn reveal(&self, targets: &[String]) {
        self.restore_focus(targets, None, false);
    }

    pub fn restore(&self, targets: &[String], composer_focus_id: Option<&str>) {
        self.restore_focus(targets, composer_focus_id, true);
    }

    fn restore_focus(
        &self,
        targets: &[String],
        composer_focus_id: Option<&str>,
        prevent_scroll: bool,
    ) {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::JsCast;
            let Some(active) = &self.active else { return };
            let Some(document) = document() else { return };
            let Some(scope) = &self.scope else { return };
            let current_identity = scope.element.get_attribute(scope.attribute);
            if !scope_matches(
                &scope.identity,
                current_identity.as_deref(),
                scope.element.is_connected(),
            ) {
                return;
            }
            let removed_or_disabled =
                !active.is_connected() || active.matches(":disabled").unwrap_or(false);
            let body_active = document
                .active_element()
                .is_some_and(|element| element.tag_name() == "BODY");
            if !should_restore(removed_or_disabled, body_active) {
                return;
            }
            let options = web_sys::FocusOptions::new();
            options.set_prevent_scroll(prevent_scroll);
            for id in targets {
                if let Some(target) = document
                    .get_element_by_id(id)
                    .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok())
                {
                    let in_scope = scope.element.contains(Some(&target));
                    let explicit_composer = composer_focus_id == Some(id.as_str());
                    if (!in_scope && !explicit_composer)
                        || target.matches(":disabled").unwrap_or(false)
                    {
                        continue;
                    }
                    let _ = target.focus_with_options(&options);
                    if document
                        .active_element()
                        .is_some_and(|element| target.is_same_node(Some(&element)))
                    {
                        break;
                    }
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = (targets, composer_focus_id, prevent_scroll);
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
        #[cfg(target_arch = "wasm32")]
        {
            let Some(document) = document() else {
                return Self::default();
            };
            let Some(queue) = document.get_element_by_id(queue_id) else {
                return Self::default();
            };
            let active = document.active_element();
            let mut capture = Self {
                snapshot: FocusSnapshot::within(queue_id),
                ..Self::default()
            };
            if let Ok(rows) = queue.query_selector_all("[data-queue-id]") {
                use wasm_bindgen::JsCast;
                for index in 0..rows.length() {
                    if let Some(row) = rows
                        .item(index)
                        .and_then(|node| node.dyn_into::<web_sys::Element>().ok())
                    {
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
                }
            }
            capture
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = queue_id;
            Self::default()
        }
    }

    pub fn restore(
        &self,
        after: &[String],
        queue_id: &str,
        composer_focus_id: Option<&str>,
        history_id: &str,
    ) {
        let successor = self
            .focused
            .as_ref()
            .and_then(|focused| queue_successor(&self.before, after, focused));
        let mut targets = Vec::new();
        if let Some(successor) = successor {
            targets.push(format!("{queue_id}-{successor}"));
        }
        if let Some(composer_focus_id) = composer_focus_id {
            targets.push(composer_focus_id.into());
        }
        targets.push(history_id.into());
        self.snapshot.restore(&targets, composer_focus_id);
    }
}

#[cfg(target_arch = "wasm32")]
fn document() -> Option<web_sys::Document> {
    web_sys::window()?.document()
}

#[cfg(any(target_arch = "wasm32", test))]
fn scope_matches(expected: &str, current: Option<&str>, connected: bool) -> bool {
    connected && current == Some(expected)
}

#[cfg(any(target_arch = "wasm32", test))]
fn should_restore(removed_or_disabled: bool, body_active: bool) -> bool {
    removed_or_disabled && body_active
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
    #[cfg(target_arch = "wasm32")]
    {
        document()
            .and_then(|document| document.get_element_by_id(id))
            .is_some_and(|element| element.has_attribute("open"))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = id;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|id| (*id).into()).collect()
    }

    #[test]
    fn queue_removal_prefers_next_then_previous_then_composer_fallback() {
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
    fn focus_recovery_requires_lost_control_and_body_not_focus_elsewhere() {
        assert!(should_restore(true, true));
        assert!(!should_restore(false, true));
        assert!(!should_restore(true, false));
        assert!(!should_restore(false, false));
    }

    #[test]
    fn navigation_invalidates_old_focus_even_if_the_dom_scope_is_reused() {
        assert!(scope_matches("agent-a", Some("agent-a"), true));
        assert!(!scope_matches("agent-a", Some("agent-b"), true));
        assert!(!scope_matches("agent-a", Some("agent-a"), false));
        assert!(!scope_matches("agent-a", None, true));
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
        assert!(!scope_matches(&first_a, Some(&returned_a), true));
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
