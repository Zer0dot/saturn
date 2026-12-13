//! Revalidate cached programs before use. Keep no live workers or resource responses.
use super::{
    layout::{Item, Room},
    model::{Place, Scene, SceneKey},
    window::random_id,
};
use dioxus::prelude::*;
use std::rc::Rc;
use wasm_bindgen::JsCast;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement, ImageBitmap};

const LIMIT: usize = 6;

#[derive(Clone, PartialEq)]
pub(super) struct Stamp {
    pub owner: SceneKey,
    pub revision: i64,
    pub place: Place,
    pub grant: Option<String>,
    pub state: serde_json::Value,
}

#[derive(PartialEq)]
pub(super) struct Preview {
    pub stamp: Stamp,
    pub program: Scene,
    pub bitmap: ImageBitmap,
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.bitmap.close();
    }
}

// Six canvases at most 1024x1024 each. Release backing stores on eviction.
#[derive(Default)]
pub(super) struct Previews(Vec<Rc<Preview>>);
impl Previews {
    pub fn forget(&mut self, owner: &SceneKey) {
        self.0.retain(|p| p.stamp.owner != *owner);
    }
    pub fn reconcile(&mut self, room: &Room, items: &[Item]) {
        self.0.retain(|p| {
            !room.owns(&p.stamp.owner)
                || items.iter().any(|i| {
                    i.scene_id == p.stamp.owner.scene_id
                        && i.revision == p.stamp.revision
                        && i.status != "removed"
                })
        });
    }
    pub fn remember(&mut self, preview: Preview) {
        self.forget(&preview.stamp.owner);
        self.0.insert(0, Rc::new(preview));
        self.0.truncate(LIMIT);
    }
    pub fn find(&self, stamp: &Stamp) -> Option<Rc<Preview>> {
        self.0.iter().find(|p| p.stamp == *stamp).cloned()
    }
}

#[component]
pub(super) fn Still(preview: Rc<Preview>) -> Element {
    let id = use_hook(random_id);
    let target = id.clone();
    rsx! {
        canvas { id, class:"scene-still", aria_hidden:"true", width:preview.bitmap.width(),height:preview.bitmap.height(),
            onmounted:move |_| {
                let Some(ctx)=web_sys::window().and_then(|w|w.document())
                    .and_then(|d|d.get_element_by_id(&target))
                    .and_then(|e|e.dyn_into::<HtmlCanvasElement>().ok())
                    .and_then(|c|c.get_context("2d").ok().flatten())
                    .and_then(|ctx|ctx.dyn_into::<CanvasRenderingContext2d>().ok()) else{return};
                let _=ctx.draw_image_with_image_bitmap(&preview.bitmap,0.,0.);
            }
        }
    }
}
