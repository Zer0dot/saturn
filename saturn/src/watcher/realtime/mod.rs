//! One outbound socket per installed chat watcher, owned by its existing
//! cancellable watcher slot. REST is for gap recovery, never a polling loop.
mod discord;
mod discord_inbox;
mod discord_message;
mod discord_routes;
mod incoming;
mod slack;
mod slack_inbox;
#[cfg(test)]
mod tests;
mod transport;

use super::{
    credentials::resolve_poll_credentials,
    outcome::{handle_error, handle_fire, Delivery, Failure},
    poll::{Poll, PollContext},
};
use crate::{
    api::integrations::{HttpPollConfig, WatcherConfig},
    db::{self, Integration},
    tools::{http_integration::chat_request, mcp_catalog::Chat},
};
use futures::{stream::FuturesUnordered, StreamExt};
use serde_json::{json, Value};
use std::{path::Path, time::Duration};
use tokio::sync::mpsc;
use tracing::instrument::WithSubscriber;
use transport::{connect, slack_open, Socket};

struct Session<'a> {
    bot: &'a str,
    app: Option<&'a str>,
    channel: &'a str,
    dms: bool,
    slack: Option<(String, String)>,
}

enum Event {
    Ready,
    DiscordReady(String),
    Message(Value),
}

struct Binding<'a> {
    ctx: &'a PollContext,
    watcher: &'a Integration,
    target: &'a db::Agent,
    workspace: Option<&'a Path>,
    credentials: &'a [(String, String)],
    chat: Chat,
    #[cfg(test)]
    fixture: Option<&'a str>,
}

