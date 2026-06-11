//! Skill system — server-side storage, parsing, validation, indexing.
//!
//! See `(private notes)` for the design. Phase 1 ships
//! storage + REST scaffolding without an agent surface; phase 2 adds the
//! `use_skill` tool, phase 3 adds authoring, phase 4 adds the meta-scout.
//!
//! The on-disk format is **byte-compatible** with Anthropic's Claude Skills:
//! `{config.skills.dir}/<name>/SKILL.md` carries YAML frontmatter + markdown
//! body; supporting files sit alongside. A Saturn-only `_saturn.yaml` sidecar
//! tracks provenance (created_by_agent_id, created_at, updated_at) so the
//! SKILL.md frontmatter stays clean for export back to Claude Code.

pub mod index;
pub mod invoke;
pub mod models;
pub mod ownership;
pub mod parser;
pub mod prompt_cache;
pub mod run;
pub mod scout;
pub mod similarity;
pub mod storage;
pub mod sync_wait;
pub mod validate;

pub use models::{Frontmatter, ParsedSkill, SaturnSidecar};
pub use parser::{parse_skill_md, ParseError};
pub use validate::{validate_frontmatter, validate_skill_name, ValidationError};
