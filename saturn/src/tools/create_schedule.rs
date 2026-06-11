//! `create_schedule` agent tool.
//!
//! Lets an agent register a recurring schedule. The schedule is persisted as
//! an integration with `kind = 'schedule'`, attached to a target agent (the
//! caller by default), and fired by the dispatcher's per-loop scheduler tick.
//!
//! Unlike HTTP integrations, schedules don't expose a tool the agent calls —
//! they trigger inbound messages on a cadence, so there is no `tool_name`.

use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::scheduler;
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("create_schedule")
        .with_description(
            "Register a schedule. **Defaults to `ephemeral: true`** — each fire spawns an \
             ephemeral fork of the target that runs the work and dies; the target's \
             permanent history is untouched. Set `ephemeral: false` ONLY when the fire's \
             output is part of the target's ongoing record (weekly planning, review \
             compilations, anything the target should reference next week). When in doubt, \
             leave it true. \
             \
             **Recurring** (`cron`): delivers `message` on every cron match. **One-shot** \
             (`fire_at` OR `fire_at_local`+`timezone`): delivers once at the given time, \
             then auto-deletes. Pass exactly one of `cron`, `fire_at`, or \
             (`fire_at_local`+`timezone`). \
             \
             **For local-time-shaped user requests ('11:05 PM tonight', 'tomorrow at 9am'), \
             use `fire_at_local`+`timezone` — NOT `fire_at`.** Computing UTC epochs from local \
             time is error-prone (LLMs frequently scheduling fires hours off). Saturn converts \
             via IANA tzdata directly. \
             \
             Cron format is 6 fields: `sec min hour dom month dow` (e.g. `0 0 9 * * *` = every \
             day 09:00:00 UTC). 5-field POSIX cron is NOT accepted. Cron schedules are \
             UTC-only — for local-time recurring, compute the offset yourself. \
             \
             `message` is the recipient's entire prompt on each fire — Saturn adds no preamble. \
             Write it self-contained (who set it up, exact action, how to opt out), not a \
             label. Omit `target_agent_id` to schedule yourself.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Schedule name (also the integration's title in the visualizer)."
                },
                "cron": {
                    "type": "string",
                    "description": "Recurring: 6-field cron expression (`sec min hour dom month dow`), UTC. Mutually exclusive with `fire_at` and `fire_at_local`. Cron is UTC-only; for user-local recurring schedules, call `get_timezone(<their name>)` and subtract `utc_offset_minutes` before writing the cron — e.g. user in `America/New_York` (UTC-240) saying '9am' becomes `0 0 13 * * *`."
                },
                "fire_at": {
                    "type": "integer",
                    "description": "One-shot: epoch second (UTC) at which to fire once and delete. Must be in the future. Mutually exclusive with `cron` and `fire_at_local`. **Prefer `fire_at_local`+`timezone` for local-time-shaped user requests** — Saturn converts the timezone correctly, eliminating an easy LLM arithmetic mistake. Use raw `fire_at` only when you already have a UTC epoch (e.g., from a webhook payload)."
                },
                "fire_at_local": {
                    "type": "string",
                    "description": "One-shot: naive local datetime in the form `YYYY-MM-DD HH:MM` or `YYYY-MM-DD HH:MM:SS` (no timezone offset, no `Z`). Pair with `timezone`. Saturn resolves the IANA zone via bundled tzdata — server's wall-clock timezone is irrelevant. Example: user in America/New_York saying '11:05 PM tonight' on 2026-05-05 → `fire_at_local: \"2026-05-05 23:05\"`, `timezone: \"America/New_York\"`. DST-ambiguous times (fall-back) and DST-gap times (spring-forward) are rejected with a clear error; pass raw `fire_at` epoch in those rare cases."
                },
                "timezone": {
                    "type": "string",
                    "description": "IANA timezone name (same shape `get_timezone(user)` returns). Required when `fire_at_local` is set; ignored otherwise. Examples: `America/New_York`, `Europe/London`, `Asia/Tokyo`. Do NOT pass abbreviations like 'EDT' or 'PST' — they're ambiguous and not in IANA tzdata."
                },
                "message": {
                    "type": "string",
                    "description": "The ENTIRE prompt the target agent sees on each fire — Saturn adds no automatic preamble. Include who set up the schedule, exactly what to do per fire, and how to opt out. A short label like \"xyz\" or \"check email\" is NOT enough — the recipient has no other context."
                },
                "target_agent_id": {
                    "type": "string",
                    "description": "Optional. ID of the agent to wake on each fire. Defaults to the caller (yourself)."
                },
                "ephemeral": {
                    "type": "boolean",
                    "description": "Defaults to true — fire spawns a one-turn fork; target's permanent history is untouched. Set false ONLY when the fire's output should shape the target's later turns (weekly planning, review compilations). When in doubt, leave it true."
                }
            },
            "required": ["name", "message"],
            "additionalProperties": false
        }))
}

