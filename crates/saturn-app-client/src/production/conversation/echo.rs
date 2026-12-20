use std::collections::BTreeMap;

use saturn_app_client::surfaces::conversation::{AttachmentDisplay, HumanMessage, TranscriptEntry};

use super::flow::Session;
use crate::models::{HistoryEntry, HistoryOrigin, HistorySourceType, InboxMessage, MessageType};

#[derive(Default)]
pub(super) struct Echoes(BTreeMap<u64, Echo>);

#[derive(Clone, PartialEq)]
pub(super) enum Evidence {
    Inbox(InboxMessage),
    History,
    Delivered,
    ProcessedOnly,
    Removed,
}

pub(super) struct Echo {
    pub agent: String,
    pub session: Session,
    pub rewind: u64,
    callback: Option<String>,
    reserved: Option<String>,
    message: HumanMessage,
    evidence: Option<Evidence>,
    confirmed: bool,
    unconfirmed: bool,
    finished: bool,
    restored_draft: Option<u64>,
}

impl Echoes {
    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &mut self,
        serial: u64,
        session: Session,
        agent: &str,
        rewind: u64,
        callback: Option<&str>,
        text: String,
        attachments: Vec<AttachmentDisplay>,
    ) {
        let Some(user) = &session.user else { return };
        // An intentional retry replaces only the unresolved echo for this draft.
        self.0.retain(|_, echo| {
            !(echo.unconfirmed && echo.agent == agent && echo.callback.as_deref() == callback)
        });
        self.0.insert(
            serial,
            Echo {
                agent: agent.to_owned(),
                message: HumanMessage {
                    id: format!("local-delivery-{serial}"),
                    sender_id: user.clone(),
                    sender_name: "You".into(),
                    text,
                    attachments,
                    edit: None,
                    can_edit: false,
                },
                session,
                rewind,
                callback: callback.map(str::to_owned),
                reserved: None,
                evidence: None,
                confirmed: false,
                unconfirmed: false,
                finished: false,
                restored_draft: None,
            },
        );
    }

    pub fn bind(&mut self, serial: u64, reserved: String) -> bool {
        self.0.get_mut(&serial).is_some_and(|echo| {
            if echo.reserved.is_some() || echo.finished || !super::accepted::valid_id(&reserved) {
                return false;
            }
            echo.reserved = Some(reserved);
            true
        })
    }

    pub fn get(&self, serial: u64) -> Option<&Echo> {
        self.0.get(&serial)
    }

    pub fn for_agent<'a>(&'a self, agent: &'a str) -> impl Iterator<Item = (u64, &'a Echo)> {
        self.0
            .iter()
            .filter_map(move |(&serial, echo)| (echo.agent == agent).then_some((serial, echo)))
    }

    pub fn observe(&mut self, serial: u64, evidence: Evidence) -> Option<u64> {
        let mut restored = None;
        if let Some(echo) = self.0.get_mut(&serial) {
            if !echo.needs_observation(&evidence) {
                return None;
            }
            if !matches!(evidence, Evidence::Removed) {
                echo.confirmed = true;
                restored = echo.restored_draft.take();
            }
            echo.evidence = Some(evidence);
            if echo.is_terminal() {
                if echo.finished {
                    self.0.remove(&serial);
                }
            } else {
                echo.unconfirmed = false;
            }
        }
        restored
    }

    pub fn track_restored_draft(&mut self, serial: u64, revision: u64) {
        if let Some(echo) = self.0.get_mut(&serial) {
            if echo.finished && echo.unconfirmed {
                echo.restored_draft = Some(revision);
            }
        }
    }

    pub fn finish(&mut self, serial: u64, uncertain: bool, keep_confirmed_inbox: bool) {
        if let Some(echo) = self.0.get_mut(&serial) {
            echo.finished = true;
            echo.unconfirmed = uncertain;
            if echo.is_terminal() || !(uncertain || keep_confirmed_inbox && echo.confirmed) {
                self.0.remove(&serial);
            }
        }
    }

    pub fn stale(&self, rewound: impl Fn(&str, u64) -> bool) -> Vec<u64> {
        self.0
            .iter()
            .filter_map(|(&serial, echo)| {
                (echo.finished && rewound(&echo.agent, echo.rewind)).then_some(serial)
            })
            .collect()
    }

    pub fn remove(&mut self, serial: u64) {
        self.0.remove(&serial);
    }

    pub fn dismiss(&mut self, agent: &str, id: &str) {
        self.0.retain(|_, echo| {
            !(echo.agent == agent
                && echo.unconfirmed
                && (echo.message.id == id || echo.reserved() == Some(id)))
        });
    }
}

impl Echo {
    pub fn finished(&self) -> bool {
        self.finished
    }

    pub fn message(&self) -> &HumanMessage {
        &self.message
    }

    pub fn confirmed(&self) -> bool {
        self.confirmed
    }

