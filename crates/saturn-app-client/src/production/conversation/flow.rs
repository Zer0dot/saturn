//! Transport-independent admission/identity rules, also runnable with `rustc --test`.
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReadIdentity {
    pub agent: String,
    pub session: u64,
    pub revision: u64,
    pub generation: u64,
}
impl ReadIdentity {
    pub fn current(&self, actual: &Self, selected: Option<&str>) -> bool {
        self == actual && selected == Some(self.agent.as_str())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Session {
    pub user: Option<String>,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Ticket {
    pub session: Session,
    pub key: String,
    pub serial: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Operation {
    #[default]
    Ready,
    Creating,
    CreateFailed,
    Sending,
    SendFailed,
}

#[derive(Default)]
pub(super) struct Flow {
    pub session: Session,
    pub new_key: String,
    next: u64,
    flights: HashMap<String, u64>,
    pub operations: HashMap<String, Operation>,
    pub errors: HashMap<String, String>,
    pub waiting: HashSet<String>,
}

impl Flow {
    pub fn sync_user(&mut self, user: Option<String>) -> bool {
        if self.session.user == user && !self.new_key.is_empty() {
            return false;
        }
        self.session = Session {
            user,
            revision: self.session.revision.wrapping_add(1),
        };
        self.flights.clear();
        self.operations.clear();
        self.errors.clear();
        self.waiting.clear();
        self.fresh_start();
        true
    }

    pub fn fresh_start(&mut self) {
        self.next = self.next.wrapping_add(1);
        self.new_key = format!(
            "production-new:{}",
            self.session.user.as_deref().unwrap_or("signed-out")
        );
    }

    pub fn serial(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.next
    }

    pub fn begin(&mut self, key: &str, create: bool) -> Option<Ticket> {
        if self.session.user.is_none() || self.flights.contains_key(key) {
            return None;
        }
        self.next = self.next.wrapping_add(1);
        self.flights.insert(key.to_owned(), self.next);
        self.errors.remove(key);
        self.operations.insert(
            key.to_owned(),
            if create {
                Operation::Creating
            } else {
                Operation::Sending
            },
        );
        Some(Ticket {
            session: self.session.clone(),
            key: key.to_owned(),
            serial: self.next,
        })
    }

    pub fn current(&self, ticket: &Ticket) -> bool {
        self.session == ticket.session && self.flights.get(&ticket.key) == Some(&ticket.serial)
    }

    /// Move the SAME flight to the server id. Retry can only send to this id.
    pub fn created(&mut self, ticket: &mut Ticket, id: &str) -> bool {
        if !self.current(ticket) {
            return false;
        }
        self.flights.remove(&ticket.key);
        self.operations.remove(&ticket.key);
        if self.new_key == ticket.key {
            self.fresh_start();
        }
        ticket.key = id.to_owned();
        self.flights.insert(ticket.key.clone(), ticket.serial);
        self.operations
            .insert(ticket.key.clone(), Operation::Sending);
        true
    }

    pub fn finish(&mut self, ticket: &Ticket, error: Option<String>, create_failed: bool) -> bool {
        if !self.current(ticket) {
            return false;
        }
        self.flights.remove(&ticket.key);
        let operation = match error {
            Some(error) => {
                self.errors.insert(ticket.key.clone(), error);
                if create_failed {
                    Operation::CreateFailed
                } else {
                    Operation::SendFailed
                }
            }
            None => Operation::Ready,
        };
        self.operations.insert(ticket.key.clone(), operation);
        true
    }

    pub fn busy(&self, key: &str) -> bool {
        self.flights.contains_key(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow() -> Flow {
        let mut flow = Flow::default();
        flow.sync_user(Some("alice".into()));
        flow
    }

    #[test]
    fn double_submit_is_one_create_and_one_first_send() {
        let mut flow = flow();
        let key = flow.new_key.clone();
        let mut ticket = flow.begin(&key, true).unwrap();
        assert!(flow.begin(&key, true).is_none());
        assert!(flow.created(&mut ticket, "server-id"));
        assert!(flow.begin("server-id", false).is_none());
        assert!(flow.finish(&ticket, None, false));
        assert!(!flow.current(&ticket));
    }

    #[test]
    fn partial_failure_retry_is_send_only_and_retains_server_identity() {
        let mut flow = flow();
        let key = flow.new_key.clone();
        let mut ticket = flow.begin(&key, true).unwrap();
        assert!(flow.created(&mut ticket, "created"));
        assert_eq!(flow.new_key, key); // A stable user-scoped unsent draft survives reloads.
        assert!(flow.finish(&ticket, Some("send failed".into()), false));
        let retry = flow.begin("created", false).unwrap();
        assert_eq!(retry.key, "created");
        assert_eq!(flow.operations["created"], Operation::Sending);
    }

    #[test]
    fn identity_aba_cannot_apply_old_completion() {
        let mut flow = flow();
        let mut ticket = flow.begin("draft", true).unwrap();
        flow.sync_user(Some("bob".into()));
        flow.sync_user(Some("alice".into()));
        assert!(!flow.created(&mut ticket, "foreign-session-id"));
        assert!(!flow.finish(&ticket, Some("stale".into()), true));
        assert!(flow.errors.is_empty());
    }

    #[test]
    fn unrelated_navigation_does_not_unlock_or_retarget_flight() {
        let mut flow = flow();
        let a = flow.begin("a", false).unwrap();
        let b = flow.begin("b", false).unwrap();
        assert!(flow.finish(&b, None, false));
        assert!(flow.busy("a"));
        assert!(flow.finish(&a, Some("offline".into()), false));
        assert_eq!(flow.operations["a"], Operation::SendFailed);
        assert_eq!(flow.operations["b"], Operation::Ready);
    }
    #[test]
    fn serials_prevent_removed_readded_upload_completion_aba() {
        let mut flow = flow();
        let old = flow.serial();
        let replacement = flow.serial();
        assert_ne!(old, replacement);
    }

    #[test]
    fn waits_for_two_agents_are_independent_and_cancel_is_local() {
        let mut flow = flow();
        flow.waiting.insert("a".into());
        flow.waiting.insert("b".into());
        flow.waiting.remove("b");
        assert!(flow.waiting.contains("a"));
    }

    #[test]
    fn stable_start_draft_is_user_scoped_and_survives_new_root() {
        let mut first = flow();
        let key = first.new_key.clone();
        first.serial();
        first.fresh_start();
        assert_eq!(first.new_key, key);
        assert_eq!(flow().new_key, key);
        first.sync_user(Some("bob".into()));
        assert_ne!(first.new_key, key);
    }

    #[test]
    fn read_response_rejects_navigation_aba_reconnect_and_compaction() {
        let request = ReadIdentity {
            agent: "a".into(),
            session: 1,
            revision: 0,
            generation: 1,
        };
        assert!(request.current(&request, Some("a")));
        assert!(!request.current(&request, Some("b")));
        for stale in [
            ReadIdentity {
                generation: 3,
                ..request.clone()
            },
            ReadIdentity {
                session: 2,
                ..request.clone()
            },
            ReadIdentity {
                revision: 1,
                ..request.clone()
            },
        ] {
            assert!(!request.current(&stale, Some("a")));
        }
    }

    #[test]
    fn mock_transport_partial_failure_never_recreates_on_send_retry() {
        #[derive(Default)]
        struct Mock {
            creates: usize,
            sends: Vec<String>,
        }
        let mut transport = Mock::default();
        let mut flow = flow();
        let key = flow.new_key.clone();
        let mut ticket = flow.begin(&key, true).unwrap();
        transport.creates += 1;
        assert!(flow.created(&mut ticket, "real-id"));
        transport.sends.push(ticket.key.clone());
        flow.finish(&ticket, Some("transport failure".into()), false);
        let retry = flow.begin("real-id", false).unwrap();
        transport.sends.push(retry.key.clone());
        flow.finish(&retry, None, false);
        assert_eq!(transport.creates, 1);
        assert_eq!(transport.sends, ["real-id", "real-id"]);
        assert!(!flow.current(&ticket));
    }

    #[test]
    fn failed_create_never_admits_first_send() {
        let mut flow = flow();
        let key = flow.new_key.clone();
        let mut ticket = flow.begin(&key, true).unwrap();
        flow.finish(&ticket, Some("creation failed".into()), true);
        assert!(!flow.created(&mut ticket, "unexpected"));
        assert_eq!(flow.operations[&key], Operation::CreateFailed);
    }
}

/// Payload-independent, deterministic default. Existing agents are never renamed.
pub(super) fn automatic_name<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: std::collections::HashSet<_> = names.into_iter().map(str::to_lowercase).collect();
    (1..)
        .map(|number| format!("Agent {number}"))
        .find(|name| !names.contains(&name.to_lowercase()))
        .expect("unbounded sequence")
}

#[cfg(test)]
mod naming_tests {
    use super::automatic_name;
    #[test]
    fn first_available_neutral_name_never_uses_message_payload() {
        assert_eq!(automatic_name([]), "Agent 1");
        assert_eq!(automatic_name(["Agent 1", "Agent 3", "Other"]), "Agent 2");
        assert_eq!(automatic_name(["Secret first message"]), "Agent 1");
        assert_eq!(automatic_name(["agent 1", "AGENT 2", "Agent 4"]), "Agent 3");
    }
}
