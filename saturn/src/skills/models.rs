//! Data structures for the on-disk skill format.
//!
//! `Frontmatter` mirrors the Claude Skills YAML frontmatter schema (verified
//! against Anthropic's skills docs and `quick_validate.py`). Unrecognized
//! fields land in `extras` so load → save round-trips new Anthropic fields
//! without dropping data.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Parsed SKILL.md frontmatter (unknowns collect into `extras`); `name`/
/// `description` are optional here but required at
/// `validate::validate_frontmatter`, so bad imports still parse.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Frontmatter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    /// Accepts a space-separated string ("Bash(git *) Read") or a YAML
    /// sequence; kept as raw `serde_norway::Value`, normalized to
    /// `Vec<String>` downstream.
    #[serde(
        default,
        rename = "allowed-tools",
        skip_serializing_if = "Option::is_none"
    )]
    pub allowed_tools: Option<serde_norway::Value>,
    /// `arguments` may be a space-separated string OR a YAML list (same dual
    /// shape as `allowed-tools`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<serde_norway::Value>,
    #[serde(
        default,
        rename = "argument-hint",
        skip_serializing_if = "Option::is_none"
    )]
    pub argument_hint: Option<String>,
    #[serde(
        default,
        rename = "disable-model-invocation",
        skip_serializing_if = "Option::is_none"
    )]
    pub disable_model_invocation: Option<bool>,
    #[serde(
        default,
        rename = "user-invocable",
        skip_serializing_if = "Option::is_none"
    )]
    pub user_invocable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// `fork` triggers Anthropic's isolated-subagent mode; Saturn is always
    /// isolated, so this is recorded but a no-op in v1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Path-glob hints for auto-trigger; logged in v1, auto-trigger itself
    /// is a stretch goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<serde_norway::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<serde_norway::Value>,

    /// Unknown frontmatter fields land here; re-emitted on save so newer
    /// Anthropic fields round-trip without data loss.
    #[serde(flatten)]
    pub extras: BTreeMap<String, serde_norway::Value>,
}

/// A parsed SKILL.md: the frontmatter struct plus the raw markdown body
/// after the closing `---`.
#[derive(Debug, Clone)]
pub struct ParsedSkill {
    pub frontmatter: Frontmatter,
    pub body: String,
}

/// Saturn-only provenance sidecar (`_saturn.yaml`), kept separate so
/// SKILL.md stays format-pure for export. Missing file is non-fatal
/// (older/imported skills lack one) → `created_by_agent_id: None`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SaturnSidecar {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_agent_id: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    /// Skill this one was copied from by a fork.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
}
