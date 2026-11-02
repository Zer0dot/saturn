//! Add-provider catalog: the searchable list behind "+ Add provider". Built-in
//! BYOK providers add a key-entry row; presets and the manual option open the
//! custom-provider create flow with fields prefilled.

use super::provider_models::PROVIDERS;

/// What selecting a catalog entry does.
#[derive(Debug, Clone, PartialEq)]
pub enum CatalogAction {
    /// One of the 8 BYOK providers — reveal its inline key-entry row.
    Builtin { id: &'static str },
    /// A curated custom endpoint — open the create flow with these prefilled.
    /// Both fields stay editable before save.
    Preset {
        name: &'static str,
        base_url: &'static str,
    },
    /// Blank custom-endpoint create flow.
    Custom,
    /// A subscription sign-in — no key to paste; picking it starts OAuth.
    OAuth,
}

impl CatalogAction {
    /// One-axis tag describing the entry's kind (built-in / preset / custom).
    /// A preset whose endpoint the hosted https guard rejects (localhost /
    /// non-https) is tagged "local dev" so its Test-connection failure reads
    /// as expected off a dev box.
    pub fn tag(&self) -> &'static str {
        match self {
            CatalogAction::Builtin { .. } => "built-in",
            CatalogAction::Preset { base_url, .. } if !base_url.starts_with("https://") => {
                "local dev"
            }
            CatalogAction::Preset { .. } => "preset",
            CatalogAction::Custom => "custom",
            CatalogAction::OAuth => "sign-in",
        }
    }
}

/// One row in the add-provider catalog. `configured` marks an entry that's
/// already present — a built-in with a key (or a pending add), or a preset
/// whose name matches an existing custom provider — so picking it is a no-op:
/// the row renders disabled with an "Added" badge.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogEntry {
    pub label: &'static str,
    pub action: CatalogAction,
    pub configured: bool,
}

/// Curated custom-endpoint presets; `base_url` includes the `/v1/` segment the
/// discovery probe appends `models` onto. Editable, never locked. The Ollama
/// entry only resolves with the dev SSRF-bypass env; the hosted https guard
/// rejects it.
const PRESETS: &[(&str, &str)] = &[
    ("OpenCode Go", "https://opencode.ai/zen/go/v1/"),
    ("OpenCode Zen", "https://opencode.ai/zen/v1/"),
    ("OpenRouter", "https://openrouter.ai/api/v1/"),
    ("Ollama (local)", "http://localhost:11434/v1/"),
];

