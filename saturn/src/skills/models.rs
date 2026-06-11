//! Data structures for the on-disk skill format.
//!
//! `Frontmatter` mirrors the Claude Skills YAML frontmatter schema (verified
//! against `code.claude.com/docs/en/skills.md` and Anthropic's own
//! `anthropics/skills/skills/skill-creator/scripts/quick_validate.py`).
//! Unrecognized fields go into `extras` so we round-trip any new Anthropic
//! additions without dropping data — load → save preserves the file.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Parsed YAML frontmatter from a SKILL.md file. Every Claude Skills field
/// is represented; unknown fields collect in `extras`. `name` is required
/// per the spec; `description` is *highly* recommended (Anthropic's validator
/// flags missing descriptions). We treat both as required at the validation
/// layer (see `validate::validate_frontmatter`), but allow them through the
/// parser so a malformed import surfaces in validation with a clearer error.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Frontmatter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    /// Frontmatter accepts both a space-separated string ("Bash(git *) Read")
    /// and a YAML sequence. We parse to `Vec<String>` post-deserialization
    /// so downstream code sees one shape; the raw `serde_norway::Value`
    /// captures both forms here.
    #[serde(
        default,
        rename = "allowed-tools",
        skip_serializing_if = "Option::is_none"
    )]
    pub allowed_tools: Option<serde_norway::Value>,
    /// `arguments` may be a space-separated string OR a YAML list. Same dual
    /// shape as `allowed-tools`.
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
    /// `fork` triggers Anthropic's isolated-subagent mode. Saturn's ephemeral
    /// path is always isolated, so the field is recorded but otherwise a
    /// no-op in v1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Path-glob hints for auto-trigger. Logged in v1 — auto-trigger itself
    /// is a stretch goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<serde_norway::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<serde_norway::Value>,

    /// Round-trip preservation for fields Anthropic adds after this parser
    /// was written. Unknown frontmatter fields land here; saving the skill
    /// re-emits them so we don't silently drop data.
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

/// Saturn-only provenance sidecar (`_saturn.yaml`). Lives alongside SKILL.md
/// so the SKILL.md frontmatter stays format-pure for export back to Claude.
/// Missing-file is non-fatal — older skills (and Anthropic-authored imports)
/// won't have one; we treat them as `created_by_agent_id = None`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SaturnSidecar {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_agent_id: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}
