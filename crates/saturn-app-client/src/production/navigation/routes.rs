//! Browser route projection only; selected-agent and drafts remain existing App owners.
use dioxus::prelude::*;
use saturn_app_client::surfaces::shell::ShellIntent;

/// Rejected browser pops compensate without rewriting the popped history entry.
pub(in crate::production) fn use_routes(request: Callback<(ShellIntent, bool), bool>) {
    let ui = use_context::<Signal<crate::models::UiState>>();
    let graph = use_context::<Signal<crate::models::GraphState>>();
    let user = use_context::<Signal<crate::models::CurrentUserState>>();
    let browser = use_hook(Browser::new);
    let initial = use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(current())));
    let mut projected = use_signal(|| false);
    let listener_browser = browser.clone();
    let _listener = use_hook(move || {
        #[cfg(target_arch = "wasm32")]
        {
            let browser = listener_browser.clone();
            Listener::new(EventHandler::new(move |entry| {
                use super::browser_history::Change;
                let change = browser.entries.borrow_mut().pop(entry);
                let change = if let Change::Request(target) = change {
                    let exists = match &target.route {
                        Route::New => true,
                        Route::Chat(id) => graph.peek().nodes.get(id).is_some_and(|node| {
                            node.status != crate::models::AgentStatus::Terminated
                        }),
                    };
                    let admitted = exists && request.call((target.route.clone().intent(), true));
                    browser.entries.borrow_mut().decide(target, admitted)
                } else {
                    change
                };
                browser.apply(change);
                browser.project(ui.peek().selected_node.as_deref(), false);
            }))
            .map(std::rc::Rc::new)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = listener_browser;
            None::<()>
        }
    });
    use_effect(move || {
        let selected = ui.read().selected_node.clone();
        let authenticated = user.read().user.is_some();
        let graph = graph.read();
        if !authenticated {
            return;
        }
        let pending = initial.borrow().clone();
        if let Some(route) = pending {
            // A real intervening user selection wins over a deferred bootstrap URL.
            if selected.is_some() && Route::selected(selected.as_deref()) != route {
                initial.borrow_mut().take();
                projected.set(true);
                browser.project(selected.as_deref(), true);
                return;
            }
            if let Route::Chat(id) = &route {
                match graph.nodes.get(id) {
                    None => return,
                    Some(node) if node.status == crate::models::AgentStatus::Terminated => {
                        initial.borrow_mut().take();
                        projected.set(true);
                        browser.project(None, true);
                        return;
                    }
                    Some(_) => {}
                }
            }
            initial.borrow_mut().take();
            projected.set(true);
            if !request.call((route.intent(), false)) {
                browser.project(selected.as_deref(), true);
            }
            return;
        }
        let replace = !*projected.peek();
        if replace {
            projected.set(true);
        }
        browser.project(selected.as_deref(), replace);
    });
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Route {
    New,
    Chat(String),
}
impl Route {
    fn intent(self) -> ShellIntent {
        match self {
            Self::New => ShellIntent::NewChat,
            Self::Chat(id) => ShellIntent::SelectAgent(id),
        }
    }

    #[cfg(any(target_arch = "wasm32", test))]
    pub fn parse(hash: &str) -> Option<Self> {
        if hash == "#saturn/new" {
            return Some(Self::New);
        }
        let id = hash.strip_prefix("#saturn/chat/")?;
        (!id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b"-_".contains(&ch)))
        .then(|| Self::Chat(id.into()))
    }
    #[cfg(any(target_arch = "wasm32", test))]
    pub fn hash(&self) -> String {
        match self {
            Self::New => "#saturn/new".into(),
            Self::Chat(id) => format!("#saturn/chat/{id}"),
        }
    }
    pub fn selected(id: Option<&str>) -> Self {
        id.map_or(Self::New, |id| Self::Chat(id.into()))
    }
}

#[cfg(target_arch = "wasm32")]
fn current() -> Option<Route> {
    Route::parse(&web_sys::window()?.location().hash().ok()?)
}

#[cfg(not(target_arch = "wasm32"))]
fn current() -> Option<Route> {
    None
}

