//! Liquid-glass agent switch: frame-0 highlight, cover, swap at full cover, reveal.
//! Only Work map navigation plays it; every other pick (rail, launcher, chat
//! links, routes) swaps instantly.
//!
//! Hook contract for content that must stay live and sharp (the Work map):
//! an element inside the composer slot with `data-switch-members="<id> <id> …"`
//! listing the shown wait group is cut out of the glass when it lists both the
//! current and the next agent, and input inside any `[data-switch-members]`
//! is never dropped. `AgentSwitch` is provided as context; `target()` is the
//! agent to highlight while the old one is still under the glass.
use super::switch_motion::GlassMotion;
use crate::dom;
use dioxus::prelude::*;
use std::rc::Rc;
use wasm_bindgen::JsCast;

/// Pending selection: agent id and whether it was a direct user selection.
pub type SwitchSelection = (String, bool);

/// Cut-out rect in the glass element's own coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GlassHole {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, PartialEq)]
pub struct AgentSwitch {
    shell_id: CopyValue<String>,
    motion: Signal<GlassMotion<SwitchSelection>>,
    level: Signal<f64>,
    target: Signal<Option<String>>,
    hole: Signal<Option<GlassHole>>,
    refract: bool,
    work_map: CopyValue<bool>,
    wake: Coroutine<()>,
}

impl AgentSwitch {
    /// The agent the rail and map highlight while a switch is covering.
    pub fn target(&self) -> Option<String> {
        self.target.read().clone()
    }
    pub fn level(&self) -> f64 {
        *self.level.read()
    }
    pub fn hole(&self) -> Option<GlassHole> {
        *self.hole.read()
    }
    pub fn glass_id(&self) -> String {
        glass_id(&self.shell_id.read())
    }
    pub fn refract(&self) -> bool {
        self.refract
    }

    /// Is a Work map pick being requested right now (inside `from_work_map`)?
    pub fn on_work_map(&self) -> bool {
        *self.work_map.peek()
    }

    /// Run `f` as Work map navigation: a selection it admits plays the glass.
    pub fn from_work_map<R>(&self, f: impl FnOnce() -> R) -> R {
        let mut work_map = self.work_map;
        work_map.set(true);
        let result = f();
        work_map.set(false);
        result
    }

    /// Admit an already-guarded selection. Returns true when the switch owns it
    /// (it is applied later, at full cover); false means apply it now.
    pub fn request(
        &self,
        id: String,
        user_selection: bool,
        current: Option<&str>,
        reduced_motion: bool,
    ) -> bool {
        let pending = self.target.peek().clone();
        if pending.as_deref() == Some(id.as_str()) {
            return true;
        }
        if !cfg!(target_arch = "wasm32")
            || !glides(
                *self.work_map.peek(),
                pending.is_some(),
                current,
                &id,
                reduced_motion,
            )
        {
            return false;
        }
        let shell = self.shell_id.peek().clone();
        release_focus(&shell);
        let hole = current.and_then(|current| map_hole(&shell, Some((current, &id))));
        let mut motion = self.motion;
        motion
            .write()
            .begin(dom::now(), (id.clone(), user_selection));
        let mut target = self.target;
        target.set(Some(id));
        let mut glass_hole = self.hole;
        glass_hole.set(hole);
        self.wake.send(());
        true
    }
}

/// Does a selection play the glass? Only a Work map pick to another agent, or
/// any pick that retargets a cover already running (the last pick wins).
pub(super) fn glides(
    work_map: bool,
    covering: bool,
    current: Option<&str>,
    next: &str,
    reduced_motion: bool,
) -> bool {
    !reduced_motion && (covering || (work_map && current.is_some_and(|current| current != next)))
}

fn glass_id(shell: &str) -> String {
    format!("{shell}-switch-glass")
}

/// Owns the switch for `shell_id`; `on_swap` applies the selection at full cover.
pub fn use_agent_switch(shell_id: &str, on_swap: Callback<SwitchSelection>) -> AgentSwitch {
    let shell_id = use_hook(|| CopyValue::new(shell_id.to_owned()));
    let motion = use_signal(GlassMotion::<SwitchSelection>::default);
    let mut level = use_signal(|| 0.);
    let mut target = use_signal(|| None::<String>);
    let mut hole = use_signal(|| None::<GlassHole>);
    let refract = use_hook(chromium);
    let wake = use_coroutine(move |mut rx: UnboundedReceiver<()>| async move {
        use futures_util::StreamExt;
        while rx.next().await.is_some() {
            let mut motion = motion;
            while motion.peek().active() {
                let now = dom::next_frame().await;
                let frame = motion.write().advance(now);
                level.set(frame.level);
                // The incoming composer can move the dock during reveal.
                if hole.peek().is_some() && target.peek().is_none() {
                    hole.set(map_hole(&shell_id.peek(), None));
                }
                if let Some(selection) = frame.swap {
                    let shell = shell_id.peek().clone();
                    let view = drawer_view(&shell);
                    let scroll = view.as_ref().map(|view| view.scroll_top());
                    target.set(None);
                    on_swap.call(selection);
                    if let Some(scroll) = scroll {
                        dom::next_frame().await;
                        if let Some(view) = drawer_view(&shell) {
                            view.set_scroll_top(scroll);
                        }
                    }
                }
            }
            hole.set(None);
        }
    });
    let switch = AgentSwitch {
        shell_id,
        motion,
        level,
        target,
        hole,
        refract,
        work_map: use_hook(|| CopyValue::new(false)),
        wake,
    };
    use_hook(move || Rc::new(shield(switch)));
    use_context_provider(|| switch);
    switch
}

