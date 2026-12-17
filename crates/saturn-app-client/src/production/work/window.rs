//! The opener owns selection and graph updates. No session bootstrap or
//! second subscription in the detached map.
use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;
use js_sys::{Array, Function, Reflect};
use saturn_app_client::surfaces::work::{WorkMap, WorkMapModel};
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use web_sys::Window;

const LINK: &str = "saturnWorkMap";
const QUERY: &str = "?work-window=1";
const CHILD: u32 = 0;
const SELECT: u32 = 1;
const SNAPSHOT: u32 = 2;
type Snapshot = (WorkMapModel, Option<String>);

pub(crate) fn detached() -> bool {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .as_deref()
        == Some(QUERY)
}

struct Popup {
    window: Window,
    link: Array,
    _select: Closure<dyn Fn(String)>,
}

impl Drop for Popup {
    fn drop(&mut self) {
        if let Some(owner) = web_sys::window() {
            let _ = Reflect::delete_property(&owner, &LINK.into());
        }
        let _ = self.window.close();
    }
}

#[derive(Clone, Copy)]
pub(super) struct MapWindow {
    popup: Signal<Option<Popup>>,
    select: EventHandler<String>,
}

impl MapWindow {
    pub(super) fn is_open(self) -> bool {
        self.popup.read().is_some()
    }

    pub(super) fn open(mut self) {
        if self.popup.peek().is_some() {
            self.focus();
            return;
        }
        let Some(owner) = web_sys::window() else {
            return;
        };
        let url = format!("{}/{QUERY}", saturn_app_client::canvas::prefix());
        let Ok(Some(window)) = owner.open_with_url_and_target_and_features(
            &url,
            "_blank",
            "popup,width=820,height=640",
        ) else {
            return;
        };
        let select = Closure::<dyn Fn(String)>::new(move |id| self.select.call(id));
        let link = Array::new();
        link.set(CHILD, window.clone().into());
        link.set(SELECT, select.as_ref().clone());
        let popup = Popup {
            window,
            link,
            _select: select,
        };
        if Reflect::set(&owner, &LINK.into(), &popup.link).unwrap_or(false) {
            self.popup.set(Some(popup));
        }
    }

    pub(super) fn focus(self) {
        if let Some(popup) = self.popup.peek().as_ref() {
            let _ = popup.window.focus();
        }
    }

    pub(super) fn close(mut self) {
        self.popup.set(None);
    }
}

pub(super) fn use_window(
    model: Option<WorkMapModel>,
    highlight: Option<String>,
    select: EventHandler<String>,
) -> MapWindow {
    let popup = use_signal(|| None::<Popup>);
    let current = model.clone();
    let select = use_callback(move |id: String| {
        if current
            .as_ref()
            .is_some_and(|map| map.agents.iter().any(|a| a.id == id))
        {
            select.call(id);
        }
    });
    let handle = MapWindow { popup, select };
    use_effect(use_reactive!(|model, highlight| {
        if !handle.is_open() {
            return;
        }
        let Some(model) = model else {
            return handle.close();
        };
        if let Some(popup) = popup.peek().as_ref() {
            let raw = serde_json::to_string(&(model, highlight)).unwrap();
            popup.link.set(SNAPSHOT, raw.into());
        }
    }));
    use_resource(move || {
        let watching = handle.is_open();
        async move {
            if !watching {
                return;
            }
            loop {
                TimeoutFuture::new(400).await;
                if popup
                    .peek()
                    .as_ref()
                    .is_some_and(|p| p.window.closed().unwrap_or(true))
                {
                    handle.close();
                    break;
                }
            }
        }
    });
    handle
}

// Reading the opener's property requires same origin. A copied URL does not
// suffice: the owner must have opened this exact browsing context.
fn linked() -> Option<Array> {
    let window = web_sys::window()?;
    let owner = window.opener().ok()?;
    if owner.is_null() || owner.unchecked_ref::<Window>().closed().ok()? {
        return None;
    }
    let value = Reflect::get(&owner, &LINK.into()).ok()?;
    if !Array::is_array(&value) {
        return None;
    }
    let link: Array = value.unchecked_into();
    (link.get(CHILD) == JsValue::from(window)).then_some(link)
}

#[component]
pub(crate) fn WorkWindow() -> Element {
    let mut snapshot = use_signal(|| None::<Snapshot>);
    use_future(move || async move {
        let mut previous = JsValue::UNDEFINED;
        while let Some(link) = linked() {
            let raw = link.get(SNAPSHOT);
            if raw != previous {
                snapshot.set(raw.as_string().and_then(|s| serde_json::from_str(&s).ok()));
                previous = raw;
            }
            TimeoutFuture::new(80).await;
        }
        snapshot.set(None);
        let _ = web_sys::window().unwrap().close();
    });
    rsx! {
        document::Title { "Saturn · Work map" }
        document::Stylesheet { href: crate::MAIN_CSS }
        document::Stylesheet { href: crate::TAILWIND_CSS }
        document::Stylesheet { href: asset!("/assets/ui.css") }
        document::Stylesheet { href: asset!("/assets/ui-shell.css") }
        div { class: "saturn-ui work-window",
            if let Some((model, highlight)) = snapshot() {
                WorkMap { model, highlight,
                    on_select: move |id: String| {
                        if let Some(select) = linked().and_then(|l| l.get(SELECT).dyn_into::<Function>().ok()) {
                            let _ = select.call1(&JsValue::UNDEFINED, &id.into());
                        }
                    },
                    controls: rsx! {
                        button {
                            r#type: "button", title: "Return work map", aria_label: "Return work map",
                            onclick: move |_| { let _ = web_sys::window().unwrap().close(); },
                            "↩"
                        }
                    }
                }
            } else {
                "Open the work map from chat."
            }
        }
    }
}
