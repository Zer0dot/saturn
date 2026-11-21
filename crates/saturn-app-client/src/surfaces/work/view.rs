//! Work map mini canvas: renders a [`MapLayout`] with a per-wait-group camera.
//! Drag pans, Ctrl/⌘+wheel or pinch zooms, arrows/+/-/0 drive it from the
//! keyboard. Clicking a node only selects; it never relayouts.

use super::{layout, Camera, MapLayout, Viewport, HINT_STRIP, NODE_WIDTH, PAN_STEP};
use crate::surfaces::shell::{AgentAvatar, AgentRow, AgentStatus};
use crate::work_graph::{WorkAgent, WorkGraph};
use dioxus::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

/// One wait group, ready to draw. Selection only changes highlighting.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkMapModel {
    /// DOM id prefix (unique per mounted map).
    pub instance: String,
    pub agents: Vec<AgentRow>,
    /// Direct `waiter → awaited` pairs inside the group.
    pub pairs: BTreeSet<(String, String)>,
    /// Members of a wait cycle.
    pub stuck: BTreeSet<String>,
    pub selected: String,
}

impl WorkMapModel {
    /// The selected agent's wait group; `None` unless it waits or is awaited.
    pub fn project(
        graph: &WorkGraph,
        selected: &str,
        instance: &str,
        row: impl Fn(&WorkAgent) -> AgentRow,
    ) -> Option<Self> {
        let members = graph.wait_group(selected);
        if members.len() < 2 {
            return None;
        }
        let agents = members
            .iter()
            .filter_map(|id| graph.agent(id).map(&row))
            .collect();
        let pairs = graph
            .pairs()
            .into_iter()
            .filter(|(f, t)| members.contains(*f) && members.contains(*t))
            .map(|(f, t)| (f.to_owned(), t.to_owned()))
            .collect();
        let stuck = graph
            .stuck_agents()
            .into_iter()
            .filter(|id| members.contains(id))
            .collect();
        Some(Self {
            instance: instance.to_owned(),
            agents,
            pairs,
            stuck,
            selected: selected.to_owned(),
        })
    }

    pub fn members(&self) -> BTreeSet<String> {
        self.agents.iter().map(|a| a.id.clone()).collect()
    }

    /// Camera key: the group's sorted members.
    pub fn group_key(&self) -> String {
        self.members().into_iter().collect::<Vec<_>>().join(" ")
    }

    fn layout_inputs(&self) -> LayoutInputs {
        let working = self
            .agents
            .iter()
            .filter(|a| a.status == AgentStatus::Working)
            .map(|a| a.id.clone())
            .collect();
        LayoutInputs {
            members: self.members(),
            pairs: self.pairs.clone(),
            working,
        }
    }

    pub fn layout(&self) -> MapLayout {
        self.layout_inputs().layout()
    }
}

#[derive(Clone, PartialEq)]
struct LayoutInputs {
    members: BTreeSet<String>,
    pairs: BTreeSet<(String, String)>,
    working: BTreeSet<String>,
}

impl LayoutInputs {
    fn layout(&self) -> MapLayout {
        layout(&self.members, &self.pairs, &self.working)
    }
}

fn use_layout(model: &WorkMapModel) -> Memo<MapLayout> {
    // Selection, labels and camera do not affect geometry. Working agents
    // need extra arrow clearance, so that subset is part of the key.
    let inputs = model.layout_inputs();
    use_memo(use_reactive!(|inputs| {
        #[cfg(test)]
        LAYOUT_RUNS.with(|runs| runs.set(runs.get() + 1));
        inputs.layout()
    }))
}

