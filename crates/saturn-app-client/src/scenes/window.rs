use super::{model::*, Player};
use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;
use js_sys::Reflect;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::Window;

pub(super) fn random_id() -> String {
    let mut bytes = [0u8; 16];
    let crypto = web_sys::window().unwrap().crypto().unwrap();
    crypto.get_random_values_with_u8_array(&mut bytes).unwrap();
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn token() -> Option<String> {
    let search = web_sys::window()?.location().search().ok()?;
    let id = search.strip_prefix("?scene-window=")?;
    uuid(id).then(|| id.into())
}

pub fn detached() -> bool {
    token().is_some()
}

// A single slot per viewer/widget, shared by reference with only its linked
// window. Never serialize approval into drafts, storage or a popup URL.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Consent(js_sys::Array);

fn identity(scene: &Scene) -> String {
    serde_json::to_string(&(
        crate::canvas::prefix(),
        &scene.key,
        &scene.source,
        &scene.resources,
    ))
    .unwrap()
}

impl Consent {
    pub fn approve(&self, scene: &Scene) {
        self.0.set(0, identity(scene).into());
        self.0.set(1, random_id().into());
    }
    pub fn generation(&self) -> Option<String> {
        self.0.get(1).as_string()
    }
    pub fn revoke(&self) {
        self.0.set_length(0);
    }
    pub fn refresh(&self, scene: &Scene) -> Option<i64> {
        if matches!(scene.status.as_str(), "active" | "minimized")
            && self
                .0
                .get(0)
                .as_string()
                .is_some_and(|value| value == identity(scene))
        {
            Some(scene.revision)
        } else {
            self.revoke();
            None
        }
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Popup {
    window: Window,
    name: String,
}
impl Popup {
    pub fn open(key: &SceneKey, consent: Consent) -> Option<Self> {
        let parent = web_sys::window()?;
        let token = random_id();
        let name = format!("saturnScene:{token}");
        let url = format!("{}/?scene-window={token}", crate::canvas::prefix());
        let window = parent
            .open_with_url_and_target_and_features(&url, "_blank", "popup,width=1050,height=780")
            .ok()??;
        let handoff = js_sys::Object::new();
        Reflect::set(&handoff, &"consent".into(), &consent.0).ok()?;
        Reflect::set(&handoff, &"window".into(), &window).ok()?;
        Reflect::set(
            &handoff,
            &"key".into(),
            &serde_json::to_string(key).ok()?.into(),
        )
        .ok()?;
        Reflect::set(&parent, &JsValue::from_str(&name), &handoff).ok()?;
        Some(Self { window, name })
    }
    pub fn closed(&self) -> bool {
        self.window.closed().unwrap_or(true)
    }
    pub fn focus(&self) {
        let _ = self.window.focus();
    }
    pub fn dock(&self) {
        if let Some(parent) = web_sys::window() {
            let _ = Reflect::delete_property(&parent, &JsValue::from_str(&self.name));
        }
        let _ = self.window.close();
    }
}

// A URL alone cannot launch a scene or choose its recipient.
fn linked() -> Option<(SceneKey, Consent)> {
    let window = web_sys::window()?;
    let name = format!("saturnScene:{}", token()?);
    let parent = window.opener().ok()?;
    let handoff = Reflect::get(&parent, &name.into()).ok()?;
    if Reflect::get(&handoff, &"window".into()).ok()? != JsValue::from(window) {
        return None;
    }
    let raw = Reflect::get(&handoff, &"key".into()).ok()?.as_string()?;
    let key: SceneKey = serde_json::from_str(&raw).ok()?;
    let slot = Reflect::get(&handoff, &"consent".into()).ok()?;
    if !js_sys::Array::is_array(&slot) {
        return None;
    }
    key.valid().then(|| (key, Consent(slot.unchecked_into())))
}

// Install before the shell shortcuts. An opaque frame forwards Escape
// separately via the source-checked player bridge.
pub(super) fn use_escape(deck: super::Deck) {
    use wasm_bindgen::closure::Closure;
    let listener = use_hook(move || {
        let callback = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(
            move |event: web_sys::KeyboardEvent| {
                if event.key() != "Escape"
                    || event.default_prevented()
                    || event.is_composing()
                    || deck.overlay.peek().is_none()
                {
                    return;
                }
                // Keep the shell from consuming the same key. Leave the native
                // default intact for open dialogs and popovers.
                event.stop_immediate_propagation();
                if !event.repeat() && deck.escape() {
                    event.prevent_default();
                }
            },
        );
        if let Some(w) = web_sys::window() {
            let _ = w.add_event_listener_with_callback_and_bool(
                "keydown",
                callback.as_ref().unchecked_ref(),
                true,
            );
        }
        std::rc::Rc::new(callback)
    });
    use_drop(move || {
        if let Some(w) = web_sys::window() {
            let _ = w.remove_event_listener_with_callback_and_bool(
                "keydown",
                listener.as_ref().as_ref().unchecked_ref(),
                true,
            );
        }
    });
}

#[component]
pub fn SceneWindow() -> Element {
    let mut link = use_signal(linked);
    use_future(move || async move {
        while link.peek().is_some() {
            TimeoutFuture::new(500).await;
            if linked() != *link.peek() {
                link.set(None);
                let _ = web_sys::window().unwrap().close();
                break;
            }
        }
    });
    let owner = link();
    rsx! {
        document::Stylesheet{href:super::STYLE}
        document::Stylesheet{href:super::PLAYER_STYLE}
        document::Title { "Saturn · Studio" }
        if let Some((owner,consent))=owner {
            Player{owner,place:Place::Detached,handoff:consent}
        } else {
            div{class:"scene-unlinked","This scene is no longer linked. Open it from chat."}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    proptest! {
        #[test]
        fn consent_follows_layout_but_never_other_programs_or_viewers(
            source in "[a-z]{0,32}", path in "[a-z]{1,10}", revision in 2..i64::MAX
        ) {
            let mut scene: Scene = serde_json::from_value(json!({
                "user_id":"viewer", "agent_id":"agent", "scene_id":"widget",
                "revision":1, "status":"active", "source":source,
                "title":"Title", "agent_title":"Author",
                "resources":["osm",format!("https://example.org/{path}")]
            })).unwrap();
            let approved = identity(&scene);
            scene.revision = revision;
            scene.status = "minimized".into();
            scene.title = "Moved".into();
            prop_assert_eq!(identity(&scene), approved.as_str());
            crate::canvas::with_prefix("/c/other", || assert_ne!(identity(&scene), approved));
            for change in [
                (|s: &mut Scene| s.source.push(';')) as fn(&mut Scene),
                |s| s.key.scene_id.push('2'),
                |s| s.key.user_id.push('2'),
                |s| s.key.agent_id.push('2'),
                |s| s.resources.reverse(),
            ] {
                let mut updated = scene.clone();
                change(&mut updated);
                prop_assert_ne!(identity(&updated), approved.as_str());
            }
        }
    }
}
