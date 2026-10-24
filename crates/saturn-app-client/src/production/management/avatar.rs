use super::*;
use crate::models::{AgentStatus, AvatarWriteGuard};

impl Controller {
    pub(super) fn edit_avatar(mut self, session: SectionSession, id: String) {
        if !self.live(&session) || !self.avatar_capable(&id) || self.state.peek().avatar_pending {
            return;
        }
        let identity = {
            let mut state = self.state.write();
            state.avatar_identity = state.avatar_identity.wrapping_add(1);
            state.avatar_identity
        };
        let expected = session.clone();
        let expected_id = id.clone();
        let guard = AvatarWriteGuard {
            identity,
            mounted: self.mounted.peek().clone(),
            valid: Callback::new(move |_| self.avatar_current(&expected, &expected_id, identity)),
            pending: Callback::new(move |pending| {
                if self.state.try_peek().is_ok_and(|state| {
                    state.session.as_ref() == Some(&session) && state.avatar_identity == identity
                }) {
                    if let Ok(mut state) = self.state.try_write() {
                        state.avatar_pending = pending;
                    }
                }
            }),
        };
        *self.avatar_owner.peek().borrow_mut() = Some(guard.clone());
        *self.avatar.write() = AvatarModalState {
            agent_id: Some(id),
            write_guard: Some(guard),
        };
    }
    fn avatar_capable(self, id: &str) -> bool {
        !id.starts_with("local-")
            && self.graph.try_peek().is_ok_and(|graph| {
                graph.nodes.get(id).is_some_and(|node| {
                    !node.is_ephemeral() && node.status != AgentStatus::Terminated
                })
            })
    }
    fn avatar_current(self, session: &SectionSession, id: &str, identity: u64) -> bool {
        self.live(session)
            && self.avatar_capable(id)
            && self
                .state
                .try_peek()
                .is_ok_and(|state| state.avatar_identity == identity)
            && self.avatar.try_peek().is_ok_and(|state| {
                state.agent_id.as_deref() == Some(id)
                    && state
                        .write_guard
                        .as_ref()
                        .is_some_and(|guard| guard.identity == identity)
            })
    }
}