#[cfg(test)]
thread_local! {
    pub(super) static LAYOUT_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Edge draw class and paint order: plain, then edges touching `highlight`,
/// then cycle edges on top.
pub fn edge_rank(
    from: &str,
    to: &str,
    highlight: &str,
    stuck: &BTreeSet<String>,
) -> (u8, &'static str) {
    if stuck.contains(from) && stuck.contains(to) {
        (2, "work-map-edge is-stuck")
    } else if from == highlight || to == highlight {
        (1, "work-map-edge is-hot")
    } else {
        (0, "work-map-edge")
    }
}

/// Cameras persist per wait group for the page session, so selecting another
/// member never moves the map.
static CAMERAS: GlobalSignal<BTreeMap<String, Camera>> = Signal::global(BTreeMap::new);
/// Once the user has zoomed, hover stops showing the zoom hint.
static ZOOM_KNOWN: GlobalSignal<bool> = Signal::global(|| false);

#[derive(Clone, Copy, PartialEq)]
struct Drag {
    id: i32,
    start: (f64, f64),
    camera: Camera,
    moved: bool,
}

const VIEWFINDER: &str = "M2 6V2h4M10 2h4v4M14 10v4h-4M6 14H2v-4";
const HOVER_HINT_MS: u32 = 450;
const FLASH_HINT_MS: u32 = 1600;

/// Why the zoom hint is up. A plain wheel answers the user's attempt to scroll the
/// map, so it shows even with shortcut hints off; hover follows that setting (CSS).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Hint {
    Off,
    Hover,
    Wheel,
}

impl Hint {
    pub(super) fn attr(self) -> &'static str {
        match self {
            Hint::Off => "false",
            Hint::Hover => "hover",
            Hint::Wheel => "wheel",
        }
    }
}

