use std::cell::Cell;

#[derive(Default, Clone, Copy)]
struct Activity {
    events: u32,
    updates: u32,
    rows: u32,
    pages: u32,
    probe_ms: u32,
    window_events: u32,
    paged: bool,
}

thread_local! {
    static ACTIVITY: Cell<Option<Activity>> = const { Cell::new(None) };
}

pub fn active() -> bool {
    ACTIVITY.get().is_some()
}

#[cfg(target_arch = "wasm32")]
pub fn start() {
    if root().is_some_and(|root| root.has_attribute("data-saturn-desktop")) {
        ACTIVITY.set(Some(Activity::default()));
        flush();
    }
}

fn root() -> Option<web_sys::Element> {
    web_sys::window()?.document()?.document_element()
}

pub fn signal(value: &str) {
    if !active() {
        return;
    }
    let Some(root) = root() else { return };
    if let (Some(document), Ok(event)) =
        (root.owner_document(), web_sys::Event::new("saturn-health"))
    {
        if root.set_attribute("data-saturn-signal", value).is_ok() {
            let _ = document.dispatch_event(&event);
        }
    }
}

impl Activity {
    fn event(&mut self) -> bool {
        self.events = self.events.saturating_add(1);
        self.window_events = self.window_events.saturating_add(1);
        self.window_events == 64
    }

    fn page(&mut self) -> bool {
        self.pages = self.pages.saturating_add(1);
        !std::mem::replace(&mut self.paged, true)
    }

    fn sample(&mut self, memory: u32) -> String {
        self.window_events = 0;
        self.paged = false;
        let revision = option_env!("SATURN_WASM_REVISION")
            .filter(|value| {
                value.len() == 12
                    && value
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
            .unwrap_or("unknown");
        format!(
            "{revision},{},{},{},{},{memory},{}",
            self.events, self.updates, self.rows, self.pages, self.probe_ms
        )
    }
}

fn update<T>(action: impl FnOnce(&mut Activity) -> T) -> Option<T> {
    let mut activity = ACTIVITY.get()?;
    let result = action(&mut activity);
    ACTIVITY.set(Some(activity));
    Some(result)
}

pub fn event() {
    if update(Activity::event) == Some(true) {
        signal("burst");
    }
}

#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub fn page() {
    if update(Activity::page) == Some(true) {
        signal("page");
    }
}

pub fn history(rows: usize) {
    update(|a| {
        a.updates = a.updates.saturating_add(1);
        a.rows = rows.try_into().unwrap_or(u32::MAX);
    });
}

pub fn latency(elapsed: f64) {
    update(|a| a.probe_ms = elapsed.ceil() as u32);
}

pub fn flush() {
    #[cfg(target_arch = "wasm32")]
    let pages = core::arch::wasm32::memory_size::<0>() as u32;
    #[cfg(not(target_arch = "wasm32"))]
    let pages = 0;
    if let Some(value) = update(|a| a.sample(pages)) {
        if let Some(root) = root() {
            let _ = root.set_attribute("data-saturn-health", &value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breadcrumbs_are_bounded_even_after_totals_saturate() {
        let mut activity = Activity {
            events: u32::MAX - 1,
            pages: u32::MAX,
            ..Activity::default()
        };
        for _ in 0..2 {
            assert_eq!((0..20_000).filter(|_| activity.event()).count(), 1);
            assert!(activity.page());
            assert!(!activity.page());
            let sample = activity.sample(200);
            assert_eq!(
                sample.split_once(',').unwrap().1,
                "4294967295,0,0,4294967295,200,0"
            );
        }
    }
}
