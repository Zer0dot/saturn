use crate::production::contract::{CreateCommitted, CreateOptions, CreateTarget};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Draft {
    pub target: Option<CreateTarget>,
    pub title: String,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub revision: u64,
    pub open: bool,
}

fn sparse(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_string())
}

impl Draft {
    pub fn select(&mut self, target: CreateTarget) {
        if self.target.as_ref() == Some(&target) {
            return;
        }
        let revision = self.revision.wrapping_add(1);
        *self = Self {
            target: Some(target),
            revision,
            ..Default::default()
        };
    }
    pub fn options(&self, target: &CreateTarget) -> Option<CreateOptions> {
        (self.target.as_ref() == Some(target)).then(|| CreateOptions {
            title: sparse(&self.title),
            system_prompt: sparse(&self.prompt),
            model: self.model.clone(),
            model_tier: None,
            reasoning_effort: self.effort.clone(),
            revision: self.revision,
        })
    }
    pub fn guard_target(
        &self,
        valid: bool,
        pending: bool,
    ) -> super::super::sections::SectionTarget {
        super::super::sections::SectionTarget {
            id: "precreate".into(),
            label: "New agent overrides".into(),
            dirty: valid && self.dirty(),
            pending: valid && pending,
            ..Default::default()
        }
    }
    pub fn dirty(&self) -> bool {
        !self.title.is_empty()
            || !self.prompt.is_empty()
            || self.model.is_some()
            || self.effort.is_some()
    }
    pub fn valid(&self) -> bool {
        self.effort
            .as_deref()
            .is_none_or(|value| super::super::draft::REASONING_EFFORTS.contains(&value))
    }
    pub fn committed(&mut self, completion: &CreateCommitted) -> bool {
        if self.target.as_ref() != Some(&completion.target) || self.revision != completion.revision
        {
            return false;
        }
        let revision = self.revision.wrapping_add(1);
        *self = Self {
            revision,
            ..Default::default()
        };
        true
    }
    pub fn reset(&mut self) {
        let target = self.target.clone();
        let revision = self.revision.wrapping_add(1);
        let open = self.open;
        *self = Self {
            target,
            revision,
            open,
            ..Default::default()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn target(key: &str) -> CreateTarget {
        CreateTarget {
            user_id: "human".into(),
            epoch: 2,
            new_key: key.into(),
        }
    }
    #[test]
    fn untouched_fields_are_independently_sparse_and_blank_name_uses_creator_allocator() {
        let mut draft = Draft::default();
        draft.select(target("new"));
        let options = draft.options(&target("new")).unwrap();
        assert_eq!(options.title, None);
        assert_eq!(options.system_prompt, None);
        assert_eq!(options.model, None);
        assert_eq!(options.reasoning_effort, None);
        draft.model = Some("powerful".into());
        draft.prompt = "  ".into();
        draft.title = " ".into();
        let options = draft.options(&target("new")).unwrap();
        assert_eq!(options.title, None);
        assert_eq!(options.system_prompt, None);
        assert_eq!(options.model, Some("powerful".into()));
        assert_eq!(options.reasoning_effort, None);
    }
    #[test]
    fn old_target_or_revision_cannot_resolve_or_clear_newer_draft() {
        let mut draft = Draft::default();
        draft.select(target("a"));
        draft.title = "Edited".into();
        draft.revision += 1;
        let first = draft.options(&target("a")).unwrap();
        draft.revision += 1;
        let stale = CreateCommitted {
            target: target("a"),
            revision: first.revision,
            agent_id: "agent".into(),
        };
        assert!(!draft.committed(&stale));
        assert_eq!(draft.title, "Edited");
        draft.select(target("b"));
        assert!(draft.options(&target("a")).is_none());
        assert!(!draft.committed(&stale));
        let committed = CreateCommitted {
            target: target("b"),
            revision: draft.revision,
            agent_id: "b".into(),
        };
        assert!(draft.committed(&committed));
        assert!(draft.target.is_none());
    }
    #[test]
    fn creation_completion_keeps_a_clean_stable_guard_target_for_reconciliation() {
        let mut draft = Draft::default();
        draft.select(target("a"));
        draft.title = "Configured".into();
        assert!(draft.guard_target(true, true).blocks_close());
        let completion = CreateCommitted {
            target: target("a"),
            revision: draft.revision,
            agent_id: "persisted".into(),
        };
        assert!(draft.committed(&completion));
        let target = draft.guard_target(false, false);
        assert_eq!(target.id, "precreate");
        assert!(!target.blocks_close());
    }
}