#[component]
pub fn WorkMap(
    model: WorkMapModel,
    on_select: EventHandler<String>,
    /// Agent to highlight instead of `model.selected` (e.g. a pending switch).
    #[props(default)]
    highlight: Option<String>,
) -> Element {
    let layout = use_layout(&model);
    let lay = layout.read();
    let key = model.group_key();
    let canvas_id = format!("{}-work-map", model.instance);
    let highlight = highlight.unwrap_or_else(|| model.selected.clone());
    let width = use_signal(|| 0.);
    #[cfg(target_arch = "wasm32")]
    {
        let observer =
            use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(None::<WidthObserver>)));
        use_effect(use_reactive!(|canvas_id| {
            *observer.borrow_mut() = WidthObserver::new(&canvas_id, width);
        }));
    }
    let map = (lay.width, lay.height);
    let view = Viewport {
        width: width(),
        height: lay.viewport_height(),
        strip: HINT_STRIP,
    };
    let stored = CAMERAS.read().get(&key).copied().filter(|c| !c.fit);
    let camera = stored.unwrap_or_else(|| Camera::fit(lay.content_x, lay.height, view));
    let mut animate = use_signal(|| false);
    let mut drag = use_signal(|| None::<Drag>);
    let mut pointers = use_signal(BTreeMap::<i32, (f64, f64)>::new);
    let mut pinch = use_signal(|| None::<(f64, f64)>);
    let mut swallow = use_signal(|| false);
    let mut pressing = use_signal(|| false);
    let mut from_map = use_signal(|| false);
    let mut hint = use_signal(|| Hint::Off);
    let mut hint_gen = use_signal(|| 0u64);

    let set_camera = {
        let key = key.clone();
        move |next: Camera, anim: bool| {
            animate.set(anim);
            CAMERAS.write().insert(key.clone(), next);
        }
    };
    let mut show_hint = move |kind: Hint, delay: u32, hold: Option<u32>| {
        let generation = hint_gen() + 1;
        hint_gen.set(generation);
        spawn(async move {
            sleep(delay).await;
            if hint_gen() != generation {
                return;
            }
            hint.set(kind);
            if let Some(hold) = hold {
                sleep(hold).await;
                if hint_gen() == generation {
                    hint.set(Hint::Off);
                }
            }
        });
    };
    let mut hide_hint = move || {
        hint_gen += 1;
        hint.set(Hint::Off);
    };

    // Reveal the selected agent when selection arrives from outside the map.
    {
        let selected = model.selected.clone();
        let node = lay.node(&selected).map(|n| (n.left, n.top));
        let mut set_camera = set_camera.clone();
        use_effect(use_reactive!(|selected, node| {
            let _ = &selected;
            if from_map() {
                from_map.set(false);
                return;
            }
            let (Some((left, top)), true) = (node, view.width > 0.) else {
                return;
            };
            let next = camera.reveal((left, top, NODE_WIDTH, 52.), view);
            if next != camera {
                set_camera(next, true);
            }
        }));
    }

    let mut edges: Vec<_> = lay
        .edges
        .iter()
        .map(|e| {
            let edge_key = format!("{}>{}", e.from, e.to);
            (
                (edge_rank(&e.from, &e.to, &highlight, &model.stuck), e),
                edge_key,
            )
        })
        .collect();
    edges.sort_by_key(|(((rank, _), _), _)| *rank);
    let marker = |class: &str| {
        let suffix = if class.ends_with("is-stuck") {
            "stuck"
        } else if class.ends_with("is-hot") {
            "hot"
        } else {
            "plain"
        };
        format!("url(#{}-{suffix})", model.instance)
    };
    let members = model
        .agents
        .iter()
        .map(|a| a.id.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let transform = format!(
        "transform:translate({}px,{}px) scale({})",
        camera.x, camera.y, camera.zoom
    );
    let rect_of = {
        let id = canvas_id.clone();
        move || canvas_origin(&id)
    };

    rsx! {
        div { id: canvas_id.clone(), class: "work-map", tabindex: "0", role: "group",
            aria_label: "Wait map. Drag to move, Control or Command plus scroll to zoom, 0 to fit.",
            "data-switch-members": members, "data-hint": hint().attr(),
            "data-grabbing": drag().is_some_and(|d| d.moved).to_string(),
            style: format!("height:{}px", view.height),
            onpointerenter: move |e| {
                if e.data().pointer_type() == "mouse" && !ZOOM_KNOWN() {
                    show_hint(Hint::Hover, HOVER_HINT_MS, None);
                }
            },
            onpointerleave: move |_| hide_hint(),
            onpointerdown: move |e| {
                if e.data().trigger_button().is_some_and(|b| b != dioxus::html::input_data::MouseButton::Primary) {
                    return;
                }
                let p = e.data().client_coordinates();
                pressing.set(true);
                pointers.write().insert(e.data().pointer_id(), (p.x, p.y));
                let pts = pointers.read().clone();
                if pts.len() == 1 {
                    // A fresh gesture: a stale post-drag swallow must not eat this click.
                    swallow.set(false);
                    drag.set(Some(Drag { id: e.data().pointer_id(), start: (p.x, p.y), camera, moved: false }));
                } else if pts.len() == 2 {
                    let mut v = pts.values();
                    let (a, b) = (v.next().copied().unwrap_or_default(), v.next().copied().unwrap_or_default());
                    pinch.set(Some(((a.0 - b.0).hypot(a.1 - b.1), camera.zoom)));
                    if let Some(d) = drag.write().as_mut() { d.moved = true; }
                }
            },
            onpointermove: {
                let mut set_camera = set_camera.clone();
                let rect_of = rect_of.clone();
                let cap_id = canvas_id.clone();
                move |e: PointerEvent| {
                    let id = e.data().pointer_id();
                    if drag().is_none() || !pointers.read().contains_key(&id) { return; }
                    let p = e.data().client_coordinates();
                    pointers.write().insert(id, (p.x, p.y));
                    if let (Some((d0, z0)), 2) = (pinch(), pointers.read().len()) {
                        let pts: Vec<_> = pointers.read().values().copied().collect();
                        let (a, b) = (pts[0], pts[1]);
                        let (ox, oy) = rect_of().unwrap_or_default();
                        let next = camera.zoom_at((a.0 + b.0) / 2. - ox, (a.1 + b.1) / 2. - oy,
                            z0 * (a.0 - b.0).hypot(a.1 - b.1) / d0.max(1.), map, view);
                        set_camera(next, false);
                        return;
                    }
                    let Some(mut d) = drag() else { return };
                    if id != d.id { return; }
                    let (dx, dy) = (p.x - d.start.0, p.y - d.start.1);
                    if !d.moved {
                        if dx.hypot(dy) < 4. { return; }
                        d.moved = true;
                        drag.set(Some(d));
                        capture(&cap_id, id);
                    }
                    let next = Camera { x: d.camera.x, y: d.camera.y, ..camera }.pan(dx, dy, map, view);
                    set_camera(next, false);
                }
            },
            onpointerup: move |e| end_pointer(e.data().pointer_id(), camera, &mut pointers, &mut drag, &mut pinch, &mut swallow, &mut pressing),
            onpointercancel: move |e| end_pointer(e.data().pointer_id(), camera, &mut pointers, &mut drag, &mut pinch, &mut swallow, &mut pressing),
            onwheel: {
                let mut set_camera = set_camera.clone();
                let rect_of = rect_of.clone();
                move |e: WheelEvent| {
                    let m = e.modifiers();
                    if !(m.ctrl() || m.meta()) {
                        show_hint(Hint::Wheel, 0, Some(FLASH_HINT_MS));
                        return;
                    }
                    e.prevent_default();
                    *ZOOM_KNOWN.write() = true;
                    hide_hint();
                    let p = e.client_coordinates();
                    let (ox, oy) = rect_of().unwrap_or_default();
                    let factor = Camera::wheel_factor(e.delta().strip_units().y);
                    set_camera(camera.zoom_at(p.x - ox, p.y - oy, camera.zoom * factor, map, view), false);
                }
            },
            ondoubleclick: {
                let key = key.clone();
                move |_| { animate.set(true); CAMERAS.write().remove(&key); }
            },
            onkeydown: {
                let mut set_camera = set_camera.clone();
                let key = key.clone();
                move |e: KeyboardEvent| {
                    let step = match e.key() {
                        Key::ArrowLeft => Some((PAN_STEP, 0.)),
                        Key::ArrowRight => Some((-PAN_STEP, 0.)),
                        Key::ArrowUp => Some((0., PAN_STEP)),
                        Key::ArrowDown => Some((0., -PAN_STEP)),
                        _ => None,
                    };
                    let centre = (view.width / 2., view.height / 2.);
                    if let Some((dx, dy)) = step {
                        e.prevent_default();
                        set_camera(camera.pan(dx, dy, map, view), true);
                    } else if let Key::Character(c) = e.key() {
                        match c.as_str() {
                            "+" | "=" => set_camera(camera.zoom_at(centre.0, centre.1, camera.zoom * 1.1, map, view), true),
                            "-" => set_camera(camera.zoom_at(centre.0, centre.1, camera.zoom * 0.9, map, view), true),
                            "0" => { animate.set(true); CAMERAS.write().remove(&key); }
                            _ => {}
                        }
                    }
                }
            },
            div { class: "work-map-plane", "data-animate": animate().to_string(),
                style: format!("width:{}px;height:{}px;{transform}", lay.width, lay.height),
                svg { class: "work-map-edges", width: lay.width.to_string(), height: lay.height.to_string(), "aria-hidden": "true",
                    defs {
                        for (suffix, colour) in [("stuck", "var(--ui-danger)"), ("hot", "var(--ui-text)"), ("plain", "#777168")] {
                            marker { key: "{suffix}", id: format!("{}-{suffix}", model.instance), view_box: "0 0 6 6", ref_x: "5", ref_y: "3",
                                marker_width: "6", marker_height: "6", orient: "auto",
                                path { d: "M0 0L6 3L0 6z", fill: colour }
                            }
                        }
                    }
                    for (((_, class), e), edge_key) in edges {
                        path { key: "{edge_key}", class, d: e.path.clone(), marker_end: marker(class),
                            "data-edge": format!("{}>{}", e.from, e.to) }
                    }
                }
                for node in lay.nodes.iter() {
                    if let Some(agent) = model.agents.iter().find(|a| a.id == node.id).cloned() {
                        MapNode { key: "{node.id}", agent, left: node.left, top: node.top,
                            current: node.id == highlight, stuck: model.stuck.contains(&node.id),
                            on_click: move |id: String| {
                                if swallow() { swallow.set(false); return; }
                                from_map.set(true);
                                on_select.call(id);
                            },
                            on_focus: {
                                let mut set_camera = set_camera.clone();
                                let (left, top) = (node.left, node.top);
                                move |_| {
                                    if pressing() || view.width <= 0. { return; }
                                    let next = camera.reveal((left, top, NODE_WIDTH, 52.), view);
                                    if next != camera { set_camera(next, true); }
                                }
                            },
                        }
                    }
                }
            }
            if !camera.fit {
                button { class: "work-map-fit", r#type: "button", aria_label: "Fit map", title: "Fit (0)",
                    onpointerdown: move |e| e.stop_propagation(),
                    ondoubleclick: move |e| e.stop_propagation(),
                    onclick: {
                        let key = key.clone();
                        move |_| { animate.set(true); CAMERAS.write().remove(&key); }
                    },
                    svg { view_box: "0 0 16 16", width: "14", height: "14", "aria-hidden": "true", path { d: VIEWFINDER } }
                }
            }
            div { class: "work-map-hint", aria_hidden: "true", kbd { {modifier_label()} } "+ scroll to zoom" }
        }
    }
}

