use super::ConversationIntent;
use crate::dom::{element, ResizeWatch};
use dioxus::prelude::EventHandler;
use std::{cell::RefCell, rc::Rc};
use web_sys::HtmlElement;

#[derive(Clone, Default)]
pub(super) struct ScrollController {
    memory: Rc<RefCell<ScrollMemory>>,
    watch: Rc<RefCell<Option<GeometryWatch>>>,
    history: Rc<RefCell<OlderLoader>>,
    asks: Rc<RefCell<OlderLoader>>,
}

#[derive(Clone, Default)]
struct Position {
    top: i32,
    following: bool,
    anchor: Option<Anchor>,
    maximum: i32,
    viewport: i32,
}

#[derive(Clone)]
struct Anchor {
    entry_id: String,
    offset: f64,
}

#[derive(Default)]
struct ScrollMemory {
    upward: u64,
    current: Option<String>,
    positions: std::collections::BTreeMap<String, Position>,
}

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

    // Native scroll events can arrive after the next render or resize. With
    // CSS anchoring disabled only a range clamp explains movement we didn't write.
    fn movement(&self, id: &str, top: i32, max: i32, viewport: i32) -> Option<bool> {
        let previous = self.positions.get(id)?;
        // WebKit at fractional zoom can report an endpoint one pixel beyond
        // scrollHeight - clientHeight. Compare in range without treating the
        // pixel *below* the endpoint as equivalent (a real upward gesture).
        if self.current.as_deref() != Some(id)
            || top == previous.top
            || top.min(max) == previous.top.min(previous.maximum).min(max)
        {
            return None;
        }
        // At fractional scale scrollTop truncates while the range rounds.
        // A tolerance outside a clamp would swallow one-pixel gestures.
        if previous.maximum > max && previous.top >= max && top.abs_diff(max) <= 1 {
            return None;
        }
        // A cleared composer can expand the viewport before its echo arrives.
        let growth = viewport - previous.viewport;
        if previous.following
            && growth > 0
            && top < previous.top
            && top.abs_diff((previous.maximum - growth).max(0)) <= 1
        {
            return None;
        }
        // The stream may have grown since a downward gesture hit the end.
        Some(top > previous.top && top >= previous.maximum.min(max) - 1)
    }

    fn remember(&mut self, id: &str, position: Position) {
        self.current = Some(id.into());
        self.positions.insert(id.into(), position);
    }
}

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
        apply(&self.memory, id, following)
    }

    pub fn observe(&self, id: &str, on_intent: EventHandler<ConversationIntent>) {
        let mut watch = self.watch.borrow_mut();
        if watch.as_ref().is_some_and(|watch| watch.id == id) {
            return;
        }
        *watch = GeometryWatch::new(id, &self.memory, on_intent);
    }

    pub fn suspend(&self) {
        self.watch.borrow_mut().take();
        self.memory.borrow_mut().current = None;
    }

    pub fn scrolled(&self, id: &str) -> Option<bool> {
        let element = element::<HtmlElement>(id)?;
        let mut memory = self.memory.borrow_mut();
        let before = memory.positions.get(id)?.following;
        let following = capture_movement(&mut memory, id, &element, maximum(&element))?;
        (before != following).then_some(following)
    }

    pub fn lost_anchor(&self, id: &str, entries: &[super::TranscriptEntry]) -> bool {
        self.memory
            .borrow()
            .positions
            .get(id)
            .and_then(|p| p.anchor.as_ref())
            .is_some_and(|anchor| !entries.iter().any(|row| row.id() == anchor.entry_id))
    }

    pub fn jump(&self, id: &str) {
        if let Some(element) = element::<HtmlElement>(id) {
            let mut memory = self.memory.borrow_mut();
            let target = maximum(&element);
            element.set_scroll_top(target);
            memory.remember(id, measure(&element, true, target));
        }
    }

    /// Requests the next older history and ask pages once each is near view.
    pub fn preload_older(
        &self,
        id: &str,
        cursor: Option<&super::OlderCursor>,
        ready: bool,
        asks: Option<&super::OlderAsksDisplay>,
        on_intent: EventHandler<ConversationIntent>,
    ) {
        let near = |boundary: Option<&str>| {
            element::<HtmlElement>(id).is_some_and(|element| {
                let distance = boundary
                    .and_then(|entry| entry_offset(&element, entry))
                    .map_or(element.scroll_top() as f64, |top| -top);
                within_runway(distance, element.client_height())
            })
        };
        self.admit_older(id, cursor, ready, asks, near, |intent| {
            on_intent.call(intent)
        });
    }

    fn admit_older(
        &self,
        id: &str,
        cursor: Option<&super::OlderCursor>,
        ready: bool,
        asks: Option<&super::OlderAsksDisplay>,
        near: impl Fn(Option<&str>) -> bool,
        mut emit: impl FnMut(ConversationIntent),
    ) {
        if self.admit(&self.history, id, cursor, ready, ready && near(None)) {
            emit(ConversationIntent::LoadOlder);
        }
        if let Some(page) = asks {
            let ready = page.ready();
            let near = ready && near(page.boundary.as_deref());
            if self.admit(&self.asks, id, Some(&page.cursor), ready, near) {
                emit(ConversationIntent::LoadOlderAsks);
            }
        }
    }

    // The loader borrow must end before the caller emits its intent.
    fn admit(
        &self,
        loader: &RefCell<OlderLoader>,
        id: &str,
        cursor: Option<&super::OlderCursor>,
        ready: bool,
        near: bool,
    ) -> bool {
        let upward = self.memory.borrow().upward;
        let mut loader = loader.borrow_mut();
        if loader.upward != upward {
            loader.upward = upward;
            loader.resume();
        }
        loader.admit(id, cursor, ready, near)
    }

    pub fn asks_paused(&self) -> bool {
        self.asks.borrow().paused()
    }

    /// Click handler that resumes a paused loader and requests its next page.
    pub fn resume_older(
        &self,
        asks: bool,
        on_intent: EventHandler<ConversationIntent>,
    ) -> impl FnMut(dioxus::prelude::MouseEvent) + 'static {
        let (loader, intent) = if asks {
            (self.asks.clone(), ConversationIntent::LoadOlderAsks)
        } else {
            (self.history.clone(), ConversationIntent::LoadOlder)
        };
        move |_| {
            loader.borrow_mut().resume();
            on_intent.call(intent.clone());
        }
    }
}

