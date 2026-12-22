use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) struct SceneKey {
    pub user_id: String,
    pub agent_id: String,
    pub scene_id: String,
}
impl SceneKey {
    pub fn valid(&self) -> bool {
        is_uuid(&self.agent_id) && is_uuid(&self.scene_id) && !self.user_id.is_empty()
    }
    pub fn endpoint(&self) -> String {
        format!(
            "{}/agents/{}/scenes/{}",
            crate::canvas::ApiBase,
            self.agent_id,
            self.scene_id
        )
    }
    pub fn storage(&self) -> String {
        crate::canvas::scoped_key(&format!(
            "saturn:scene:{}:{}:{}",
            self.user_id, self.agent_id, self.scene_id
        ))
        .into_owned()
    }
}

pub fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

#[derive(Clone, PartialEq, Deserialize)]
pub(super) struct Scene {
    #[serde(flatten)]
    pub key: SceneKey,
    pub revision: i64,
    pub title: String,
    pub agent_title: String,
    pub source: String,
    #[serde(default)]
    pub resources: Vec<String>,
    #[serde(default)]
    pub status: String,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Draft {
    pub state: Value,
    pub receipt: Option<String>,
    pub proposal: Option<Proposal>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Proposal {
    pub label: String,
    pub result: String,
    pub request: String,
    pub revision: i64,
}

impl Proposal {
    pub fn action(&self, user: &str) -> Value {
        serde_json::json!({"revision":self.revision,"result":self.result,"user_id":user,"request_id":self.request})
    }
}

impl Draft {
    pub fn offer(&self, revision: i64) -> Option<Proposal> {
        self.proposal
            .as_ref()
            .filter(|p| p.revision == revision)
            .cloned()
    }
    pub fn update(&mut self, state: Value) {
        if self.state != state {
            self.proposal = None;
            self.state = state;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    Inline,
    Left,
    Right,
    Wings,
    Immersive,
    Detached,
}
impl Place {
    pub fn name(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Left => "left",
            Self::Right => "right",
            Self::Wings => "wings",
            Self::Immersive => "immersive",
            Self::Detached => "detached",
        }
    }
}

#[derive(Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Event {
    Ready,
    Escape,
    Wheel { mode: u32, delta: f64 },
    State { state: Value },
    Proposal { label: String, result: String },
    Error { message: String },
}
impl Event {
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.len() > 34_000 {
            return None;
        }
        let msg = serde_json::from_str(raw).ok()?;
        match &msg {
            Self::State { state } if state.to_string().len() > 32768 => None,
            Self::Proposal { label, result } if !plain(label, 120) || !plain(result, 2048) => None,
            Self::Error { message } if !plain(message, 512) => None,
            _ => Some(msg),
        }
    }
}
fn plain(s: &str, limit: usize) -> bool {
    !s.trim().is_empty() && s.len()<=limit && !s.chars().any(|c| c.is_control() || matches!(c,'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn a_scene_can_only_offer_a_visible_bounded_proposal() {
        assert!(Event::parse(r#"{"type":"send","result":"ok"}"#).is_none());
        for result in ["", "a\u{202e}b", "ok\nhidden", &"×".repeat(1025)] {
            assert!(Event::parse(
                &json!({"type":"proposal","label":"Choose","result":result}).to_string()
            )
            .is_none());
        }
    }
    #[test]
    fn a_pending_offer_moves_with_the_selection_but_not_to_a_different_revision() {
        let mut draft = Draft {
            state: json!("Fern"),
            receipt: None,
            proposal: Some(Proposal {
                label: "Get the vibe".into(),
                result: "Fern".into(),
                request: "nonce".into(),
                revision: 1,
            }),
        };
        draft = serde_json::from_str(&serde_json::to_string(&draft).unwrap()).unwrap();
        draft.update(json!("Fern"));
        let frozen = draft.offer(1).unwrap();
        assert!(draft.offer(2).is_none());
        draft.update(json!("Daylight"));
        assert!(draft.offer(1).is_none());
        assert_eq!(
            frozen.action("viewer"),
            json!({"revision":1,"result":"Fern","user_id":"viewer","request_id":"nonce"})
        );
    }

    proptest! {
        #[test]
        fn frame_wheel_preserves_direction_and_units(mode in 0u32..=2, eighths in -8000i32..8000) {
            let delta = f64::from(eighths) / 8.;
            let msg = json!({"type":"wheel", "mode":mode, "delta":delta});
            prop_assert!(Event::parse(&msg.to_string()) == Some(Event::Wheel {mode, delta}), "wheel changed");
        }

        #[test]
        fn proposal_round_trips_plain_text(label in "[a-zA-Z]{1,20}", result in "[a-zA-Z0-9]{1,100}") {
            let msg=json!({"type":"proposal","label":label,"result":result});
            prop_assert!(Event::parse(&msg.to_string())==Some(Event::Proposal{label,result}),"proposal lost");
        }
    }
    #[test]
    fn drafts_are_scoped_by_canvas_user_and_owner() {
        let mut key = SceneKey {
            user_id: "alice".into(),
            agent_id: "a".into(),
            scene_id: "s".into(),
        };
        let original = key.storage();
        crate::canvas::with_prefix("/c/b", || assert_ne!(key.storage(), original));
        key.user_id = "bob".into();
        assert_ne!(key.storage(), original);
        assert!(!key.valid());
    }
}
