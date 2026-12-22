//! Persisted UI/sim settings: localStorage keys + backing serde shapes.

use crate::models::{SimParams, UiState};

pub const CHAT_WIDTH_DEFAULT: u32 = 700;
pub const CHAT_WIDTH_MIN: u32 = 560;
pub const CHAT_WIDTH_MAX: u32 = 1400;

pub fn chat_width(value: u32) -> u32 {
    value.clamp(CHAT_WIDTH_MIN, CHAT_WIDTH_MAX)
}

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

/// Fields added after the first release are `Option`: older blobs still load
/// and `None` keeps the `UiState` default.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UiSettings {
    pub chat_width: Option<u32>,
    pub font_scale: f64,
    pub sidebar_open: bool,
    pub agent_panel_open: bool,
    pub typewriter_enabled: Option<bool>,
    pub typewriter_rate_cps: Option<f64>,
    pub typewriter_drain_multiplier: Option<f64>,
    pub show_hotkey_hints: Option<bool>,
    pub show_xyzoom: Option<bool>,
    pub show_minimap: Option<bool>,
    pub terminated_linger_secs: Option<f64>,
}

impl From<&UiState> for UiSettings {
    fn from(ui: &UiState) -> Self {
        Self {
            chat_width: Some(chat_width(ui.chat_width)),
            font_scale: ui.agent_panel_font_scale,
            sidebar_open: ui.sidebar_open,
            agent_panel_open: ui.agent_panel_open,
            typewriter_enabled: Some(ui.typewriter_enabled),
            typewriter_rate_cps: Some(ui.typewriter_rate_cps),
            typewriter_drain_multiplier: Some(ui.typewriter_drain_multiplier),
            show_hotkey_hints: Some(ui.show_hotkey_hints),
            show_xyzoom: Some(ui.show_xyzoom),
            show_minimap: Some(ui.show_minimap),
            terminated_linger_secs: Some(ui.terminated_linger_secs),
        }
    }
}

impl UiSettings {
    pub fn apply(self, ui: &mut UiState) {
        ui.agent_panel_font_scale = self.font_scale.clamp(0.5, 2.0);
        ui.chat_width = chat_width(self.chat_width.unwrap_or(CHAT_WIDTH_DEFAULT));
        ui.sidebar_open = self.sidebar_open;
        ui.agent_panel_open = self.agent_panel_open;
        ui.typewriter_enabled = self.typewriter_enabled.unwrap_or(ui.typewriter_enabled);
        if let Some(v) = self.typewriter_rate_cps {
            ui.typewriter_rate_cps = v.clamp(30.0, 1500.0);
        }
        if let Some(v) = self.typewriter_drain_multiplier {
            ui.typewriter_drain_multiplier = v.clamp(1.0, 10.0);
        }
        ui.show_hotkey_hints = self.show_hotkey_hints.unwrap_or(ui.show_hotkey_hints);
        ui.show_xyzoom = self.show_xyzoom.unwrap_or(ui.show_xyzoom);
        ui.show_minimap = self.show_minimap.unwrap_or(ui.show_minimap);
        if let Some(v) = self.terminated_linger_secs {
            ui.terminated_linger_secs = v.clamp(1.0, 3600.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD_BLOB: &str = r#"{"font_scale":1.0,"sidebar_open":true,"agent_panel_open":true"#;

    fn parse(extra: &str) -> UiSettings {
        serde_json::from_str(&format!("{OLD_BLOB}{extra}}}")).unwrap()
    }

    #[test]
    fn chat_width_keeps_old_preferences_and_bounds_saved_values() {
        let mut preferences = parse("");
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
    fn old_blobs_load_and_apply_clamps() {
        let old = parse("");
        assert_eq!(old.show_hotkey_hints, None);
        assert_eq!(old.show_xyzoom, None);
        assert_eq!(old.show_minimap, None);
        assert_eq!(old.terminated_linger_secs, None);
        let new = parse(
            r#","show_hotkey_hints":true,"show_xyzoom":true,"show_minimap":true,"terminated_linger_secs":45.0"#,
        );
        assert_eq!(new.show_hotkey_hints, Some(true));
        assert_eq!(new.show_xyzoom, Some(true));
        assert_eq!(new.show_minimap, Some(true));
        assert_eq!(new.terminated_linger_secs, Some(45.0));

        let mut ui = UiState::default();
        parse("").apply(&mut ui);
        assert_eq!(ui, UiState::default(), "None keeps every default");

        // (font_scale, rate, drain, linger) in, then the clamped values out.
        let cases = [
            ((9.0, 1.0, 0.0, 0.0), (2.0, 30.0, 1.0, 1.0)),
            ((0.1, 1e6, 99.0, 1e9), (0.5, 1500.0, 10.0, 3600.0)),
        ];
        for ((font, rate, drain, linger), expected) in cases {
            let mut settings = parse("");
            settings.font_scale = font;
            settings.typewriter_rate_cps = Some(rate);
            settings.typewriter_drain_multiplier = Some(drain);
            settings.terminated_linger_secs = Some(linger);
            let mut ui = UiState::default();
            settings.apply(&mut ui);
            let got = (
                ui.agent_panel_font_scale,
                ui.typewriter_rate_cps,
                ui.typewriter_drain_multiplier,
                ui.terminated_linger_secs,
            );
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn ui_settings_round_trip_every_persisted_field() {
        for flag in [false, true] {
            let source = UiState {
                agent_panel_font_scale: 1.5,
                chat_width: 900,
                sidebar_open: flag,
                agent_panel_open: !flag,
                typewriter_enabled: flag,
                typewriter_rate_cps: 120.0,
                typewriter_drain_multiplier: 5.0,
                show_hotkey_hints: !flag,
                show_xyzoom: flag,
                show_minimap: !flag,
                terminated_linger_secs: 45.0,
                ..UiState::default()
            };
            let saved = serde_json::to_string(&UiSettings::from(&source)).unwrap();
            let mut restored = UiState::default();
            serde_json::from_str::<UiSettings>(&saved)
                .unwrap()
                .apply(&mut restored);
            assert_eq!(restored, source);
        }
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
