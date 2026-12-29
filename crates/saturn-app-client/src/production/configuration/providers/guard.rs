use super::super::sections::SectionTarget;
use saturn_app_client::surfaces::settings::providers::FormStatus;
use std::collections::BTreeMap;

#[derive(Clone, Default, Debug)]
pub struct TargetState {
    pub dirty: bool,
    pub pending: bool,
    pub unknown: bool,
    pub error: Option<String>,
    pub note: Option<String>,
    generation: u64,
}
#[derive(Clone, Default, Debug)]
pub struct Guards {
    next: u64,
    pub targets: BTreeMap<String, TargetState>,
}
impl Guards {
    pub fn edit(&mut self, id: &str, dirty: bool) -> bool {
        if self.busy() {
            return false;
        }
        let target = self.targets.entry(id.into()).or_default();
        target.dirty = dirty;
        target.error = None;
        target.note = None;
        true
    }
    pub fn busy(&self) -> bool {
        self.targets.values().any(|target| target.pending)
    }
    pub fn status(&self, id: &str, loading: bool) -> FormStatus {
        let target = self.targets.get(id).cloned().unwrap_or_default();
        FormStatus {
            pending: self.busy() || loading,
            dirty: target.dirty,
            error: target.error,
            note: target.note,
        }
    }
    pub fn section_targets(&self, label: fn(&str) -> String) -> Vec<SectionTarget> {
        self.targets
            .iter()
            .map(|(id, target)| SectionTarget {
                id: id.clone(),
                label: label(id),
                dirty: target.dirty,
                pending: target.pending,
                needs_guard: target.unknown,
                error: target.error.clone(),
            })
            .collect()
    }
    pub fn begin(&mut self, id: &str) -> Option<u64> {
        if self.busy() {
            return None;
        }
        self.next += 1;
        let target = self.targets.entry(id.into()).or_default();
        target.generation = self.next;
        target.pending = true;
        target.error = None;
        target.note = None;
        Some(self.next)
    }
    pub fn current(&self, id: &str, generation: u64) -> bool {
        self.targets
            .get(id)
            .is_some_and(|target| target.pending && target.generation == generation)
    }
    pub fn finish(&mut self, id: &str, generation: u64, result: Result<String, String>) -> bool {
        if !self.current(id, generation) {
            return false;
        }
        let target = self.targets.get_mut(id).unwrap();
        target.pending = false;
        match result {
            Ok(note) => {
                target.dirty = false;
                target.unknown = false;
                target.note = Some(note);
            }
            Err(error) => {
                target.unknown = true;
                target.error = Some(error);
            }
        }
        true
    }
    /// Records an outcome no request reports; one in flight reports its own.
    pub fn report(&mut self, id: &str, result: Result<String, String>) {
        let target = self.targets.entry(id.into()).or_default();
        if target.pending {
            return;
        }
        *target = TargetState {
            note: result.as_ref().ok().cloned(),
            error: result.err(),
            ..Default::default()
        };
    }
    pub fn discard(&mut self, id: &str) -> bool {
        if self.targets.get(id).is_none_or(|target| target.pending) {
            return false;
        }
        self.targets.remove(id);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_blocks_discard_and_parallel_dispatch_but_not_sibling_state() {
        let mut guards = Guards::default();
        guards.edit("context:a", true);
        guards.edit("provider:b", true);
        let ticket = guards.begin("context:a").unwrap();
        assert!(!guards.discard("context:a"));
        assert!(guards.begin("provider:b").is_none());
        assert!(guards.targets["provider:b"].dirty);
        assert!(guards.finish("context:a", ticket, Ok("Saved".into())));
        assert!(guards.targets["provider:b"].dirty);
    }
    #[test]
    fn failed_clean_immediate_write_is_guarded_and_stale_completion_ignored() {
        let mut guards = Guards::default();
        let first = guards.begin("tier:cheap").unwrap();
        guards.finish("tier:cheap", first, Err("Unknown outcome".into()));
        assert!(guards.targets["tier:cheap"].unknown);
        let second = guards.begin("tier:cheap").unwrap();
        assert!(!guards.finish("tier:cheap", first, Ok("Saved".into())));
        assert!(guards.current("tier:cheap", second));
    }
    #[test]
    fn discarding_named_sibling_does_not_hide_pending_target() {
        let mut guards = Guards::default();
        guards.edit("provider:one", true);
        guards.begin("github:pat");
        assert!(guards.discard("provider:one"));
        assert!(guards.busy());
        assert!(!guards.discard("missing"));
    }
}
