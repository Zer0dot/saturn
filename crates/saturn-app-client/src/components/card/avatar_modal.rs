//! Profile-picture crop modal: darkened overlay with a transparent circle
//! cutout; drag positions the image, wheel/slider zoom about the circle
//! center, SAVE bakes the circle content to a 512px square via canvas.

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};

use crate::components::shell::ModalBackdrop;
use crate::helpers::avatar_crop::{
    clamp_offset, crop_rect, default_offset, offset_from_transform, scale, zoom_offset, BAKE_SIZE,
    MAX_ZOOM, MIN_ZOOM,
};
use crate::helpers::dom::{add_listener, ListenerHandle};
use crate::helpers::errors::report_api_error;
use crate::helpers::files::upload_url;
use crate::helpers::hooks::{call_if_mounted, use_mounted};
use crate::models::{AvatarModalState, AvatarWriteGuard, GraphState, ToastState};
use crate::net::api;

/// Viewport side (CSS px); the cutout circle is centered in it.
const VIEW: f64 = 420.0;
/// Cutout circle radius (CSS px).
const RADIUS: f64 = 150.0;

/// App-root host (Lightbox pattern): renders the modal outside the agent
/// panel, whose `transform` would trap a fixed-pos backdrop inside its box.
#[component]
pub fn AvatarModalHost() -> Element {
    let mut state = use_context::<Signal<AvatarModalState>>();

    let Some(agent_id) = state.read().agent_id.clone() else {
        return rsx! {};
    };

    let guard = state.read().write_guard.clone();
    let identity = guard.as_ref().map(|guard| guard.identity).unwrap_or(0);
    let close_guard = guard.clone();
    rsx! {
        AvatarModal {
            key: "{identity}", agent_id, guard,
            on_close: move |_| {
                if guard_check(&close_guard).is_ok() {
                    let mut value=state.write();
                    if value.write_guard==close_guard { value.agent_id=None;value.write_guard=None; }
                }
            },
        }
    }
}

#[derive(Clone)]
enum AvatarSource {
    /// Existing original upload on the server (its `POST /files` path).
    Server(String),
    /// Freshly picked local file, not yet uploaded.
    Local(web_sys::File),
}

