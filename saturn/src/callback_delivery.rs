use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

static USER_ANSWERS: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Mutex::default);

pub(crate) struct UserAnswerGuard(String);

impl UserAnswerGuard {
    pub(crate) fn new(agent_id: &str) -> Self {
        *USER_ANSWERS
            .lock()
            .unwrap()
            .entry(agent_id.to_string())
            .or_default() += 1;
        Self(agent_id.to_string())
    }
}

impl Drop for UserAnswerGuard {
    fn drop(&mut self) {
        let mut answers = USER_ANSWERS.lock().unwrap();
        if let Some(count) = answers.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                answers.remove(&self.0);
            }
        }
    }
}

pub(crate) fn user_answer_in_flight(agent_id: &str) -> bool {
    USER_ANSWERS.lock().unwrap().contains_key(agent_id)
}
