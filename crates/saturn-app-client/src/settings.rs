//! Persisted UI/dev/sim settings: localStorage keys + backing serde shapes.

use crate::models::SimParams;

pub const CHAT_WIDTH_DEFAULT: u32 = 700;
pub const CHAT_WIDTH_MIN: u32 = 560;
pub const CHAT_WIDTH_MAX: u32 = 1400;

pub fn chat_width(value: u32) -> u32 {
    value.clamp(CHAT_WIDTH_MIN, CHAT_WIDTH_MAX)
}

pub const DEV_SETTINGS_KEY: &str = "saturn_dev_settings";
pub const SIM_SETTINGS_KEY: &str = "saturn_settings_sim";
pub const UI_SETTINGS_KEY: &str = "saturn_settings_ui";
pub const KEYMAP_SETTINGS_KEY: &str = "saturn_settings_keymap";
/// Bare f64 (px), not part of `UiSettings`: written on resize drag-end, so it
/// must not ride the UiState save effect (60Hz drag writes would hit storage).
pub const PANEL_WIDTH_KEY: &str = "saturn_settings_panel_width";
const DRAFTS_KEY: &str = "saturn_drafts_v1";

/// Drafts are keyed by agent id, so each canvas keeps its own.
pub fn drafts_key() -> std::borrow::Cow<'static, str> {
    saturn_app_client::canvas::scoped_key(DRAFTS_KEY)
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
pub struct DevSettings {
    #[serde(default)]
    pub sim_params: Option<SimParams>,
    #[serde(default)]
    pub font_scale: Option<f64>,
    #[serde(default)]
    pub sidebar_open: Option<bool>,
    #[serde(default)]
    pub agent_panel_open: Option<bool>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct SimSettings {
    pub params: SimParams,
}

/// Per-agent draft text (chat + ask). Attachments/priority/height are
/// session-only — blob URLs and upload state can't survive a reload.
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub struct DraftSettings {
    #[serde(default)]
    pub chat: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub ask: std::collections::HashMap<String, String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct UiSettings {
    #[serde(default)]
    pub chat_width: Option<u32>,
    pub font_scale: f64,
    pub sidebar_open: bool,
    pub agent_panel_open: bool,
    #[serde(default)]
    pub typewriter_enabled: Option<bool>,
    #[serde(default)]
    pub typewriter_rate_cps: Option<f64>,
    #[serde(default)]
    pub typewriter_drain_multiplier: Option<f64>,
    #[serde(default)]
    pub show_hotkey_hints: Option<bool>,
    #[serde(default)]
    pub show_xyzoom: Option<bool>,
    #[serde(default)]
    pub show_minimap: Option<bool>,
    #[serde(default)]
    pub terminated_linger_secs: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_width_keeps_old_preferences_and_bounds_saved_values() {
        let old = r#"{"font_scale":1.0,"sidebar_open":true,"agent_panel_open":true}"#;
        let mut preferences: UiSettings = serde_json::from_str(old).unwrap();
        assert_eq!(preferences.chat_width, None);
        assert_eq!(chat_width(CHAT_WIDTH_DEFAULT), 700);
        for (value, expected) in [
            (0, 560),
            (560, 560),
            (700, 700),
            (1400, 1400),
            (u32::MAX, 1400),
        ] {
            preferences.chat_width = Some(value);
            let saved = serde_json::to_string(&preferences).unwrap();
            let restored: UiSettings = serde_json::from_str(&saved).unwrap();
            assert_eq!(chat_width(restored.chat_width.unwrap()), expected);
        }
    }

    #[test]
    fn ui_settings_without_hotkey_hints_field_loads_as_none() {
        // Blobs predating `show_hotkey_hints` must deserialize; None = keep default.
        let json = r#"{"font_scale":1.0,"sidebar_open":true,"agent_panel_open":true}"#;
        let parsed: UiSettings = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.show_hotkey_hints, None);
    }

    #[test]
    fn ui_settings_round_trips_hotkey_hints_flag() {
        let json = r#"{"font_scale":1.0,"sidebar_open":true,"agent_panel_open":true,"show_hotkey_hints":true}"#;
        let parsed: UiSettings = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.show_hotkey_hints, Some(true));
    }

    #[test]
    fn ui_settings_without_overlay_fields_load_as_none() {
        // Blobs predating xyzoom/minimap toggles must deserialize; None = keep default.
        let json = r#"{"font_scale":1.0,"sidebar_open":true,"agent_panel_open":true}"#;
        let parsed: UiSettings = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.show_xyzoom, None);
        assert_eq!(parsed.show_minimap, None);
    }

    #[test]
    fn ui_settings_round_trips_overlay_flags() {
        let json = r#"{"font_scale":1.0,"sidebar_open":true,"agent_panel_open":true,"show_xyzoom":true,"show_minimap":true}"#;
        let parsed: UiSettings = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.show_xyzoom, Some(true));
        assert_eq!(parsed.show_minimap, Some(true));
    }

    #[test]
    fn ui_settings_without_linger_field_loads_as_none() {
        // Blobs predating the linger setting must deserialize; None = default.
        let json = r#"{"font_scale":1.0,"sidebar_open":true,"agent_panel_open":true}"#;
        let parsed: UiSettings = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.terminated_linger_secs, None);
    }

    #[test]
    fn ui_settings_round_trips_linger_secs() {
        let json = r#"{"font_scale":1.0,"sidebar_open":true,"agent_panel_open":true,"terminated_linger_secs":45.0}"#;
        let parsed: UiSettings = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.terminated_linger_secs, Some(45.0));
    }

    #[test]
    fn drafts_are_canvas_scoped_but_ui_settings_are_not() {
        assert_eq!(drafts_key(), "saturn_drafts_v1");
        saturn_app_client::canvas::with_prefix("/c/x", || {
            assert_eq!(drafts_key(), "saturn_drafts_v1@x");
        });
        assert_eq!(UI_SETTINGS_KEY, "saturn_settings_ui");
    }
}