pub(super) async fn run(p: &Poll<'_>, credentials: &[(String, String)], chat: Chat) {
    let binding = Binding {
        ctx: p.ctx,
        watcher: p.watcher,
        target: p.target,
        workspace: p.workspace,
        credentials,
        chat,
        #[cfg(test)]
        fixture: None,
    };
    if let Err(error) = binding.listen(p.cfg).await {
        // A healthy connection can last hours. Base retry on disconnection,
        // not the original scheduler tick, and use the latest error streak.
        if let Ok(Some(mut current)) = binding.current().await {
            current.interval_seconds = current.interval_seconds.max(5);
            let failure = Failure::new(error, "error", None);
            handle_error(
                &p.ctx.pool,
                &p.watcher.id,
                &current,
                now(),
                failure,
                credentials,
            )
            .await;
        }
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Binding<'_> {
    fn session(&self) -> Result<Session<'_>, String> {
        let token = |name: &str| {
            self.credentials
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, t)| t.as_str())
        };
        let bot = token(match self.chat {
            Chat::Discord => "DISCORD_BOT_TOKEN",
            Chat::Slack => "SLACK_BOT_TOKEN",
        })
        .ok_or("Missing bot token")?;
        self.chat.auth(bot)?;
        let install = &self.watcher.config["common_install"];
        let dms = matches!(self.chat, Chat::Discord)
            && crate::tools::mcp_catalog::discord_policy::Policy::parse(install)?.dms();
        Ok(Session {
            bot,
            dms,
            slack: None,
            app: token("SLACK_APP_TOKEN"),
            channel: install["channel_id"]
                .as_str()
                .or((dms || matches!(self.chat, Chat::Slack)).then_some(""))
                .ok_or("Missing chat channel")?,
        })
    }

    async fn listen(&self, cfg: &WatcherConfig) -> Result<(), String> {
        if !cfg.persistent {
            return Err("Chat requires persistent delivery".into());
        }
        let mut session = self.session()?;
        let hp = cfg
            .http_poll
            .as_deref()
            .ok_or("Missing recovery settings")?;
        self.chat.poll_url(&self.watcher.config, hp)?;
        if matches!(self.chat, Chat::Slack) {
            session.slack = Some(self.slack_identity(&session, hp).await?);
        }
        let (tx, rx) = mpsc::channel(64);
        // Drive protocol ACKs/heartbeats independently of REST and inbox IO.
        // Even verbose wire tracing must not record a ticket or IDENTIFY.
        let driver = async {
            let result = match self.chat {
                Chat::Slack => slack::run(&session, tx).await,
                Chat::Discord => discord::run(&session, tx).await,
            };
            // Drop the sender and drain already acknowledged messages first.
            Ok::<_, String>(result)
        }
        .with_subscriber(tracing::subscriber::NoSubscriber::default());
        let (result, ()) = tokio::try_join!(driver, self.consume(&session, hp.clone(), rx))?;
        result
    }

    // Recheck also on idle sockets: removal, retargeting, and token rotation
    // must retire the old session even if no provider traffic arrives.
    async fn current(&self) -> Result<Option<WatcherConfig>, String> {
        let pool = &self.ctx.pool;
        let id = &self.watcher.id;
        let Some(row) = db::get_integration(pool, id)
            .await
            .map_err(|_| "Watcher unavailable")?
        else {
            return Ok(None);
        };
        let cfg: WatcherConfig =
            serde_json::from_value(row.config.clone()).map_err(|_| "Invalid watcher settings")?;
        if !cfg.enabled
            || row.config["common_install"] != self.watcher.config["common_install"]
            || !db::get_agents_for_integration(pool, id)
                .await
                .map_err(|_| "Watcher target unavailable")?
                .iter()
                .any(|a| a.id == self.target.id && a.status != db::AgentStatus::Terminated)
        {
            return Ok(None);
        }
        let resolved =
            resolve_poll_credentials(pool, &self.ctx.credential_key, id, &cfg.credential_refs)
                .await?;
        if resolved.plaintext != self.credentials {
            return Ok(None);
        }
        Ok(Some(cfg))
    }

    async fn consume(
        &self,
        s: &Session<'_>,
        hp: HttpPollConfig,
        rx: mpsc::Receiver<Event>,
    ) -> Result<(), String> {
        if matches!(self.chat, Chat::Slack) {
            return self.slack_inbox(s, hp, rx).await;
        }
        let (tx, mut incoming) = mpsc::channel(16);
        // Keep polling in-flight receipts while the inbox is waiting for DB
        // access, even on a single-connection pool. No detached tasks.
        let settings = hp.clone();
        let worker = async {
            let mut receipts = FuturesUnordered::new();
            loop {
                tokio::select! {
                    _ = receipts.next(), if !receipts.is_empty() => (),
                    batch = incoming.recv(), if receipts.len() < 8 => match batch {
                        Some(payload) => receipts.push(self.receipt(s, &settings, payload)),
                        None => return receipts.collect::<Vec<_>>().await,
                    }
                }
            }
        };
        tokio::pin!(worker);
        tokio::select! {
            _ = &mut worker => Err("Receipt worker stopped".into()),
            result = self.ingest(s, hp, rx, tx) => {
                result?;
                let _ = tokio::time::timeout(Duration::from_secs(3), worker).await;
                Ok(())
            }
        }
    }

    async fn connected(&self, degraded: bool) -> Result<(), String> {
        let cfg = self.current().await?.ok_or("Chat session changed")?;
        let now = now();
        db::update_watcher_after_poll(
            &self.ctx.pool,
            &self.watcher.id,
            now,
            None,
            now,
            0,
            &json!(super::outcome::preserved_last_errors(&cfg)),
            None,
            &db::WatcherPollDiag {
                outcome: match (degraded, self.chat) {
                    (true, Chat::Slack) => "partial_slack_recovery",
                    (true, Chat::Discord) => "partial_discord_recovery",
                    (false, _) => "connected",
                },
                output: None,
                duration_ms: None,
            },
        )
        .await
        .map_err(|_| "Failed to record chat connection")?;
        Ok(())
    }
    async fn ingest(
        &self,
        s: &Session<'_>,
        mut hp: HttpPollConfig,
        mut rx: mpsc::Receiver<Event>,
        receipts: mpsc::Sender<String>,
    ) -> Result<(), String> {
        use crate::tools::mcp_catalog::{
            discord::{snowflake, verified_channel},
            discord_policy::Policy,
        };
        let policy = Policy::parse(&self.watcher.config["common_install"])?;
        if policy.shared() || policy.dms() {
            return self.discord_inbox(s, hp, rx, receipts, policy).await;
        }
        let bot_id = match rx.recv().await {
            Some(Event::DiscordReady(id)) => id,
            None => return Ok(()),
            _ => return Err("Missing Discord handshake".into()),
        };
        snowflake(&bot_id)?;
        let info = self.discord_rest(s, &hp, s.channel, None).await?;
        if !verified_channel(&info, s.channel, None) {
            return Err("Select a Discord server text channel".into());
        }
        // Subscribe first. Live messages queue while history is in flight.
        loop {
            let url = Chat::Discord.poll_url(&self.watcher.config, &hp)?;
            #[cfg(test)]
            let url = self.fixture.map(str::to_owned).unwrap_or(url);
            let body = chat_request(
                Chat::Discord,
                &url,
                Some(s.bot),
                &hp.request.headers,
                None,
                Duration::from_secs(10),
            )
            .await?;
            let items = serde_json::from_str::<Vec<Value>>(&body)
                .map_err(|_| "Invalid Discord message batch")?;
            let more = items.len() == 100;
            let prior = hp.cursor.clone();
            let batch = private_batch(&self.watcher.config, &hp, &bot_id, items)?;
            if let Some(payload) = self.accept(&mut hp, batch).await? {
                let _ = receipts.try_send(payload);
            }
            if !more || hp.cursor == prior {
                break;
            }
        }
        self.connected(false).await?;
        let mut check = tokio::time::interval(Duration::from_secs(15));
        // Live messages may arrive out of order above the recovery floor.
        let mut seen = std::collections::BTreeSet::new();
        let mut floor = hp.clone();
        loop {
            let item = tokio::select! {
                _ = check.tick() => {
                    self.current().await?.ok_or("Chat session changed")?;
                    continue;
                },
                event = rx.recv() => match event {
                    Some(Event::Message(item)) => item,
                    None => return Ok(()),
                    _ => return Err("Unexpected Discord handshake".into()),
                },
            };
            let Ok(id) = snowflake(item["id"].as_str().unwrap_or_default()) else {
                continue;
            };
            if item["channel_id"] != s.channel || seen.contains(&id) {
                continue;
            }
            if let Ok((Some(fire), Some(_))) =
                private_batch(&self.watcher.config, &floor, &bot_id, vec![item])
            {
                let high = id.max(snowflake(hp.cursor.as_deref().unwrap_or_default())?);
                if let Some(payload) = self
                    .accept(&mut hp, (Some(fire), Some(high.to_string())))
                    .await?
                {
                    if receipts.try_send(payload).is_err() {
                        tracing::warn!(integration_id=%self.watcher.id,"Chat receipt capacity reached");
                    }
                }
                seen.insert(id);
                if seen.len() > 512 {
                    floor.cursor = seen.pop_first().map(|k| k.to_string());
                }
            }
        }
    }

    async fn accept(
        &self,
        hp: &mut HttpPollConfig,
        (fire, next): (Option<String>, Option<String>),
    ) -> Result<Option<String>, String> {
        let Some(next) = next else { return Ok(None) };
        let previous = hp.cursor.as_deref().ok_or("Missing chat cursor")?;
        let cfg = self.current().await?.ok_or("Chat session changed")?;
        if !cfg.persistent {
            return Err("Chat requires persistent delivery".into());
        }
        if let Some(payload) = &fire {
            if self
                .credentials
                .iter()
                .any(|(_, secret)| !secret.is_empty() && payload.contains(secret))
            {
                return Err("Blocked credential in chat message".into());
            }
            let poll = Poll {
                ctx: self.ctx,
                watcher: self.watcher,
                target: self.target,
                cfg: &cfg,
                workspace: self.workspace,
                now_secs: now(),
            };
            let delivery = Delivery::Chat {
                previous,
                next: &next,
            };
            let delivered = handle_fire(
                &poll,
                payload.as_bytes().to_vec(),
                Duration::ZERO,
                self.credentials,
                Some(delivery),
            )
            .await;
            if !delivered {
                return Err("Chat inbox unavailable".into());
            }
        } else if !matches!(
            db::advance_communication_poll_cursor(
                &self.ctx.pool,
                &self.watcher.id,
                previous,
                &next
            )
            .await,
            Ok(true)
        ) {
            return Err("Chat cursor changed".into());
        }
        hp.cursor = Some(next);
        Ok(fire)
    }

    async fn receipt(&self, s: &Session<'_>, hp: &HttpPollConfig, payload: String) {
        let channel = if s.dms || payload.bytes().all(|b| b.is_ascii_digit()) {
            &payload
        } else {
            s.channel
        };
        let url = format!("https://discord.com/api/v10/channels/{channel}/typing");
        #[cfg(test)]
        let url = self.fixture.map_or(url, |base| format!("{base}/receipt"));
        if !matches!(self.current().await, Ok(Some(_))) {
            return;
        }
        if chat_request(
            self.chat,
            &url,
            Some(s.bot),
            &hp.request.headers,
            Some(json!({})),
            Duration::from_secs(3),
        )
        .await
        .is_err()
        {
            tracing::warn!(integration_id=%self.watcher.id,"chat receipt failed; check bot scopes");
        }
    }
}

