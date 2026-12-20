use crate::helpers::dom::add_listener;
use dioxus::core::{generation, schedule_update};
use dioxus::prelude::*;
use gloo_timers::callback::Interval;
use std::{cell::Cell, rc::Rc};

pub mod desktop;
#[cfg(any(target_arch = "wasm32", test))]
mod file_key;

#[cfg(any(target_arch = "wasm32", test))]
fn source_key(file: &str) -> u32 {
    const KEYS: &[u32] = include!(concat!(env!("OUT_DIR"), "/file_keys.rs"));
    let normalized = file.replace('\\', "/");
    let Some((prefix, relative)) = normalized.rsplit_once("crates/saturn-app-client/src/") else {
        return 0;
    };
    if !prefix.is_empty() && !prefix.ends_with('/') {
        return 0;
    }
    let key = file_key::key(relative);
    if KEYS.binary_search(&key).is_ok() {
        key
    } else {
        0
    }
}

#[cfg(target_arch = "wasm32")]
pub fn install_panic_hook() {
    desktop::start();
    std::panic::set_hook(Box::new(|info| {
        let (key, line, col) = info.location().map_or((0, 0, 0), |loc| {
            (source_key(loc.file()), loc.line(), loc.column())
        });
        desktop::signal(&format!("panic,{key},{line},{col}"));
        if let Some(banner) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id("saturn-recovery"))
        {
            let _ = banner.set_attribute("data-fatal", "");
            let _ = banner.remove_attribute("hidden");
        }
        web_sys::console::error_1(&format!("Saturn UI panic at {key}:{line}:{col}").into());
    }));
}

#[derive(Clone, Copy, Default)]
struct Probe {
    pending: Option<usize>,
    missed: u8,
    started: Option<f64>,
}

impl Probe {
    fn sample(&mut self, rendered: usize) -> bool {
        if self.pending == Some(rendered) {
            self.missed = self.missed.saturating_add(1);
            false
        } else {
            self.pending = Some(rendered);
            self.missed = 0;
            true
        }
    }

    fn resumed(mut self) -> Self {
        self.missed = 0;
        self.started = None;
        self
    }

    fn stalled(self) -> bool {
        self.missed >= 3
    }
}

#[component]
pub fn RenderProbe() -> Element {
    // Timer and recovery control must not depend on the VDOM task polling.
    let handle = use_hook(|| {
        let window = web_sys::window()?;
        let document = window.document()?;
        let banner = document.get_element_by_id("saturn-recovery")?;
        let state = Rc::new(Cell::new(Probe::default()));
        let render = state.clone();
        let reset = state.clone();
        let visibility = add_listener(&document, "visibilitychange", move |_| {
            reset.set(reset.get().resumed())
        });
        let update = schedule_update();
        let timer = Interval::new(5_000, move || {
            if document.hidden() {
                return;
            }
            desktop::flush();
            if banner.has_attribute("data-fatal") {
                return;
            }
            let Some(rendered) = document
                .get_element_by_id("saturn-render")
                .and_then(|el| el.text_content())
                .and_then(|text| text.parse().ok())
            else {
                return;
            };
            let mut probe = state.get();
            let request = probe.sample(rendered);
            if request && desktop::active() {
                probe.started = web_sys::window()
                    .and_then(|w| w.performance())
                    .map(|p| p.now());
            }
            state.set(probe);
            if probe.stalled() && banner.has_attribute("hidden") {
                desktop::signal("stall");
                web_sys::console::error_1(
                    &"Saturn UI: no render after three foreground checks".into(),
                );
                let _ = banner.remove_attribute("hidden");
            } else if request {
                if !banner.has_attribute("hidden") {
                    desktop::signal("recovered");
                    let _ = banner.set_attribute("hidden", "");
                }
                update();
            }
        });
        Some((render, Rc::new((timer, visibility))))
    });
    if let Some((state, _)) = handle {
        let mut probe = state.get();
        if let Some(start) = probe.started.take() {
            state.set(probe);
            if let Some(clock) = web_sys::window().and_then(|w| w.performance()) {
                desktop::latency(clock.now() - start);
            }
        }
    }
    let rendered = generation();
    rsx! { span { id: "saturn-render", hidden: true, "{rendered}" } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_sites_only_identify_known_client_sources() {
        assert_eq!(source_key(file!()), file_key::key("render_health.rs"));
        assert_eq!(
            source_key(r"C:\private\crates\saturn-app-client\src\main.rs"),
            2939842921
        );
        assert_eq!(source_key("/private/dependency/src/main.rs"), 0);
        assert_eq!(source_key("crates/saturn-app-client/src/canary.rs"), 0);
    }

    #[test]
    fn backgrounding_resets_the_deadline_without_queuing_another_render() {
        let mut probe = Probe::default();
        assert!(probe.sample(1));
        for _ in 0..2 {
            assert!(!probe.sample(1));
        }
        probe = probe.resumed();
        assert!(!probe.sample(1));
        assert!(!probe.stalled());
    }

    #[test]
    fn slow_render_keeps_one_probe_outstanding_and_recovers() {
        let mut probe = Probe::default();
        assert!(probe.sample(1));
        for _ in 0..2 {
            assert!(!probe.sample(1));
            assert!(!probe.stalled());
        }
        assert!(!probe.sample(1));
        assert!(probe.stalled());
        assert!(probe.sample(2));
        assert!(!probe.stalled());
    }
}
