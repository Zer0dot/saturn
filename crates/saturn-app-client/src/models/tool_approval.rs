use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolApprovalRules {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub allow_tools: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// Jev allow cutoff when none is stored.
pub const DEFAULT_JEV_ALLOW_BELOW: f64 = 0.2;
/// Jev block cutoff when none is stored, with the LLM layer on and off.
pub const DEFAULT_JEV_BLOCK_AT: f64 = 0.9;
pub const DEFAULT_JEV_SOLO_BLOCK_AT: f64 = 0.5;

fn default_jev_allow_below() -> f64 {
    DEFAULT_JEV_ALLOW_BELOW
}

fn default_jev_block_at() -> f64 {
    DEFAULT_JEV_BLOCK_AT
}

/// Parses a cutoff input; `None` unless a number in `[0, 1]`.
pub fn parse_cutoff(raw: &str) -> Option<f64> {
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| (0.0..=1.0).contains(v))
}

fn hundredths(v: f64) -> f64 {
    (v.clamp(0.0, 1.0) * 100.0).round() / 100.0
}

/// Jev's two cutoffs; `allow_below <= block_at` always holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JevCutoffs {
    pub allow_below: f64,
    pub block_at: f64,
}

impl JevCutoffs {
    pub fn defaults(llm_on: bool) -> Self {
        Self {
            allow_below: DEFAULT_JEV_ALLOW_BELOW,
            block_at: if llm_on {
                DEFAULT_JEV_BLOCK_AT
            } else {
                DEFAULT_JEV_SOLO_BLOCK_AT
            },
        }
    }

    /// Moves the allow handle; it stops at the block handle.
    pub fn with_allow(self, v: f64) -> Self {
        Self {
            allow_below: hundredths(v).min(self.block_at),
            ..self
        }
    }

    /// Moves the block handle; with the LLM layer on it stops at the allow
    /// handle, with it off the hidden allow cutoff follows it down.
    pub fn with_block(self, v: f64, llm_on: bool) -> Self {
        let v = hundredths(v);
        if llm_on {
            Self {
                block_at: v.max(self.allow_below),
                ..self
            }
        } else {
            Self {
                allow_below: self.allow_below.min(v),
                block_at: v,
            }
        }
    }

    /// Moves `handle` to `v`; a drag that began with the handles stacked moves
    /// the one on the side it heads toward.
    pub fn drag(self, handle: Handle, v: f64, llm_on: bool, from_stack: bool) -> Self {
        let v = hundredths(v);
        match handle {
            Handle::Block if llm_on && from_stack && v < self.block_at => self.with_allow(v),
            Handle::Allow if from_stack && v > self.allow_below => self.with_block(v, llm_on),
            Handle::Allow => self.with_allow(v),
            Handle::Block => self.with_block(v, llm_on),
        }
    }

    /// Cutoffs once the LLM layer flips to `now_on`: the ones last used with
    /// it that way, else these with a default block cutoff swapped for the
    /// other default.
    pub fn after_toggle(self, now_on: bool, previous: Option<Self>) -> Self {
        if let Some(previous) = previous {
            return previous;
        }
        let block = Self::defaults(now_on).block_at;
        if self.block_at != Self::defaults(!now_on).block_at {
            return self;
        }
        if now_on {
            Self {
                block_at: block,
                ..self
            }
        } else {
            self.with_block(block, false)
        }
    }
}

/// One of the two cutoff handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    Allow,
    Block,
}

/// Rows shown in the Recent decisions list.
pub const DECISIONS_LIMIT: u32 = 20;

pub use saturn_app_client::surfaces::settings::tool_approval::CHEAP_MODEL;

/// The LLM layer behind Jev; `model` is `"cheap"` or a model id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecondLayerSettings {
    pub enabled: bool,
    pub model: String,
}

impl Default for SecondLayerSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            model: CHEAP_MODEL.into(),
        }
    }
}

/// Stored settings as served; `rules`/`second_layer` are `None` when the
/// server could not read them, with the reason in the matching `_error`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ToolApprovalSettings {
    pub mode: String,
    #[serde(default)]
    pub rules: Option<ToolApprovalRules>,
    #[serde(default)]
    pub second_layer: Option<SecondLayerSettings>,
    #[serde(default = "default_jev_allow_below")]
    pub jev_allow_below: f64,
    #[serde(default = "default_jev_block_at")]
    pub jev_block_at: f64,
    #[serde(default)]
    pub rules_error: Option<String>,
    #[serde(default)]
    pub second_layer_error: Option<String>,
    /// The pinned second-layer model is gone; its judgments are denied.
    #[serde(default)]
    pub second_layer_unroutable: Option<String>,
}

