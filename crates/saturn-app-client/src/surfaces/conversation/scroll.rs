#[derive(Clone, Default)]
pub(super) struct ScrollController {
    #[cfg(target_arch = "wasm32")]
    memory: std::rc::Rc<std::cell::RefCell<ScrollMemory>>,
}

#[cfg(any(target_arch = "wasm32", test))]
#[derive(Clone, Default)]
struct Position {
    top: i32,
    following: bool,
    anchor: Option<Anchor>,
}

#[cfg(any(target_arch = "wasm32", test))]
#[derive(Clone)]
struct Anchor {
    entry_id: String,
    offset: f64,
}

#[cfg(any(target_arch = "wasm32", test))]
#[derive(Default)]
struct ScrollMemory {
    current: Option<String>,
    positions: std::collections::BTreeMap<String, Position>,
    #[cfg(target_arch = "wasm32")]
    expected_top: Option<i32>,
}

#[cfg(any(target_arch = "wasm32", test))]
impl ScrollMemory {
    fn mode(&self, id: &str, controlled: bool) -> bool {
        if self.current.as_deref() != Some(id) {
            self.positions
                .get(id)
                .map_or(controlled, |position| position.following)
        } else {
            controlled
        }
    }

    fn remember(&mut self, id: &str, position: Position) {
        self.current = Some(id.into());
        self.positions.insert(id.into(), position);
    }
}

#[cfg(any(target_arch = "wasm32", test))]
fn target_top(
    position: Option<&Position>,
    following: bool,
    max: i32,
    current: i32,
    anchor_top: Option<f64>,
) -> i32 {
    if following {
        return max.max(0);
    }
    let restored = position.map_or(current, |position| {
        if let (Some(anchor), Some(top)) = (&position.anchor, anchor_top) {
            current + (top - anchor.offset).round() as i32
        } else {
            position.top
        }
    });
    restored.clamp(0, max.max(0))
}

impl ScrollController {
    pub fn apply(&self, id: &str, following: bool) -> Option<bool> {
        #[cfg(target_arch = "wasm32")]
        {
            let element = element(id)?;
            let mut memory = self.memory.borrow_mut();
            let switched = memory.current.as_deref() != Some(id);
            let restored_mode = memory.mode(id, following);
            let previous = memory.positions.get(id);
            let anchor_top = previous
                .and_then(|position| position.anchor.as_ref())
                .and_then(|anchor| entry_offset(&element, &anchor.entry_id));
            let target = target_top(
                previous,
                restored_mode,
                maximum(&element),
                if switched && previous.is_none() {
                    0
                } else {
                    element.scroll_top()
                },
                anchor_top,
            );
            memory.expected_top = Some(target);
            element.set_scroll_top(target);
            memory.remember(id, measure(&element, restored_mode));
            (restored_mode != following).then_some(restored_mode)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (id, following);
            None
        }
    }

    pub fn scrolled(&self, id: &str) -> Option<bool> {
        #[cfg(target_arch = "wasm32")]
        {
            let element = element(id)?;
            let mut memory = self.memory.borrow_mut();
            if memory
                .expected_top
                .take()
                .is_some_and(|top| (top - element.scroll_top()).abs() <= 1)
            {
                return None;
            }
            let following = maximum(&element) - element.scroll_top() <= 1;
            memory.remember(id, measure(&element, following));
            Some(following)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = id;
            None
        }
    }