#[component]
pub fn AvatarModal(
    agent_id: String,
    on_close: EventHandler<()>,
    #[props(default)] guard: Option<AvatarWriteGuard>,
) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let mut source = use_signal(|| None::<AvatarSource>);
    let mut img_src = use_signal(|| None::<String>);
    let mut object_url = use_signal(|| None::<String>);
    let mut saved_transform = use_signal(|| None::<api::AvatarTransform>);
    // Consumed by the img onload: restore the saved crop (server image) vs
    // seed centered-cover (fresh upload).
    let mut restore_saved = use_signal(|| false);
    let mut nat_dims = use_signal(|| None::<(f64, f64)>);
    let mut offset = use_signal(|| (0.0f64, 0.0f64));
    let mut zoom = use_signal(|| MIN_ZOOM);
    // (mouse_x, mouse_y, offset_x, offset_y) at drag start.
    let mut drag = use_signal(|| None::<(f64, f64, f64, f64)>);
    let mut saving = use_signal(|| false);
    let mounted = use_mounted();

    // Seed from the agent's stored avatar; the modal mounts fresh per open.
    let load_id = agent_id.clone();
    use_future(move || {
        let id = load_id.clone();
        async move {
            let fetched = api::fetch_agent(&id).await;
            // A local pick made while the fetch was in flight wins outright.
            if source.peek().is_some() {
                return;
            }
            match fetched {
                Ok(agent) => {
                    if let Some(src_path) = agent.avatar_source_path {
                        saved_transform.set(agent.avatar_transform);
                        restore_saved.set(true);
                        source.set(Some(AvatarSource::Server(src_path.clone())));
                        img_src.set(Some(upload_url(&src_path)));
                    }
                }
                Err(e) => report_api_error(&mut toasts, "Failed to load avatar", e),
            }
        }
    });

    // Window-level drag tracking; RAII-cleared on unmount.
    let drag_handles: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    {
        let drag_handles = drag_handles.clone();
        use_effect(move || {
            drag_handles.borrow_mut().clear();
            let window = web_sys::window().unwrap();
            let target: &web_sys::EventTarget = window.unchecked_ref();
            let mut h = drag_handles.borrow_mut();

            h.push(add_listener(target, "mousemove", move |evt| {
                let Some((sx, sy, ox0, oy0)) = drag.try_read().ok().and_then(|d| *d) else {
                    return;
                };
                let Some((w, hgt)) = nat_dims.try_read().ok().and_then(|d| *d) else {
                    return;
                };
                let mouse: web_sys::MouseEvent = evt.unchecked_into();
                let z = zoom.try_read().map(|z| *z).unwrap_or(MIN_ZOOM);
                let dx = mouse.client_x() as f64 - sx;
                let dy = mouse.client_y() as f64 - sy;
                if let Ok(mut o) = offset.try_write() {
                    *o = clamp_offset(ox0 + dx, oy0 + dy, w, hgt, RADIUS, z);
                }
            }));
            h.push(add_listener(target, "mouseup", move |_| {
                if let Ok(mut d) = drag.try_write() {
                    *d = None;
                }
            }));
            // Mouseup outside the browser window never fires; blur does.
            h.push(add_listener(target, "blur", move |_| {
                if let Ok(mut d) = drag.try_write() {
                    *d = None;
                }
            }));
        });
    }
    {
        let drag_handles = drag_handles.clone();
        use_drop(move || {
            drag_handles.borrow_mut().clear();
            if let Some(url) = object_url.peek().as_deref() {
                web_sys::Url::revoke_object_url(url).ok();
            }
        });
    }

    let mut apply_zoom = move |new_zoom: f64| {
        let Some((w, h)) = *nat_dims.read() else {
            return;
        };
        let old = *zoom.peek();
        let clamped = new_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let (ox, oy) = *offset.peek();
        let next = zoom_offset(ox, oy, old, clamped, w, h, RADIUS);
        zoom.set(clamped);
        offset.set(next);
    };

    let file_input_id = format!("avatar-file-{agent_id}");
    let img_id = format!("avatar-crop-img-{agent_id}");
    let canvas_id = format!("avatar-bake-{agent_id}");

    let pick_id = file_input_id.clone();
    let open_picker = move |_| {
        if let Some(input) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(&pick_id))
            .and_then(|el| el.dyn_into::<web_sys::HtmlInputElement>().ok())
        {
            input.click();
        }
    };

    let onchange_pick_id = file_input_id.clone();
    let on_file_picked = move |_| {
        let Some(input) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(&onchange_pick_id))
            .and_then(|el| el.dyn_into::<web_sys::HtmlInputElement>().ok())
        else {
            return;
        };
        let Some(file) = input.files().and_then(|fl| fl.get(0)) else {
            return;
        };
        input.set_value("");
        if !file.type_().starts_with("image/") {
            return;
        }
        let Ok(url) = web_sys::Url::create_object_url_with_blob(&file) else {
            return;
        };
        if let Some(old) = object_url.peek().as_deref() {
            web_sys::Url::revoke_object_url(old).ok();
        }
        object_url.set(Some(url.clone()));
        source.set(Some(AvatarSource::Local(file)));
        restore_saved.set(false);
        nat_dims.set(None);
        img_src.set(Some(url));
    };

    let onload_img_id = img_id.clone();
    let on_img_load = move |_| {
        let Some(img) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(&onload_img_id))
            .and_then(|el| el.dyn_into::<web_sys::HtmlImageElement>().ok())
        else {
            return;
        };
        let (w, h) = (img.natural_width() as f64, img.natural_height() as f64);
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        nat_dims.set(Some((w, h)));
        let restored = restore_saved
            .peek()
            .then(|| *saved_transform.peek())
            .flatten();
        restore_saved.set(false);
        match restored {
            Some(t) => {
                let z = t.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
                zoom.set(z);
                offset.set(offset_from_transform(t.x, t.y, w, h, RADIUS, z));
            }
            None => {
                zoom.set(MIN_ZOOM);
                offset.set(default_offset(w, h, RADIUS));
            }
        }
    };

    let save_agent_id = agent_id.clone();
    let save_img_id = img_id.clone();
    let save_canvas_id = canvas_id.clone();
    let mounted_remove = mounted.clone();
    let save_guard = guard.clone();
    let on_save = move |_| {
        if *saving.peek() {
            return;
        }
        let Some((w, h)) = *nat_dims.peek() else {
            return;
        };
        let Some(src) = source.peek().clone() else {
            return;
        };
        let (ox, oy) = *offset.peek();
        let z = *zoom.peek();
        let (cx, cy, side) = crop_rect(ox, oy, w, h, RADIUS, z);
        if guard_check(&save_guard).is_err() {
            return;
        }
        saving.set(true);
        if let Some(guard) = &save_guard {
            if guard.mounted.get() {
                guard.pending.call(true);
            }
        }
        let guard = save_guard.clone();

        let id = save_agent_id.clone();
        let img_id = save_img_id.clone();
        let canvas_id = save_canvas_id.clone();
        let mounted = mounted.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let result =
                bake_and_save(&id, &img_id, &canvas_id, src, (cx, cy, side), z, &guard).await;
            if let Some(guard) = &guard {
                if guard.mounted.get() {
                    guard.pending.call(false);
                }
            }
            if guard_check(&guard).is_err() {
                return;
            }
            match result {
                Ok(cropped_path) => {
                    // Context signal (app-lifetime): plain write, no unmount risk.
                    if let Some(node) = graph.write().nodes.get_mut(&id) {
                        node.avatar_path = Some(cropped_path);
                    }
                    call_if_mounted(&mounted, on_close, ());
                }
                Err(e) => {
                    report_api_error(&mut toasts, "Avatar save failed", e);
                    if let Ok(mut s) = saving.try_write() {
                        *s = false;
                    }
                }
            }
        });
    };

    let remove_agent_id = agent_id.clone();
    let remove_guard = guard.clone();
    let on_remove = move |_| {
        if *saving.peek() {
            return;
        }
        if guard_check(&remove_guard).is_err() {
            return;
        }
        saving.set(true);
        if let Some(guard) = &remove_guard {
            if guard.mounted.get() {
                guard.pending.call(true);
            }
        }
        let guard = remove_guard.clone();
        let id = remove_agent_id.clone();
        let mounted = mounted_remove.clone();
        wasm_bindgen_futures::spawn_local(async move {
            if guard_check(&guard).is_err() {
                if let Some(guard) = &guard {
                    if guard.mounted.get() {
                        guard.pending.call(false);
                    }
                }
                return;
            }
            let result =
                guarded_request(&guard, || api::update_agent_avatar(&id, None, None, None)).await;
            if let Some(guard) = &guard {
                if guard.mounted.get() {
                    guard.pending.call(false);
                }
            }
            if guard_check(&guard).is_err() {
                return;
            }
            match result {
                Ok(_) => {
                    if let Some(node) = graph.write().nodes.get_mut(&id) {
                        node.avatar_path = None;
                    }
                    call_if_mounted(&mounted, on_close, ());
                }
                Err(e) => {
                    report_api_error(&mut toasts, "Avatar remove failed", e);
                    if let Ok(mut s) = saving.try_write() {
                        *s = false;
                    }
                }
            }
        });
    };

    // Read everything the rsx needs up front (no reads inside branches).
    let has_existing = graph
        .read()
        .nodes
        .get(&agent_id)
        .is_some_and(|n| n.avatar_path.is_some());
    let current_src = img_src.read().clone();
    let dims = *nat_dims.read();
    let (ox, oy) = *offset.read();
    let zoom_now = *zoom.read();
    let dragging = drag.read().is_some();
    let is_saving = saving();

    let img_scale = dims
        .map(|(w, h)| scale(w, h, RADIUS, zoom_now))
        .unwrap_or(1.0);
    let img_style = format!(
        "position: absolute; left: 0; top: 0; max-width: none; transform-origin: 0 0; \
         transform: translate({tx}px, {ty}px) scale({img_scale}); \
         opacity: {op}; pointer-events: none;",
        tx = VIEW / 2.0 + ox,
        ty = VIEW / 2.0 + oy,
        op = if dims.is_some() { "1" } else { "0" },
    );
    let cursor = if dragging { "grabbing" } else { "grab" };
    let can_save = dims.is_some() && !is_saving;
    let hole = RADIUS * 2.0;
    let hole_off = VIEW / 2.0 - RADIUS;

    let guarded = guard.is_some();
    let request_close = Callback::new(move |_: ()| {
        if !guarded || !*saving.peek() {
            on_close.call(());
        }
    });
    let crop = rsx! {
            div {
                id: "avatar-editor-{agent_id}",
                class: "relative shadow-2xl flex flex-col",
                style: "background-color: rgba(20,26,36,0.92); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
                if !guarded {
                div {
                    class: "flex items-center justify-between px-4 py-3 border-b border-gray-700",
                    h3 {
                        class: "font-mono text-[11px] text-cream font-bold",
                        style: "letter-spacing: 0.22em;",
                        "PROFILE PICTURE"
                    }
                    button {
                        class: "text-mute hover:text-cream text-lg leading-none",
                        onclick: move |_| request_close.call(()),
                        "\u{00d7}"
                    }
                }
                }

                div {
                    class: "relative overflow-hidden select-none bg-black/40",
                    style: "width: {VIEW}px; height: {VIEW}px; cursor: {cursor};",
                    onmousedown: move |evt| {
                        evt.prevent_default();
                        if nat_dims.peek().is_none() {
                            return;
                        }
                        let coords = evt.data().client_coordinates();
                        let (ox0, oy0) = *offset.peek();
                        drag.set(Some((coords.x, coords.y, ox0, oy0)));
                    },
                    onwheel: move |evt| {
                        evt.prevent_default();
                        let dy = evt.data().delta().strip_units().y;
                        let z = *zoom.peek();
                        apply_zoom(z * (-dy * 0.002).exp());
                    },
                    if let Some(src) = current_src {
                        img {
                            id: "{img_id}",
                            src: "{src}",
                            style: "{img_style}",
                            draggable: "false",
                            onload: on_img_load,
                            // A 404'd server original must not strand a blank
                            // viewport — reset to the upload empty state.
                            onerror: move |_| {
                                source.set(None);
                                img_src.set(None);
                                nat_dims.set(None);
                                if let Ok(mut t) = toasts.try_write() {
                                    t.push(
                                        crate::models::ToastKind::Error,
                                        "Couldn't load the stored image — upload a new one"
                                            .to_string(),
                                    );
                                }
                            },
                        }
                    } else {
                        button {
                            class: "absolute inset-0 flex items-center justify-center font-mono text-[11px] text-mute hover:text-gold transition-colors cursor-pointer",
                            style: "letter-spacing: 0.18em;",
                            onclick: open_picker.clone(),
                            "UPLOAD AN IMAGE TO BEGIN"
                        }
                    }
                    // The transparent circle: the box-shadow spread darkens
                    // everything outside it, clipped by the viewport.
                    div {
                        class: "absolute rounded-full pointer-events-none border border-gold/50",
                        style: "left: {hole_off}px; top: {hole_off}px; width: {hole}px; height: {hole}px; box-shadow: 0 0 0 9999px rgba(0,0,0,0.72);",
                    }
                }

                div {
                    class: "flex items-center gap-3 px-4 py-3 border-t border-gray-700",
                    span {
                        class: "font-mono text-[10px] text-mute font-bold shrink-0",
                        style: "letter-spacing: 0.18em;",
                        "ZOOM"
                    }
                    input {
                        r#type: "range",
                        class: "flex-1 accent-gold",
                        min: "{MIN_ZOOM}",
                        max: "{MAX_ZOOM}",
                        step: "0.01",
                        value: "{zoom_now}",
                        disabled: dims.is_none(),
                        oninput: move |evt| {
                            if let Ok(v) = evt.value().parse::<f64>() {
                                apply_zoom(v);
                            }
                        },
                    }
                }

                div {
                    class: "flex items-center justify-between gap-2 px-4 py-3 border-t border-gray-700",
                    div {
                        class: "flex items-center gap-1.5",
                        button {
                            class: "font-mono text-[10px] font-bold px-2 py-1 border border-gold/60 text-gold hover:bg-gold/10 transition-colors disabled:opacity-60 disabled:cursor-not-allowed",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
                            disabled: is_saving,
                            onclick: open_picker,
                            "UPLOAD IMAGE"
                        }
                        if has_existing {
                            button {
                                class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:text-red-400 hover:border-red-500/50 transition-colors disabled:opacity-60",
                                style: "letter-spacing: 0.18em; border-radius: 2px;",
                                disabled: is_saving,
                                onclick: on_remove,
                                "REMOVE"
                            }
                        }
                    }
                    div {
                        class: "flex items-center gap-1.5",
                        button {
                            class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:text-cream transition-colors",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
                            onclick: move |_| request_close.call(()),
                            "CANCEL"
                        }
                        button {
                            class: "font-mono text-[10px] font-bold px-2 py-1 border border-gold/60 text-gold hover:bg-gold/10 transition-colors disabled:opacity-60 disabled:cursor-not-allowed",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
                            disabled: !can_save,
                            onclick: on_save,
                            if is_saving { "SAVING\u{2026}" } else { "SAVE" }
                        }
                    }
                }

                input {
                    r#type: "file",
                    accept: "image/*",
                    id: "{file_input_id}",
                    style: "display: none;",
                    onchange: on_file_picked,
                }
                canvas {
                    id: "{canvas_id}",
                    width: "{BAKE_SIZE}",
                    height: "{BAKE_SIZE}",
                    style: "display: none;",
                }
            }
    };
    rsx! {AvatarPresentation {agent_id, guarded, on_close:move |_|request_close.call(()), {crop}}}
}

