//! `create_schedule` agent tool.
//!
//! Registers a schedule as a `kind = 'schedule'` integration attached to a
//! target agent (caller by default), fired by the dispatcher's scheduler
//! tick. Unlike HTTP integrations, schedules trigger inbound messages on a
//! cadence rather than exposing a callable tool — no `tool_name`.

use super::{integration_auth::create_attached_integration, Args, ToolContext, ToolOut};
use crate::db;
use crate::events::IntegrationActor;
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

/// Resolved fire spec: recurring cron with computed next-fire, or a
/// one-shot epoch (fire_at and fire_at_local+timezone both collapse here).
#[derive(Debug, PartialEq, Eq)]
pub enum FireSpec {
    Recurring {
        cron: String,
        next_fire_at: i64,
    },
    Oneshot {
        fire_at: i64,
        /// Set when the agent passed `fire_at_local`+`timezone`; echoed
        /// back in the response so the agent can spot-check the conversion.
        local: Option<(String, String)>,
    },
}

/// Parses and validates the cron / fire_at / fire_at_local+timezone args.
/// fire_at_local+timezone spares the LLM epoch math: chrono-tz converts here.
pub fn parse_fire_spec(args: &Value, now_secs: i64) -> Result<FireSpec, String> {
    let nonempty = |key: &str| args.opt_str(key).filter(|s| !s.is_empty());
    let cron = nonempty("cron");
    let fire_at = args.opt_i64("fire_at");
    let fire_at_local = nonempty("fire_at_local");
    let timezone = nonempty("timezone");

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

    let mode_count = [cron.is_some(), fire_at.is_some(), local_pair.is_some()]
        .into_iter()
        .filter(|&set| set)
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

/// Converts a naive local datetime in the given IANA zone to a UTC epoch
/// second. Accepts `YYYY-MM-DD HH:MM` or `YYYY-MM-DD HH:MM:SS`.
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

    // chrono-tz's MappedLocalTime surfaces DST edge cases: reject Ambiguous
    // (fall-back overlap) and None (spring-forward gap) — agents should
    // pass raw `fire_at` epoch in those cases instead.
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let name = args.nonempty_str("name")?;
    let message = args.nonempty_str("message")?;
    let fire_spec = parse_fire_spec(args, chrono::Utc::now().timestamp())?;
    let (oneshot, next_fire_at) = match &fire_spec {
        FireSpec::Recurring { next_fire_at, .. } => (false, *next_fire_at),
        FireSpec::Oneshot { fire_at, .. } => (true, *fire_at),
    };

    // Default target to caller; validate it exists and isn't terminated.
    let target_agent_id = args.opt_str("target_agent_id").unwrap_or(ctx.agent_id);
    let target = db::get_agent(ctx.pool, target_agent_id)
        .await
        .map_err(|e| format!("DB error resolving target: {}", e))?
        .ok_or_else(|| format!("Target agent '{}' not found", target_agent_id))?;
    if matches!(target.status, db::AgentStatus::Terminated) {
        return Err(format!(
            "Target agent '{}' is terminated; schedule would never deliver",
            target_agent_id
        )
        .into());
    }

    let ephemeral = args.bool_or("ephemeral", true);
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
    let config_str = config.to_string();

    // Attached to the target so the scheduler tick finds the recipient.
    let integration = create_attached_integration(
        ctx.pool,
        ctx.events,
        db::NewAttachedIntegration {
            agent_id: target_agent_id,
            next_fire_at: Some(next_fire_at),
            ..db::NewAttachedIntegration::by_agent("schedule", name, &config_str, ctx.agent_id)
        },
        IntegrationActor::Agent(ctx.agent_id.to_string()),
    )
    .await
    .map_err(|e| format!("Failed to create schedule: {}", e))?;

    info!(
        agent_id = %ctx.agent_id,
        integration_id = %integration.id,
        target_agent_id = %target_agent_id,
        oneshot,
        next_fire_at,
        "create_schedule: registered"
    );

    // Round-trip the local form when fire_at_local+timezone was used so the
    // agent can self-verify; raw-`fire_at` callers get a UTC-only note instead.
    let note = match &fire_spec {
        FireSpec::Oneshot {
            local: Some((local_str, tz_str)),
            ..
        } => format!(
            "One-shot schedule '{}' registered. Fires once at {} in {} (epoch {} UTC), then deleted. Verify this matches the time you intended — if it's off, you computed the timezone wrong.",
            name, local_str, tz_str, next_fire_at
        ),
        FireSpec::Oneshot { local: None, .. } => format!(
            "One-shot schedule '{}' registered. Fires once at epoch {} (UTC) and is then deleted.",
            name, next_fire_at
        ),
        FireSpec::Recurring { .. } => format!(
            "Schedule '{}' registered. First fire at epoch {} (UTC). The target agent will receive the message automatically.",
            name, next_fire_at
        ),
    };

    Ok(json!({
        "status": "scheduled",
        "integration_id": integration.id,
        "target_agent_id": target_agent_id,
        "oneshot": oneshot,
        "next_fire_at": next_fire_at,
        "note": note,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{agent, pool};
    use crate::tools::test_rig::Rig;

    #[tokio::test]
    async fn schedules_attach_to_a_live_target_and_default_to_forks() {
        let pool = pool().await;
        let caller = agent(&pool, "Caller").await;
        let (target, gone) = (agent(&pool, "Target").await, agent(&pool, "Gone").await);
        assert!(db::force_terminate_agent(&pool, &gone.id).await.unwrap());
        let rig = Rig::new(&pool);
        let schedule = |extra: Value| {
            let mut args = json!({"name": "s", "message": "wake"});
            let fields = extra.as_object().unwrap().clone();
            args.as_object_mut().unwrap().extend(fields);
            args
        };
        for (id, expected) in [
            ("nobody", "Target agent 'nobody' not found".to_string()),
            (
                &gone.id,
                format!(
                    "Target agent '{}' is terminated; schedule would never deliver",
                    gone.id
                ),
            ),
        ] {
            let args = schedule(json!({"cron": "0 0 9 * * *", "target_agent_id": id}));
            let refused = rig.run(&caller.id, "create_schedule", &args).await;
            assert_eq!(refused.unwrap_err().0, expected);
        }

        let recurring = json!({"cron": "0 0 9 * * *", "target_agent_id": target.id});
        let epoch = json!({"fire_at": 4_102_444_800i64, "ephemeral": false});
        let local = json!({"fire_at_local": "2100-01-01 00:00", "timezone": "UTC"});
        for (extra, recipient, ephemeral, oneshot, note) in [
            (recurring, &target.id, true, false, "First fire at epoch"),
            (
                epoch,
                &caller.id,
                false,
                true,
                "Fires once at epoch 4102444800 (UTC)",
            ),
            (
                local,
                &caller.id,
                true,
                true,
                "Fires once at 2100-01-01 00:00 in UTC (epoch 4102444800 UTC)",
            ),
        ] {
            let args = schedule(extra);
            let made = rig.run(&caller.id, "create_schedule", &args).await.unwrap();
            assert_eq!(made["status"], "scheduled");
            assert_eq!(made["target_agent_id"], json!(recipient));
            assert_eq!(made["oneshot"], oneshot);
            assert!(made["note"].as_str().unwrap().contains(note), "{made}");
            let attached = db::get_integrations_for_agent(&pool, recipient)
                .await
                .unwrap();
            let row = attached
                .iter()
                .find(|row| made["integration_id"] == json!(row.id));
            let row = row.expect("attached to the recipient");
            assert_eq!(row.config["ephemeral"], ephemeral);
            assert_eq!(json!(row.next_fire_at), made["next_fire_at"]);
        }
    }
}
