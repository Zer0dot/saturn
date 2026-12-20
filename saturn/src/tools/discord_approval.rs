use super::{mcp_catalog::discord, ToolContext, ToolResult};
use crate::db::{self, Integration, MessageSender};
use crate::events::{self, IntegrationActor, SystemEvent};
use serde_json::{json, Value};
use sqlx::{types::Json, SqliteConnection, SqlitePool};

pub(crate) const PURPOSE: &str = "discord_access";
pub(crate) const SLACK_PURPOSE: &str = "slack_access";
const STALE: &str = "Access unchanged: installation changed. Request approval again.";

fn valid_id(id: &str, prefixes: &str) -> bool {
    (2..=32).contains(&id.len())
        && id.starts_with(|c: char| prefixes.contains(c))
        && id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn token_id<'a>(watcher: &str, config: &'a Value, key: &str) -> Option<&'a str> {
    let name = format!("watcher:{watcher}:{key}");
    let item = config["credential_refs"]
        .as_array()?
        .iter()
        .find(|r| r["name"] == key && r["source_credential_name"] == name)?;
    item["source_credential_id"].as_str()
}

#[derive(serde::Deserialize, serde::Serialize, PartialEq)]
struct SlackBinding {
    app: String,
    team: String,
    owner: String,
    dm: String,
}

impl SlackBinding {
    fn read(watcher: &str, config: &Value) -> Option<Self> {
        let routes = &config["slack_routes"];
        let owner = routes["owner"].as_str().filter(|id| valid_id(id, "UW"))?;
        let team = routes["team"].as_str().filter(|id| valid_id(id, "T"))?;
        let dm = routes["dm"][owner]
            .as_str()
            .filter(|id| valid_id(id, "D"))?;
        let app = token_id(watcher, config, "SLACK_APP_TOKEN")?;
        Some(Self {
            owner: owner.into(),
            team: team.into(),
            dm: dm.into(),
            app: app.into(),
        })
    }
}