/// Full add-provider catalog in display order: the 8 built-ins, then the
/// curated presets, then the manual custom-endpoint option. `configured`
/// contains built-in ids that already have a key or a pending add;
/// `custom_names` holds existing custom-provider display names, which mark
/// name-matching presets as already added (case-insensitive).
pub fn catalog(
    configured: &[&str],
    custom_names: &[&str],
    oauth: &[(&'static str, bool)],
) -> Vec<CatalogEntry> {
    let mut out = Vec::with_capacity(PROVIDERS.len() + PRESETS.len() + 1);
    for p in PROVIDERS {
        out.push(CatalogEntry {
            label: p.label,
            action: CatalogAction::Builtin { id: p.id },
            configured: configured.contains(&p.id),
        });
    }
    for (name, url) in PRESETS {
        out.push(CatalogEntry {
            label: name,
            action: CatalogAction::Preset {
                name,
                base_url: url,
            },
            configured: custom_names.iter().any(|c| c.eq_ignore_ascii_case(name)),
        });
    }
    // Subscription sign-ins, when the runtime exposes them at all.
    for (label, connected) in oauth {
        out.push(CatalogEntry {
            label,
            action: CatalogAction::OAuth,
            configured: *connected,
        });
    }
    out.push(CatalogEntry {
        label: "Custom endpoint",
        action: CatalogAction::Custom,
        configured: false,
    });
    out
}

/// Case-insensitive label filter over the catalog; empty query keeps all.
pub fn search_catalog(
    query: &str,
    configured: &[&str],
    custom_names: &[&str],
    oauth: &[(&'static str, bool)],
) -> Vec<CatalogEntry> {
    let q = query.trim().to_lowercase();
    catalog(configured, custom_names, oauth)
        .into_iter()
        .filter(|e| q.is_empty() || e.label.to_lowercase().contains(&q))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_builtins_presets_and_custom() {
        let c = catalog(&[], &[], &[]);
        let builtins = c
            .iter()
            .filter(|e| matches!(e.action, CatalogAction::Builtin { .. }))
            .count();
        let presets = c
            .iter()
            .filter(|e| matches!(e.action, CatalogAction::Preset { .. }))
            .count();
        let custom = c
            .iter()
            .filter(|e| e.action == CatalogAction::Custom)
            .count();
        assert_eq!(builtins, 8);
        assert_eq!(presets, 4);
        assert_eq!(custom, 1);
    }

    #[test]
    fn presets_carry_a_label_and_editable_base_url() {
        for e in catalog(&[], &[], &[]) {
            if let CatalogAction::Preset { name, base_url } = e.action {
                assert!(!name.is_empty());
                assert!(base_url.ends_with("/v1/"));
            }
        }
    }

    #[test]
    fn builtin_entries_map_to_a_real_provider() {
        for e in catalog(&[], &[], &[]) {
            if let CatalogAction::Builtin { id } = e.action {
                assert!(PROVIDERS.iter().any(|p| p.id == id));
            }
        }
    }

    #[test]
    fn opencode_presets_use_parallel_zen_urls() {
        let c = catalog(&[], &[], &[]);
        let go = c.iter().find(|e| e.label == "OpenCode Go").unwrap();
        let zen = c.iter().find(|e| e.label == "OpenCode Zen").unwrap();
        assert_eq!(
            go.action,
            CatalogAction::Preset {
                name: "OpenCode Go",
                base_url: "https://opencode.ai/zen/go/v1/",
            }
        );
        assert_eq!(
            zen.action,
            CatalogAction::Preset {
                name: "OpenCode Zen",
                base_url: "https://opencode.ai/zen/v1/",
            }
        );
    }

    #[test]
    fn presets_include_openrouter_and_ollama() {
        let c = catalog(&[], &[], &[]);
        assert!(c.iter().any(|e| e.label == "OpenRouter"));
        assert!(c.iter().any(|e| e.label == "Ollama (local)"));
    }

    /// The hosted build 404s the sign-in routes, so it must not advertise a
    /// per-user subscription login at all.
    #[test]
    fn oauth_entries_appear_only_when_offered() {
        assert!(!catalog(&[], &[], &[])
            .iter()
            .any(|e| e.action == CatalogAction::OAuth));
        let c = catalog(&[], &[], &[("Codex", false)]);
        let codex = c.iter().find(|e| e.label == "Codex").unwrap();
        assert_eq!(codex.action, CatalogAction::OAuth);
        assert!(!codex.configured, "not signed in — pickable");
    }

    /// Already signed in: the row greys out with "Added" like any configured
    /// provider, since it is now in the list instead.
    #[test]
    fn a_connected_oauth_entry_reads_as_configured() {
        let c = catalog(&[], &[], &[("Codex", true)]);
        assert!(c.iter().find(|e| e.label == "Codex").unwrap().configured);
    }

    #[test]
    fn search_matches_builtin_names() {
        let hits = search_catalog("anthropic", &[], &[], &[]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].action, CatalogAction::Builtin { id: "anthropic" });
    }

    #[test]
    fn search_matches_preset_labels() {
        let hits = search_catalog("opencode", &[], &[], &[]);
        assert_eq!(hits.len(), 2);
        assert!(hits
            .iter()
            .all(|e| matches!(e.action, CatalogAction::Preset { .. })));
    }

    #[test]
    fn search_is_case_insensitive() {
        assert_eq!(search_catalog("GROQ", &[], &[], &[]).len(), 1);
    }

    #[test]
    fn empty_query_returns_full_catalog() {
        assert_eq!(
            search_catalog("  ", &[], &[], &[]).len(),
            catalog(&[], &[], &[]).len()
        );
    }

    #[test]
    fn no_match_returns_empty() {
        assert!(search_catalog("nonexistent-provider", &[], &[], &[]).is_empty());
    }

    #[test]
    fn configured_builtins_are_marked() {
        let c = catalog(&["anthropic", "openai"], &[], &[]);
        let anthropic = c
            .iter()
            .find(|e| e.action == CatalogAction::Builtin { id: "anthropic" })
            .unwrap();
        let groq = c
            .iter()
            .find(|e| e.action == CatalogAction::Builtin { id: "groq" })
            .unwrap();
        assert!(anthropic.configured);
        assert!(!groq.configured);
    }

    #[test]
    fn preset_matching_a_custom_name_is_marked_added() {
        let c = catalog(&[], &["opencode go"], &[]);
        let go = c.iter().find(|e| e.label == "OpenCode Go").unwrap();
        let zen = c.iter().find(|e| e.label == "OpenCode Zen").unwrap();
        assert!(go.configured);
        assert!(!zen.configured);
    }

    #[test]
    fn custom_endpoint_never_marked_configured() {
        let c = catalog(&["anthropic"], &["Custom endpoint", "OpenRouter"], &[]);
        let custom = c
            .iter()
            .find(|e| e.action == CatalogAction::Custom)
            .unwrap();
        assert!(!custom.configured);
    }

    #[test]
    fn search_can_match_builtin_and_preset_together() {
        // "o" hits several built-ins and every preset in one merged result.
        let hits = search_catalog("o", &[], &[], &[]);
        assert!(hits
            .iter()
            .any(|e| matches!(e.action, CatalogAction::Builtin { .. })));
        assert!(hits
            .iter()
            .any(|e| matches!(e.action, CatalogAction::Preset { .. })));
    }

    #[test]
    fn tags_read_as_one_axis() {
        assert_eq!(CatalogAction::Builtin { id: "openai" }.tag(), "built-in");
        assert_eq!(
            CatalogAction::Preset {
                name: "x",
                base_url: "https://x/v1/"
            }
            .tag(),
            "preset"
        );
        assert_eq!(CatalogAction::Custom.tag(), "custom");
    }

    #[test]
    fn non_https_preset_tags_as_local_dev() {
        let c = catalog(&[], &[], &[]);
        let ollama = c.iter().find(|e| e.label == "Ollama (local)").unwrap();
        assert_eq!(ollama.action.tag(), "local dev");
        // Hosted https presets keep the plain preset tag.
        let zen = c.iter().find(|e| e.label == "OpenCode Zen").unwrap();
        assert_eq!(zen.action.tag(), "preset");
    }
}

#[cfg(test)]
mod claude_catalog_tests {
    use super::*;
    #[test]
    fn claude_and_codex_oauth_entries_remain_distinct_and_opt_in() {
        let entries = catalog(
            &[],
            &[],
            &[("Codex", true), ("Claude", false)],
        );
        let codex = entries.iter().find(|e| e.label == "Codex").unwrap();
        let claude = entries
            .iter()
            .find(|e| e.label == "Claude")
            .unwrap();
        assert!(codex.configured);
        assert!(!claude.configured);
        assert_eq!(claude.action, CatalogAction::OAuth);
        assert!(!catalog(&[], &[], &[])
            .iter()
            .any(|e| e.label.contains("Claude")));
    }
}
