//! Add-provider catalog: the searchable list behind "+ Add provider". Built-in
//! BYOK providers add a key-entry row; presets and the manual option open the
//! custom-provider create flow with fields prefilled.

use super::provider_models::PROVIDERS;

/// What selecting a catalog entry does.
#[derive(Debug, Clone, PartialEq)]
pub enum CatalogAction {
    /// A BYOK provider — reveal its inline key-entry row.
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
    /// One-axis kind tag. A non-https preset, which the hosted https guard
    /// rejects, reads "local dev" so its failed connection test is expected.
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

/// One catalog row; a `configured` row is already present and renders
/// disabled with an "Added" badge.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogEntry {
    pub label: &'static str,
    pub action: CatalogAction,
    pub configured: bool,
}

/// `base_url` keeps the `/v1/` segment the discovery probe appends `models` to.
/// Ollama only resolves with the dev SSRF-bypass env.
const PRESETS: &[(&str, &str)] = &[
    ("OpenCode Go", "https://opencode.ai/zen/go/v1/"),
    ("OpenCode Zen", "https://opencode.ai/zen/v1/"),
    ("OpenRouter", "https://openrouter.ai/api/v1/"),
    ("Ollama (local)", "http://localhost:11434/v1/"),
];

/// Built-ins, presets, offered sign-ins, then the manual option. `configured`
/// holds keyed or pending built-in ids; a preset is added when its name
/// matches one of `custom_names` (case-insensitive).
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

    fn find<'a>(catalog: &'a [CatalogEntry], label: &str) -> &'a CatalogEntry {
        catalog.iter().find(|e| e.label == label).unwrap()
    }

    fn is_builtin(entry: &CatalogEntry) -> bool {
        matches!(entry.action, CatalogAction::Builtin { .. })
    }

    fn is_preset(entry: &CatalogEntry) -> bool {
        matches!(entry.action, CatalogAction::Preset { .. })
    }

    #[test]
    fn catalog_lists_builtins_presets_and_custom() {
        let c = catalog(&[], &[], &[]);
        let count = |action: &CatalogAction| c.iter().filter(|e| e.action == *action).count();
        assert_eq!(c.iter().filter(|e| is_builtin(e)).count(), PROVIDERS.len());
        assert_eq!(c.iter().filter(|e| is_preset(e)).count(), 4);
        assert_eq!(count(&CatalogAction::Custom), 1);
        // The hosted build 404s the sign-in routes: no OAuth row unless offered.
        assert_eq!(count(&CatalogAction::OAuth), 0);
        for e in &c {
            match e.action {
                CatalogAction::Preset { name, base_url } => {
                    assert!(!name.is_empty());
                    assert!(base_url.ends_with("/v1/"));
                }
                CatalogAction::Builtin { id } => assert!(PROVIDERS.iter().any(|p| p.id == id)),
                _ => {}
            }
        }
        for (name, base_url) in [
            ("OpenCode Go", "https://opencode.ai/zen/go/v1/"),
            ("OpenCode Zen", "https://opencode.ai/zen/v1/"),
        ] {
            assert_eq!(
                find(&c, name).action,
                CatalogAction::Preset { name, base_url }
            );
        }
        for label in ["OpenRouter", "Ollama (local)"] {
            assert!(c.iter().any(|e| e.label == label), "{label}");
        }
    }

    #[test]
    fn oauth_entries_appear_when_offered_and_read_configured_once_connected() {
        for connected in [false, true] {
            let c = catalog(&[], &[], &[("Codex", connected)]);
            let codex = find(&c, "Codex");
            assert_eq!(codex.action, CatalogAction::OAuth);
            assert_eq!(codex.configured, connected);
        }
    }

    #[test]
    fn configured_builtins_and_name_matching_presets_are_marked() {
        let custom_names = ["opencode go", "Custom endpoint", "OpenRouter"];
        let c = catalog(&["anthropic", "openai"], &custom_names, &[]);
        for (label, configured) in [
            ("Anthropic", true),
            ("Groq", false),
            ("OpenCode Go", true),
            ("OpenCode Zen", false),
            ("OpenRouter", true),
            ("Custom endpoint", false),
        ] {
            assert_eq!(find(&c, label).configured, configured, "{label}");
        }
    }

    #[test]
    fn search_filters_labels_case_insensitively() {
        let search = |query| search_catalog(query, &[], &[], &[]);
        let anthropic = search("anthropic");
        assert_eq!(anthropic.len(), 1);
        assert_eq!(
            anthropic[0].action,
            CatalogAction::Builtin { id: "anthropic" }
        );
        let opencode = search("opencode");
        assert_eq!(opencode.len(), 2);
        assert!(opencode.iter().all(is_preset));
        assert_eq!(search("GROQ").len(), 1);
        assert_eq!(search("  ").len(), catalog(&[], &[], &[]).len());
        assert!(search("nonexistent-provider").is_empty());
        let mixed = search("o");
        assert!(mixed.iter().any(is_builtin) && mixed.iter().any(is_preset));
    }

    #[test]
    fn tags_read_as_one_axis() {
        let preset = |base_url| CatalogAction::Preset {
            name: "x",
            base_url,
        };
        for (action, tag) in [
            (CatalogAction::Builtin { id: "openai" }, "built-in"),
            (preset("https://x/v1/"), "preset"),
            (preset("http://localhost:11434/v1/"), "local dev"),
            (CatalogAction::Custom, "custom"),
            (CatalogAction::OAuth, "sign-in"),
        ] {
            assert_eq!(action.tag(), tag);
        }
        let c = catalog(&[], &[], &[]);
        assert_eq!(find(&c, "Ollama (local)").action.tag(), "local dev");
        assert_eq!(find(&c, "OpenCode Zen").action.tag(), "preset");
    }
}
