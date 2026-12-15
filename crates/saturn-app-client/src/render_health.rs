use crate::helpers::dom::add_listener;
use dioxus::core::{generation, schedule_update};
use dioxus::prelude::*;
use gloo_timers::callback::Interval;
use std::{cell::Cell, rc::Rc};

#[cfg(target_arch = "wasm32")]
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        // No panic payloads, absolute build paths or application state.
        let location = info.location().map_or_else(String::new, |location| {
            let file = location
                .file()
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or_default();
            format!(" at {file}:{}:{}", location.line(), location.column())
        });
        web_sys::console::error_1(&format!("Saturn UI panic{location}").into());
    }));
}

#[derive(Clone, Copy, Default)]
struct Probe {
    pending: Option<usize>,
    missed: u8,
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
        self
    }

    fn stalled(self) -> bool {
        self.missed >= 3
    }
}

#[component]
pub fn RenderProbe() -> Element {
    // Timer and recovery control must not depend on the VDOM task polling.
    use_hook(|| {
        let window = web_sys::window()?;
        let document = window.document()?;
        let banner = document.get_element_by_id("saturn-recovery")?;
        let button = document.get_element_by_id("saturn-reload")?;
        let reload = add_listener(&button, "click", move |_| {
            let _ = window.location().reload();
        });
        let state = Rc::new(Cell::new(Probe::default()));
        let reset = state.clone();
        let visibility = add_listener(&document, "visibilitychange", move |_| {
            reset.set(reset.get().resumed())
        });
        let update = schedule_update();
        let timer = Interval::new(5_000, move || {
            if document.hidden() {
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
            state.set(probe);
            if probe.stalled() && banner.has_attribute("hidden") {
                web_sys::console::error_1(
                    &"Saturn UI: no render after three foreground checks".into(),
                );
                let _ = banner.remove_attribute("hidden");
            } else if request {
                if !banner.has_attribute("hidden") {
                    let _ = banner.set_attribute("hidden", "");
                }
                update();
            }
        });
        Some(Rc::new((timer, visibility, reload)))
    });
    let rendered = generation();
    rsx! { span { id: "saturn-render", hidden: true, "{rendered}" } }
}

#[cfg(test)]
mod tests {
    use super::*;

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