fn capture_movement(
    memory: &mut ScrollMemory,
    id: &str,
    element: &HtmlElement,
    max: i32,
) -> Option<bool> {
    let top = element.scroll_top();
    let following = memory.movement(id, top, max, element.client_height())?;
    if top < memory.positions.get(id)?.top {
        memory.upward = memory.upward.wrapping_add(1);
    }
    if following && top < max {
        element.set_scroll_top(max);
    }
    memory.remember(id, measure(element, following, max));
    Some(following)
}

fn apply(memory: &RefCell<ScrollMemory>, id: &str, following: bool) -> Option<bool> {
    let element = element::<HtmlElement>(id)?;
    let mut memory = memory.borrow_mut();
    sync_range(&element);
    let max = maximum(&element);
    if let Some(mode) = capture_movement(&mut memory, id, &element, max) {
        return (mode != following).then_some(mode);
    }
    let restored_mode = memory.mode(id, following);
    let previous = memory.positions.get(id);
    let anchor_top = if restored_mode {
        None
    } else {
        previous
            .and_then(|position| position.anchor.as_ref())
            .and_then(|anchor| entry_offset(&element, &anchor.entry_id))
    };
    let current = element.scroll_top().min(max);
    let target = target_top(
        previous,
        restored_mode,
        max,
        if previous.is_none() { 0 } else { current },
        anchor_top,
    );
    if target != current {
        element.set_scroll_top(target);
    }
    let position = if anchor_top.is_some() {
        Position {
            top: element.scroll_top(),
            maximum: max,
            viewport: element.client_height(),
            following: false,
            anchor: previous.and_then(|p| p.anchor.clone()),
        }
    } else {
        measure(&element, restored_mode, max)
    };
    memory.remember(id, position);
    (restored_mode != following).then_some(restored_mode)
}

struct GeometryWatch {
    id: String,
    range: HtmlElement,
    _resize: ResizeWatch,
}

impl GeometryWatch {
    fn new(
        id: &str,
        memory: &Rc<RefCell<ScrollMemory>>,
        on_intent: EventHandler<ConversationIntent>,
    ) -> Option<Self> {
        let port = element::<HtmlElement>(id)?;
        let range = transcript_range(&port)?;
        let content = port.query_selector(".cv-transcript-content").ok().flatten();
        let targets: Vec<&web_sys::Element> = [Some(port.as_ref()), content.as_ref()]
            .into_iter()
            .flatten()
            .collect();
        let weak = Rc::downgrade(memory);
        let identity = id.to_owned();
        let resize = ResizeWatch::new(&targets, move |_| {
            let Some(memory) = weak.upgrade() else {
                return;
            };
            let Some(following) = memory
                .borrow()
                .positions
                .get(&identity)
                .map(|p| p.following)
            else {
                return;
            };
            if let Some(following) = apply(&memory, &identity, following) {
                on_intent.call(ConversationIntent::ReadingPositionChanged {
                    conversation_id: identity.clone(),
                    following,
                });
            }
        })?;
        Some(Self {
            id: id.into(),
            range,
            _resize: resize,
        })
    }
}

impl Drop for GeometryWatch {
    fn drop(&mut self) {
        let _ = self.range.style().remove_property("min-height");
    }
}

