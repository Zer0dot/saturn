use super::lifecycle::{changed_override, Override};
use saturn_app_client::surfaces::loadout::{Scout, ScoutConfig, Scouts};

pub const REASONING_EFFORTS: [&str; 6] =
    saturn_app_client::surfaces::settings::providers::ladder::effort_ids();

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct AgentValues {
    pub name: String,
    pub instructions: String,
    pub model: Option<String>,
    pub model_tier: Option<String>,
    pub effort: Option<String>,
    pub scouts: Scouts<ScoutConfig<Option<String>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavePart {
    Name,
    Configuration,
    Model,
    Instructions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentPatch {
    pub name: Option<String>,
    pub instructions: Option<String>,
    pub model: Override<String>,
    pub model_tier: Override<String>,
    pub effort: Override<String>,
    pub scouts: Scouts<ScoutConfig<Override<String>>>,
}

impl AgentPatch {
    pub fn canonical_title_available(&self, title: &Option<String>) -> bool {
        self.name.is_none() || title.is_some()
    }

    pub fn conflicts(&self, baseline: &AgentValues, current: &AgentValues) -> bool {
        fn scalar<T: PartialEq>(desired: &Option<T>, old: &T, current: &T) -> bool {
            desired
                .as_ref()
                .is_some_and(|desired| current != old && current != desired)
        }
        fn field<T: PartialEq>(
            desired: &Override<T>,
            old: &Option<T>,
            current: &Option<T>,
        ) -> bool {
            match desired {
                Override::Omit => false,
                Override::Clear => current != old && current.is_some(),
                Override::Set(desired) => current != old && current.as_ref() != Some(desired),
            }
        }
        scalar(&self.name, &baseline.name, &current.name)
            || scalar(
                &self.instructions,
                &baseline.instructions,
                &current.instructions,
            )
            || field(&self.model, &baseline.model, &current.model)
            || field(&self.model_tier, &baseline.model_tier, &current.model_tier)
            || field(&self.effort, &baseline.effort, &current.effort)
            || Scout::ALL.into_iter().any(|kind| {
                let patch = &self.scouts[kind];
                let old = &baseline.scouts[kind];
                let new = &current.scouts[kind];
                field(&patch.model, &old.model, &new.model)
                    || field(&patch.effort, &old.effort, &new.effort)
            })
    }
}

impl AgentValues {
    pub fn patch(&self, baseline: &Self, hydrated: bool, part: SavePart) -> Option<AgentPatch> {
        if !hydrated {
            return None;
        }
        let config = part == SavePart::Configuration;
        let model = matches!(part, SavePart::Configuration | SavePart::Model);
        let name = matches!(part, SavePart::Name | SavePart::Configuration);
        let instructions = part == SavePart::Instructions;
        if name && self.name.trim().is_empty() {
            return None;
        }
        let changed = name && self.name != baseline.name
            || instructions && self.instructions != baseline.instructions
            || model
                && (self.model != baseline.model
                    || self.model_tier != baseline.model_tier
                    || self.effort != baseline.effort)
            || config && self.scouts != baseline.scouts;
        if !changed {
            return None;
        }
        // Model and tier form one identity: send both when either changes.
        let binding_changed =
            model && (self.model != baseline.model || self.model_tier != baseline.model_tier);
        fn binding_patch(changed: bool, value: &Option<String>) -> Override<String> {
            if !changed {
                Override::Omit
            } else {
                value.clone().map(Override::Set).unwrap_or(Override::Clear)
            }
        }
        Some(AgentPatch {
            name: (name && self.name != baseline.name).then(|| self.name.clone()),
            instructions: (instructions && self.instructions != baseline.instructions)
                .then(|| self.instructions.clone()),
            model: binding_patch(binding_changed, &self.model),
            model_tier: binding_patch(binding_changed, &self.model_tier),
            effort: changed_override(model, &baseline.effort, &self.effort),
            scouts: Scouts::from_fn(|kind| {
                let old = &baseline.scouts[kind];
                let new = &self.scouts[kind];
                ScoutConfig {
                    model: changed_override(config, &old.model, &new.model),
                    effort: changed_override(config, &old.effort, &new.effort),
                }
            }),
        })
    }

    /// Refresh a peer's canonical configuration without replacing a local draft.
    /// Returns whether changed canonical data conflicts with that retained draft.
    pub fn observe_remote(&mut self, baseline: &mut Self, canonical: Self) -> bool {
        if self == baseline {
            *baseline = canonical.clone();
            *self = canonical;
            false
        } else if *baseline != canonical {
            *baseline = canonical;
            true
        } else {
            false
        }
    }

    pub fn pending_conflict(&self, old: &Self, canonical: &Self, committed: SavePart) -> bool {
        [SavePart::Configuration, SavePart::Instructions]
            .into_iter()
            .filter(|part| *part != committed)
            .filter_map(|part| self.patch(old, true, part))
            .any(|patch| patch.conflicts(old, canonical))
    }

    pub fn reconcile(&mut self, old: &Self, canonical: &Self, part: SavePart) {
        if matches!(part, SavePart::Name | SavePart::Configuration) || self.name == old.name {
            self.name = canonical.name.clone();
        }
        if part == SavePart::Instructions || self.instructions == old.instructions {
            self.instructions = canonical.instructions.clone();
        }
        if part == SavePart::Configuration
            || (self.model == old.model && self.model_tier == old.model_tier)
        {
            self.model = canonical.model.clone();
            self.model_tier = canonical.model_tier.clone();
        }
        if part == SavePart::Configuration || self.effort == old.effort {
            self.effort = canonical.effort.clone();
        }
        for kind in Scout::ALL {
            let draft = &mut self.scouts[kind];
            let previous = &old.scouts[kind];
            let fresh = &canonical.scouts[kind];
            if part == SavePart::Configuration || draft.model == previous.model {
                draft.model.clone_from(&fresh.model);
            }
            if part == SavePart::Configuration || draft.effort == previous.effort {
                draft.effort.clone_from(&fresh.effort);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_tier_changes_are_atomic_and_distinct_from_colliding_direct_pins() {
        let baseline = AgentValues {
            name: "Atlas".into(),
            model: Some("cheap".into()),
            ..Default::default()
        };
        let tier = AgentValues {
            model: None,
            model_tier: Some("cheap".into()),
            ..baseline.clone()
        };
        let patch = tier
            .patch(&baseline, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(patch.model, Override::Clear);
        assert_eq!(patch.model_tier, Override::Set("cheap".into()));
        let other_tier = AgentValues {
            model_tier: Some("normal".into()),
            ..tier.clone()
        };
        let patch = other_tier
            .patch(&tier, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(patch.model, Override::Clear);
        assert_eq!(patch.model_tier, Override::Set("normal".into()));
        let peer_pin = AgentValues {
            model: Some("peer".into()),
            model_tier: None,
            ..tier.clone()
        };
        assert!(patch.conflicts(&tier, &peer_pin));
        let mut draft = tier.clone();
        draft.instructions = "Unsaved instructions".into();
        draft.reconcile(&tier, &peer_pin, SavePart::Name);
        assert_eq!(draft.model, peer_pin.model);
        assert_eq!(draft.model_tier, None);
        assert_eq!(draft.instructions, "Unsaved instructions");
    }

    fn saved() -> AgentValues {
        AgentValues {
            name: "Atlas".into(),
            instructions: "Original".into(),
            model: Some("powerful".into()),
            model_tier: None,
            effort: Some("high".into()),
            scouts: Scouts {
                skill: ScoutConfig {
                    model: Some("cheap".into()),
                    effort: None,
                },
                ..Default::default()
            },
        }
    }
    #[test]
    fn remote_clean_refreshes_but_dirty_content_is_retained_with_conflict() {
        let mut baseline = saved();
        let mut draft = baseline.clone();
        let remote = AgentValues {
            name: "Peer title".into(),
            instructions: "Peer prompt".into(),
            ..baseline.clone()
        };
        assert!(!draft.observe_remote(&mut baseline, remote.clone()));
        assert_eq!(draft, remote);
        draft.instructions = "My unsaved prompt".into();
        let held = draft.clone();
        assert!(!draft.observe_remote(&mut baseline, remote.clone()));
        let newer = AgentValues {
            model: Some("peer-model".into()),
            ..remote
        };
        assert!(draft.observe_remote(&mut baseline, newer.clone()));
        assert_eq!(draft, held);
        assert_eq!(baseline, newer);
    }

    #[test]
    fn sparse_save_cannot_silently_rebase_another_draft_over_a_peer_edit() {
        let baseline = saved();
        let draft = AgentValues {
            name: "My name".into(),
            instructions: "My prompt".into(),
            ..baseline.clone()
        };
        let canonical = AgentValues {
            name: draft.name.clone(),
            instructions: "Peer prompt".into(),
            ..baseline.clone()
        };
        assert!(draft.pending_conflict(&baseline, &canonical, SavePart::Name));
        let own_only = AgentValues {
            name: draft.name.clone(),
            ..baseline.clone()
        };
        assert!(!draft.pending_conflict(&baseline, &own_only, SavePart::Name));
        assert!(!draft.pending_conflict(&baseline, &canonical, SavePart::Instructions));
    }

    #[test]
    fn name_commit_does_not_apply_other_local_configuration_or_prompt_drafts() {
        let baseline = saved();
        let mut draft = AgentValues {
            name: "Renamed".into(),
            instructions: "Uncommitted instructions".into(),
            model: Some("new-model".into()),
            model_tier: None,
            effort: Some("high".into()),
            scouts: Scouts {
                skill: ScoutConfig {
                    model: Some("scout-model".into()),
                    effort: Some("low".into()),
                },
                ..Default::default()
            },
        };
        let patch = draft.patch(&baseline, true, SavePart::Name).unwrap();
        assert_eq!(patch.name.as_deref(), Some("Renamed"));
        assert_eq!(patch.instructions, None);
        for value in [
            &patch.model,
            &patch.effort,
            &patch.scouts.skill.model,
            &patch.scouts.skill.effort,
        ] {
            assert_eq!(value, &Override::Omit);
        }
        let canonical = AgentValues {
            name: "Renamed".into(),
            ..baseline.clone()
        };
        draft.reconcile(&baseline, &canonical, SavePart::Name);
        assert_eq!(draft.name, canonical.name);
        assert_eq!(draft.instructions, "Uncommitted instructions");
        assert_eq!(draft.model.as_deref(), Some("new-model"));
        assert_eq!(draft.effort.as_deref(), Some("high"));
        assert_eq!(draft.scouts.skill.model.as_deref(), Some("scout-model"));
        assert_eq!(draft.scouts.skill.effort.as_deref(), Some("low"));
        assert!(draft.patch(&canonical, true, SavePart::Name).is_none());
        assert!(draft
            .patch(&canonical, true, SavePart::Configuration)
            .is_some());
        assert!(draft
            .patch(&canonical, true, SavePart::Instructions)
            .is_some());
    }

    #[test]
    fn name_commit_requires_hydration_a_nonblank_changed_name() {
        let baseline = saved();
        assert!(baseline.patch(&baseline, true, SavePart::Name).is_none());
        let mut draft = baseline.clone();
        draft.name = "Renamed".into();
        assert!(draft.patch(&baseline, false, SavePart::Name).is_none());
        draft.name = "  ".into();
        assert!(draft.patch(&baseline, true, SavePart::Name).is_none());
    }

    #[test]
    fn extended_agent_and_scout_efforts_survive_sparse_save_and_canonical_reload() {
        assert!(REASONING_EFFORTS.contains(&"xhigh"));
        assert!(REASONING_EFFORTS.contains(&"max"));
        let mut baseline = saved();
        baseline.effort = Some("xhigh".into());
        baseline.scouts.skill.effort = Some("max".into());
        let mut draft = baseline.clone();
        draft.name = "Renamed".into();
        let rename = draft
            .patch(&baseline, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(rename.effort, Override::Omit);
        assert_eq!(rename.scouts.skill.effort, Override::Omit);
        let canonical = AgentValues {
            name: "Canonical rename".into(),
            ..baseline.clone()
        };
        draft.reconcile(&baseline, &canonical, SavePart::Configuration);
        assert_eq!(draft.effort.as_deref(), Some("xhigh"));
        assert_eq!(draft.scouts.skill.effort.as_deref(), Some("max"));
        let mut change = canonical.clone();
        change.effort = Some("max".into());
        let agent = change
            .patch(&canonical, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(agent.effort, Override::Set("max".into()));
        assert_eq!(agent.scouts.skill.effort, Override::Omit);
        change = canonical.clone();
        change.scouts.skill.effort = Some("xhigh".into());
        let scout = change
            .patch(&canonical, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(scout.scouts.skill.effort, Override::Set("xhigh".into()));
        assert_eq!(scout.effort, Override::Omit);
    }

    #[test]
    fn rename_requires_observed_canonical_title_never_request_echo() {
        let baseline = saved();
        let mut draft = baseline.clone();
        draft.name = "requested title".into();
        let rename = draft
            .patch(&baseline, true, SavePart::Configuration)
            .unwrap();
        assert!(!rename.canonical_title_available(&None));
        assert!(rename.canonical_title_available(&Some("canonical title".into())));
        draft.instructions = "new instructions".into();
        let instructions = draft
            .patch(&baseline, true, SavePart::Instructions)
            .unwrap();
        assert!(instructions.canonical_title_available(&None));
    }

    #[test]
    fn rename_omits_every_untouched_override() {
        let original = saved();
        let mut draft = original.clone();
        draft.name = "Atlas two".into();
        let patch = draft
            .patch(&original, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(patch.name.as_deref(), Some("Atlas two"));
        assert_eq!(patch.instructions, None);
        assert_eq!(patch.model, Override::Omit);
        assert_eq!(patch.effort, Override::Omit);
        assert_eq!(patch.scouts.skill.model, Override::Omit);
        assert_eq!(patch.scouts.skill.effort, Override::Omit);
    }
    #[test]
    fn unhydrated_edits_never_form_a_put() {
        let draft = AgentValues {
            name: "new".into(),
            ..Default::default()
        };
        assert!(draft
            .patch(&saved(), false, SavePart::Configuration)
            .is_none());
    }
    #[test]
    fn explicit_inherit_clears_only_requested_field() {
        let original = saved();
        let mut draft = original.clone();
        draft.effort = None;
        let patch = draft
            .patch(&original, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(patch.effort, Override::Clear);
        assert_eq!(patch.model, Override::Omit);
    }
    #[test]
    fn instructions_apply_does_not_silently_commit_rename() {
        let original = saved();
        let mut draft = original.clone();
        draft.name = "unapplied".into();
        draft.instructions = "updated".into();
        let patch = draft
            .patch(&original, true, SavePart::Instructions)
            .unwrap();
        assert_eq!(patch.name, None);
        assert_eq!(patch.model, Override::Omit);
        assert_eq!(patch.instructions.as_deref(), Some("updated"));
        let mut canonical = original.clone();
        canonical.instructions = "canonical update".into();
        draft.reconcile(&original, &canonical, SavePart::Instructions);
        assert_eq!(draft.name, "unapplied");
        assert_eq!(draft.instructions, "canonical update");
    }
    #[test]
    fn canonical_refresh_updates_untouched_remote_fields_but_keeps_other_draft() {
        let original = saved();
        let mut draft = original.clone();
        draft.name = "renamed".into();
        draft.instructions = "still drafting".into();
        let mut canonical = original.clone();
        canonical.name = "canonical rename".into();
        canonical.model = None;
        draft.reconcile(&original, &canonical, SavePart::Configuration);
        assert_eq!(draft.name, "canonical rename");
        assert_eq!(draft.model, None);
        assert_eq!(draft.instructions, "still drafting");
    }
    #[test]
    fn empty_or_unchanged_part_never_sends_empty_put() {
        let original = saved();
        let mut draft = original.clone();
        draft.instructions = "draft".into();
        assert!(draft
            .patch(&original, true, SavePart::Configuration)
            .is_none());
        draft.name.clear();
        assert!(draft
            .patch(&original, true, SavePart::Configuration)
            .is_none());
    }
    #[test]
    fn preflight_ignores_unmodified_fields_but_rejects_changed_field_conflicts() {
        let original = saved();
        let mut draft = original.clone();
        draft.name = "rename".into();
        let patch = draft
            .patch(&original, true, SavePart::Configuration)
            .unwrap();
        let mut current = original.clone();
        current.effort = None;
        assert!(!patch.conflicts(&original, &current));
        current.name = "remote rename".into();
        assert!(patch.conflicts(&original, &current));
        current.name = draft.name.clone();
        assert!(!patch.conflicts(&original, &current));
    }
    #[test]
    fn retry_after_unknown_write_outcome_accepts_already_persisted_draft() {
        let original = saved();
        let mut draft = original.clone();
        draft.model = None;
        let patch = draft
            .patch(&original, true, SavePart::Configuration)
            .unwrap();
        assert!(!patch.conflicts(&original, &draft));
    }
}
