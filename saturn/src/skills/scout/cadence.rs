use crate::{
    config::{SkillsConfig, ToolsConfig},
    db::{self, SqlitePool},
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScoutKind {
    Skill,
    Tool,
}

impl ScoutKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::Skill => "skill_scout_interval_turns",
            Self::Tool => "tool_scout_interval_turns",
        }
    }
    pub(super) fn purpose(self) -> &'static str {
        match self {
            Self::Skill => "skill_scout",
            Self::Tool => "tool_scout",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Intervals {
    pub skill_turns: u32,
    pub tool_turns: u32,
    pub skill_enabled: bool,
}

/// Read both overrides from this canvas (not the shared catalog) at turn end.
/// A zero interval clears that scout's activity window without affecting the other.
pub async fn intervals(
    pool: &SqlitePool,
    skills: &SkillsConfig,
    tools: &ToolsConfig,
) -> Result<Intervals, sqlx::Error> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM settings WHERE key IN (?, ?)")
            .bind(ScoutKind::Skill.key())
            .bind(ScoutKind::Tool.key())
            .fetch_all(pool)
            .await?;
    let mut out = Intervals {
        skill_turns: skills.scout.interval_turns,
        tool_turns: tools.scout_interval_turns,
        skill_enabled: skills.enabled && skills.scout.enabled,
    };
    for (key, value) in rows {
        let turns = value
            .parse()
            .map_err(|_| sqlx::Error::Protocol(format!("invalid {key}")))?;
        if key == ScoutKind::Skill.key() {
            out.skill_turns = turns;
        } else {
            out.tool_turns = turns;
        }
    }
    Ok(out)
}

pub async fn set_interval(
    pool: &SqlitePool,
    kind: ScoutKind,
    turns: u32,
) -> Result<(), sqlx::Error> {
    db::set_setting(pool, kind.key(), &turns.to_string()).await
}

#[derive(Default)]
struct Window {
    turns: u32,
    did_work: bool,
}

impl Window {
    fn due(&mut self, interval: u32, worked: bool) -> bool {
        if interval == 0 {
            *self = Self::default();
            return false;
        }
        self.turns = self.turns.saturating_add(1);
        self.did_work |= worked;
        if self.turns < interval || !self.did_work {
            return false;
        }
        *self = Self::default();
        true
    }
}

#[derive(Default)]
pub struct ScoutState {
    skill: Window,
    tool: Window,
    worked_this_turn: bool,
}

pub type ScoutTracker = Arc<Mutex<HashMap<String, ScoutState>>>;
pub fn new_tracker() -> ScoutTracker {
    Default::default()
}

pub fn note_activity(tracker: &ScoutTracker, agent_id: &str) {
    if let Ok(mut map) = tracker.lock() {
        map.entry(agent_id.into()).or_default().worked_this_turn = true;
    }
}

pub fn tick(tracker: &ScoutTracker, agent_id: &str, intervals: &Intervals) -> Vec<ScoutKind> {
    let Ok(mut map) = tracker.lock() else {
        return Vec::new();
    };
    let state = map.entry(agent_id.into()).or_default();
    let worked = std::mem::take(&mut state.worked_this_turn);
    let mut due = Vec::new();
    if state.skill.due(
        if intervals.skill_enabled {
            intervals.skill_turns
        } else {
            0
        },
        worked,
    ) {
        due.push(ScoutKind::Skill);
    }
    if state.tool.due(intervals.tool_turns, worked) {
        due.push(ScoutKind::Tool);
    }
    due
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_windows_require_activity_and_reset_while_disabled() {
        let tracker = new_tracker();
        let mut i = Intervals {
            skill_turns: 2,
            tool_turns: 3,
            skill_enabled: true,
        };
        note_activity(&tracker, "a");
        assert!(tick(&tracker, "a", &i).is_empty());
        assert_eq!(tick(&tracker, "a", &i), [ScoutKind::Skill]);
        assert_eq!(tick(&tracker, "a", &i), [ScoutKind::Tool]);
        for _ in 0..3 {
            assert!(tick(&tracker, "a", &i).is_empty());
        }
        i.tool_turns = 0;
        note_activity(&tracker, "a");
        assert!(tick(&tracker, "b", &i).is_empty());
        assert_eq!(tick(&tracker, "a", &i), [ScoutKind::Skill]);
        i.skill_enabled = false;
        i.tool_turns = 1;
        assert!(tick(&tracker, "a", &i).is_empty());
        note_activity(&tracker, "a");
        assert_eq!(tick(&tracker, "a", &i), [ScoutKind::Tool]);
    }
}