pub(super) fn slack_patch(watcher: &Integration, args: &Value) -> Result<(Value, String), String> {
    let prior = &watcher.config["common_install"];
    if prior.get("channel_id").is_some()
        || !prior["revision"].is_string()
        || !prior["allowed_user_ids"].is_array()
    {
        return Err("Reinstall Slack and pair your account before editing access.".into());
    }
    let binding = SlackBinding::read(&watcher.id, &watcher.config)
        .ok_or("Finish Slack pairing before editing access.")?;
    if !args.as_object().is_some_and(|o| {
        o.keys()
            .all(|k| matches!(k.as_str(), "integration_id" | "allowed_user_ids"))
    }) {
        return Err(
            "For Slack access submit only allowed_user_ids. Slack does not support allow_all."
                .into(),
        );
    }
    let ids: Vec<String> = serde_json::from_value(args["allowed_user_ids"].clone())
        .map_err(|_| "Expected Slack member IDs")?;
    if ids.len() > 8
        || ids
            .iter()
            .any(|id| !valid_id(id, "UW") || *id == binding.owner)
    {
        return Err(
            "Supply up to eight additional Slack member IDs (U… or W…), excluding the owner."
                .into(),
        );
    }
    let who = if ids.is_empty() {
        "owner only".into()
    } else {
        format!("owner plus {}", ids.join(", "))
    };
    let summary = format!("Replace Slack DM access for agent {} (watcher {}) with {who}? All senders reach the SAME agent and history. No privacy between senders. Slack messages do not authorize Saturn actions.",watcher.created_by_id,watcher.id);
    Ok((json!({"allowed_user_ids":ids}), summary))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Change {
    watcher: String,
    sender: String,
    credential: String,
    prior: Value,
    proposed: Value,
}

#[derive(serde::Deserialize)]
struct Grant {
    #[serde(flatten)]
    change: Change,
    slack: Option<SlackBinding>,
}

impl Change {
    fn purpose(&self) -> &'static str {
        if self.prior["slug"] == "slack" {
            SLACK_PURPOSE
        } else {
            PURPOSE
        }
    }

    // Runtime cursor and route updates are not policy edits. Compare only the
    // versioned install and its identity, retaining the latest runtime state.
    async fn owner(
        &self,
        conn: &mut SqliteConnection,
        agent: &str,
    ) -> Result<Option<(String, Option<SlackBinding>)>, sqlx::Error> {
        let slack = self.prior["slug"] == "slack";
        let key = if slack {
            "SLACK_BOT_TOKEN"
        } else {
            "DISCORD_BOT_TOKEN"
        };
        let name = format!("watcher:{}:{key}", self.watcher);
        let row: Option<(String, Json<Value>, Json<Value>)> = sqlx::query_as(
            "SELECT c.owner_user_id, w.config, s.config
             FROM integrations w JOIN integrations s ON s.created_by_id = w.created_by_id
             JOIN credentials c ON c.id = ? AND c.name = ? AND c.owner_user_id != ?
             WHERE w.id = ? AND s.id = ? AND w.kind = 'watcher' AND s.kind = 'http'
               AND w.created_by_kind = 'agent' AND s.created_by_kind = 'agent' AND w.created_by_id = ?
               AND s.credential_id IS NULL AND NOT EXISTS
                 (SELECT 1 FROM credentials other WHERE other.name = c.name AND other.id != c.id)",
        ).bind(&self.credential).bind(&name).bind(db::SYSTEM_USER_ID)
        .bind(&self.watcher).bind(&self.sender).bind(agent).fetch_optional(&mut *conn).await?;
        let Some((owner, Json(w), Json(s))) = row else {
            return Ok(None);
        };
        let matches = (slack || self.prior["slug"] == "discord")
            && self.proposed["slug"] == self.prior["slug"]
            && self.prior["prefix"] == self.proposed["prefix"]
            && w["common_install"] == self.prior
            && s["common_install"] == self.prior
            && w["credential_refs"]
                .as_array()
                .is_some_and(|refs| refs.len() == if slack { 2 } else { 1 })
            && token_id(&self.watcher, &w, key) == Some(self.credential.as_str())
            && s["credential_lookup_name"] == name;
        if !matches {
            return Ok(None);
        }
        if !slack {
            return Ok(Some((owner, None)));
        }
        let Some(binding) = SlackBinding::read(&self.watcher, &w) else {
            return Ok(None);
        };
        let owners: Vec<(String, String)> =
            sqlx::query_as("SELECT id, owner_user_id FROM credentials WHERE name = ?")
                .bind(format!("watcher:{}:SLACK_APP_TOKEN", self.watcher))
                .fetch_all(conn)
                .await?;
        if !matches!(owners.as_slice(),[(id,user)] if *id == binding.app && *user == owner) {
            return Ok(None);
        }
        Ok(Some((owner, Some(binding))))
    }

    async fn apply_slack(
        &self,
        conn: &mut SqliteConnection,
        binding: &SlackBinding,
    ) -> Result<(), sqlx::Error> {
        let Json(mut routes): Json<Value> = sqlx::query_scalar(
            "SELECT json_extract(config, '$.slack_routes') FROM integrations WHERE id = ?",
        )
        .bind(&self.watcher)
        .fetch_one(&mut *conn)
        .await?;
        let now = chrono::Utc::now();
        let cursor = format!("{}.{:06}", now.timestamp(), now.timestamp_subsec_micros());
        let dm = routes["dm"]
            .as_object_mut()
            .ok_or_else(|| sqlx::Error::Protocol("Invalid Slack routes".into()))?;
        dm.retain(|id, channel| {
            let permitted = |policy: &Value| {
                policy["allowed_user_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|v| v == id.as_str()))
            };
            id == &binding.owner
                || (permitted(&self.prior)
                    && permitted(&self.proposed)
                    && channel
                        .as_str()
                        .is_some_and(|v| valid_id(v, "D") && v != binding.dm))
        });
        let mut cursors = json!({});
        for channel in dm.values().filter_map(Value::as_str) {
            cursors[channel] = json!(cursor);
        }
        routes["thread_cursors"] = cursors.clone();
        routes["cursors"] = cursors;
        let install = self.proposed.to_string();
        sqlx::query(
            "UPDATE integrations SET updated_at = ?,
            next_fire_at = CASE WHEN json_extract(config, '$.enabled') THEN ? END,
            config = json_set(json_remove(config, '$.slack_replies'),
              '$.common_install', json(?), '$.slack_routes', json(?), '$.http_poll.cursor', ?)
            WHERE id = ?",
        )
        .bind(now.timestamp())
        .bind(now.timestamp())
        .bind(&install)
        .bind(routes.to_string())
        .bind(cursor)
        .bind(&self.watcher)
        .execute(&mut *conn)
        .await?;
        sqlx::query("UPDATE integrations SET updated_at = ?,
            config = json_set(json_remove(config, '$.slack_replies'), '$.common_install', json(?)) WHERE id = ?")
            .bind(now.timestamp()).bind(install).bind(&self.sender).execute(conn).await?;
        Ok(())
    }

    async fn apply(&self, conn: &mut SqliteConnection) -> Result<(), sqlx::Error> {
        let channel = self.proposed["channel_id"]
            .as_str()
            .or_else(|| self.proposed["user_id"].as_str());
        let url = discord::messages(channel.unwrap_or_default()).map_err(sqlx::Error::Protocol)?;
        let now = chrono::Utc::now();
        let cursor = ((now.timestamp_millis() - 1_420_070_400_000) as u64) << 22;
        let mut approved = self.proposed.clone();
        approved["since"] = json!(cursor.to_string());
        let install = approved.to_string();
        sqlx::query(
            "UPDATE integrations SET updated_at = ?,
            next_fire_at = CASE WHEN json_extract(config, '$.enabled') THEN ? END,
            config = json_set(json_remove(config, '$.discord_routes', '$.discord_replies'),
              '$.common_install', json(?), '$.http_poll.request.url', ?, '$.http_poll.cursor', ?)
            WHERE id = ?",
        )
        .bind(now.timestamp())
        .bind(now.timestamp())
        .bind(&install)
        .bind(format!("{url}?limit=100&after={{{{cursor}}}}"))
        .bind(cursor.to_string())
        .bind(&self.watcher)
        .execute(&mut *conn)
        .await?;
        sqlx::query("UPDATE integrations SET updated_at = ?,
            config = json_set(json_remove(config, '$.discord_routes', '$.discord_replies'), '$.common_install', json(?), '$.url', ?)
            WHERE id = ?")
            .bind(now.timestamp()).bind(install).bind(url).bind(&self.sender).execute(conn).await?;
        Ok(())
    }
}

async fn create(
    pool: &SqlitePool,
    agent: &str,
    change: &Change,
    question: &str,
) -> Result<Option<db::Callback>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let Some((owner, slack)) = change.owner(&mut conn, agent).await? else {
        return Ok(None);
    };
    let mut reference = json!(change);
    let mut question = question.to_string();
    if let Some(binding) = slack {
        reference["slack"] = json!(binding);
        question = format!(
            "Slack workspace {}, paired owner {}. {question}",
            binding.team, binding.owner
        );
    }
    db::create_callback(
        &mut *conn,
        db::NewCallback {
            target_user: Some(&owner),
            question: Some(&question),
            options: Some(&["Approve".into(), "Deny".into()]),
            purpose: Some(change.purpose()),
            purpose_ref: Some(&reference.to_string()),
            ..db::NewCallback::new(&MessageSender::Agent(agent.to_owned()), None, 3600)
        },
    )
    .await
    .map(Some)
}

pub(crate) async fn request(
    ctx: &ToolContext<'_>,
    watcher: &Integration,
    sender: &Integration,
    proposed: Value,
    summary: String,
) -> ToolResult {
    let key = if proposed["slug"] == "slack" {
        "SLACK_BOT_TOKEN"
    } else {
        "DISCORD_BOT_TOKEN"
    };
    let Some(credential) = token_id(&watcher.id, &watcher.config, key) else {
        return ToolResult::Error("Finish bot token setup first.".into());
    };
    let change = Change {
        watcher: watcher.id.clone(),
        sender: sender.id.clone(),
        credential: credential.to_string(),
        prior: watcher.config["common_install"].clone(),
        proposed,
    };
    let callback = match create(ctx.pool, ctx.agent_id, &change, &summary).await {
        Ok(Some(cb)) => cb,
        Ok(None) => {
            return ToolResult::Error(
                "Cannot verify this installation. All tokens must belong to one owner.".into(),
            )
        }
        Err(e) => return ToolResult::Error(format!("Cannot request access approval: {e}")),
    };
    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(agent)) => agent.title,
        _ => ctx.agent_id.to_string(),
    };
    events::emit(
        ctx.events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: ctx.agent_id.to_string(),
            to: "user".into(),
        },
    );
    events::emit(
        ctx.events,
        SystemEvent::AgentAskUser {
            agent_id: ctx.agent_id.to_string(),
            agent_title,
            callback_id: callback.id.clone(),
            question: callback.question.unwrap_or(summary),
            options: callback.options.unwrap_or_default(),
            sub_questions: Vec::new(),
            target_user: callback.target_user_id,
            purpose: callback.purpose,
        },
    );
    ToolResult::Success(
        json!({"status":"approval_requested", "slug":change.prior["slug"], "callback_id":callback.id, "note":"No changes yet. Wait for the bot token owner's CallbackResponse."}),
    )
}

