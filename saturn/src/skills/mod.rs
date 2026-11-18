//! Skill system — server-side storage, parsing, validation, indexing.
//!
//! On-disk format is byte-compatible with Anthropic's Claude Skills:
//! `{config.skills.dir}/<name>/SKILL.md` (YAML frontmatter + markdown body,
//! supporting files alongside). A Saturn-only `_saturn.yaml` sidecar carries
//! provenance so SKILL.md frontmatter stays export-clean.

pub mod fork;
pub mod index;
pub mod invoke;
pub mod load;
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
