use std::collections::HashMap;

use saturn_app_client::surfaces::conversation::{AttachmentDisplay, HumanMessage, TranscriptEntry};

use crate::models::{InboxMessage, MessageType};
use crate::net::api::AcceptedMessage;

#[derive(Default)]
pub(super) struct Accepted(HashMap<String, AgentReceipts>);

#[derive(Default)]
struct AgentReceipts {
    revision: u64,
    rows: Vec<InboxMessage>,
}

impl Accepted {
    pub fn record(
        &mut self,
        user: &str,
        agent: &str,
        callback: Option<&str>,
        revision: u64,
        receipt: AcceptedMessage,
    ) {
        let message = receipt.message;
        if receipt.to_agent != agent
            || !valid_id(&message.id)
            || !owned(&message, user)
            || message.callback_id.as_deref() != callback
            || !match callback {
                Some(_) => message.msg_type == MessageType::CallbackResponse,
                None => message.msg_type == MessageType::Standard && message.urgency.is_priority(),
            }
        {
            return;
        }
        let held = self.0.entry(agent.to_owned()).or_default();
        if held.revision != revision {
            held.revision = revision;
            held.rows.clear();
        }
        if !held.rows.iter().any(|row| row.id == message.id) {
            held.rows.push(message);
        }
    }

    pub fn rows(&self, agent: &str, revision: u64) -> &[InboxMessage] {
        self.0
            .get(agent)
            .filter(|held| held.revision == revision)
            .map(|held| held.rows.as_slice())
            .unwrap_or_default()
    }

    pub fn needs_retire(
        &self,
        agent: &str,
        revision: u64,
        retired: impl Fn(&InboxMessage) -> bool,
    ) -> bool {
        self.0
            .get(agent)
            .is_some_and(|held| held.revision != revision || held.rows.iter().any(retired))
    }

    pub fn retire(&mut self, agent: &str, revision: u64, retired: impl Fn(&InboxMessage) -> bool) {
        if let Some(held) = self.0.get_mut(agent) {
            if held.revision == revision {
                held.rows.retain(|row| !retired(row));
            }
            if held.revision != revision || held.rows.is_empty() {
                self.0.remove(agent);
            }
        }
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
}

pub(super) fn owned(message: &InboxMessage, viewer: &str) -> bool {
    !viewer.is_empty()
        && message
            .sender
            .as_ref()
            .is_some_and(|sender| sender.kind == "user" && sender.id.as_deref() == Some(viewer))
}

pub(super) fn own_message(message: &InboxMessage, viewer: &str) -> TranscriptEntry {
    TranscriptEntry::Human(human(message, viewer))
}

pub(super) fn human(message: &InboxMessage, viewer: &str) -> HumanMessage {
    HumanMessage {
        id: message.id.clone(),
        sender_id: viewer.to_owned(),
        sender_name: "You".into(),
        text: message.payload.clone(),
        attachments: attachments(&message.attachments),
        edit: None,
        can_edit: false,
    }
}

pub(super) fn attachments(paths: &[String]) -> Vec<AttachmentDisplay> {
    paths
        .iter()
        .map(|path| super::projection::uploaded_attachment(path, ""))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn receipt(id: &str, sender: &str, agent: &str, callback: Option<&str>) -> AcceptedMessage {
        serde_json::from_value(json!({
            "id": id, "to_agent": agent, "sender": {"kind":"user", "id":sender},
            "msg_type": if callback.is_some() { "callback_response" } else { "standard" },
            "urgency": if callback.is_some() { "normal" } else { "priority" },
            "payload":"identical body", "processed":false,"created_at":4,
            "callback_id":callback,
        }))
        .unwrap()
    }

    #[test]
    fn receipts_require_exact_authenticated_owner_target_and_callback() {
        let mut held = Accepted::default();
        let callback = Some("intended-callback");
        for (sender, agent, id) in [
            ("other", "agent", callback),
            ("user", "other", callback),
            ("user", "agent", Some("other-callback")),
        ] {
            held.record(
                "user",
                "agent",
                callback,
                0,
                receipt("wrong", sender, agent, id),
            );
        }
        let mut peer = receipt("peer", "user", "agent", callback);
        peer.message.sender.as_mut().unwrap().kind = "agent".into();
        held.record("user", "agent", callback, 0, peer);
        assert!(held.rows("agent", 0).is_empty());
        for id in ["first", "first", "second"] {
            held.record(
                "user",
                "agent",
                callback,
                0,
                receipt(id, "user", "agent", callback),
            );
        }
        assert_eq!(
            held.rows("agent", 0)
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        held.retire("agent", 0, |row| row.id == "first");
        assert_eq!(held.rows("agent", 0)[0].id, "second");
    }

    #[test]
    fn destructive_rewind_retires_receipts_without_affecting_other_agents() {
        let mut stream = crate::models::HistoryStreamState::default();
        let mut held = Accepted::default();
        for agent in ["rewound", "unrelated"] {
            held.record(
                "user",
                agent,
                None,
                stream.rewind_revision(agent),
                receipt("first", "user", agent, None),
            );
        }
        stream.set_connected(true);
        stream.invalidate("rewound");
        assert_eq!(
            held.rows("rewound", stream.rewind_revision("rewound"))
                .len(),
            1
        );
        stream.rewind("rewound");
        let revision = stream.rewind_revision("rewound");
        assert!(held.rows("rewound", revision).is_empty());
        assert!(held.needs_retire("rewound", revision, |_| false));
        held.retire("rewound", revision, |_| false);
        assert!(!held.needs_retire("rewound", revision, |_| false));
        held.record(
            "user",
            "rewound",
            None,
            revision,
            receipt("new", "user", "rewound", None),
        );
        assert_eq!(held.rows("rewound", revision)[0].id, "new");
        assert_eq!(
            held.rows("unrelated", stream.rewind_revision("unrelated"))[0].id,
            "first"
        );
    }
}