async fn resolve(
    pool: &SqlitePool,
    callback: &db::Callback,
    user: &str,
    payload: &str,
) -> Result<Option<(&'static str, Option<Change>)>, sqlx::Error> {
    let MessageSender::Agent(agent) = &callback.asker else {
        return Ok(None);
    };
    if callback.target_user_id.as_deref() != Some(user)
        || !matches!(callback.purpose.as_deref(), Some(PURPOSE | SLACK_PURPOSE))
        || callback.to_agent.is_some()
    {
        return Ok(None);
    }
    // The write reservation spans claim, owner and revision checks, and both updates.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !db::claim_callback_answer(&mut tx, &callback.id).await? {
        return Ok(None);
    }
    let outcome = if payload == "Approve" {
        let Grant { change, slack } =
            serde_json::from_str(callback.purpose_ref.as_deref().unwrap_or_default())
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        if callback.purpose.as_deref() == Some(change.purpose())
            && change
                .owner(&mut tx, agent)
                .await?
                .is_some_and(|(owner, binding)| owner == user && binding == slack)
        {
            if let Some(binding) = slack {
                change.apply_slack(&mut tx, &binding).await?;
            } else {
                change.apply(&mut tx).await?;
            }
            ("Approve", Some(change))
        } else {
            (STALE, None)
        }
    } else {
        ("Deny", None)
    };
    db::set_callback_response_payload(&mut *tx, &callback.id, outcome.0).await?;
    tx.commit().await?;
    Ok(Some(outcome))
}

pub(crate) async fn answer(
    state: &crate::api::AppState,
    callback: &db::Callback,
    user: &str,
    payload: &str,
) -> Result<Option<&'static str>, sqlx::Error> {
    // Serialize policy replacement with outbound owner sends.
    let change: Change = serde_json::from_str(callback.purpose_ref.as_deref().unwrap_or_default())
        .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
    let _guard = super::http_integration::private_artifact::lock_policy(&change.sender).await;
    let Some((answer, applied)) = resolve(&state.pool, callback, user, payload).await? else {
        return Ok(None);
    };
    if let (Some(change), MessageSender::Agent(agent)) = (applied, &callback.asker) {
        state.watcher.cancel(&change.watcher);
        for (id, kind) in [(change.watcher, "watcher"), (change.sender, "http")] {
            events::emit(
                &state.events,
                SystemEvent::IntegrationUpdated {
                    id,
                    agent_id: agent.clone(),
                    kind: kind.into(),
                    fields_changed: vec!["common_install".into()],
                    by: IntegrationActor::User(user.to_string()),
                },
            );
        }
    }
    Ok(Some(answer))
}

#[cfg(test)]
mod slack_tests;
#[cfg(test)]
mod tests;
