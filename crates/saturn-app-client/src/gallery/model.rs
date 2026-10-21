use saturn_app_client::ui::EditorState;

#[derive(Clone, Default, PartialEq)]
pub enum SaveResult {
    #[default]
    Success,
    Failure,
    Conflict,
}

#[derive(Clone, PartialEq)]
pub struct EditorFixture {
    pub baseline: String,
    pub draft: String,
    pub state: EditorState,
}

impl Default for EditorFixture {
    fn default() -> Self {
        let baseline = "Keep handoffs concise and report verified results.".to_string();
        Self {
            draft: baseline.clone(),
            baseline,
            state: EditorState::Ready,
        }
    }
}

impl EditorFixture {
    pub fn dirty(&self) -> bool {
        self.draft != self.baseline
    }

    pub fn edit(&mut self, text: String) {
        if !self.state.is_busy() {
            self.draft = text;
            if self.state != EditorState::Conflict {
                self.state = EditorState::Ready;
            }
        }
    }

    pub fn reset(&mut self) {
        if !self.state.is_busy() {
            self.draft.clone_from(&self.baseline);
            self.state = EditorState::Ready;
        }
    }

    pub fn begin_apply(&mut self) -> bool {
        if !self.dirty() || self.state.is_busy() || self.state == EditorState::Conflict {
            return false;
        }
        self.state = EditorState::Saving;
        true
    }

    pub fn settle(&mut self, result: SaveResult) {
        if !self.state.is_busy() {
            return;
        }
        match result {
            SaveResult::Success => {
                self.baseline.clone_from(&self.draft);
                self.state = EditorState::Saved;
            }
            SaveResult::Failure => {
                self.state = EditorState::Failed("Couldn't save. Draft kept.".into());
            }
            SaveResult::Conflict => {
                self.baseline = "Shared guidance changed on another device.".into();
                self.state = EditorState::Conflict;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_op_does_not_apply_and_editing_does_not_change_saved_value() {
        let mut model = EditorFixture::default();
        assert!(!model.begin_apply());
        let saved = model.baseline.clone();
        model.edit("New guidance".into());
        assert_eq!(model.baseline, saved);
        model.edit(saved);
        assert!(!model.dirty());
        assert!(!model.begin_apply());
    }

    #[test]
    fn success_commits_empty_draft_without_a_second_apply() {
        let mut model = EditorFixture::default();
        model.edit(String::new());
        assert!(model.begin_apply());
        assert!(!model.begin_apply());
        model.settle(SaveResult::Success);
        assert!(model.baseline.is_empty());
        assert!(!model.dirty());
        assert!(model.state == EditorState::Saved);
    }

    #[test]
    fn failed_save_keeps_draft_and_supports_retry() {
        let mut model = EditorFixture::default();
        let baseline = model.baseline.clone();
        model.edit("My draft".into());
        assert!(model.begin_apply());
        model.settle(SaveResult::Failure);
        assert_eq!(model.draft, "My draft");
        assert_eq!(model.baseline, baseline);
        assert!(model.dirty());
        assert!(model.begin_apply());
        model.settle(SaveResult::Success);
        assert_eq!(model.baseline, "My draft");
    }

    #[test]
    fn conflict_preserves_draft_and_reset_loads_changed_baseline() {
        let mut model = EditorFixture::default();
        model.edit("My draft".into());
        model.begin_apply();
        model.settle(SaveResult::Conflict);
        assert_eq!(model.draft, "My draft");
        assert_ne!(model.baseline, model.draft);
        assert!(!model.begin_apply());
        model.edit("Still my draft".into());
        assert!(model.state == EditorState::Conflict);
        model.reset();
        assert_eq!(model.draft, model.baseline);
        assert!(!model.dirty());
    }

    #[test]
    fn inflight_draft_is_locked_and_unsolicited_results_are_ignored() {
        let mut model = EditorFixture::default();
        model.edit("Submitted".into());
        model.begin_apply();
        model.edit("Changed".into());
        model.reset();
        assert_eq!(model.draft, "Submitted");
        model.settle(SaveResult::Success);
        model.settle(SaveResult::Conflict);
        assert_eq!(model.baseline, "Submitted");
    }
}