/// The pane right of the rail (full width on narrow screens). It never takes
/// pointer events itself; input is filtered by the shield instead.
#[component]
pub fn SwitchGlass(switch: AgentSwitch) -> Element {
    let level = switch.level();
    let active = level > 0. || switch.target().is_some();
    let id = switch.glass_id();
    let filter_id = format!("{id}-refract");
    let refract = if switch.refract() {
        format!("url(#{filter_id}) ")
    } else {
        String::new()
    };
    let filter = format!(
        "blur({:.2}px) saturate({:.3}) brightness({:.3})",
        12. * level,
        1. + 0.45 * level,
        1. + 0.05 * level
    );
    let mut style = format!(
        "--ui-switch-level:{level:.4};backdrop-filter:{refract}{filter};-webkit-backdrop-filter:{filter};"
    );
    if let Some(hole) = switch.hole() {
        style.push_str(&format!(
            "--ui-switch-hole:linear-gradient(#000 0 0) {:.1}px {:.1}px / {:.1}px {:.1}px no-repeat;",
            hole.x, hole.y, hole.width, hole.height
        ));
    }
    rsx! {
        div { id: id.clone(), class: "ui-switch-glass", aria_hidden: "true",
            "data-active": active.to_string(), "data-hole": switch.hole().is_some().to_string(),
            style,
            i { class: "ui-switch-sheen" }
            if switch.refract() {
                svg { width: "0", height: "0", class: "ui-switch-filters",
                    filter { id: filter_id, "x": "0", "y": "0", "width": "100%", "height": "100%", "color-interpolation-filters": "sRGB",
                        feTurbulence { "type": "fractalNoise", "baseFrequency": "0.006 0.011", "numOctaves": "2", "seed": "7", "result": "noise" }
                        feDisplacementMap { "in": "SourceGraphic", "in2": "noise", "scale": format!("{:.2}", 18. * level), "xChannelSelector": "R", "yChannelSelector": "G" }
                    }
                }
            }
        }
    }
}

/// Is `target` inside the region the glass covers (the old agent's content),
/// excluding the live map? Pure on class/attr chains for testability.
pub(super) fn drops_input(ancestors: &[(&str, bool)]) -> bool {
    let mut covered = false;
    for (class, live) in ancestors {
        if *live {
            return false;
        }
        if class
            .split_whitespace()
            .any(|c| c == "ui-shell-main" || c == "ui-shell-loadout")
        {
            covered = true;
        }
    }
    covered
}

fn shares_map(members: &str, current: &str, next: &str) -> bool {
    [current, next]
        .iter()
        .all(|id| members.split_whitespace().any(|member| member == *id))
}

/// `navigator.userAgentData.brands` names Chromium; refraction is Chromium-only.
fn chromium() -> bool {
    use wasm_bindgen::JsValue;
    let get =
        |value: &JsValue, key: &str| js_sys::Reflect::get(value, &JsValue::from_str(key)).ok();
    dom::window()
        .and_then(|window| get(&window.navigator(), "userAgentData"))
        .and_then(|data| get(&data, "brands"))
        .filter(|brands| brands.is_object())
        .is_some_and(|brands| {
            js_sys::Array::from(&brands).iter().any(|brand| {
                get(&brand, "brand")
                    .and_then(|name| name.as_string())
                    .is_some_and(|name| name.contains("Chromium"))
            })
        })
}

fn covered(shell: &str, element: &web_sys::Element) -> bool {
    let mut chain = Vec::new();
    let mut node = Some(element.clone());
    while let Some(current) = node {
        if current.id() == shell {
            break;
        }
        chain.push((
            current.class_name(),
            current.has_attribute("data-switch-members"),
        ));
        node = current.parent_element();
    }
    let chain: Vec<_> = chain.iter().map(|(c, l)| (c.as_str(), *l)).collect();
    drops_input(&chain)
}

/// Focus leaves the old agent's controls; rail/map focus is kept.
fn release_focus(shell: &str) {
    if let Some(active) = dom::active().filter(|active| covered(shell, active)) {
        if let Ok(active) = active.dyn_into::<web_sys::HtmlElement>() {
            let _ = active.blur();
        }
    }
}

