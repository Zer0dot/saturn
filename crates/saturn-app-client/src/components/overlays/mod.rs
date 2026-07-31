//! Glass HUD overlays over the canvas: layer root is `pointer-events: none`,
//! each panel opts in with `auto` so empty regions don't block canvas clicks.
//!
//! Mounted by `main.rs` as a sibling of `Canvas`. Panels: NodesPanel +
//! CreateButton (top-left), CameraHud (bottom-left), Thumbnail (bottom-right),
//! HintPill (top-center).

mod box_select_menu;
mod camera_hud;
mod create_button;
mod hint_pill;
mod nodes_panel;
mod thumbnail;

use dioxus::prelude::*;

use box_select_menu::BoxSelectMenu;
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
            BoxSelectMenu {}
        }
    }
}
