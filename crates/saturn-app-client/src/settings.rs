//! Persisted UI/dev/sim settings: localStorage keys + the serde shapes that
//! back them. Loaded once on App mount and re-saved by effects on change.

use crate::models::SimParams;

pub const DEV_SETTINGS_KEY: &str = "saturn_dev_settings";
pub const SIM_SETTINGS_KEY: &str = "saturn_settings_sim";
pub const UI_SETTINGS_KEY: &str = "saturn_settings_ui";
pub const KEYMAP_SETTINGS_KEY: &str = "saturn_settings_keymap";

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

#[derive(serde::Serialize, serde::Deserialize)]
pub struct UiSettings {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_settings_without_hotkey_hints_field_loads_as_none() {
        // An existing persisted blob predating `show_hotkey_hints` must still
        // deserialize; the absent field is `None`, which the loader treats as
        // "keep the default" (hidden).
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
        // A blob predating the xyzoom/minimap toggles must still deserialize;
        // absent fields are `None`, which the loader treats as "keep the
        // default" (both overlays hidden).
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
}