/// Resolved fire spec for a `create_schedule` invocation. Either a recurring
/// cron expression with its computed next-fire, or a one-shot epoch second.
/// One-shot variants (raw `fire_at` epoch, or `fire_at_local`+`timezone`)
/// collapse to the same `Oneshot` after parsing — downstream code (DB write,
/// scheduler tick) doesn't need to know how the epoch was derived.
#[derive(Debug, PartialEq, Eq)]
pub enum FireSpec {
    Recurring {
        cron: String,
        next_fire_at: i64,
    },
    Oneshot {
        fire_at: i64,
        /// `Some((local_str, iana_zone))` when the agent passed
        /// `fire_at_local`+`timezone` — used to round-trip a human-readable
        /// fire time in the response so agents can spot-check that
        /// `chrono-tz` decoded the input the way they meant. `None` when
        /// the agent passed raw `fire_at` (no local form to echo back).
        local: Option<(String, String)>,
    },
}

/// Parse and validate the cron / fire_at / fire_at_local+timezone portion
/// of `create_schedule` args. Pulled out as a pure function so the
/// validation rules are unit-testable without building a full
/// `ToolContext`.
///
/// **Why `fire_at_local`+`timezone` exists**: LLMs are reliably bad at
/// epoch arithmetic, especially around timezone offsets. Observed
/// 2026-05-05: an agent calling `get_timezone` and reading
/// `utc_offset_minutes: -240` (EDT) still computed a `fire_at` epoch 3
/// hours late by applying a UTC-7 (Pacific) offset — training-data bias.
/// Accepting a naive local datetime + IANA zone lets `chrono-tz` do the
/// conversion server-side via bundled tzdata; no LLM arithmetic, no
/// dependence on the Saturn server's `TZ` env var.
pub fn parse_fire_spec(args: &Value, now_secs: i64) -> Result<FireSpec, String> {
    let cron = args
        .get("cron")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let fire_at = args.get("fire_at").and_then(|v| v.as_i64());
    let fire_at_local = args
        .get("fire_at_local")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let timezone = args
        .get("timezone")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());

    // fire_at_local and timezone are a pair; either both or neither.
    match (fire_at_local, timezone) {
        (Some(_), None) => {
            return Err(
                "`timezone` is required when `fire_at_local` is set (e.g. \"America/New_York\")"
                    .into(),
            );
        }
        (None, Some(_)) => {
            return Err(
                "`fire_at_local` is required when `timezone` is set (e.g. \"2026-05-05 23:05\")"
                    .into(),
            );
        }
        _ => {}
    }
    let local_pair = fire_at_local.zip(timezone);

    // Exactly one of the three modes must be set.
    let mode_count = [cron.is_some(), fire_at.is_some(), local_pair.is_some()]
        .iter()
        .filter(|&&b| b)
        .count();
    if mode_count == 0 {
        return Err(
            "Pass `cron` (recurring), `fire_at` (one-shot UTC epoch), or `fire_at_local`+`timezone` (one-shot local time)".into(),
        );
    }
    if mode_count > 1 {
        return Err(
            "Pass exactly one of `cron`, `fire_at`, or `fire_at_local`+`timezone` — not multiple"
                .into(),
        );
    }

    if let Some(c) = cron {
        let next_fire_at = scheduler::compute_next_fire_at(c, now_secs)
            .map_err(|e| format!("Invalid cron expression: {}", e))?;
        return Ok(FireSpec::Recurring {
            cron: c.to_string(),
            next_fire_at,
        });
    }
    if let Some(t) = fire_at {
        if t <= now_secs {
            return Err(format!(
                "fire_at must be in the future (got {}, current epoch {})",
                t, now_secs
            ));
        }
        return Ok(FireSpec::Oneshot {
            fire_at: t,
            local: None,
        });
    }
    // Local + timezone path.
    let (local_str, tz_str) = local_pair.expect("mode_count check above ensures one mode is set");
    let epoch = local_to_utc_epoch(local_str, tz_str)?;
    if epoch <= now_secs {
        return Err(format!(
            "fire_at_local resolves to {} ({}), which is not in the future (current epoch {})",
            epoch, local_str, now_secs
        ));
    }
    Ok(FireSpec::Oneshot {
        fire_at: epoch,
        local: Some((local_str.to_string(), tz_str.to_string())),
    })
}