#[component]
fn MapNode(
    agent: AgentRow,
    left: f64,
    top: f64,
    current: bool,
    stuck: bool,
    on_click: EventHandler<String>,
    on_focus: EventHandler<()>,
) -> Element {
    let id = agent.id.clone();
    let label = format!(
        "{}, {}{}",
        agent.name,
        agent.status.label(),
        if stuck { ", stuck" } else { "" }
    );
    rsx! {
        button { class: "work-map-node", r#type: "button", "data-status": agent.status.class(),
            "data-current": current.to_string(), aria_current: current.then_some("true"), aria_label: label,
            style: "left:{left}px;top:{top}px",
            onclick: move |_| on_click.call(id.clone()),
            onfocus: move |_| on_focus.call(()),
            ondoubleclick: move |e| e.stop_propagation(),
            onkeydown: move |e| e.stop_propagation(),
            AgentAvatar { agent: agent.clone(), stuck }
            span { class: "work-map-name", "{agent.name}" }
        }
    }
}

fn end_pointer(
    id: i32,
    camera: Camera,
    pointers: &mut Signal<BTreeMap<i32, (f64, f64)>>,
    drag: &mut Signal<Option<Drag>>,
    pinch: &mut Signal<Option<(f64, f64)>>,
    swallow: &mut Signal<bool>,
    pressing: &mut Signal<bool>,
) {
    if pointers.write().remove(&id).is_none() {
        return;
    }
    if drag().is_some_and(|d| d.moved) {
        swallow.set(true);
    }
    pinch.set(None);
    let rest: Vec<(i32, (f64, f64))> = pointers.read().iter().map(|(k, v)| (*k, *v)).collect();
    match rest.as_slice() {
        [] => {
            drag.set(None);
            pressing.set(false);
        }
        // Pinch ended with one finger down: pan continues from here, no jump.
        [(id, start)] => drag.set(Some(Drag {
            id: *id,
            start: *start,
            camera,
            moved: true,
        })),
        _ => {}
    }
}