    pub fn jump(&self, id: &str) {
        #[cfg(target_arch = "wasm32")]
        if let Some(element) = element(id) {
            let mut memory = self.memory.borrow_mut();
            let target = maximum(&element);
            memory.expected_top = Some(target);
            element.set_scroll_top(target);
            memory.remember(id, measure(&element, true));
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = id;
    }
}

#[cfg(target_arch = "wasm32")]
fn element(id: &str) -> Option<web_sys::HtmlElement> {
    use wasm_bindgen::JsCast;
    web_sys::window()?
        .document()?
        .get_element_by_id(id)?
        .dyn_into()
        .ok()
}

#[cfg(target_arch = "wasm32")]
fn maximum(element: &web_sys::HtmlElement) -> i32 {
    (element.scroll_height() - element.client_height()).max(0)
}

#[cfg(target_arch = "wasm32")]
fn entries(element: &web_sys::HtmlElement) -> Vec<web_sys::Element> {
    use wasm_bindgen::JsCast;
    element
        .query_selector_all("[data-entry-id]")
        .ok()
        .map_or_else(Vec::new, |nodes| {
            (0..nodes.length())
                .filter_map(|index| nodes.item(index)?.dyn_into().ok())
                .collect()
        })
}

#[cfg(target_arch = "wasm32")]
fn entry_offset(element: &web_sys::HtmlElement, id: &str) -> Option<f64> {
    entries(element)
        .into_iter()
        .find(|entry| entry.get_attribute("data-entry-id").as_deref() == Some(id))
        .map(|entry| {
            entry.get_bounding_client_rect().top() - element.get_bounding_client_rect().top()
        })
}

#[cfg(target_arch = "wasm32")]
fn measure(element: &web_sys::HtmlElement, following: bool) -> Position {
    let boundary = element.get_bounding_client_rect().top();
    let anchor = entries(element)
        .into_iter()
        .find(|entry| entry.get_bounding_client_rect().bottom() > boundary)
        .and_then(|entry| {
            Some(Anchor {
                entry_id: entry.get_attribute("data-entry-id")?,
                offset: entry.get_bounding_client_rect().top() - boundary,
            })
        });
    Position {
        top: element.scroll_top(),
        following,
        anchor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading() -> Position {
        Position {
            top: 240,
            following: false,
            anchor: Some(Anchor {
                entry_id: "entry-4".into(),
                offset: -12.0,
            }),
        }
    }

    #[test]
    fn reading_anchor_restores_exact_offset_after_prepend_or_append() {
        let position = reading();
        assert_eq!(position.anchor.as_ref().unwrap().entry_id, "entry-4");
        assert_eq!(
            target_top(Some(&position), false, 1200, 240, Some(138.0)),
            390
        );
        assert_eq!(
            target_top(Some(&position), false, 1400, 240, Some(-12.0)),
            240
        );
    }

    #[test]
    fn following_and_jump_target_bottom_and_deleted_anchor_falls_back_safely() {
        let position = reading();
        assert_eq!(
            target_top(Some(&position), true, 1200, 240, Some(138.0)),
            1200
        );
        assert_eq!(target_top(Some(&position), false, 900, 0, None), 240);
        assert_eq!(target_top(Some(&position), false, 50, 0, None), 50);
        assert_eq!(target_top(None, false, 0, 0, None), 0);
    }

    #[test]
    fn navigation_restores_independent_modes_then_controlled_jump_can_resume_following() {
        let mut memory = ScrollMemory::default();
        memory.remember("agent-a", reading());
        memory.remember(
            "agent-b",
            Position {
                top: 900,
                following: true,
                anchor: None,
            },
        );
        assert!(!memory.mode("agent-a", true));
        assert!(memory.mode("agent-b", true));
        assert!(memory.mode("unvisited", true));
        let position = memory.positions.get("agent-a").unwrap().clone();
        memory.remember("agent-a", position);
        assert!(memory.mode("agent-a", true));
        assert_eq!(memory.positions["agent-b"].top, 900);
    }
}

#[derive(Default)]
pub(super) struct OlderLoader {
    attempts: std::collections::HashMap<String, super::OlderCursor>,
}

impl OlderLoader {
    pub fn admit(
        &mut self,
        id: &str,
        cursor: Option<&super::OlderCursor>,
        ready: bool,
        near: bool,
    ) -> bool {
        let Some(cursor) = cursor else {
            return false;
        };
        if !ready || !near || self.attempts.get(id).is_some_and(|old| old == cursor) {
            return false;
        }
        self.attempts.insert(id.to_owned(), cursor.clone());
        true
    }
}

impl ScrollController {
    pub fn near_start(&self, id: &str) -> bool {
        #[cfg(target_arch = "wasm32")]
        return element(id).is_some_and(|element| element.scroll_top() <= 160);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = id;
            false
        }
    }
}

#[cfg(test)]
mod pagination_tests {
    use super::OlderLoader;
    use crate::surfaces::conversation::OlderCursor;
    fn cursor(seq: Option<i64>, offset: u32, generation: u64) -> OlderCursor {
        OlderCursor {
            session: 1,
            revision: 1,
            generation,
            before_seq: seq,
            offset,
        }
    }
    #[test]
    fn canonical_cursor_progresses_independently_of_an_unchanged_first_rendered_ask() {
        let mut loader = OlderLoader::default();
        let first = cursor(Some(40), 10, 1);
        assert!(!loader.admit("a", Some(&first), true, false));
        assert!(!loader.admit("a", Some(&first), false, true));
        assert!(loader.admit("a", Some(&first), true, true));
        assert!(!loader.admit("a", Some(&first), true, true));
        let second = cursor(Some(30), 20, 1);
        assert!(loader.admit("a", Some(&second), true, true));
        assert!(!loader.admit("a", Some(&second), true, true));
        assert!(loader.admit("a", Some(&cursor(Some(20), 30, 1)), true, true));
        assert!(!loader.admit("a", Some(&cursor(Some(10), 40, 1)), false, true));
        assert!(loader.admit("a", Some(&cursor(Some(30), 20, 2)), true, true));
        assert!(!loader.admit("a", None, true, true));
    }
    #[test]
    fn legacy_offset_cursor_and_new_session_are_not_rendered_entry_ids() {
        let mut loader = OlderLoader::default();
        assert!(loader.admit("a", Some(&cursor(None, 10, 1)), true, true));
        assert!(loader.admit("a", Some(&cursor(None, 20, 1)), true, true));
        let mut next = cursor(None, 20, 1);
        next.session += 1;
        assert!(loader.admit("a", Some(&next), true, true));
        next.revision += 1;
        assert!(loader.admit("a", Some(&next), true, true));
    }
}
