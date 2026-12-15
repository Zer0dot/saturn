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

pub use saturn_app_client::surfaces::settings::jev_thresholds::{
    JevCutoffs, DEFAULT_JEV_ALLOW_BELOW, DEFAULT_JEV_BLOCK_AT,
};

fn default_jev_allow_below() -> f64 {
    DEFAULT_JEV_ALLOW_BELOW
}

fn default_jev_block_at() -> f64 {
    DEFAULT_JEV_BLOCK_AT
}

use saturn_app_client::surfaces::settings::tool_approval::DecisionView;
pub use saturn_app_client::surfaces::settings::tool_approval::{CHEAP_MODEL, DECISIONS_LIMIT};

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
    #[serde(default)]
    pub judge_instructions: Option<String>,
    #[serde(default)]
    pub judge_instructions_error: Option<String>,
    /// The pinned second-layer model is gone; its judgments are denied.
    #[serde(default)]
    pub second_layer_unroutable: Option<String>,
}

impl ToolApprovalSettings {
    pub fn readable_judge_instructions(&self) -> Option<&str> {
        if self.judge_instructions_error.is_some() {
            None
        } else {
            self.judge_instructions.as_deref()
        }
    }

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
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules: Option<ToolApprovalRules>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub second_layer: Option<SecondLayerSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jev_allow_below: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jev_block_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    judge_instructions: Option<String>,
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
        let llm_on = layer.enabled;
        // Older runtimes without judge instructions require a mode on every save.
        let legacy =
            loaded.judge_instructions.is_none() && loaded.judge_instructions_error.is_none();
        Self {
            mode: (legacy || mode != loaded.mode).then_some(mode),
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
            jev_allow_below: (layer_readable
                && llm_on
                && loaded.jev_allow_below != cutoffs.allow_below)
                .then_some(cutoffs.allow_below),
            jev_block_at: (layer_readable && !llm_on && loaded.jev_block_at != cutoffs.block_at)
                .then_some(cutoffs.block_at),
            judge_instructions: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.mode.is_none()
            && self.rules.is_none()
            && self.second_layer.is_none()
            && self.jev_allow_below.is_none()
            && self.jev_block_at.is_none()
            && self.judge_instructions.is_none()
    }

    pub fn with_judge_instructions(
        mut self,
        loaded: &ToolApprovalSettings,
        draft: Option<&str>,
    ) -> Result<Self, String> {
        if let (Some(stored), Some(draft)) = (loaded.readable_judge_instructions(), draft) {
            let normalized = normalize_judge_instructions(draft)?;
            self.judge_instructions = (normalized != stored).then_some(normalized);
        }
        Ok(self)
    }
}

pub fn normalize_judge_instructions(draft: &str) -> Result<String, String> {
    let normalized = draft.replace("\r\n", "\n").replace('\r', "\n");
    if normalized
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err(
            "Judge instructions cannot contain control characters other than newlines and tabs."
                .into(),
        );
    }
    let trimmed = normalized.trim();
    if trimmed.len() > 4096 {
        return Err("Judge instructions must be at most 4096 UTF-8 bytes.".into());
    }
    Ok(trimmed.into())
}

/// How judgment runs for this key and layer setting; `None` when calls
/// needing judgment are always denied.
#[cfg(any(feature = "ui-production", test))]
pub fn judgment_summary(jev_key: bool, layer: &SecondLayerSettings) -> Option<&'static str> {
    match (jev_key, layer.enabled) {
        (true, true) => {
            Some("Jev allows scores below the threshold. The LLM decides at or above it.")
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
    pub fn view(&self, now_secs: i64) -> DecisionView {
        DecisionView {
            id: self.id.clone(),
            blocked: self.decision == "block",
            tool: self.tool.clone(),
            summary: self.summary.clone(),
            reason: self.reason.clone(),
            detail: format!(
                "{} · {}",
                self.provenance(),
                relative_time(now_secs, self.created_at)
            ),
        }
    }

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
        Some("unreadable_setting") => {
            "A stored setting could not be read. Reload Tool approval before retrying.".into()
        }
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
    fn judge_instructions_put_preserves_untouched_unreadable_and_legacy_settings() {
        for (input, draft, expected) in [
            (
                r#"{"mode":"auto","judge_instructions":"previous"}"#,
                None,
                None,
            ),
            (
                r#"{"mode":"auto","judge_instructions":"previous"}"#,
                Some(" previous\r\n"),
                None,
            ),
            (
                r#"{"mode":"auto","judge_instructions":"previous"}"#,
                Some(" \r\n\t"),
                Some(""),
            ),
            (
                r#"{"mode":"auto","judge_instructions":""}"#,
                Some(" One\r\nTwo\rThree "),
                Some("One\nTwo\nThree"),
            ),
            (
                r#"{"mode":"auto","judge_instructions":null,"judge_instructions_error":"unreadable"}"#,
                Some("replacement"),
                None,
            ),
            (r#"{"mode":"auto"}"#, Some("replacement"), None),
        ] {
            let settings = loaded(input);
            let update = ToolApprovalUpdate::new(
                &settings,
                "off".into(),
                ToolApprovalRules::default(),
                SecondLayerSettings::default(),
                settings.cutoffs(),
            )
            .with_judge_instructions(&settings, draft)
            .unwrap();
            let mut want = serde_json::json!({"mode":"off"});
            if let Some(value) = expected {
                want["judge_instructions"] = value.into();
            }
            assert_eq!(serde_json::to_value(update).unwrap(), want);
        }
    }

    #[test]
    fn an_instructions_only_update_does_not_send_unchanged_mode() {
        let s = loaded(r#"{"mode":"auto","judge_instructions":"before"}"#);
        let update = ToolApprovalUpdate::new(
            &s,
            s.mode.clone(),
            ToolApprovalRules::default(),
            SecondLayerSettings::default(),
            s.cutoffs(),
        )
        .with_judge_instructions(&s, Some("after"))
        .unwrap();
        assert_eq!(
            serde_json::to_value(update).unwrap(),
            serde_json::json!({"judge_instructions":"after"})
        );
    }

    #[test]
    fn judge_instructions_bounds_normalized_utf8_and_rejects_controls() {
        let max = "é".repeat(2048);
        assert_eq!(
            normalize_judge_instructions(&format!("\r\n{max}\t ")).unwrap(),
            max
        );
        assert!(normalize_judge_instructions(&format!("{max}x")).is_err());
        assert_eq!(
            normalize_judge_instructions(" a\r\nb\rc\td ").unwrap(),
            "a\nb\nc\td"
        );
        for control in ['\0', '\u{000b}', '\u{007f}', '\u{0085}'] {
            assert!(normalize_judge_instructions(&format!("{control}text")).is_err());
        }
    }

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
            s.cutoffs().with_active(true, 0.3),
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
        let moved = s.cutoffs().with_active(false, 0.75);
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
            JevCutoffs::default().with_active(true, 0.3),
        );
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            serde_json::json!({"mode":"auto"})
        );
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
        assert!(judgment_summary(true, &on).unwrap().contains("at or above"));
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
