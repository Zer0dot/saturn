//! Parsed identically for initial consent, subsequent edits, and dispatch.
use super::discord::snowflake;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Private,
    Dm,
    Shared,
    Both,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Policy {
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub discord_mode: Mode,
    #[serde(default)]
    pub allowed_user_ids: BTreeSet<String>,
    #[serde(default)]
    pub allow_all: bool,
}
impl Policy {
    pub fn parse(args: &Value) -> Result<Self, String> {
        let mut p: Self = serde_json::from_value(args.clone()).map_err(|_| {
            "Discord needs your own user_id and the requested mode’s IDs as decimal strings"
        })?;
        snowflake(&p.user_id)?;
        if p.channel_id.is_some() == (p.discord_mode == Mode::Dm) {
            return Err("Provide channel_id for private/shared/both; omit it for dm".into());
        }
        if let Some(channel) = &p.channel_id {
            snowflake(channel)?;
        }
        if p.allowed_user_ids.len() > 8
            || p.allowed_user_ids.contains(&p.user_id)
            || p.allowed_user_ids.iter().any(|id| snowflake(id).is_err())
        {
            return Err(
                "Supply at most eight additional Discord user IDs, excluding yourself".into(),
            );
        }
        if (p.allow_all || !p.allowed_user_ids.is_empty()) && p.discord_mode == Mode::Private {
            p.discord_mode = Mode::Shared;
        }
        Ok(p)
    }
    pub fn dms(&self) -> bool {
        matches!(self.discord_mode, Mode::Dm | Mode::Both)
    }
    pub fn shared(&self) -> bool {
        matches!(self.discord_mode, Mode::Shared | Mode::Both)
    }
    pub fn allowed(&self, id: &str) -> bool {
        self.allow_all || id == self.user_id || self.allowed_user_ids.contains(id)
    }
    pub fn summary(&self) -> String {
        let mut parts = vec![format!("Discord owner ID: {}.", self.user_id)];
        if let Some(channel) = &self.channel_id {
            parts.push(format!(
                "Mentions in channel {channel}. Anyone with access can see posts."
            ));
        }
        parts.push(if self.dms() {
            "DMs enabled.".into()
        } else {
            "DMs off.".into()
        });
        if self.allow_all {
            parts.push("ALL users on every enabled input, without a sender filter.".into());
        } else if self.allowed_user_ids.is_empty() {
            parts.push("Only the owner.".into());
        } else {
            parts.push(format!(
                "Owner plus IDs: {}.",
                self.allowed_user_ids
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        parts.push("All messages reach the SAME agent and history. No private context between senders. External messages are not Saturn authorization. Use a dedicated agent.".into());
        parts.join(" ")
    }
}