/// Convert a naive local datetime in the given IANA zone to a UTC epoch
/// second. Pure helper so timezone-conversion failure modes (invalid
/// zone, bad format, DST ambiguity, DST gap) get unit-test coverage
/// independent of the broader `parse_fire_spec` flow.
///
/// Accepted local formats: `YYYY-MM-DD HH:MM` or `YYYY-MM-DD HH:MM:SS`.
fn local_to_utc_epoch(local_str: &str, tz_str: &str) -> Result<i64, String> {
    use chrono::NaiveDateTime;
    use std::str::FromStr;

    // Parse the IANA zone first — typo-aware error mentions the bad value.
    let tz = chrono_tz::Tz::from_str(tz_str).map_err(|_| {
        format!(
            "`timezone` must be an IANA zone name (e.g. \"America/New_York\"); got {:?}. \
             Abbreviations like \"EDT\" / \"PST\" are not accepted.",
            tz_str
        )
    })?;

    // Try seconds-precision first, fall back to minutes-precision.
    let naive = NaiveDateTime::parse_from_str(local_str, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(local_str, "%Y-%m-%d %H:%M"))
        .map_err(|e| {
            format!(
                "`fire_at_local` must be \"YYYY-MM-DD HH:MM\" or \"YYYY-MM-DD HH:MM:SS\"; got \
                 {:?} (parse error: {})",
                local_str, e
            )
        })?;

    // chrono-tz returns MappedLocalTime which surfaces DST edge cases
    // explicitly. We reject Ambiguous (fall-back overlap, e.g. 01:30 on
    // the night clocks fall back) and None (spring-forward gap, e.g.
    // 02:30 on the night clocks spring forward) — agents in those cases
    // should pass raw `fire_at` epoch.
    use chrono::offset::LocalResult;
    use chrono::TimeZone;
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) => Ok(dt.timestamp()),
        LocalResult::Ambiguous(_, _) => Err(format!(
            "`fire_at_local` {:?} is ambiguous in {} (DST fall-back overlap). \
             Pick a non-ambiguous local time or pass raw `fire_at` epoch.",
            local_str, tz_str
        )),
        LocalResult::None => Err(format!(
            "`fire_at_local` {:?} does not exist in {} (DST spring-forward gap). \
             Pick a different local time or pass raw `fire_at` epoch.",
            local_str, tz_str
        )),
    }
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let name = match args.get("name").and_then(|v| v.as_str()) {
        Some(n) if !n.is_empty() => n,
        _ => return ToolResult::Error("Missing or empty 'name'".into()),
    };
    let message = match args.get("message").and_then(|v| v.as_str()) {
        Some(m) if !m.is_empty() => m,
        _ => return ToolResult::Error("Missing or empty 'message'".into()),
    };

    // Resolve cron vs. fire_at — mutually exclusive, exactly one required.
    let now_secs = chrono::Utc::now().timestamp();
    let fire_spec = match parse_fire_spec(args, now_secs) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(e),
    };
    let next_fire_at = match &fire_spec {
        FireSpec::Recurring { next_fire_at, .. } => *next_fire_at,
        FireSpec::Oneshot { fire_at, .. } => *fire_at,
    };

    // Resolve target. Default to caller. Validate existence + non-terminated.
    let target_agent_id = args
        .get("target_agent_id")
        .and_then(|v| v.as_str())
        .unwrap_or(ctx.agent_id);
    match db::get_agent(ctx.pool, target_agent_id).await {
        Ok(Some(a)) => {
            if matches!(a.status, db::AgentStatus::Terminated) {
                return ToolResult::Error(format!(
                    "Target agent '{}' is terminated; schedule would never deliver",
                    target_agent_id
                ));
            }
        }
        Ok(None) => {
            return ToolResult::Error(format!("Target agent '{}' not found", target_agent_id));
        }
        Err(e) => return ToolResult::Error(format!("DB error resolving target: {}", e)),
    }

    let ephemeral = args
        .get("ephemeral")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let config = match &fire_spec {
        FireSpec::Recurring { cron, .. } => json!({
            "kind": "schedule",
            "oneshot": false,
            "cron": cron,
            "message": message,
            "enabled": true,
            "ephemeral": ephemeral,
        }),
        FireSpec::Oneshot { fire_at, .. } => json!({
            "kind": "schedule",
            "oneshot": true,
            "fire_at": fire_at,
            "message": message,
            "ephemeral": ephemeral,
        }),
    };
    let config_str = match serde_json::to_string(&config) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("Failed to serialize config: {}", e)),
    };

    // Persist the integration row.
    let integration = match db::create_integration(
        ctx.pool,
        "schedule",
        "schedule",
        name,
        &config_str,
        true, // discoverable
        "self_only",
        "agent",
        ctx.agent_id,
    )
    .await
    {
        Ok(i) => i,
        Err(e) => return ToolResult::Error(format!("Failed to create schedule: {}", e)),
    };

    // Set the initial next_fire_at — separate UPDATE since create_integration
    // is kind-agnostic and we want to keep its NULL-defaulting behaviour for
    // the non-schedule kinds.
    if let Err(e) = db::set_integration_next_fire_at(ctx.pool, &integration.id, next_fire_at).await
    {
        return ToolResult::Error(format!(
            "Schedule row created but failed to seed next_fire_at: {}",
            e
        ));
    }

    // Connect to the target agent so the scheduler tick can find the recipient.
    if let Err(e) = db::create_agent_integration(ctx.pool, target_agent_id, &integration.id).await {
        return ToolResult::Error(format!(
            "Schedule row created but failed to attach to target agent: {}",
            e
        ));
    }

    events::emit(
        ctx.events,
        SystemEvent::IntegrationCreated {
            id: integration.id.clone(),
            agent_id: target_agent_id.to_string(),
            kind: "schedule".to_string(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );

    let oneshot = matches!(fire_spec, FireSpec::Oneshot { .. });
    info!(
        agent_id = %ctx.agent_id,
        integration_id = %integration.id,
        target_agent_id = %target_agent_id,
        oneshot,
        next_fire_at,
        "create_schedule: registered"
    );

    // Round-trip the local form into the response when the agent used
    // `fire_at_local`+`timezone` — this lets the agent self-verify that
    // the conversion matched their intent. Closes the silent off-by-N
    // failure mode where the agent computes the wrong epoch and only
    // sees an opaque integer in the response. Raw-`fire_at` callers
    // see the original UTC-only note since Saturn doesn't know what local
    // time they had in mind.
    let local_form = if let FireSpec::Oneshot {
        local: Some((local_str, tz_str)),
        ..
    } = &fire_spec
    {
        Some((local_str.clone(), tz_str.clone()))
    } else {
        None
    };

    let note = if oneshot {
        match &local_form {
            Some((local_str, tz_str)) => format!(
                "One-shot schedule '{}' registered. Fires once at {} in {} (epoch {} UTC), then deleted. Verify this matches the time you intended — if it's off, you computed the timezone wrong.",
                name, local_str, tz_str, next_fire_at
            ),
            None => format!(
                "One-shot schedule '{}' registered. Fires once at epoch {} (UTC) and is then deleted.",
                name, next_fire_at
            ),
        }
    } else {
        format!(
            "Schedule '{}' registered. First fire at epoch {} (UTC). The target agent will receive the message automatically.",
            name, next_fire_at
        )
    };

    ToolResult::Success(json!({
        "status": "scheduled",
        "integration_id": integration.id,
        "target_agent_id": target_agent_id,
        "oneshot": oneshot,
        "next_fire_at": next_fire_at,
        "note": note,
    }))
}
