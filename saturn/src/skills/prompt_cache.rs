//! In-memory freeze for the Level-1 SKILLS system-prompt section.
//!
//! Rebuilding it every turn is correct but busts the prompt cache by
//! changing the prefix; freezing per agent and refreshing only at
//! compaction or every `section_refresh_turns` keeps it stable. Keyed by
//! fork parent so fork/target prompts stay byte-identical, sharing cache.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// One agent's frozen SKILLS section; `section: None` = built-with-no-skills
/// (distinct from map-absence = no entry yet). Public only for `SkillsPromptCache`.
pub struct FrozenSkills {
    section: Option<String>,
    turns_since_build: u32,
}

/// Shared per-agent freeze, keyed by the agent (or its parent, for forks).
pub type SkillsPromptCache = Arc<Mutex<HashMap<String, FrozenSkills>>>;

/// Empty cache for the dispatcher to own and clone into executors.
pub fn new_cache() -> SkillsPromptCache {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Ticks `key`'s turn counter; true if rebuild needed (no snapshot, ceiling
/// hit, or `refresh_turns == 0`). Poisoned lock also returns true
/// (correctness over cache).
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

/// Frozen section for `key`, if it exists (inner `None` = no skills).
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

/// Drop `key`'s snapshot so the next turn rebuilds; called on compaction
/// (the cached prefix busts anyway, so refreshing is free).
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