#[cfg(target_arch = "wasm32")]
struct Browser {
    entries: std::cell::RefCell<super::browser_history::Entries>,
}
#[cfg(target_arch = "wasm32")]
impl Browser {
    fn new() -> std::rc::Rc<Self> {
        let entry = browser_entry().unwrap_or(super::browser_history::Entry {
            index: 0,
            route: current().unwrap_or(Route::New),
        });
        stamp(entry.index, None, true);
        std::rc::Rc::new(Self {
            entries: std::cell::RefCell::new(super::browser_history::Entries::new(entry)),
        })
    }
    fn project(&self, selected: Option<&str>, replace: bool) {
        let change = self
            .entries
            .borrow_mut()
            .project(Route::selected(selected), replace);
        self.apply(change);
    }
    fn apply(&self, change: super::browser_history::Change) {
        use super::browser_history::Change;
        match change {
            Change::Go(delta) => {
                if let Some(history) = web_sys::window().and_then(|window| window.history().ok()) {
                    let _ = history.go_with_delta(delta);
                }
            }
            Change::Push(entry) => stamp(entry.index, Some(&entry.route.hash()), false),
            Change::Replace(entry) => stamp(entry.index, Some(&entry.route.hash()), true),
            Change::None | Change::Request(_) => {}
        }
    }
}
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
struct Browser;
#[cfg(not(target_arch = "wasm32"))]
impl Browser {
    fn new() -> Self {
        Self
    }
    fn project(&self, _: Option<&str>, _: bool) {}
}

#[cfg(target_arch = "wasm32")]
fn browser_entry() -> Option<super::browser_history::Entry> {
    let history = web_sys::window()?.history().ok()?;
    let state = history.state().ok()?;
    let index = js_sys::Reflect::get(&state, &"saturnUiIndex".into())
        .ok()?
        .as_f64()?;
    if !index.is_finite() || index.fract() != 0.0 || index.abs() > i32::MAX as f64 {
        return None;
    }
    Some(super::browser_history::Entry {
        index: index as i32,
        route: current()?,
    })
}

#[cfg(target_arch = "wasm32")]
fn stamp(index: i32, hash: Option<&str>, replace: bool) {
    use wasm_bindgen::JsCast;
    if let Some(history) = web_sys::window().and_then(|window| window.history().ok()) {
        let state = js_sys::Object::new();
        if let Ok(old) = history.state() {
            if old.is_object() {
                js_sys::Object::assign(&state, old.unchecked_ref());
            }
        }
        let _ = js_sys::Reflect::set(&state, &"saturnUiIndex".into(), &index.into());
        let _ = if replace {
            history.replace_state_with_url(&state, "", hash)
        } else {
            history.push_state_with_url(&state, "", hash)
        };
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) struct Listener {
    window: web_sys::Window,
    callback: wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
}
#[cfg(target_arch = "wasm32")]
impl Listener {
    pub fn new(
        on_route: dioxus::prelude::EventHandler<super::browser_history::Entry>,
    ) -> Option<Self> {
        use wasm_bindgen::JsCast;
        let window = web_sys::window()?;
        let callback = wasm_bindgen::closure::Closure::wrap(Box::new(move |_: web_sys::Event| {
            if let Some(entry) = browser_entry() {
                on_route.call(entry);
            }
        }) as Box<dyn FnMut(_)>);
        window
            .add_event_listener_with_callback("popstate", callback.as_ref().unchecked_ref())
            .ok()?;
        Some(Self { window, callback })
    }
}
#[cfg(target_arch = "wasm32")]
impl Drop for Listener {
    fn drop(&mut self) {
        use wasm_bindgen::JsCast;
        let _ = self.window.remove_event_listener_with_callback(
            "popstate",
            self.callback.as_ref().unchecked_ref(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes_carry_only_valid_canonical_identity_and_roundtrip_without_a_message() {
        for route in [Route::New, Route::Chat("canonical-agent-id".into())] {
            assert_eq!(Route::parse(&route.hash()), Some(route));
        }
        for hash in [
            "",
            "#fixture/chat/id",
            "#saturn/chat/",
            "#saturn/chat/a/b",
            "#saturn/chat/a?secret=body",
            "#saturn/chat/%2f",
        ] {
            assert!(Route::parse(hash).is_none());
        }
        assert_eq!(Route::selected(None), Route::New);
    }
}
