//! In-memory freeze for the Level-1 SKILLS system-prompt section.
//!
//! Spec: (private notes).
//!
//! The SKILLS section is deterministic from the skill set, so rebuilding it
//! live every turn is correct — but the instant a skill is authored it changes
//! the system-prompt front, which (with prompt caching on) invalidates the
//! entire cached history behind it. To keep the cached prefix stable we freeze
//! the rendered section per agent and refresh it only at boundaries: compaction
//! (the prefix is busting anyway → free) or every `section_refresh_turns` turns.
//!
//! Mirrors [`crate::skills::scout::ScoutTracker`]: an in-memory map owned by the
//! dispatcher and cloned into each executor. Resets on restart (one rebuild per
//! agent), which is fine and avoids a schema change. Keyed by the agent's
//! parent for forks (`ephemeral_parent_id.unwrap_or(agent_id)` at the call
//! site), so a fork reuses its target's frozen section and the fork/target
//! prompt prefix stays byte-identical (preserving cross-fork cache sharing).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// One agent's frozen SKILLS section. `section = None` means "built, but no
/// skills exist" (distinct from "no entry yet", which is map-absence). Fields
/// private; the type is public only because it appears in [`SkillsPromptCache`].
pub struct FrozenSkills {
    section: Option<String>,
    turns_since_build: u32,
}

/// Shared per-agent freeze, keyed by the agent (or its parent, for forks).
pub type SkillsPromptCache = Arc<Mutex<HashMap<String, FrozenSkills>>>;

/// Construct an empty cache for the dispatcher to own and clone into executors.
pub fn new_cache() -> SkillsPromptCache {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Tick `key`'s turn counter and report whether the section must be (re)built
/// this turn: true when there's no snapshot yet, the staleness ceiling is hit,
/// or `refresh_turns == 0` (freeze disabled → rebuild every turn). A poisoned
/// lock returns true (rebuild) — correctness over cache efficiency.
pub fn needs_build(cache: &SkillsPromptCache, key: &str, refresh_turns: u32) -> bool {
    let Ok(mut map) = cache.lock() else {
        return true;
    };
    match map.get_mut(key) {
        None => true,
        Some(f) => {
            f.turns_since_build = f.turns_since_build.saturating_add(1);
            refresh_turns == 0 || f.turns_since_build >= refresh_turns
        }
    }
}

/// The frozen section for `key`, if a snapshot exists (inner `None` = no skills).
pub fn cached_section(cache: &SkillsPromptCache, key: &str) -> Option<String> {
    cache.lock().ok()?.get(key)?.section.clone()
}

/// Store a freshly-rendered snapshot and reset its turn counter.
pub fn store(cache: &SkillsPromptCache, key: &str, section: Option<String>) {
    if let Ok(mut map) = cache.lock() {
        map.insert(
            key.to_string(),
            FrozenSkills {
                section,
                turns_since_build: 0,
            },
        );
    }
}

/// Drop `key`'s snapshot so the next turn rebuilds. Called when the agent
/// compacts (the cached prefix is busting regardless, so refreshing is free).
pub fn invalidate(cache: &SkillsPromptCache, key: &str) {
    if let Ok(mut map) = cache.lock() {
        map.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_key_needs_build_then_reuses_until_ceiling() {
        let c = new_cache();
        // No snapshot yet → must build.
        assert!(needs_build(&c, "a", 3));
        store(&c, "a", Some("SECTION-V1".into()));
        // Reused for the next (refresh-1) turns.
        assert!(!needs_build(&c, "a", 3)); // turns=1
        assert!(!needs_build(&c, "a", 3)); // turns=2
        assert_eq!(cached_section(&c, "a").as_deref(), Some("SECTION-V1"));
        // Ceiling hit → rebuild signalled.
        assert!(needs_build(&c, "a", 3)); // turns=3 >= 3
    }

    #[test]
    fn frozen_section_does_not_reflect_changes_until_refresh() {
        let c = new_cache();
        assert!(needs_build(&c, "a", 10));
        store(&c, "a", Some("OLD".into()));
        // A skill changes in the DB and the section would render "NEW" — but
        // until a refresh boundary, the agent keeps seeing the frozen "OLD".
        assert!(!needs_build(&c, "a", 10));
        assert_eq!(cached_section(&c, "a").as_deref(), Some("OLD"));
    }

    #[test]
    fn invalidate_forces_rebuild() {
        let c = new_cache();
        store(&c, "a", Some("X".into()));
        assert!(!needs_build(&c, "a", 10));
        invalidate(&c, "a");
        assert!(needs_build(&c, "a", 10)); // entry gone → rebuild
    }

    #[test]
    fn refresh_turns_zero_disables_freeze() {
        let c = new_cache();
        store(&c, "a", Some("X".into()));
        // Ceiling 0 → rebuild every turn (freeze off).
        assert!(needs_build(&c, "a", 0));
        assert!(needs_build(&c, "a", 0));
    }

    #[test]
    fn none_section_is_remembered_as_no_skills() {
        let c = new_cache();
        store(&c, "a", None);
        assert!(!needs_build(&c, "a", 10)); // snapshot exists (empty), reuse
        assert_eq!(cached_section(&c, "a"), None);
    }
}