fn transcript_range(port: &HtmlElement) -> Option<HtmlElement> {
    use wasm_bindgen::JsCast;
    port.query_selector(":scope > .cv-transcript-range")
        .ok()??
        .dyn_into()
        .ok()
}

fn sync_range(port: &HtmlElement) {
    // WebKit clamps scrollTop as keyed rows are removed, before insertion.
    // Round up: offsetHeight truncation can still lose a pixel at zoom.
    let Some(range) = transcript_range(port) else {
        return;
    };
    let Some(content) = range.first_element_child() else {
        return;
    };
    let height = content.get_bounding_client_rect().height().ceil();
    let _ = range
        .style()
        .set_property("min-height", &format!("{height}px"));
}

fn maximum(element: &HtmlElement) -> i32 {
    (element.scroll_height() - element.client_height()).max(0)
}

fn entry_offset(element: &HtmlElement, id: &str) -> Option<f64> {
    let id = id.replace('\\', "\\\\").replace('"', "\\\"");
    let entry = element
        .query_selector(&format!(r#"[data-entry-id="{id}"]"#))
        .ok()??;
    Some(entry.get_bounding_client_rect().top() - element.get_bounding_client_rect().top())
}

fn reading_anchor(element: &HtmlElement) -> Option<Anchor> {
    use wasm_bindgen::JsCast;
    let boundary = element.get_bounding_client_rect().top();
    let nodes = element.query_selector_all("[data-entry-id]").ok()?;
    let (mut start, mut end) = (0, nodes.length());
    while start < end {
        let mid = start + (end - start) / 2;
        let entry = nodes.item(mid)?.dyn_into::<web_sys::Element>().ok()?;
        if entry.get_bounding_client_rect().bottom() <= boundary {
            start = mid + 1;
        } else {
            end = mid;
        }
    }
    let entry = nodes.item(start)?.dyn_into::<web_sys::Element>().ok()?;
    Some(Anchor {
        entry_id: entry.get_attribute("data-entry-id")?,
        offset: entry.get_bounding_client_rect().top() - boundary,
    })
}

fn measure(element: &HtmlElement, following: bool, maximum: i32) -> Position {
    Position {
        top: element.scroll_top(),
        following,
        maximum,
        viewport: element.client_height(),
        anchor: if following {
            None
        } else {
            reading_anchor(element)
        },
    }
}

#[derive(Default)]
pub(super) struct OlderLoader {
    last: Option<(String, super::OlderCursor)>,
    fills: u8,
    upward: u64,
}

impl OlderLoader {
    pub fn resume(&mut self) {
        self.fills = 0;
    }

    fn admit(
        &mut self,
        id: &str,
        cursor: Option<&super::OlderCursor>,
        ready: bool,
        near: bool,
    ) -> bool {
        let Some(cursor) = cursor else {
            return false;
        };
        if let Some((agent, old)) = &self.last {
            if agent != id
                || (old.session, old.revision, old.generation)
                    != (cursor.session, cursor.revision, cursor.generation)
            {
                self.resume();
            } else if old == cursor {
                return false;
            }
        }
        if !ready || !near || self.paused() {
            return false;
        }
        self.last = Some((id.to_owned(), cursor.clone()));
        self.fills += 1;
        true
    }

    // Coalesced tool rows may not extend the scroll range at all.
    pub fn paused(&self) -> bool {
        self.fills >= 4
    }
}

fn within_runway(distance: f64, height: i32) -> bool {
    height > 0 && distance <= (height * 3).clamp(1200, 3200) as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surfaces::conversation::OlderCursor;

    fn following(top: i32, maximum: i32, viewport: i32) -> Position {
        Position {
            top,
            maximum,
            viewport,
            following: true,
            anchor: None,
        }
    }

    fn reading() -> Position {
        Position {
            top: 240,
            maximum: 900,
            viewport: 600,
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
    fn resize_preserves_reader_intent_even_if_layout_clamps_scroll_to_bottom() {
        let mut memory = ScrollMemory::default();
        memory.remember("a", reading());
        assert!(memory.mode("a", true));
        assert_eq!(memory.movement("a", 180, 180, 600), None);
        assert_eq!(
            target_top(memory.positions.get("a"), false, 1200, 240, Some(88.0)),
            340
        );
        assert_eq!(
            target_top(memory.positions.get("a"), false, 1200, 340, Some(-12.0)),
            340
        );
        assert_eq!(memory.movement("a", 900, 960, 600), Some(true));
    }

    #[test]
    fn composer_collapse_before_echo_insertion_does_not_leave_follow_mode() {
        let mut memory = ScrollMemory::default();
        memory.remember("a", following(6659, 6659, 589));
        assert_eq!(memory.movement("a", 6639, 6727, 610), None);
        assert_eq!(memory.movement("a", 6638, 6727, 610), None);
        assert_eq!(memory.movement("a", 6658, 6727, 610), Some(false));
        assert_eq!(memory.movement("a", 6638, 6727, 589), Some(false));
    }

    #[test]
    fn webkit_wheel_endpoint_stays_following_until_the_reader_moves_up() {
        let mut memory = ScrollMemory::default();
        memory.remember("a", reading());
        assert_eq!(memory.movement("a", 901, 900, 600), Some(true));
        memory.remember("a", following(901, 900, 600));
        assert_eq!(memory.movement("a", 901, 900, 600), None);
        assert_eq!(memory.movement("a", 901, 940, 600), None);
        assert_eq!(memory.movement("a", 900, 900, 600), None);
        assert_eq!(memory.movement("a", 900, 940, 600), None);
        assert_eq!(memory.movement("a", 899, 900, 600), Some(false));
    }

    #[test]
    fn fractional_bottom_clamp_preserves_following_without_masking_one_pixel_scrolls() {
        let mut memory = ScrollMemory::default();
        memory.remember("a", following(450, 450, 600));
        assert_eq!(memory.movement("a", 396, 397, 600), None);
        assert_eq!(memory.movement("a", 395, 397, 600), Some(false));
        assert_eq!(memory.movement("a", 449, 450, 600), Some(false));
        memory.remember("a", reading());
        assert_eq!(memory.movement("a", 179, 180, 600), None);
        assert_eq!(memory.movement("a", 239, 800, 600), Some(false));
    }

    #[test]
    fn upward_motion_wins_over_stream_growth_even_before_scroll_event() {
        let mut memory = ScrollMemory::default();
        memory.remember("a", following(900, 900, 600));
        assert_eq!(memory.movement("a", 900, 960, 600), None);
        assert_eq!(memory.movement("a", 899, 960, 600), Some(false));
        assert_eq!(memory.movement("a", 790, 800, 600), Some(false));
        assert_eq!(memory.movement("b", 790, 800, 600), None);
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
        memory.remember("agent-b", following(900, 900, 600));
        assert!(!memory.mode("agent-a", true));
        assert!(memory.mode("agent-b", true));
        assert!(memory.mode("unvisited", true));
        let position = memory.positions.get("agent-a").unwrap().clone();
        memory.remember("agent-a", position);
        assert!(memory.mode("agent-a", true));
        assert_eq!(memory.positions["agent-b"].top, 900);
    }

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
    fn runway_scales_with_the_viewport_and_caps_stationary_fills() {
        assert!(within_runway(2100.0, 700));
        assert!(!within_runway(2101.0, 700));
        assert!(within_runway(1200.0, 300));
        assert!(!within_runway(3201.0, 2000));
        assert!(!within_runway(0.0, 0));
        let mut loader = OlderLoader::default();
        for n in 1..=4 {
            assert!(loader.admit("a", Some(&cursor(None, n, 1)), true, true));
        }
        let next = cursor(None, 5, 1);
        assert!(!loader.admit("a", Some(&next), true, true));
        loader.resume();
        assert!(loader.admit("a", Some(&next), true, true));
        loader.resume();
        assert!(!loader.admit("a", Some(&next), true, true));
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
    fn each_loader_emits_its_own_intent_and_upward_scroll_resumes_both() {
        use ConversationIntent::{LoadOlder, LoadOlderAsks};
        let scroll = ScrollController::default();
        let asks = crate::surfaces::conversation::OlderAsksDisplay {
            cursor: cursor(Some(40), 10, 1),
            boundary: Some("ask-1".into()),
            has_older: true,
            loading: false,
            error: None,
        };
        let mut n = 0;
        let mut run = |near: &dyn Fn(Option<&str>) -> bool| {
            n += 1;
            let history = cursor(None, n, 1);
            let mut asks = asks.clone();
            asks.cursor = cursor(Some(40), n, 1);
            let mut emitted = Vec::new();
            scroll.admit_older("a", Some(&history), true, Some(&asks), near, |intent| {
                emitted.push(intent)
            });
            emitted
        };
        assert_eq!(run(&|boundary| boundary.is_none()), [LoadOlder]);
        assert_eq!(run(&|boundary| boundary == Some("ask-1")), [LoadOlderAsks]);
        assert_eq!(run(&|_| true), [LoadOlder, LoadOlderAsks]);
        assert_eq!(run(&|_| true), [LoadOlder, LoadOlderAsks]);
        assert_eq!(run(&|_| true), [LoadOlder, LoadOlderAsks]);
        assert!(
            run(&|_| true).is_empty(),
            "both loaders pause after 4 fills"
        );
        scroll.memory.borrow_mut().upward += 1;
        assert_eq!(run(&|_| true), [LoadOlder, LoadOlderAsks]);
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