fn private_batch(
    config: &Value,
    hp: &HttpPollConfig,
    bot_id: &str,
    mut items: Vec<Value>,
) -> Result<(Option<String>, Option<String>), String> {
    // Keep skipped rows for pagination, even on an entire unmentioned page.
    for item in &mut items {
        if discord_message::parse(item, bot_id).is_some_and(|msg| msg.mentions_bot) {
            continue;
        }
        if let Some(content) = item.get_mut("content") {
            *content = Value::String(String::new());
        }
    }
    Chat::Discord.process(config, hp, &Value::Array(items).to_string())
}

#[test]
fn private_discord_advances_past_unmentioned_history_but_only_delivers_real_mentions() {
    let config = json!({"common_install":{"slug":"discord","channel_id":"123","user_id":"456"}});
    let mut entry = crate::tools::mcp_catalog::find_by_slug("discord").unwrap();
    Chat::Discord
        .configure(&mut entry, &config["common_install"])
        .unwrap();
    let mut hp = entry.watcher.unwrap().http_poll.unwrap();
    hp.cursor = Some("100".into());
    let msg = |id: u64, text: &str, mentions: Value| json!({"id":id.to_string(),"channel_id":"123","type":19,"author":{"id":"456"},"content":text,"mentions":mentions});
    let page = (101..=200)
        .map(|id| msg(id, "reply only", json!([{"id":"55"}])))
        .collect();
    let (payload, cursor) = private_batch(&config, &hp, "55", page).unwrap();
    assert!(payload.is_none());
    assert_eq!(cursor.as_deref(), Some("200"));
    hp.cursor = cursor;
    let (payload, cursor) = private_batch(
        &config,
        &hp,
        "55",
        vec![
            msg(203, "<@55> fake", json!([])),
            msg(202, "<@55> hello", json!([{"id":"55"}])),
            msg(201, "<@66> other", json!([{"id":"66"}])),
        ],
    )
    .unwrap();
    assert_eq!(cursor.as_deref(), Some("203"));
    assert_eq!(
        serde_json::from_str::<Value>(&payload.unwrap()).unwrap(),
        json!([{"id":"202","text":"<@55> hello"}])
    );
}