fn map_hole(shell: &str, pair: Option<(&str, &str)>) -> Option<GlassHole> {
    let map = dom::by_id(shell)?
        .query_selector(".ui-shell-composer [data-switch-members]")
        .ok()??;
    if let Some((current, next)) = pair {
        let members = map.get_attribute("data-switch-members")?;
        if !shares_map(&members, current, next) {
            return None;
        }
    }
    let glass = dom::by_id(&glass_id(shell))?.get_bounding_client_rect();
    let map = map.get_bounding_client_rect();
    clip_hole(
        (map.left(), map.top(), map.right(), map.bottom()),
        (glass.left(), glass.top(), glass.right(), glass.bottom()),
        (glass.left(), glass.top()),
    )
}

fn drawer_view(shell: &str) -> Option<web_sys::Element> {
    dom::document()?
        .query_selector(&format!("#{shell}-loadout .ui-shell-loadout-scroll"))
        .ok()?
}

const SHIELDED: [&str; 12] = [
    "pointerdown",
    "mousedown",
    "click",
    "dblclick",
    "contextmenu",
    "keydown",
    "keypress",
    "beforeinput",
    "input",
    "paste",
    "drop",
    "submit",
];

/// While a switch is covering, input aimed at the old agent (main + drawer,
/// outside the live map) is dropped in the capture phase; Tab still moves.
fn shield(switch: AgentSwitch) -> Option<[dom::Listener; SHIELDED.len()]> {
    let window = dom::window()?;
    let guard = move |event: web_sys::Event| {
        if switch.target.try_peek().ok().is_none_or(|t| t.is_none()) {
            return;
        }
        if event.type_() == "keydown"
            && event
                .dyn_ref::<web_sys::KeyboardEvent>()
                .is_some_and(|key| key.key() == "Tab")
        {
            return;
        }
        let shell = switch.shell_id.peek().clone();
        let target = event
            .target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok());
        if target.is_some_and(|target| covered(&shell, &target)) {
            event.prevent_default();
            event.stop_immediate_propagation();
        }
    };
    Some(SHIELDED.map(|kind| dom::Listener::new(&window, kind, true, guard)))
}

/// Intersect the map with the glass viewport, in glass coordinates.
pub(super) fn clip_hole(
    map: (f64, f64, f64, f64),
    view: (f64, f64, f64, f64),
    glass_origin: (f64, f64),
) -> Option<GlassHole> {
    let (left, top) = (map.0.max(view.0), map.1.max(view.1));
    let (right, bottom) = (map.2.min(view.2), map.3.min(view.3));
    (right > left && bottom > top).then_some(GlassHole {
        x: left - glass_origin.0,
        y: top - glass_origin.1,
        width: right - left,
        height: bottom - top,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_work_map_navigation_plays_the_glass() {
        // Rail, launcher, chat-link and route picks swap instantly.
        assert!(!glides(false, false, Some("atlas"), "lyra", false));
        assert!(glides(true, false, Some("atlas"), "lyra", false));
        // Nothing to swap from, or the same agent: instant.
        assert!(!glides(true, false, None, "lyra", false));
        assert!(!glides(true, false, Some("lyra"), "lyra", false));
        // Any pick during a running cover retargets it rather than racing it.
        assert!(glides(false, true, Some("atlas"), "scout", false));
        assert!(!glides(true, false, Some("atlas"), "lyra", true));
    }

    #[test]
    fn cover_drops_input_to_old_agent_but_keeps_rail_and_map_live() {
        assert!(drops_input(&[
            ("ui-composer-input", false),
            ("ui-shell-composer", false),
            ("ui-shell-main", false)
        ]));
        assert!(drops_input(&[
            ("ui-loadout-field", false),
            ("ui-shell-loadout", false)
        ]));
        assert!(!drops_input(&[
            ("ui-shell-agent-row", false),
            ("ui-shell-sidebar", false)
        ]));
        assert!(!drops_input(&[
            ("work-node", false),
            ("work-dock", true),
            ("ui-shell-composer", false),
            ("ui-shell-main", false)
        ]));
        assert!(!drops_input(&[]));
    }

    #[test]
    fn glass_keeps_only_a_shared_dock_sharp() {
        assert!(shares_map("alpha beta gamma", "alpha", "gamma"));
        assert!(!shares_map("alpha beta", "alp", "beta"));
        assert!(!shares_map("alpha beta", "alpha", "gamma"));
    }

    #[test]
    fn map_hole_is_clipped_to_glass_viewport_in_glass_coordinates() {
        let hole = clip_hole(
            (900., 40., 1300., 400.),
            (880., 100., 1320., 900.),
            (280., 0.),
        );
        assert_eq!(
            hole,
            Some(GlassHole {
                x: 620.,
                y: 100.,
                width: 400.,
                height: 300.
            })
        );
        assert_eq!(
            clip_hole(
                (900., 0., 1300., 90.),
                (880., 100., 1320., 900.),
                (280., 0.)
            ),
            None
        );
    }
}