fn modifier_label() -> &'static str {
    #[cfg(target_arch = "wasm32")]
    if web_sys::window()
        .and_then(|w| w.navigator().platform().ok())
        .is_some_and(|p| p.contains("Mac") || p.contains("iPhone") || p.contains("iPad"))
    {
        return "⌘";
    }
    "Ctrl"
}

async fn sleep(ms: u32) {
    #[cfg(target_arch = "wasm32")]
    gloo_timers::future::TimeoutFuture::new(ms).await;
    #[cfg(not(target_arch = "wasm32"))]
    let _ = ms;
}

/// Canvas top-left in client px.
fn canvas_origin(id: &str) -> Option<(f64, f64)> {
    #[cfg(target_arch = "wasm32")]
    {
        let rect = web_sys::window()?
            .document()?
            .get_element_by_id(id)?
            .get_bounding_client_rect();
        Some((rect.left(), rect.top()))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = id;
        None
    }
}

fn capture(id: &str, pointer: i32) {
    #[cfg(target_arch = "wasm32")]
    if let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
    {
        let _ = el.set_pointer_capture(pointer);
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (id, pointer);
}

#[cfg(target_arch = "wasm32")]
struct WidthObserver {
    observer: web_sys::ResizeObserver,
    _callback: wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array, web_sys::ResizeObserver)>,
}

