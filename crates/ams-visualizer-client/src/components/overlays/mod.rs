//! Glass HUD overlays that float over the canvas. Each sub-panel is
//! `position: absolute` with `pointer-events: auto`, sitting on top of the SVG
//! visually but transparent to pan/drag where there's nothing to click.
//!
//! Mounted by `main.rs` as a sibling of `Canvas` inside the canvas viewport
//! wrapper (a `relative` flex-child). The layer itself is `pointer-events:
//! none` so empty regions don't intercept mouse events meant for the SVG.
//!
//! Four panels — top-left NodesPanel (+ floating CreateButton beside it),
//! bottom-left CameraHud, bottom-right Thumbnail, top-center HintPill.

mod camera_hud;
mod create_button;
mod hint_pill;
mod nodes_panel;
mod thumbnail;

use dioxus::prelude::*;

use camera_hud::CameraHud;
use create_button::CreateButton;
use hint_pill::HintPill;
use nodes_panel::NodesPanel;
use thumbnail::Thumbnail;

#[component]
pub fn OverlayLayer() -> Element {
    rsx! {
        div {
            class: "absolute inset-0 pointer-events-none z-10",
            NodesPanel {}
            CreateButton {}
            CameraHud {}
            Thumbnail {}
            HintPill {}
        }
    }
}
