//! `get_timezone` agent tool: a user's IANA timezone, local time and UTC
//! offset (DST-aware), looked up by ID, ID prefix or name like `ask_user`.

use super::target_ref::{self, Resolved};
use super::{ToolContext, ToolOut};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let target = match args.get("user").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s.trim(),
        _ => return Err("Missing or empty 'user'".into()),
    };
    let user = match target_ref::resolve_user(ctx.pool, target).await? {
        Resolved::Found(user) => user,
        Resolved::NotFound => {
            return Err(format!(
                "No user found with id, unique id prefix or display_name '{target}'.{}",
                target_ref::user_not_found_hint(target)
            )
            .into());
        }
        Resolved::Ambiguous(message) => return Err(message.into()),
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
                // Null makes the agent ask the user.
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

    Ok(json!({
        "user_id": user.id,
        "display_name": user.display_name,
        "timezone": user.timezone,
        "current_local_time": current_local_time,
        "utc_offset_minutes": utc_offset_minutes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::tools::dispatch::fixture::Fixture;

    #[tokio::test]
    async fn users_resolve_by_id_or_name_and_unusable_timezones_read_as_null() {
        let f = Fixture::new().await;
        let mut ids = Vec::new();
        for (name, timezone) in [
            ("Alice", Some("Asia/Kolkata")),
            ("Bob", None),
            ("Corrupt", Some("Mars/Base")),
        ] {
            let id = db::create_user(&f.pool, name).await.unwrap().id;
            db::set_user_timezone(&f.pool, &id, timezone).await.unwrap();
            ids.push(id);
        }
        for (user, id, name, timezone, offset) in [
            (
                ids[0].as_str(),
                &ids[0],
                "Alice",
                json!("Asia/Kolkata"),
                json!(330),
            ),
            (
                " Alice ",
                &ids[0],
                "Alice",
                json!("Asia/Kolkata"),
                json!(330),
            ),
            (&ids[1][..8], &ids[1], "Bob", Value::Null, Value::Null),
            ("Bob", &ids[1], "Bob", Value::Null, Value::Null),
            (
                "Corrupt",
                &ids[2],
                "Corrupt",
                json!("Mars/Base"),
                Value::Null,
            ),
        ] {
            let mut found = f
                .run("agent", "get_timezone", json!({"user": user}))
                .await
                .unwrap();
            let local_time = found["current_local_time"].take();
            assert_eq!(local_time.is_string(), offset.is_i64(), "{user}");
            let expected = json!({
                "user_id": id, "display_name": name, "timezone": timezone,
                "current_local_time": null, "utc_offset_minutes": offset,
            });
            assert_eq!(found, expected, "{user}");
        }
        let unknown = |user: &str, hint: &str| {
            format!(
                "No user found with id, unique id prefix or display_name '{user}'.{hint} A user \
                 who changed their name keeps their ID: use the one in `(human user:<ID>)` on \
                 the `From:` line of their messages."
            )
        };
        let prefix = &ids[0][..8];
        let named = db::create_user(&f.pool, prefix).await.unwrap().id;
        let ambiguous = format!(
            "'{prefix}' matches multiple users ({named} '{prefix}', {} 'Alice'); use a full ID \
             or more ID characters.",
            ids[0]
        );
        let short = " ID prefixes need at least 4 characters.";
        for (args, error) in [
            (json!({}), "Missing or empty 'user'".into()),
            (json!({"user": "  "}), "Missing or empty 'user'".into()),
            (json!({"user": "nobody"}), unknown("nobody", "")),
            (json!({"user": "zed"}), unknown("zed", short)),
            (json!({"user": "system"}), unknown("system", "")),
            (json!({"user": prefix}), ambiguous),
        ] {
            let result = f.run("agent", "get_timezone", args).await;
            assert_eq!(result, Err(error.into()));
        }
    }
}
