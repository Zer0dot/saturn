//! Work map mini canvas: renders a [`MapLayout`] with a per-wait-group camera.
//! Drag pans, modified wheel or pinch zooms, arrows/+/-/0 drive it from the
//! keyboard. Clicking a node only selects; it never relayouts.

use super::{layout, node_dims, Camera, MapLayout, Viewport, PAN_STEP};
use crate::surfaces::shell::{AgentAvatar, AgentRow};
use crate::work_graph::{WorkAgent, WorkGraph};
use dioxus::prelude::*;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
};

/// One wait group, ready to draw. Selection only changes highlighting.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WorkMapModel {
    /// DOM id prefix (unique per mounted map).
    pub instance: String,
    pub agents: Vec<AgentRow>,
    /// Direct `waiter → awaited` pairs inside the group.
    pub pairs: BTreeSet<(String, String)>,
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
        Some(Self {
            instance: instance.to_owned(),
            agents,
            pairs,
            selected: selected.to_owned(),
        })
    }

    pub fn members(&self) -> BTreeSet<String> {
        self.agents.iter().map(|a| a.id.clone()).collect()
    }

    pub fn layout(&self) -> MapLayout {
        layout(&self.members(), &self.pairs, None)
    }
}

#[derive(Clone, PartialEq)]
struct Scene {
    instance: String,
    layout: Rc<MapLayout>,
    camera: Camera,
}

#[derive(Default)]
struct History(VecDeque<Scene>);

impl History {
    // The most recently viewed group wins when separate groups join.
    fn previous(&self, instance: &str, members: &BTreeSet<String>) -> Option<&Scene> {
        self.0.iter().find(|scene| {
            scene.instance == instance && scene.layout.nodes.iter().any(|n| members.contains(&n.id))
        })
    }

    fn remember(&mut self, scene: Scene) {
        self.0.retain(|s| !Rc::ptr_eq(&s.layout, &scene.layout));
        self.0.push_front(scene);
        self.0.truncate(16);
    }
}

static HISTORY: GlobalSignal<History> = Signal::global(History::default);

fn use_layout(model: &WorkMapModel) -> Rc<MapLayout> {
    let (instance, members, pairs) = (model.instance.clone(), model.members(), model.pairs.clone());
    let memo = use_memo(use_reactive!(|instance, members, pairs| {
        #[cfg(test)]
        LAYOUT_RUNS.with(|runs| runs.set(runs.get() + 1));
        let history = HISTORY.peek();
        let previous = history.previous(&instance, &members);
        Rc::new(layout(
            &members,
            &pairs,
            previous.map(|s| s.layout.as_ref()),
        ))
    }));
    memo()
}

