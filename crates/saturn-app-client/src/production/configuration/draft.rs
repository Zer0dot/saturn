use super::lifecycle::{changed_override, Override};

// Mirrors the existing runtime is_valid_reasoning_effort vocabulary.
pub const REASONING_EFFORTS: [&str; 6] = ["off", "low", "medium", "high", "xhigh", "max"];

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct AgentValues {
    pub name: String,
    pub instructions: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub scout_model: Option<String>,
    pub scout_effort: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavePart {
    Configuration,
    Instructions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentPatch {
    pub name: Option<String>,
    pub instructions: Option<String>,
    pub model: Override<String>,
    pub effort: Override<String>,
    pub scout_model: Override<String>,
    pub scout_effort: Override<String>,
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
            || field(&self.effort, &baseline.effort, &current.effort)
            || field(
                &self.scout_model,
                &baseline.scout_model,
                &current.scout_model,
            )
            || field(
                &self.scout_effort,
                &baseline.scout_effort,
                &current.scout_effort,
            )
    }
}

impl AgentValues {
    pub fn patch(&self, baseline: &Self, hydrated: bool, part: SavePart) -> Option<AgentPatch> {
        if !hydrated {
            return None;
        }
        let config = part == SavePart::Configuration;
        let changed = if config {
            if self.name.trim().is_empty() {
                return None;
            }
            self.name != baseline.name
                || self.model != baseline.model
                || self.effort != baseline.effort
                || self.scout_model != baseline.scout_model
                || self.scout_effort != baseline.scout_effort
        } else {
            self.instructions != baseline.instructions
        };
        if !changed {
            return None;
        }
        Some(AgentPatch {
            name: (config && self.name != baseline.name).then(|| self.name.clone()),
            instructions: (!config && self.instructions != baseline.instructions)
                .then(|| self.instructions.clone()),
            model: changed_override(config, &baseline.model, &self.model),
            effort: changed_override(config, &baseline.effort, &self.effort),
            scout_model: changed_override(config, &baseline.scout_model, &self.scout_model),
            scout_effort: changed_override(config, &baseline.scout_effort, &self.scout_effort),
        })
    }

    pub fn reconcile(&mut self, old: &Self, canonical: &Self, part: SavePart) {
        if part == SavePart::Configuration || self.name == old.name {
            self.name = canonical.name.clone();
        }
        if part == SavePart::Instructions || self.instructions == old.instructions {
            self.instructions = canonical.instructions.clone();
        }
        if part == SavePart::Configuration || self.model == old.model {
            self.model = canonical.model.clone();
        }
        if part == SavePart::Configuration || self.effort == old.effort {
            self.effort = canonical.effort.clone();
        }
        if part == SavePart::Configuration || self.scout_model == old.scout_model {
            self.scout_model = canonical.scout_model.clone();
        }
        if part == SavePart::Configuration || self.scout_effort == old.scout_effort {
            self.scout_effort = canonical.scout_effort.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn saved() -> AgentValues {
        AgentValues {
            name: "Atlas".into(),
            instructions: "Original".into(),
            model: Some("powerful".into()),
            effort: Some("high".into()),
            scout_model: Some("cheap".into()),
            scout_effort: None,
        }
    }
    #[test]
    fn extended_agent_and_scout_efforts_survive_sparse_save_and_canonical_reload() {
        assert!(REASONING_EFFORTS.contains(&"xhigh"));
        assert!(REASONING_EFFORTS.contains(&"max"));
        let baseline = AgentValues {
            effort: Some("xhigh".into()),
            scout_effort: Some("max".into()),
            ..saved()
        };
        let mut draft = baseline.clone();
        draft.name = "Renamed".into();
        let rename = draft
            .patch(&baseline, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(rename.effort, Override::Omit);
        assert_eq!(rename.scout_effort, Override::Omit);
        let canonical = AgentValues {
            name: "Canonical rename".into(),
            ..baseline.clone()
        };
        draft.reconcile(&baseline, &canonical, SavePart::Configuration);
        assert_eq!(draft.effort.as_deref(), Some("xhigh"));
        assert_eq!(draft.scout_effort.as_deref(), Some("max"));
        let mut change = canonical.clone();
        change.effort = Some("max".into());
        let agent = change
            .patch(&canonical, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(agent.effort, Override::Set("max".into()));
        assert_eq!(agent.scout_effort, Override::Omit);
        change = canonical.clone();
        change.scout_effort = Some("xhigh".into());
        let scout = change
            .patch(&canonical, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(scout.scout_effort, Override::Set("xhigh".into()));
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
        assert_eq!(patch.scout_model, Override::Omit);
        assert_eq!(patch.scout_effort, Override::Omit);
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
