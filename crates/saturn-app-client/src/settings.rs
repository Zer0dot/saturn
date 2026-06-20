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
}