#[component]
fn AvatarPresentation(
    agent_id: String,
    guarded: bool,
    on_close: EventHandler<()>,
    children: Element,
) -> Element {
    if guarded {
        rsx! {
            saturn_app_client::ui::DialogFrame {
                id:format!("avatar-modal-{agent_id}"), title:"Profile picture",
                class:"production-avatar-dialog", on_close,
                {children}
            }
        }
    } else {
        rsx! {ModalBackdrop {on_close, {children}}}
    }
}

/// Bake the crop square to the hidden canvas, upload cropped + original,
/// PUT the avatar fields. Returns the cropped upload path.
async fn bake_and_save(
    agent_id: &str,
    img_id: &str,
    canvas_id: &str,
    src: AvatarSource,
    (cx, cy, side): (f64, f64, f64),
    zoom: f64,
    guard: &Option<AvatarWriteGuard>,
) -> Result<String, String> {
    guard_check(guard)?;
    let document = web_sys::window()
        .and_then(|w| w.document())
        .ok_or("no document")?;
    let img: web_sys::HtmlImageElement = document
        .get_element_by_id(img_id)
        .and_then(|el| el.dyn_into().ok())
        .ok_or("crop image not mounted")?;
    let canvas: web_sys::HtmlCanvasElement = document
        .get_element_by_id(canvas_id)
        .and_then(|el| el.dyn_into().ok())
        .ok_or("bake canvas not mounted")?;
    let ctx: web_sys::CanvasRenderingContext2d = canvas
        .get_context("2d")
        .ok()
        .flatten()
        .and_then(|c| c.dyn_into().ok())
        .ok_or("2d context unavailable")?;

    let bake = BAKE_SIZE as f64;
    ctx.clear_rect(0.0, 0.0, bake, bake);
    ctx.draw_image_with_html_image_element_and_sw_and_sh_and_dx_and_dy_and_dw_and_dh(
        &img, cx, cy, side, side, 0.0, 0.0, bake, bake,
    )
    .map_err(|e| format!("draw failed: {e:?}"))?;

    // to_blob is callback-only; bridge it through a Promise. A sync Err must
    // reject, or the promise never settles and SAVE hangs on "SAVING…".
    let promise = js_sys::Promise::new(&mut |resolve, reject| {
        let cb = Closure::once_into_js(move |b: JsValue| {
            let _ = resolve.call1(&JsValue::NULL, &b);
        });
        if let Err(e) = canvas.to_blob(cb.unchecked_ref()) {
            let _ = reject.call1(&JsValue::NULL, &e);
        }
    });
    let blob: web_sys::Blob = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .ok()
        .and_then(|v| v.dyn_into().ok())
        .ok_or("avatar encode failed")?;

    guard_check(guard)?;
    let cropped_path = guarded_request(guard, || api::upload_blob(&blob, "avatar.png"))
        .await?
        .path;
    let source_path = match src {
        AvatarSource::Server(p) => p,
        // Content-addressed server side: re-uploading an unchanged file is a
        // no-write that returns the same path.
        AvatarSource::Local(file) => {
            guard_check(guard)?;
            guarded_request(guard, || api::upload_file(&file))
                .await?
                .path
        }
    };
    let transform = api::AvatarTransform { x: cx, y: cy, zoom };
    guard_check(guard)?;
    guarded_request(guard, || {
        api::update_agent_avatar(
            agent_id,
            Some(&cropped_path),
            Some(&source_path),
            Some(&transform),
        )
    })
    .await?;
    Ok(cropped_path)
}

