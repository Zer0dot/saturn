//! First-run tutorial state; only `completed` is persisted.

use serde::{Deserialize, Serialize};

use crate::helpers::storage;

const TUTORIAL_KEY: &str = "saturn_viz_tutorial_v2";

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TutorialState {
    pub step_index: usize,
    /// Live this session; also stops auto-launch from re-firing.
    pub launched: bool,
    /// Once true, the tutorial never auto-launches again.
    pub completed: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Persisted {
    completed: bool,
}

impl TutorialState {
    pub fn load() -> Self {
        let p: Persisted = storage::get_json(TUTORIAL_KEY).unwrap_or_default();
        Self {
            completed: p.completed,
            ..Self::default()
        }
    }

    fn persist(&self) {
        storage::set_json(
            TUTORIAL_KEY,
            &Persisted {
                completed: self.completed,
            },
        );
    }

    pub fn launch(&mut self) {
        self.step_index = 0;
        self.launched = true;
    }

    pub fn next(&mut self) {
        self.step_index += 1;
    }

    /// Done / Skip / Esc: persists the gate so it won't reopen.
    pub fn complete(&mut self) {
        self.completed = true;
        self.launched = false;
        self.persist();
    }

    /// Dev: re-run from step 0, clearing the persisted gate.
    pub fn replay(&mut self) {
        self.completed = false;
        self.step_index = 0;
        self.launched = true;
        self.persist();
    }

    /// Dev: jump to a step; the caller clamps it.
    pub fn go_to(&mut self, idx: usize) {
        self.step_index = idx;
    }
}
