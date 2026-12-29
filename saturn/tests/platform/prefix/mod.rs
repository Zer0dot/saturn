//! Regression suite for one rule: until compaction or an instruction edit,
//! every provider request extends the previous one byte for byte.
//!
//! Each scenario scripts a conversation, then attributes every drift the kit
//! finds to a violation id. An id in [`KNOWN_VIOLATIONS`] must still drift, so
//! its fix fails the scenario until the id is removed here; any other drift,
//! an unannounced compaction included, fails at once. [`told`] requires the
//! messages that replace live prompt text, and holds a listed `-notice` id to
//! their absence. Never add an id to make a test pass.

mod binding;
mod destination;
mod forks;
#[path = "../../common/prefix.rs"]
mod kit;
mod notices;
mod openai;
mod random;
mod refused;
mod replay;
mod rewind;
mod system;
mod tools;
mod upgrade;
mod users;

use kit::{Drift, Part, Talk, Wire};
use saturn::db::{self, AttachedBy, Skill};
use sqlx::SqlitePool;

/// Violations the runtime still has. A suffix marks the half of one that a
/// separate change fixes; `-notice` is the message the agent has to get.
const KNOWN_VIOLATIONS: &[(&str, &str)] =
    &[("V11-strict", "wires that may refuse user runs merge them")];

/// What a violation the runtime still has is about.
fn known(id: &str) -> Option<&'static str> {
    let listed = KNOWN_VIOLATIONS.iter().find(|(listed, _)| *listed == id);
    listed.map(|(_, meaning)| *meaning)
}

const WIRES: [Wire; 4] = [Wire::Anthropic, Wire::Responses, Wire::Chat, Wire::Gemini];

const ALL_WIRES: [Wire; 7] = [
    Wire::Anthropic,
    Wire::Responses,
    Wire::Codex,
    Wire::Chat,
    Wire::Gemini,
    Wire::DeepSeek,
    Wire::Moonshot,
];

/// Adapters that lift `System` rows out of the conversation.
const LIFTING: &[Wire] = &[Wire::Anthropic, Wire::Gemini];

/// A drift one violation causes: where it shows, and text its change contains.
#[derive(Clone, Copy)]
struct Cause {
    id: &'static str,
    part: Part,
    shows: &'static str,
    /// The wires it happens on; empty means every wire.
    on: &'static [Wire],
    /// Another violation, or its fix, can hide it: absence proves nothing.
    maskable: bool,
}

const fn cause(id: &'static str, part: Part, shows: &'static str) -> Cause {
    Cause {
        id,
        part,
        shows,
        on: &[],
        maskable: false,
    }
}

impl Cause {
    const fn on(self, on: &'static [Wire]) -> Self {
        Self { on, ..self }
    }

    const fn maskable(self) -> Self {
        Self {
            maskable: true,
            ..self
        }
    }

    fn explains(&self, drift: &Drift) -> bool {
        // A merge also changes a message.
        let part =
            self.part == drift.part || (self.part == Part::Messages && drift.part == Part::Merged);
        part && self.reaches(drift.wire) && drift.shows(self.shows)
    }

    fn reaches(&self, wire: Wire) -> bool {
        self.on.is_empty() || self.on.contains(&wire)
    }
}

/// Explains every drift since the last verdict by a cause that is a known
/// violation, and requires each known cause to show. Lost thinking and a 400
/// need no cause of their own after a known drift; without one they fail.
/// Judge an agent before a fork or copy continues it.
#[track_caller]
fn verdict(talk: &mut Talk, causes: &[Cause]) {
    let found = talk.drifts();
    for drift in &found {
        let causes: Vec<&Cause> = causes.iter().filter(|c| c.explains(drift)).collect();
        for cause in causes.iter().filter(|c| !c.maskable) {
            assert!(known(cause.id).is_some(), "{} is back: {drift}", cause.id);
        }
        match causes.iter().find_map(|c| Some((c.id, known(c.id)?))) {
            Some((id, meaning)) => eprintln!("{id}, {meaning}: {drift}"),
            None if talk.broken && drift.part == Part::Thinking => continue,
            None => panic!("no known violation explains {drift}"),
        }
        talk.broken = true;
    }
    assert_eq!(talk.alarms(), 0, "the runtime raised a false alarm");
    let rejected = talk.seen.iter().position(|request| request.rejected);
    assert!(
        talk.broken || rejected.is_none(),
        "request #{rejected:?} got a 400 without a drift"
    );
    let wire = talk.last().wire;
    for cause in causes.iter().filter(|c| c.reaches(wire) && !c.maskable) {
        let Some(meaning) = known(cause.id) else {
            continue;
        };
        assert!(
            found.iter().any(|drift| cause.explains(drift)),
            "{} ({meaning}) no longer drifts on {wire:?} for {:?}: remove it from \
             KNOWN_VIOLATIONS",
            cause.id,
            cause.shows
        );
    }
    talk.judged = talk.seen.len();
}

/// Once the violations `ids` are fixed, `text` must have reached the agent in
/// `times` messages of their own; while a `-notice` id is listed, it must not.
#[track_caller]
fn told(talk: &Talk, ids: &[&str], text: &str, times: usize) {
    let count = talk.canon().notices(text);
    match ids.iter().find(|id| known(id).is_some()) {
        None => assert_eq!(count, times, "told {text:?}"),
        Some(id) if id.ends_with("-notice") => assert_ne!(
            count, times,
            "{id}: told {text:?}, so remove it from KNOWN_VIOLATIONS"
        ),
        Some(_) => {}
    }
}

/// Catalogs a skill and pins it to `agent` without telling the agent.
async fn pin_skill(pool: &SqlitePool, agent: &str, name: &str) {
    let skill = Skill {
        name: name.into(),
        description: format!("How to {name}."),
        when_to_use: None,
        argument_hint: None,
        allowed_tools_json: None,
        source_dir: name.into(),
        disable_model_invocation: false,
        user_invocable: true,
        model: None,
        effort: None,
        created_by_agent_id: None,
        created_at: 0,
        updated_at: 0,
        last_used_at: None,
    };
    db::upsert_skill(pool, &skill).await.unwrap();
    db::attach_skill(pool, agent, name, AttachedBy::SelfAttached, 0)
        .await
        .unwrap();
}
