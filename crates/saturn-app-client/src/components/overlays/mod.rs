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
            WorkspaceInsets {}
            NodesPanel {}
            CreateButton {}
            CameraHud {}
            Thumbnail {}
            HintPill {}
            BoxSelectMenu {}
        }
    }
}

#[component]
fn WorkspaceInsets() -> Element {
    let ui = use_context::<Signal<crate::models::UiState>>();
    let insets = use_memo(move || {
        let ui = ui.read();
        let left = if ui.sidebar_open {
            nodes_panel::PANEL_INSET_PX + nodes_panel::PANEL_WIDTH_PX
        } else {
            0
        };
        let bottom = if ui.show_minimap {
            thumbnail::THUMB_MARGIN + thumbnail::THUMB_H
        } else {
            40.
        };
        (left, bottom)
    });
    let (left, bottom) = insets();
    // ResizeObserver reads these HUD clearances without tracking canvas updates.
    rsx! {
        div { id: "legacy-workspace-insets", aria_hidden: "true",
            style: "position:absolute;inset:48px 0 {bottom}px {left}px;visibility:hidden" }
    }
}
