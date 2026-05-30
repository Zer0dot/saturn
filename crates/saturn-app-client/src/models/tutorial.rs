//! First-run tutorial state. `completed` is the persisted gate (localStorage,
//! key `saturn_viz_tutorial_v2`); `step_index` + `launched` are runtime only.
//! The flow itself lives in `components/tutorial/`.

use serde::{Deserialize, Serialize};

use crate::helpers::storage;

const TUTORIAL_KEY: &str = "saturn_viz_tutorial_v2";

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TutorialState {
    /// Current step (0-based). Runtime only.
    pub step_index: usize,
    /// Whether the tutorial is live this session — gates the overlay render and
    /// prevents auto-launch from re-firing. Runtime only.
    pub launched: bool,
    /// Persisted gate. Once true, the tutorial never auto-launches again.
    pub completed: bool,
    /// The agent the tutorial spawned in step 2. Lets the advance conditions
    /// tell the orchestrator from its sub-agents. Runtime only.
    pub orchestrator_id: Option<String>,
}

/// Only the gate is persisted; step/launch start fresh each session.
#[derive(Serialize, Deserialize, Default)]
struct Persisted {
    completed: bool,
}

impl TutorialState {
    /// Load the persisted completion gate. step_index/launched start fresh.
    pub fn load() -> Self {
        let p: Persisted = storage::get_json(TUTORIAL_KEY).unwrap_or_default();
        Self {
            step_index: 0,
            launched: false,
            completed: p.completed,
            orchestrator_id: None,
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

    /// Begin the tutorial at step 0.
    pub fn launch(&mut self) {
        self.step_index = 0;
        self.launched = true;
        self.orchestrator_id = None;
    }

    /// Advance to the next step.
    pub fn next(&mut self) {
        self.step_index += 1;
    }

    /// Finish (Done / Skip / Esc) — persists the gate so it won't reopen.
    pub fn complete(&mut self) {
        self.completed = true;
        self.launched = false;
        self.persist();
    }

    /// Dev: reset and re-run from step 0, clearing the persisted gate.
    pub fn replay(&mut self) {
        self.completed = false;
        self.step_index = 0;
        self.launched = true;
        self.orchestrator_id = None;
        self.persist();
    }

    /// Dev: jump to a step (clamped by the caller) for walking the flow.
    pub fn go_to(&mut self, idx: usize) {
        self.step_index = idx;
    }
}