#[cfg(test)]
thread_local! {
    pub(super) static LAYOUT_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Edge draw class and paint order: edges touching `highlight` on top.
pub fn edge_rank(from: &str, to: &str, highlight: &str) -> (u8, &'static str) {
    if from == highlight || to == highlight {
        (1, "work-map-edge is-hot")
    } else {
        (0, "work-map-edge")
    }
}

static COLLAPSED: GlobalSignal<bool> = Signal::global(|| false);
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
    #[props(default)] controls: Option<Element>,
) -> Element {
    let (desktop, mac) = use_hook(crate::desktop_platform);
    let (modifier, zoom_modifier) = match (desktop, mac) {
        (true, true) => ("Option", "Option"),
        (true, false) => ("Alt", "Alt"),
        _ => (modifier_label(), "Control or Command"),
    };
    let lay = use_layout(&model);
    let canvas_id = format!("{}-work-map", model.instance);
    let highlight = highlight.unwrap_or_else(|| model.selected.clone());
    let viewport = use_signal(Viewport::default);
    #[cfg(target_arch = "wasm32")]
    {
        let observer = use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(None::<SizeObserver>)));
        use_effect(use_reactive!(|canvas_id| {
            *observer.borrow_mut() = SizeObserver::new(&canvas_id, viewport);
        }));
    }
    let map = lay.bounds();
    let view = viewport();
    let fit = Camera::fit(
        map,
        if view.width > 0. {
            view
        } else {
            Viewport {
                width: 740.,
                height: 354.,
            }
        },
    );
    let members = model.members();
    let camera = HISTORY
        .read()
        .previous(&model.instance, &members)
        .map_or(fit, |s| s.camera);
    let mut animate = use_signal(|| false);
    let mut drag = use_signal(|| None::<Drag>);
    let mut pointers = use_signal(BTreeMap::<i32, (f64, f64)>::new);
    let mut pinch = use_signal(|| None::<(f64, f64)>);
    let mut swallow = use_signal(|| false);
    let mut pressing = use_signal(|| false);
    let mut preview = use_signal(|| None::<String>);
    let mut hint = use_signal(|| Hint::Off);
    let mut hint_gen = use_signal(|| 0u64);
    let instance = model.instance.clone();
    let initial = Scene {
        instance,
        layout: lay.clone(),
        camera,
    };
    let scene = initial.clone();
    use_effect(use_reactive!(|scene, view| {
        if view.width > 0.
            && view.height > 0.
            && !HISTORY
                .peek()
                .0
                .front()
                .is_some_and(|s| Rc::ptr_eq(&s.layout, &scene.layout))
        {
            HISTORY.write().remember(scene);
        }
    }));
    let set_camera = move |camera: Camera, anim: bool| {
        animate.set(anim);
        HISTORY.write().remember(Scene {
            camera,
            ..initial.clone()
        });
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

    let cycle: BTreeSet<_> = lay
        .edges
        .iter()
        .filter(|e| e.cycle)
        .map(|e| e.from.as_str())
        .collect();
    let next_cycle = cycle
        .iter()
        .copied()
        .find(|id| *id > highlight.as_str())
        .or_else(|| cycle.first().copied())
        .map(String::from);
    let focused = preview()
        .filter(|id| members.contains(id))
        .unwrap_or_else(|| highlight.clone());
    let mut edges: Vec<_> = lay
        .edges
        .iter()
        .map(|e| {
            let tone = if e.from == focused {
                1
            } else if e.to == focused {
                2
            } else if e.cycle {
                3
            } else {
                0
            };
            (
                edge_rank(&e.from, &e.to, &focused),
                tone,
                e,
                format!("{}>{}", e.from, e.to),
            )
        })
        .collect();
    edges.sort_by_key(|((rank, _), ..)| *rank);
    let agents: BTreeMap<_, _> = model.agents.iter().map(|a| (&a.id, a)).collect();
    let links = |id: &str, out: bool| {
        lay.edges
            .iter()
            .filter_map(|e| {
                let (a, b) = if out {
                    (&e.from, &e.to)
                } else {
                    (&e.to, &e.from)
                };
                if a == id {
                    agents.get(b).copied()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    };
    let outgoing = links(&focused, true);
    let incoming = links(&focused, false);
    let status = if cycle.contains(focused.as_str()) {
        "In cycle".into()
    } else if !outgoing.is_empty() {
        format!("Waiting on {}", outgoing.len())
    } else {
        agents
            .get(&focused)
            .map(|a| a.status.label().to_owned())
            .unwrap_or_default()
    };
    let locate = lay
        .node(&highlight)
        .map(|n| Camera {
            x: n.x,
            y: n.y,
            zoom: camera.zoom.max(1.),
        })
        .unwrap_or(fit);
    let members = members.into_iter().collect::<Vec<_>>().join(" ");
    let (x, y) = camera.origin(view);
    let z = camera.zoom;
    let (w, h, dot) = node_dims(z);
    let font = (z * 12.7).clamp(9., 12.);
    let avatar = if dot { w * 0.85 } else { (h * 0.54).min(24.) };
    let glyph = if dot {
        (w * 0.52).min(10.)
    } else {
        font * 0.86
    };
    let transform=format!("transform:translate({x}px,{y}px) scale({z});--node-width:{}px;--node-height:{}px;--avatar:{avatar}px;--glyph:{glyph}px;--label:{font}px;--inverse:{}",w,h,z.recip());
    let rect_of = {
        let id = canvas_id.clone();
        move || canvas_origin(&id)
    };
    let colours = ["#706d65", "#dbaa60", "#8bbbd8", "#e09687"];
    let rings = lay.nodes.iter().map(|n| n.ring).collect::<BTreeSet<_>>();
    let collapsed = COLLAPSED();
    rsx! {
        div {
            class: "work-dock",
            "data-switch-members": members,
            "data-collapsed": "{collapsed}",
            div { class: "work-toolbar",
                svg {
                    width: "24",
                    height: "20",
                    view_box: "0 0 24 20",
                    fill: "none",
                    stroke: "#dbaa60",
                    stroke_width: "1.5",
                    "aria-hidden": "true",
                    path { d: "M6 10H18M9 10C14 10 11 3 17 3H18M9 10C14 10 11 17 17 17H18" }
                    for (cx, cy) in [(4, 10), (20, 3), (20, 10), (20, 17)] {
                        circle { cx: "{cx}", cy: "{cy}", r: "2" }
                    }
                }
                strong { "Work map" }
                span { class: "work-count", "{agents.len()}" }
                span { class: "work-summary",
                    if lay.edges.len() == 1 {
                        "1 wait"
                    } else {
                        "{lay.edges.len()} waits"
                    }
                }
                if let Some(next) = next_cycle {
                    button {
                        class: "work-cycle",
                        r#type: "button",
                        title: "Next agent in a cycle",
                        onclick: move |_| on_select.call(next.clone()),
                        "↻ {cycle.len()}"
                        span { class: "work-summary", " in cycles" }
                    }
                }
                div { class: "work-tools",
                    if !collapsed {
                        for (label, text, factor) in [("Zoom out", "−", 1. / 1.35), ("Zoom in", "+", 1.35)] {
                            if factor > 1. {
                                span { {format!("{:.0}%", z * 100.)} }
                            }
                            button {
                                r#type: "button",
                                aria_label: label,
                                title: label,
                                onclick: {
                                    let mut set = set_camera.clone();
                                    move |_| set(
                                        camera.zoom_at(view.width / 2., view.height / 2., z * factor, map, view),
                                        true,
                                    )
                                },
                                "{text}"
                            }
                        }
                        button {
                            class: "work-map-fit",
                            r#type: "button",
                            aria_label: "Fit map",
                            title: "Fit (0)",
                            onclick: {
                                let mut set = set_camera.clone();
                                move |_| set(fit, true)
                            },
                            svg {
                                view_box: "0 0 16 16",
                                width: "13",
                                height: "13",
                                "aria-hidden": "true",
                                path { d: VIEWFINDER }
                            }
                        }
                    }
                    {controls}
                    button {
                        r#type: "button",
                        aria_expanded: "{!collapsed}",
                        aria_label: if collapsed { "Expand work map" } else { "Collapse work map" },
                        onclick: move |_| *COLLAPSED.write() = !collapsed,
                        if collapsed {
                            "⌃"
                        } else {
                            "⌄"
                        }
                    }
                }
            }
            div {
                id: canvas_id.clone(),
                class: "work-map",
                tabindex: "0",
                role: "group",
                aria_label: "Wait map. Drag to move, {zoom_modifier} plus scroll to zoom, 0 to fit.",
                "data-hint": hint().attr(),
                "data-grabbing": drag().is_some_and(|d| d.moved).to_string(),

                onpointerenter: move |e| {
                    if e.data().pointer_type() == "mouse" && !ZOOM_KNOWN() {
                        show_hint(Hint::Hover, HOVER_HINT_MS, None);
                    }
                },
                onpointerleave: move |_| hide_hint(),
                onpointerdown: move |e| {
                    if e
                        .data()
                        .trigger_button()
                        .is_some_and(|b| b != dioxus::html::input_data::MouseButton::Primary)
                    {
                        return;
                    }
                    let p = e.data().client_coordinates();
                    pressing.set(true);
                    pointers.write().insert(e.data().pointer_id(), (p.x, p.y));
                    let pts = pointers.read().clone();
                    if pts.len() == 1 {
                        swallow.set(false);
                        drag.set(
                            Some(Drag {
                                id: e.data().pointer_id(),
                                start: (p.x, p.y),
                                camera,
                                moved: false,
                            }),
                        );
                    } else if pts.len() == 2 {
                        let mut v = pts.values();
                        let (a, b) = (
                            v.next().copied().unwrap_or_default(),
                            v.next().copied().unwrap_or_default(),
                        );
                        pinch.set(Some(((a.0 - b.0).hypot(a.1 - b.1), camera.zoom)));
                        if let Some(d) = drag.write().as_mut() {
                            d.moved = true;
                        }
                    }
                },
                onpointermove: {
                    let mut set_camera = set_camera.clone();
                    let rect_of = rect_of.clone();
                    let cap_id = canvas_id.clone();
                    move |e: PointerEvent| {
                        let id = e.data().pointer_id();
                        if drag().is_none() || !pointers.read().contains_key(&id) {
                            return;
                        }
                        let p = e.data().client_coordinates();
                        pointers.write().insert(id, (p.x, p.y));
                        if let (Some((d0, z0)), 2) = (pinch(), pointers.read().len()) {
                            let pts: Vec<_> = pointers.read().values().copied().collect();
                            let (a, b) = (pts[0], pts[1]);
                            let (ox, oy) = rect_of().unwrap_or_default();
                            let next = camera
                                .zoom_at(
                                    (a.0 + b.0) / 2. - ox,
                                    (a.1 + b.1) / 2. - oy,
                                    z0 * (a.0 - b.0).hypot(a.1 - b.1) / d0.max(1.),
                                    map,
                                    view,
                                );
                            set_camera(next, false);
                            return;
                        }
                        let Some(mut d) = drag() else { return };
                        if id != d.id {
                            return;
                        }
                        let (dx, dy) = (p.x - d.start.0, p.y - d.start.1);
                        if !d.moved {
                            if dx.hypot(dy) < 4. {
                                return;
                            }
                            d.moved = true;
                            drag.set(Some(d));
                            capture(&cap_id, id);
                        }
                        let next = Camera {
                            x: d.camera.x,
                            y: d.camera.y,
                            ..camera
                        }
                            .pan(dx, dy, map, view);
                        set_camera(next, false);
                    }
                },
                onpointerup: move |e| end_pointer(
                    e.data().pointer_id(),
                    camera,
                    &mut pointers,
                    &mut drag,
                    &mut pinch,
                    &mut swallow,
                    &mut pressing,
                ),
                onpointercancel: move |e| end_pointer(
                    e.data().pointer_id(),
                    camera,
                    &mut pointers,
                    &mut drag,
                    &mut pinch,
                    &mut swallow,
                    &mut pressing,
                ),
                onwheel: {
                    let mut set_camera = set_camera.clone();
                    let rect_of = rect_of.clone();
                    move |e: WheelEvent| {
                        let m = e.modifiers();
                        let page_zoom = m.ctrl() || m.meta();
                        if desktop && page_zoom {
                            return;
                        }
                        if !(page_zoom || (desktop && m.alt())) {
                            show_hint(Hint::Wheel, 0, Some(FLASH_HINT_MS));
                            return;
                        }
                        e.prevent_default();
                        *ZOOM_KNOWN.write() = true;
                        hide_hint();
                        let p = e.client_coordinates();
                        let (ox, oy) = rect_of().unwrap_or_default();
                        let factor = Camera::wheel_factor(e.delta().strip_units().y);
                        set_camera(
                            camera.zoom_at(p.x - ox, p.y - oy, camera.zoom * factor, map, view),
                            false,
                        );
                    }
                },
                ondoubleclick: {
                    let mut set = set_camera.clone();
                    move |_| set(fit, true)
                },
                onkeydown: {
                    let mut set_camera = set_camera.clone();

                    move |e: KeyboardEvent| {
                        let m = e.modifiers();
                        if desktop && (m.ctrl() || m.meta() || m.alt()) {
                            return;
                        }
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
                                "+" | "=" => {
                                    set_camera(
                                        camera
                                            .zoom_at(centre.0, centre.1, camera.zoom * 1.1, map, view),
                                        true,
                                    )
                                }
                                "-" => {
                                    set_camera(
                                        camera
                                            .zoom_at(centre.0, centre.1, camera.zoom * 0.9, map, view),
                                        true,
                                    )
                                }
                                "0" => {
                                    set_camera(fit, true);
                                }
                                _ => {}
                            }
                        }
                    }
                },
                div {
                    class: "work-map-plane",
                    "data-animate": "{animate()}",
                    "data-dot": "{dot}",
                    style: transform,
                    svg {
                        class: "work-map-edges",
                        width: "1",
                        height: "1",
                        "aria-hidden": "true",
                        defs {
                            for (tone, colour) in colours.iter().enumerate() {
                                marker {
                                    key: "{tone}",
                                    id: "{model.instance}-{tone}",
                                    view_box: "0 0 7 7",
                                    ref_x: "6",
                                    ref_y: "3.5",
                                    marker_units: "userSpaceOnUse",
                                    marker_width: "{7./z}",
                                    marker_height: "{7./z}",
                                    orient: "auto",
                                    path {
                                        d: "M0 0L7 3.5L0 7L1.8 3.5Z",
                                        fill: *colour,
                                    }
                                }
                            }
                        }
                        for ring in rings {
                            ellipse {
                                key: "{ring}",
                                cx: "0",
                                cy: "0",
                                rx: "{super::RING_X*ring as f64}",
                                ry: "{super::RING_Y*ring as f64}",
                                fill: "none",
                                stroke: "#49443a",
                                stroke_width: "{1./z}",
                                stroke_dasharray: "{2./z} {6./z}",
                            }
                        }
                        for ((rank, class), tone, e, edge_key) in edges {
                            path {
                                key: "{edge_key}",
                                class,
                                d: e.path(z),
                                stroke: colours[tone],
                                stroke_width: if rank == 1 { 1.8 / z } else { 1.05 / z },
                                opacity: if rank == 1 { "1" } else if tone == 3 { "0.68" } else if agents.len() > 25 { "0.32" } else { "0.65" },
                                marker_end: "url(#{model.instance}-{tone})",
                                "data-edge": "{edge_key}",
                            }
                        }
                    }
                    for node in &lay.nodes {
                        if let Some(agent) = agents.get(&node.id).copied() {
                            MapNode {
                                key: "{node.id}",
                                agent: agent.clone(),
                                left: node.x,
                                top: node.y,
                                current: node.id == highlight,
                                cycle: cycle.contains(node.id.as_str()),
                                relation: if outgoing.contains(&agent) { "to" } else if incoming.contains(&agent) { "from" } else if agents.len() > 14 && node.id != focused && node.id != highlight { "muted" } else { "" },
                                on_click: move |id: String| {
                                    if swallow() {
                                        swallow.set(false);
                                        return;
                                    }
                                    preview.set(None);
                                    on_select.call(id);
                                },
                                on_preview: {
                                    let mut set = set_camera.clone();
                                    let (x, y) = (node.x, node.y);
                                    move |(id, keyboard): (Option<String>, bool)| {
                                        if pressing() {
                                            return;
                                        }
                                        preview.set(id);
                                        if keyboard && view.width > 0. {
                                            let next = camera.reveal(x, y, view);
                                            if next != camera {
                                                set(next, true);
                                            }
                                        }
                                    }
                                },
                            }
                        }
                    }
                }
                div { class: "work-map-hint", "aria-hidden": "true",
                    kbd { "{modifier}" }
                    "+ scroll to zoom"
                }
            }
            div { class: "work-info",
                select {
                    id: "{model.instance}-work-switch",
                    aria_label: "Switch chat",
                    value: "{highlight}",
                    onchange: {
                        let picker = format!("{}-work-switch", model.instance);
                        let current = highlight.clone();
                        move |e: FormEvent| {
                            let next = e.value();
                            restore_selection(&picker, &current);
                            on_select.call(next);
                        }
                    },
                    for a in &model.agents {
                        option {
                            key: "{a.id}",
                            value: "{a.id}",
                            selected: a.id == highlight,
                            "{a.name}"
                        }
                    }
                }
                span {
                    if focused != highlight {
                        if let Some(a) = agents.get(&focused) {
                            "{a.name} · "
                        }
                    }
                    "{status}"
                }
                button {
                    r#type: "button",
                    aria_label: "Locate",
                    title: "Zoom to current chat",
                    onclick: {
                        let mut set = set_camera.clone();
                        move |_| set(locate, true)
                    },
                    "Locate"
                }
            }
            div { class: "work-links",
                for (label, neighbors) in [
                    ("Waits for →", links(&highlight, true)),
                    ("← Awaited by", links(&highlight, false)),
                ]
                {
                    span { "{label}" }
                    if neighbors.is_empty() {
                        "—"
                    }
                    for a in neighbors {
                        button {
                            r#type: "button",
                            title: "Open {a.name} chat",
                            onclick: {
                                let id = a.id.clone();
                                move |_| on_select.call(id.clone())
                            },
                            "{a.name}"
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn MapNode(
    agent: AgentRow,
    left: f64,
    top: f64,
    current: bool,
    cycle: bool,
    relation: String,
    on_click: EventHandler<String>,
    on_preview: EventHandler<(Option<String>, bool)>,
) -> Element {
    let id = agent.id.clone();
    let hover = id.clone();
    let focus = id.clone();
    let label = format!("{}, {}", agent.name, agent.status.label());
    rsx! {
        button {
            class: "work-map-node",
            r#type: "button",
            "data-id": "{agent.id}",
            "data-current": "{current}",
            "data-cycle": "{cycle}",
            "data-relation": relation,
            aria_current: current.then_some("true"),
            aria_label: "{label}",
            title: "{label}",
            style: "left:{left}px;top:{top}px",
            onclick: move |e| {
                e.stop_propagation();
                on_click.call(id.clone());
            },
            onpointerenter: move |e| {
                if e.data().pointer_type() == "mouse" {
                    on_preview.call((Some(hover.clone()), false))
                }
            },
            onpointerleave: move |_| on_preview.call((None, false)),
            onfocus: move |_| on_preview.call((Some(focus.clone()), true)),
            onblur: move |_| on_preview.call((None, false)),
            ondoubleclick: move |e| e.stop_propagation(),
            AgentAvatar { agent: agent.clone() }
            span { class: "work-map-name", "{agent.name}" }
        }
    }
}

// Native selects change before guarded navigation can reject or defer a pick.
fn restore_selection(id: &str, current: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        if let Some(select) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(id))
            .and_then(|e| e.dyn_into::<web_sys::HtmlSelectElement>().ok())
        {
            select.set_value(current);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (id, current);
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
struct SizeObserver {
    observer: web_sys::ResizeObserver,
    _callback: wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array, web_sys::ResizeObserver)>,
}

#[cfg(target_arch = "wasm32")]
impl SizeObserver {
    fn new(id: &str, width: Signal<Viewport>) -> Option<Self> {
        use wasm_bindgen::JsCast;
        let element = web_sys::window()?.document()?.get_element_by_id(id)?;
        let measure = move |el: &web_sys::Element, mut width: Signal<Viewport>| {
            let w = Viewport {
                width: el.client_width().into(),
                height: el.client_height().into(),
            };
            if w.width <= 0. || w.height <= 0. {
                return;
            }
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
impl Drop for SizeObserver {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surfaces::shell::{AgentStatus, AvatarShape};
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
            selected: "a".into(),
        });
        let highlight = use_signal(|| None::<String>);
        INPUTS.with(|slot| *slot.borrow_mut() = Some((model, highlight)));
        rsx! {
            WorkMap {
                model: model(),
                highlight: highlight(),
                on_select: move |_: String| {},
            }
        }
    }

    #[test]
    fn selection_name_and_status_reuse_geometry_but_new_pairs_update() {
        LAYOUT_RUNS.with(|runs| runs.set(0));
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let (mut model, mut highlight) = INPUTS.with(|slot| slot.borrow().unwrap());
        dom.in_runtime(|| {
            highlight.set(Some("b".into()));
            model.write().agents[1].name = "Named".into();
            model.write().agents[1].status = AgentStatus::Working;
        });
        dom.render_immediate(&mut NoOpMutations);
        assert!(dioxus_ssr::render(&dom).contains("Named, Working"));
        assert_eq!(LAYOUT_RUNS.with(Cell::get), 1);
        dom.in_runtime(|| {
            model.write().pairs.insert(("b".into(), "a".into()));
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(LAYOUT_RUNS.with(Cell::get), 2);
    }
}