impl ToolApprovalSettings {
    pub fn cutoffs(&self) -> JevCutoffs {
        JevCutoffs {
            allow_below: self.jev_allow_below,
            block_at: self.jev_block_at,
        }
    }
}

/// A save; each section is sent only when it loaded readable and was edited,
/// so saving never writes UI defaults over a value nobody could see.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolApprovalUpdate {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules: Option<ToolApprovalRules>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub second_layer: Option<SecondLayerSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jev_allow_below: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jev_block_at: Option<f64>,
}

impl ToolApprovalUpdate {
    pub fn new(
        loaded: &ToolApprovalSettings,
        mode: String,
        rules: ToolApprovalRules,
        layer: SecondLayerSettings,
        cutoffs: JevCutoffs,
    ) -> Self {
        let layer_readable = loaded.second_layer.is_some();
        Self {
            mode,
            rules: loaded
                .rules
                .as_ref()
                .filter(|r| **r != rules)
                .map(|_| rules),
            second_layer: loaded
                .second_layer
                .as_ref()
                .filter(|l| **l != layer)
                .map(|_| layer),
            jev_allow_below: (layer_readable && loaded.jev_allow_below != cutoffs.allow_below)
                .then_some(cutoffs.allow_below),
            jev_block_at: (layer_readable && loaded.jev_block_at != cutoffs.block_at)
                .then_some(cutoffs.block_at),
        }
    }
}

/// How judgment runs for this key and layer setting; `None` when calls
/// needing judgment are always denied.
pub fn judgment_summary(jev_key: bool, layer: &SecondLayerSettings) -> Option<&'static str> {
    match (jev_key, layer.enabled) {
        (true, true) => {
            Some("Jev scores each call; the LLM settles uncertain ones and explains blocks.")
        }
        (true, false) => Some("Jev alone decides; no LLM calls."),
        (false, true) => Some("No Jev key: the LLM judges every call."),
        (false, false) => None,
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ToolApprovalDecision {
    pub id: String,
    pub agent_id: String,
    pub tool: String,
    pub summary: String,
    pub decision: String,
    pub reason: String,
    pub source: String,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub jev_p: Option<f64>,
    pub created_at: i64,
}

impl ToolApprovalDecision {
    /// `stage · p=0.42` for the decision row; falls back to `source`.
    pub fn provenance(&self) -> String {
        let stage = self.stage.as_deref().unwrap_or(&self.source);
        match self.jev_p {
            Some(p) => format!("{stage} · p={p:.2}"),
            None => stage.to_string(),
        }
    }
}

/// Readable save failure from an `api_call` error (`name returned N: body`).
pub fn save_error_message(raw: &str) -> String {
    let body = raw.split_once(": ").map(|(_, b)| b).unwrap_or(raw);
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let message = parsed
        .as_ref()
        .and_then(|v| v["error"].as_str())
        .unwrap_or(body)
        .to_owned();
    match parsed.as_ref().and_then(|v| v["code"].as_str()) {
        Some("native_requires_approval") => format!("Native mode requires approval: {message}"),
        _ => message,
    }
}

/// Trims rule rows and drops blank ones.
pub fn clean_rules(rows: &[String]) -> Vec<String> {
    rows.iter()
        .map(|r| r.trim().to_owned())
        .filter(|r| !r.is_empty())
        .collect()
}

pub fn relative_time(now_secs: i64, then_secs: i64) -> String {
    let d = (now_secs - then_secs).max(0);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", d / 60),
        3600..=86399 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86400),
    }
}

