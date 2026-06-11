//! `get_timezone` agent tool — resolve a user's IANA timezone + current
//! local time + UTC offset.
//!
//! Used by agents converting time-shaped requests ("9am", "every Monday
//! morning") into UTC cron expressions for `create_schedule`. Defers to
//! `chrono-tz` for DST-aware offset computation; the caller does the offset
//! arithmetic when writing the cron expression.
//!
//! User lookup mirrors `ask_user`: accepts either a user_id or a
//! display_name (display names are UNIQUE per the schema).

use super::{ToolContext, ToolResult};
use crate::db;
use chrono::{Offset, Utc};
use chrono_tz::Tz;
use genai::chat::Tool;
use serde_json::{json, Value};
use std::str::FromStr;

pub fn tool() -> Tool {
    Tool::new("get_timezone")
        .with_description(
            "Look up a user's IANA timezone and their current local time. Use this BEFORE \
             writing a cron expression for `create_schedule` / `update_schedule` when the \
             user's request is in their local time ('9am', 'every Monday morning', \
             'in two hours'). The cron expression itself must be in UTC; you do the \
             offset arithmetic, this tool gives you the offset. \
             \
             Pass `user` as either the display_name (from the `From:` line of their \
             messages, e.g. \"Alice\" from `From: Alice (human user)`) or their user_id \
             if you have it. Returns `{user_id, display_name, timezone, current_local_time, \
             utc_offset_minutes}` — `timezone` and the time/offset fields are null when the \
             user has not set a timezone (in which case ask them via `ask_user` to clarify \
             what local timezone they meant before scheduling).",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "user": {
                    "type": "string",
                    "description": "User identifier — either display_name (e.g. \"Alice\") or user_id (UUID). Display names appear on every `From:` line of human-user messages."
                }
            },
            "required": ["user"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let target = match args.get("user").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s.trim(),
        _ => return ToolResult::Error("Missing or empty 'user'".into()),
    };

    // Try by ID first, then by display name (mirrors ask_user's resolution).
    let user = match db::get_user(ctx.pool, target).await {
        Ok(Some(u)) => Some(u),
        Ok(None) => match db::get_user_by_name(ctx.pool, target).await {
            Ok(u) => u,
            Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        },
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    let Some(user) = user else {
        return ToolResult::Error(format!(
            "No user found with id or display_name '{}'",
            target
        ));
    };

    let (current_local_time, utc_offset_minutes) = match user.timezone.as_deref() {
        Some(tz_name) => match Tz::from_str(tz_name) {
            Ok(tz) => {
                let now_utc = Utc::now();
                let now_local = now_utc.with_timezone(&tz);
                let offset_minutes = now_local.offset().fix().local_minus_utc() / 60;
                let local_str = now_local.format("%Y-%m-%d %H:%M:%S").to_string();
                (Some(local_str), Some(offset_minutes))
            }
            Err(_) => {
                // Stored value is corrupt — surface as null so the agent asks the user.
                tracing::warn!(
                    user_id = %user.id,
                    timezone = %tz_name,
                    "stored user timezone is not a valid IANA name"
                );
                (None, None)
            }
        },
        None => (None, None),
    };

    ToolResult::Success(json!({
        "user_id": user.id,
        "display_name": user.display_name,
        "timezone": user.timezone,
        "current_local_time": current_local_time,
        "utc_offset_minutes": utc_offset_minutes,
    }))
}