fn guard_check(guard: &Option<AvatarWriteGuard>) -> Result<(), String> {
    if guard
        .as_ref()
        .is_none_or(|guard| guard.mounted.get() && guard.valid.call(()))
    {
        Ok(())
    } else {
        Err("Avatar target is no longer current; no further request sent".into())
    }
}

async fn guarded_request<T, F, Fut>(
    guard: &Option<AvatarWriteGuard>,
    request: F,
) -> Result<T, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    guard_check(guard)?;
    request().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::cell::Cell;

    #[test]
    fn guarded_request_rechecks_first_poll_between_stages_and_reopened_modal_identity() {
        fn root() -> Element {
            let current = Rc::new(Cell::new(1u64));
            let calls = Rc::new(Cell::new(0));
            let owner = current.clone();
            let guard = Some(AvatarWriteGuard {
                identity: 1,
                mounted: crate::helpers::hooks::use_mounted(),
                valid: Callback::new(move |_| owner.get() == 1),
                pending: Callback::new(|_| {}),
            });
            let dispatched = calls.clone();
            let request = guarded_request(&guard, move || {
                dispatched.set(dispatched.get() + 1);
                async { Ok(()) }
            });
            current.set(2);
            assert!(request.now_or_never().unwrap().is_err());
            assert_eq!(calls.get(), 0);
            current.set(1);
            let dispatched = calls.clone();
            let request = guarded_request(&guard, move || {
                dispatched.set(dispatched.get() + 1);
                async { Ok(()) }
            });
            assert!(request.now_or_never().unwrap().is_ok());
            assert_eq!(calls.get(), 1);
            current.set(2);
            let dispatched = calls.clone();
            let request = guarded_request(&guard, move || {
                dispatched.set(dispatched.get() + 1);
                async { Ok(()) }
            });
            assert!(request.now_or_never().unwrap().is_err());
            assert_eq!(calls.get(), 1);
            assert!(guard_check(&guard).is_err());
            assert!(guard_check(&None).is_ok());
            rsx! {}
        }
        VirtualDom::new(root).rebuild_in_place();
    }
    #[test]
    fn dropped_production_owner_never_calls_released_guard_callback() {
        fn owner(output: Rc<RefCell<Option<AvatarWriteGuard>>>) -> Element {
            *output.borrow_mut() = Some(AvatarWriteGuard {
                identity: 7,
                mounted: crate::helpers::hooks::use_mounted(),
                valid: Callback::new(|_| true),
                pending: Callback::new(|_| {}),
            });
            rsx! {}
        }
        let output = Rc::new(RefCell::new(None));
        let mut dom = VirtualDom::new_with_props(owner, output.clone());
        dom.rebuild_in_place();
        let guard = output.borrow().clone();
        assert!(guard_check(&guard).is_ok());
        drop(dom);
        assert!(!guard.as_ref().unwrap().mounted.get());
        assert!(guard_check(&guard).is_err());
        let calls = Cell::new(0);
        let result = guarded_request(&guard, || {
            calls.set(calls.get() + 1);
            async { Ok(()) }
        })
        .now_or_never()
        .unwrap();
        assert!(result.is_err());
        assert_eq!(calls.get(), 0);
    }
    #[test]
    fn production_avatar_uses_native_modal_presentation_without_changing_legacy_backdrop() {
        fn production() -> Element {
            rsx! {
                AvatarPresentation { agent_id:"agent", guarded:true, on_close:move |_|{},
                    div {id:"test-crop", "Existing crop"}
                }
            }
        }
        fn legacy() -> Element {
            rsx! {
                AvatarPresentation { agent_id:"agent", guarded:false, on_close:move |_|{},
                    div {id:"test-crop", "Existing crop"}
                }
            }
        }
        let mut dom = VirtualDom::new(production);
        dom.rebuild_in_place();
        let guarded = dioxus_ssr::render(&dom);
        assert!(guarded.contains("<dialog"));
        assert!(guarded.contains("id=\"avatar-modal-agent\""));
        assert!(guarded.contains("id=\"test-crop\""));
        let mut dom = VirtualDom::new(legacy);
        dom.rebuild_in_place();
        let legacy = dioxus_ssr::render(&dom);
        assert!(!legacy.contains("<dialog"));
        assert!(legacy.contains("id=\"test-crop\""));
    }
}