#[cfg(target_arch = "wasm32")]
impl WidthObserver {
    fn new(id: &str, width: Signal<f64>) -> Option<Self> {
        use wasm_bindgen::JsCast;
        let element = web_sys::window()?.document()?.get_element_by_id(id)?;
        let measure = move |el: &web_sys::Element, mut width: Signal<f64>| {
            let w = f64::from(el.client_width());
            if width.try_peek().is_ok_and(|c| *c != w) {
                width.set(w);
            }
        };
        measure(&element, width);
        let el = element.clone();
        let callback = wasm_bindgen::closure::Closure::new(
            move |_: js_sys::Array, _: web_sys::ResizeObserver| measure(&el, width),
        );
        let observer = web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()).ok()?;
        observer.observe(&element);
        Some(Self {
            observer,
            _callback: callback,
        })
    }
}

#[cfg(target_arch = "wasm32")]
impl Drop for WidthObserver {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surfaces::shell::AvatarShape;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::{Cell, RefCell};

    type Inputs = (Signal<WorkMapModel>, Signal<Option<String>>);
    thread_local! {
        static INPUTS: RefCell<Option<Inputs>> = const { RefCell::new(None) };
    }

    fn root() -> Element {
        let model = use_signal(|| WorkMapModel {
            instance: "geometry-test".into(),
            agents: ["a", "b"]
                .map(|id| AgentRow {
                    id: id.into(),
                    name: id.into(),
                    role: String::new(),
                    initial: id.to_uppercase(),
                    avatar_src: None,
                    shape: AvatarShape::Circle,
                    depth: 0,
                    status: AgentStatus::Idle,
                    stale: false,
                    favorite: false,
                })
                .to_vec(),
            pairs: [("a".into(), "b".into())].into(),
            stuck: BTreeSet::new(),
            selected: "a".into(),
        });
        let highlight = use_signal(|| None::<String>);
        INPUTS.with(|slot| *slot.borrow_mut() = Some((model, highlight)));
        rsx! { WorkMap { model: model(), highlight: highlight(), on_select: move |_: String| {} } }
    }

    #[test]
    fn camera_and_highlight_reuse_geometry_but_working_clearance_updates() {
        LAYOUT_RUNS.with(|runs| runs.set(0));
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let (mut model, mut highlight) = INPUTS.with(|slot| slot.borrow().unwrap());
        let before = dioxus_ssr::render(&dom);
        assert_eq!(LAYOUT_RUNS.with(Cell::get), 1);
        assert!(!before.contains("work-map-fit"));
        dom.in_runtime(|| {
            CAMERAS.write().insert(
                "a b".into(),
                Camera {
                    x: 5.,
                    y: 15.,
                    zoom: 1.,
                    fit: false,
                },
            );
        });
        dom.render_immediate(&mut NoOpMutations);
        assert!(dioxus_ssr::render(&dom).contains("work-map-fit"));
        assert_eq!(LAYOUT_RUNS.with(Cell::get), 1);

        dom.in_runtime(|| {
            highlight.set(Some("b".into()));
            model.write().agents[1].name = "Named".into();
        });
        dom.render_immediate(&mut NoOpMutations);
        assert!(dioxus_ssr::render(&dom).contains("Named, Idle"));
        assert_eq!(LAYOUT_RUNS.with(Cell::get), 1);

        dom.in_runtime(|| model.write().agents[1].status = AgentStatus::Working);
        dom.render_immediate(&mut NoOpMutations);
        let after = dioxus_ssr::render(&dom);
        let expected = model.peek().layout().edges[0].path.clone();
        assert!(
            after.contains(&expected) && !before.contains(&expected),
            "working endpoint changes the drawn arrow"
        );
        assert_eq!(LAYOUT_RUNS.with(Cell::get), 2);
    }
}
