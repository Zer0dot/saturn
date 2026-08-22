//! In-memory freeze for the SKILLS system-prompt section.
//!
//! Rebuilding it every turn is correct but busts the prompt cache by
//! changing the prefix; freezing per agent and refreshing only at
//! compaction keeps it byte-stable. Keyed by fork parent so fork/target
//! prompts stay byte-identical, sharing cache. No mutation (skill or
//! attachment) invalidates an entry — compaction is the only boundary.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Shared per-agent frozen section, keyed by the agent (or its parent, for
/// forks).
pub type SkillsPromptCache = Arc<Mutex<HashMap<String, String>>>;

/// Empty cache for the dispatcher to own and clone into executors.
pub fn new_cache() -> SkillsPromptCache {
    Arc::new(Mutex::new(HashMap::new()))
}

/// True when `key` has no snapshot yet (first turn after boot or a
/// compaction). Poisoned lock also returns true (correctness over cache).
pub fn needs_build(cache: &SkillsPromptCache, key: &str) -> bool {
    match cache.lock() {
        Ok(map) => !map.contains_key(key),
        Err(_) => true,
    }
}

/// Frozen section for `key`, if one exists.
pub fn cached_section(cache: &SkillsPromptCache, key: &str) -> Option<String> {
    cache.lock().ok()?.get(key).cloned()
}

/// Store a freshly-rendered snapshot.
pub fn store(cache: &SkillsPromptCache, key: &str, section: String) {
    if let Ok(mut map) = cache.lock() {
        map.insert(key.to_string(), section);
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
    fn cold_key_needs_build_then_reuses() {
        let c = new_cache();
        assert!(needs_build(&c, "a"));
        store(&c, "a", "SECTION-V1".into());
        assert!(!needs_build(&c, "a"));
        assert_eq!(cached_section(&c, "a").as_deref(), Some("SECTION-V1"));
    }

    /// A skill/attachment change renders differently in the DB, but the
    /// frozen section holds until a compaction invalidates it — mutations
    /// must never bust the prompt-cache prefix.
    #[test]
    fn frozen_section_does_not_reflect_changes_until_invalidated() {
        let c = new_cache();
        store(&c, "a", "OLD".into());
        assert!(!needs_build(&c, "a"));
        assert_eq!(cached_section(&c, "a").as_deref(), Some("OLD"));
    }

    #[test]
    fn invalidate_forces_rebuild() {
        let c = new_cache();
        store(&c, "a", "X".into());
        assert!(!needs_build(&c, "a"));
        invalidate(&c, "a");
        assert!(needs_build(&c, "a"));
    }
}