    pub fn has_visible_echo(&self) -> bool {
        !self.is_terminal()
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self.evidence,
            Some(Evidence::Removed | Evidence::History | Evidence::ProcessedOnly)
        )
    }

    pub fn needs_observation(&self, evidence: &Evidence) -> bool {
        match self.evidence.as_ref() {
            Some(Evidence::Removed) => false,
            Some(Evidence::History | Evidence::ProcessedOnly) => {
                matches!(evidence, Evidence::Removed)
            }
            Some(Evidence::Inbox(_)) if *evidence == Evidence::Delivered => false,
            current => current != Some(evidence),
        }
    }

    pub fn reserved(&self) -> Option<&str> {
        self.reserved.as_deref()
    }

    pub fn inbox_matches(&self, row: &InboxMessage) -> bool {
        self.reserved() == Some(row.id.as_str())
            && super::accepted::owned(row, &self.message.sender_id)
            && if let Some(callback) = &self.callback {
                // SSE does not carry callback id; the admitted message ID is bound
                // to the callback. REST includes it, so require a match when present.
                row.msg_type == MessageType::CallbackResponse
                    && row.callback_id.as_ref().is_none_or(|id| id == callback)
            } else {
                row.msg_type == MessageType::Standard
                    && row.callback_id.is_none()
                    && row.urgency.is_priority()
            }
    }

    pub fn history_matches(&self, row: &HistoryEntry) -> bool {
        self.reserved().is_some_and(|id| {
            history_matches(row, id, &self.message.sender_id, self.callback.is_some())
        })
    }

    pub fn entry(&self, evidence: Option<&Evidence>) -> Option<TranscriptEntry> {
        match evidence
            .filter(|next| self.needs_observation(next))
            .or(self.evidence.as_ref())
        {
            Some(Evidence::History | Evidence::ProcessedOnly | Evidence::Removed) => None,
            Some(Evidence::Inbox(row)) => {
                Some(super::accepted::own_message(row, &self.message.sender_id))
            }
            None | Some(Evidence::Delivered) => Some(TranscriptEntry::LocalHuman {
                message: self.message.clone(),
                unconfirmed: self.unconfirmed,
            }),
        }
    }
}

pub(super) fn history_matches(row: &HistoryEntry, id: &str, user: &str, callback: bool) -> bool {
    row.message_id.as_deref() == Some(id)
        && row.origin == Some(HistoryOrigin::User)
        && row.role.eq_ignore_ascii_case("user")
        && row.msg_type
            == Some(if callback {
                HistorySourceType::CallbackResponse
            } else {
                HistorySourceType::Standard
            })
        && row.from.as_deref() != Some("user")
        && super::projection::own_sender(row.from.as_deref(), Some(user))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn start(echoes: &mut Echoes, serial: u64, callback: Option<&str>) {
        echoes.begin(
            serial,
            Session {
                user: Some("buyer".into()),
                revision: 5,
            },
            "agent",
            6,
            callback,
            "same text".into(),
            Vec::new(),
        );
    }

    fn history(id: &str, from: &str, kind: &str) -> HistoryEntry {
        serde_json::from_value(json!({"message_id":id,"from":from,"role":"user","content":"same text","created_at":1,"origin":"user","msg_type":kind})).unwrap()
    }

    fn inbox(id: &str, from: &str, callback: Option<&str>) -> InboxMessage {
        serde_json::from_value(json!({"id":id,"sender":{"kind":"user","id":from},"msg_type":"callback_response","urgency":"normal","payload":"same text","processed":true,"created_at":1,"callback_id":callback})).unwrap()
    }

    #[test]
    fn exact_id_and_provenance_adopt_only_the_intended_ordinary_answer() {
        let mut echoes = Echoes::default();
        start(&mut echoes, 1, Some("question"));
        let row = history("a", "user:buyer:Name", "callback_response");
        assert!(!echoes.get(1).unwrap().history_matches(&row));
        assert!(echoes.bind(1, "a".into()));
        assert!(!echoes.bind(1, "other".into()));
        let echo = echoes.get(1).unwrap();
        assert!(echo.history_matches(&row));
        assert!(!echo.history_matches(&history("other", "user:buyer:Name", "callback_response")));
        assert!(!echo.history_matches(&history("a", "user", "callback_response")));
        assert!(!echo.history_matches(&history("a", "user:buyer2:Name", "callback_response")));
        assert!(!echo.history_matches(&history("a", "user:buyer:Name", "standard")));
        assert!(!echo.inbox_matches(&inbox("a", "buyer", Some("different-question"))));
        assert!(!echo.inbox_matches(&inbox("a", "other-user", Some("question"))));
        assert!(echo.inbox_matches(&inbox("a", "buyer", None)));
    }

    #[test]
    fn lost_ack_can_promote_then_retire_without_restoring_stale_pixels() {
        let mut echoes = Echoes::default();
        start(&mut echoes, 1, Some("question"));
        assert!(echoes.bind(1, "answer".into()));
        echoes.finish(1, true, false);
        assert!(matches!(
            echoes.get(1).unwrap().entry(None),
            Some(TranscriptEntry::LocalHuman {
                unconfirmed: true,
                ..
            })
        ));
        let confirmed = Evidence::Inbox(inbox("answer", "buyer", Some("question")));
        echoes.observe(1, confirmed.clone());
        assert!(
            matches!(echoes.get(1).unwrap().entry(None), Some(TranscriptEntry::Human(row)) if row.id == "answer")
        );
        echoes.observe(1, Evidence::History);
        assert!(echoes.get(1).is_none());
        echoes.observe(1, confirmed);
        assert!(echoes.get(1).is_none());
    }

    #[test]
    fn destructive_evidence_does_not_turn_rejected_delivery_into_success() {
        let mut echoes = Echoes::default();
        start(&mut echoes, 1, None);
        start(&mut echoes, 2, Some("question"));
        assert!(echoes.bind(1, "a".into()));
        assert!(echoes.bind(2, "b".into()));
        echoes.observe(1, Evidence::Removed);
        assert!(!echoes.get(1).unwrap().confirmed());
        assert!(echoes.get(1).unwrap().entry(None).is_none());
        echoes.observe(2, Evidence::History);
        echoes.observe(2, Evidence::Removed);
        assert!(echoes.get(2).unwrap().confirmed());
        assert!(echoes
            .get(2)
            .unwrap()
            .entry(Some(&Evidence::Inbox(inbox("b", "buyer", None))))
            .is_none());
        echoes.finish(1, false, false);
        echoes.finish(2, false, true);
        assert!(echoes.get(1).is_none() && echoes.get(2).is_none());
    }
}