/// Bumped on `tool.blocked`; the Recent decisions list refetches on it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolApprovalRevision(pub u32);

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(json: &str) -> ToolApprovalSettings {
        serde_json::from_str(json).unwrap()
    }

    fn rules(deny: &[&str]) -> ToolApprovalRules {
        ToolApprovalRules {
            deny: deny.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    const READABLE: &str = r#"{"mode":"auto","rules":{"allow":["git status"],"allow_tools":["mcp_x"],"deny":["rm -rf"]},"second_layer":{"enabled":false,"model":"gpt-4o"},"jev_allow_below":0.35}"#;

    #[test]
    fn settings_parse() {
        let s = loaded(READABLE);
        assert_eq!(s.mode, "auto");
        let r = s.rules.unwrap();
        assert_eq!(
            (r.allow, r.allow_tools, r.deny),
            (
                vec!["git status".to_string()],
                vec!["mcp_x".to_string()],
                vec!["rm -rf".to_string()]
            )
        );
        assert_eq!(s.second_layer.unwrap().model, "gpt-4o");
        assert_eq!(s.jev_allow_below, 0.35);
        assert_eq!(
            loaded(r#"{"mode":"auto"}"#).jev_allow_below,
            DEFAULT_JEV_ALLOW_BELOW
        );
        assert_eq!(
            loaded(r#"{"mode":"auto"}"#).jev_block_at,
            DEFAULT_JEV_BLOCK_AT
        );
    }

    #[test]
    fn an_unroutable_pin_parses_with_its_warning() {
        let s = loaded(
            r#"{"mode":"auto","second_layer":{"enabled":true,"model":"openai::gone"},"second_layer_unroutable":"gone"}"#,
        );
        assert_eq!(s.second_layer_unroutable.as_deref(), Some("gone"));
        assert!(loaded(r#"{"mode":"auto"}"#)
            .second_layer_unroutable
            .is_none());
    }

    #[test]
    fn unreadable_sections_parse_as_missing_with_their_errors() {
        let s = loaded(
            r#"{"mode":"auto","rules":null,"second_layer":null,"jev_allow_below":0,"rules_error":"bad rules","second_layer_error":"bad layer"}"#,
        );
        assert_eq!((s.rules, s.second_layer), (None, None));
        assert_eq!(s.rules_error.as_deref(), Some("bad rules"));
        assert_eq!(s.second_layer_error.as_deref(), Some("bad layer"));
        assert_eq!(loaded(r#"{"mode":"off"}"#).rules, None);
    }

    #[test]
    fn a_save_sends_only_edited_readable_sections() {
        let s = loaded(READABLE);
        let (r, l) = (s.rules.clone().unwrap(), s.second_layer.clone().unwrap());
        let same = ToolApprovalUpdate::new(&s, "off".into(), r.clone(), l.clone(), s.cutoffs());
        assert_eq!(
            serde_json::to_value(&same).unwrap(),
            serde_json::json!({"mode":"off"})
        );
        let on = SecondLayerSettings::default();
        let edited = ToolApprovalUpdate::new(
            &s,
            "auto".into(),
            rules(&["sudo"]),
            on.clone(),
            s.cutoffs().with_allow(0.3),
        );
        let body = serde_json::to_value(&edited).unwrap();
        assert_eq!(body["rules"]["deny"][0], "sudo");
        assert_eq!(body["rules"]["allow_tools"], serde_json::json!([]));
        assert_eq!(
            body["second_layer"],
            serde_json::json!({"enabled":true,"model":"cheap"})
        );
        assert_eq!(body["jev_allow_below"], 0.3);
        assert!(body.get("jev_block_at").is_none());
        let moved = s.cutoffs().with_block(0.75, true);
        let update = ToolApprovalUpdate::new(&s, "auto".into(), r, l, moved);
        let body = serde_json::to_value(&update).unwrap();
        assert_eq!(body, serde_json::json!({"mode":"auto","jev_block_at":0.75}));
    }

    #[test]
    fn a_save_never_sends_ui_defaults_over_unreadable_sections() {
        let s = loaded(
            r#"{"mode":"auto","rules":null,"second_layer":null,"jev_allow_below":0,"rules_error":"x","second_layer_error":"y"}"#,
        );
        let update = ToolApprovalUpdate::new(
            &s,
            "auto".into(),
            rules(&["sudo"]),
            SecondLayerSettings::default(),
            JevCutoffs::defaults(true).with_allow(0.3),
        );
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            serde_json::json!({"mode":"auto"})
        );
    }

    #[test]
    fn cutoffs_parse_in_range() {
        assert_eq!(parse_cutoff(" 0.3 "), Some(0.3));
        assert_eq!(parse_cutoff("1"), Some(1.0));
        for bad in ["", "x", "-0.1", "1.01", "NaN"] {
            assert_eq!(parse_cutoff(bad), None, "{bad}");
        }
    }

    #[test]
    fn cutoff_handles_never_cross() {
        let c = JevCutoffs::defaults(true);
        assert_eq!((c.allow_below, c.block_at), (0.2, 0.9));
        assert_eq!(c.with_allow(0.95).allow_below, 0.9);
        assert_eq!(c.with_allow(-1.0).allow_below, 0.0);
        assert_eq!(c.with_allow(0.333).allow_below, 0.33);
        assert_eq!(c.with_block(0.1, true).block_at, 0.2);
        assert_eq!(c.with_block(1.5, true).block_at, 1.0);
        let off = c.with_block(0.1, false);
        assert_eq!((off.allow_below, off.block_at), (0.1, 0.1));
        assert_eq!(JevCutoffs::defaults(false).block_at, 0.5);
    }

    #[test]
    fn a_drag_from_stacked_handles_moves_the_side_it_heads_to() {
        let stacked = JevCutoffs::defaults(true).with_allow(0.9);
        let left = stacked.drag(Handle::Block, 0.6, true, true);
        assert_eq!((left.allow_below, left.block_at), (0.6, 0.9));
        let right = JevCutoffs {
            allow_below: 0.7,
            block_at: 0.7,
        };
        let right = right.drag(Handle::Allow, 0.8, true, true);
        assert_eq!((right.allow_below, right.block_at), (0.7, 0.8));
        let clamped = stacked.drag(Handle::Block, 0.6, true, false);
        assert_eq!((clamped.allow_below, clamped.block_at), (0.9, 0.9));
    }

    #[test]
    fn toggling_the_layer_restores_the_cutoffs_used_with_it() {
        let mine = JevCutoffs {
            allow_below: 0.3,
            block_at: 0.8,
        };
        let off = mine.after_toggle(false, None);
        assert_eq!(off, mine, "a custom block cutoff stays");
        let solo = JevCutoffs {
            allow_below: 0.1,
            block_at: 0.4,
        };
        assert_eq!(solo.after_toggle(true, Some(mine)), mine);
        let default_on = JevCutoffs::defaults(true).after_toggle(false, None);
        assert_eq!(default_on, JevCutoffs::defaults(false));
        let default_off = JevCutoffs::defaults(false).after_toggle(true, None);
        assert_eq!(default_off, JevCutoffs::defaults(true));
    }

    #[test]
    fn decisions_array_parses() {
        let json = r#"[{"id":"d1","agent_id":"a1","tool":"bash","summary":"rm -rf /","decision":"block","reason":"denied by rule","source":"rule","created_at":1700000000}]"#;
        let v: Vec<ToolApprovalDecision> = serde_json::from_str(json).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].decision, "block");
        assert_eq!(v[0].source, "rule");
        assert_eq!(v[0].created_at, 1_700_000_000);
    }

    #[test]
    fn decisions_show_stage_and_probability() {
        let json = r#"[{"id":"d","agent_id":"a","tool":"bash","summary":"s","decision":"block","reason":"r","source":"classifier","stage":"jev","jev_p":0.834,"created_at":1}]"#;
        let v: Vec<ToolApprovalDecision> = serde_json::from_str(json).unwrap();
        assert_eq!(v[0].provenance(), "jev · p=0.83");
        let old = r#"[{"id":"d","agent_id":"a","tool":"bash","summary":"s","decision":"block","reason":"r","source":"rule","created_at":1}]"#;
        let v: Vec<ToolApprovalDecision> = serde_json::from_str(old).unwrap();
        assert_eq!(v[0].provenance(), "rule");
    }

    #[test]
    fn judgment_summary_covers_every_configuration() {
        let on = SecondLayerSettings::default();
        let off = SecondLayerSettings {
            enabled: false,
            ..on.clone()
        };
        assert!(judgment_summary(true, &on).unwrap().contains("uncertain"));
        assert!(judgment_summary(true, &off).unwrap().contains("no LLM"));
        assert!(judgment_summary(false, &on).unwrap().contains("No Jev key"));
        assert_eq!(judgment_summary(false, &off), None);
    }

    #[test]
    fn save_errors_surface_the_server_message_and_native_refusal() {
        let raw = r#"save_tool_approval returned 400: {"error":"invalid deny regex: (["}"#;
        assert_eq!(save_error_message(raw), "invalid deny regex: ([");
        assert_eq!(save_error_message("x returned 500: boom"), "boom");
        let native = r#"save_tool_approval returned 409: {"error":"set it to auto","code":"native_requires_approval"}"#;
        assert_eq!(
            save_error_message(native),
            "Native mode requires approval: set it to auto"
        );
    }

    #[test]
    fn clean_rules_trims_and_drops_blank_rows() {
        let rows = vec![" git status ".to_string(), "  ".to_string()];
        assert_eq!(clean_rules(&rows), vec!["git status"]);
    }

    #[test]
    fn relative_time_buckets() {
        assert_eq!(relative_time(100, 100), "just now");
        assert_eq!(relative_time(300, 100), "3m ago");
        assert_eq!(relative_time(100 + 7200, 100), "2h ago");
        assert_eq!(relative_time(100 + 172800, 100), "2d ago");
    }
}
