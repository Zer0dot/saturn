use super::{model::*, Player};
use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;
use js_sys::Reflect;
use wasm_bindgen::JsValue;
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

#[derive(Clone, PartialEq)]
pub(super) struct Popup {
    window: Window,
    name: String,
}
impl Popup {
    pub fn open(key: &SceneKey) -> Option<Self> {
        let parent = web_sys::window()?;
        let token = random_id();
        let name = format!("saturnScene:{token}");
        let url = format!("{}/?scene-window={token}", crate::canvas::prefix());
        let window = parent
            .open_with_url_and_target_and_features(&url, "_blank", "popup,width=1050,height=780")
            .ok()??;
        let handoff = js_sys::Object::new();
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
fn linked() -> Option<SceneKey> {
    let window = web_sys::window()?;
    let name = format!("saturnScene:{}", token()?);
    let parent = window.opener().ok()?;
    let handoff = Reflect::get(&parent, &name.into()).ok()?;
    if Reflect::get(&handoff, &"window".into()).ok()? != JsValue::from(window) {
        return None;
    }
    let raw = Reflect::get(&handoff, &"key".into()).ok()?.as_string()?;
    let key: SceneKey = serde_json::from_str(&raw).ok()?;
    key.valid().then_some(key)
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
        if let Some(owner)=owner {
            Player{owner,place:Place::Detached}
        } else {
            div{class:"scene-unlinked","This scene is no longer linked. Open it from chat."}
        }
    }
}
