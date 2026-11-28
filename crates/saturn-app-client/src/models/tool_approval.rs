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

/// Jev allow cutoff when none is stored, and its upper bound.
pub const DEFAULT_JEV_ALLOW_BELOW: f64 = 0.2;
pub const MAX_JEV_ALLOW_BELOW: f64 = 0.5;

fn default_jev_allow_below() -> f64 {
    DEFAULT_JEV_ALLOW_BELOW
}

/// Parses the cutoff input; `None` outside `[0, MAX_JEV_ALLOW_BELOW]`.
pub fn parse_jev_allow_below(raw: &str) -> Option<f64> {
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| (0.0..=MAX_JEV_ALLOW_BELOW).contains(v))
}

/// Model value that follows the canvas cheap tier.
pub const CHEAP_MODEL: &str = "cheap";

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolApprovalSettings {
    pub mode: String,
    #[serde(default)]
    pub rules: ToolApprovalRules,
    #[serde(default)]
    pub second_layer: SecondLayerSettings,
    #[serde(default = "default_jev_allow_below")]
    pub jev_allow_below: f64,
}

impl Default for ToolApprovalSettings {
    fn default() -> Self {
        Self {
            mode: "off".into(),
            rules: ToolApprovalRules::default(),
            second_layer: SecondLayerSettings::default(),
            jev_allow_below: DEFAULT_JEV_ALLOW_BELOW,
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

/// Bumped on `tool.blocked`; the Recent decisions list refetches on it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolApprovalRevision(pub u32);

pub fn blocked_toast_text(title: &str, tool: &str, reason: &str) -> String {
    format!("{title} blocked {tool}: {reason}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_parse_and_roundtrip() {
        let json = r#"{"mode":"auto","rules":{"allow":["git status"],"deny":["rm -rf"]}}"#;
        let s: ToolApprovalSettings = serde_json::from_str(json).unwrap();
        assert_eq!(s.mode, "auto");
        assert_eq!(s.rules.allow, vec!["git status"]);
        assert_eq!(s.rules.deny, vec!["rm -rf"]);
        let back = serde_json::to_value(&s).unwrap();
        assert_eq!(back["rules"]["deny"][0], "rm -rf");
    }

    #[test]
    fn allow_tools_survive_a_get_put_round_trip() {
        let json = r#"{"mode":"auto","rules":{"allow":[],"allow_tools":["mcp_x"],"deny":[]}}"#;
        let s: ToolApprovalSettings = serde_json::from_str(json).unwrap();
        let back = serde_json::to_value(&s).unwrap();
        assert_eq!(back["rules"]["allow_tools"][0], "mcp_x");
    }

    #[test]
    fn settings_missing_rules_default_empty() {
        let s: ToolApprovalSettings = serde_json::from_str(r#"{"mode":"off"}"#).unwrap();
        assert!(s.rules.allow.is_empty() && s.rules.deny.is_empty());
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
    fn second_layer_defaults_and_round_trips() {
        let s: ToolApprovalSettings = serde_json::from_str(r#"{"mode":"auto"}"#).unwrap();
        assert_eq!(s.second_layer, SecondLayerSettings::default());
        assert_eq!(s.second_layer.model, CHEAP_MODEL);
        let json =
            r#"{"mode":"auto","rules":{},"second_layer":{"enabled":false,"model":"gpt-4o"}}"#;
        let s: ToolApprovalSettings = serde_json::from_str(json).unwrap();
        let back = serde_json::to_value(&s).unwrap();
        assert_eq!(back["second_layer"]["enabled"], false);
        assert_eq!(back["second_layer"]["model"], "gpt-4o");
    }

    #[test]
    fn jev_cutoff_defaults_parses_and_round_trips() {
        let s: ToolApprovalSettings = serde_json::from_str(r#"{"mode":"auto"}"#).unwrap();
        assert_eq!(s.jev_allow_below, DEFAULT_JEV_ALLOW_BELOW);
        let s: ToolApprovalSettings =
            serde_json::from_str(r#"{"mode":"auto","jev_allow_below":0.35}"#).unwrap();
        assert_eq!(serde_json::to_value(&s).unwrap()["jev_allow_below"], 0.35);
        assert_eq!(parse_jev_allow_below(" 0.3 "), Some(0.3));
        assert_eq!(parse_jev_allow_below("0.5"), Some(0.5));
        for bad in ["", "x", "-0.1", "0.51"] {
            assert_eq!(parse_jev_allow_below(bad), None, "{bad}");
        }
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
    fn toast_text_names_agent_tool_and_reason() {
        assert_eq!(
            blocked_toast_text("Scout", "bash", "denied by rule"),
            "Scout blocked bash: denied by rule"
        );
    }
}
