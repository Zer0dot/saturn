use super::Scene;
use gloo_net::http::Request;
use js_sys::{Array, ArrayBuffer};
use serde::Deserialize;
use serde_json::{json, Value};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{AbortController, MessagePort, RequestCredentials, RequestMode, RequestRedirect};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Read {
    Text { index: usize },
    Image { index: usize },
    Tile { index: usize, z: u8, x: u32, y: u32 },
}

impl Read {
    fn body(&self, scene: &Scene) -> Option<Value> {
        let mut body = json!({"user_id":scene.key.user_id, "revision":scene.revision});
        let index = match *self {
            Read::Text { index } | Read::Image { index }
                if scene.resources.get(index)? != "osm" =>
            {
                index
            }
            Read::Tile { index, z, x, y }
                if scene.resources.get(index)? == "osm" && z <= 19 && x < 1 << z && y < 1 << z =>
            {
                body["z"] = z.into();
                body["x"] = x.into();
                body["y"] = y.into();
                index
            }
            _ => return None,
        };
        body["index"] = index.into();
        Some(body)
    }

    async fn fetch(self, request: Request) -> Option<(String, ArrayBuffer)> {
        let response = request.send().await.ok()?;
        if response.status() != 200 {
            return None;
        }
        let header = response.headers().get("content-type")?;
        let mime = header.split(';').next()?.trim();
        match (self, mime) {
            (Read::Text { .. }, "text/plain")
            | (Read::Image { .. } | Read::Tile { .. }, "image/png" | "image/jpeg" | "image/webp") =>
                {}
            _ => return None,
        }
        // Keep resource payloads out of the Wasm heap. The port transfers
        // ownership of this same browser buffer to the trusted frame.
        let response: web_sys::Response = response.into();
        let buffer = JsFuture::from(response.array_buffer().ok()?)
            .await
            .ok()?
            .dyn_into::<ArrayBuffer>()
            .ok()?;
        (buffer.byte_length() <= 2 * 1024 * 1024).then(|| (mime.to_owned(), buffer))
    }
}

// One controller per mounted grant. Futures hold only its signal.
pub(super) struct Reads(AbortController);
impl Drop for Reads {
    fn drop(&mut self) {
        self.0.abort();
    }
}
impl Reads {
    pub(super) fn new() -> Option<Self> {
        AbortController::new().ok().map(Self)
    }

    fn prepare(&self, scene: &Scene, raw: &str) -> Option<(Read, Request)> {
        if raw.len() > 160 || !scene.key.valid() || scene.revision < 1 {
            return None;
        }
        let read: Read = serde_json::from_str(raw).ok()?;
        let request = Request::post(&format!("{}/resources", scene.key.endpoint()))
            .credentials(RequestCredentials::SameOrigin)
            .mode(RequestMode::SameOrigin)
            .redirect(RequestRedirect::Error)
            .abort_signal(Some(&self.0.signal()))
            .json(&read.body(scene)?)
            .ok()?;
        Some((read, request))
    }
}

pub(super) fn respond(reads: Option<&Reads>, scene: &Scene, raw: &str, reply: MessagePort) {
    let Some((read, request)) = reads.and_then(|r| r.prepare(scene, raw)) else {
        let _ = reply.post_message(&JsValue::NULL);
        return;
    };
    wasm_bindgen_futures::spawn_local(async move {
        if let Some((mime, buffer)) = read.fetch(request).await {
            let payload = Array::of2(&mime.into(), &buffer);
            if reply
                .post_message_with_transferable(&payload, &Array::of1(&buffer))
                .is_ok()
            {
                return;
            }
        }
        let _ = reply.post_message(&JsValue::NULL);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn body(message: Value) -> Option<Value> {
        let scene = serde_json::from_value(json!({
            "agent_id":"a", "scene_id":"s", "user_id":"viewer", "revision":3,
            "resources":["osm","https://example.org/image"], "status":"active",
            "source":"", "agent_title":"", "title":""
        }))
        .unwrap();
        serde_json::from_value::<Read>(message).ok()?.body(&scene)
    }

    #[test]
    fn requests_cannot_replace_the_declared_source_or_viewer() {
        assert_eq!(
            body(json!({"kind":"image","index":1})),
            Some(json!({"index":1,"revision":3,"user_id":"viewer"}))
        );
        for msg in [
            json!({"kind":"image","index":1,"url":"https://example.org/other"}),
            json!({"kind":"text","index":1,"user_id":"other"}),
            json!({"kind":"image","index":0}),
            json!({"kind":"image","index":2}),
            json!({"kind":"tile","index":1,"z":0,"x":0,"y":0}),
        ] {
            assert_eq!(body(msg), None);
        }
    }

    proptest! {
        #[test]
        fn tiles_are_within_the_declared_grid(z in 0u8..24, x in 0u32..600000, y in 0u32..600000) {
            let result=body(json!({"kind":"tile","index":0,"z":z,"x":x,"y":y}));
            let valid=z<=19 && x.max(y)<2u32.pow(z.into());
            prop_assert_eq!(result, valid.then(||json!({"user_id":"viewer","revision":3,"index":0,"z":z,"x":x,"y":y})));
        }
    }
}
