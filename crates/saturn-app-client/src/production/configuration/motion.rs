use dioxus::prelude::*;
use saturn_app_client::dom::{add_listener, window};

pub fn use_reduced_motion() -> bool {
    let mut reduced = use_signal(|| false);
    use_hook(move || {
        let media = window()?
            .match_media("(prefers-reduced-motion: reduce)")
            .ok()??;
        reduced.set(media.matches());
        let query = media.clone();
        let changed = move |_| reduced.set(query.matches());
        Some(std::rc::Rc::new(add_listener(&media, "change", changed)))
    });
    reduced()
}
