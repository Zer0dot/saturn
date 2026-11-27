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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolApprovalSettings {
    pub mode: String,
    #[serde(default)]
    pub rules: ToolApprovalRules,
}

impl Default for ToolApprovalSettings {
    fn default() -> Self {
        Self {
            mode: "off".into(),
            rules: ToolApprovalRules::default(),
        }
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
    pub created_at: i64,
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
    fn toast_text_names_agent_tool_and_reason() {
        assert_eq!(
            blocked_toast_text("Scout", "bash", "denied by rule"),
            "Scout blocked bash: denied by rule"
        );
    }
}
