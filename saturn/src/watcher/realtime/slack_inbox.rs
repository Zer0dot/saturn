//! Slack grants identity only on a live authenticated Socket Mode event.
//! History is never an enrollment source. The code only exists here in transit.
use super::{
    incoming::{enqueue, notify, Incoming},
    slack::valid_id,
    *,
};
use crate::tools::mcp_catalog::slack::{dm, timestamp};
use sha2::{Digest, Sha256};
use sqlx::types::Json;
const INVALID: &str = "Invalid Slack identity or history";
const UNAVAILABLE: &str = "Slack inbox unavailable";
const CHANGED: &str = "Slack access changed";

use std::collections::{BTreeMap, BTreeSet};
#[derive(Default)]
struct Window {
    floor: String,
    seen: BTreeSet<String>,
}
impl Window {
    fn duplicate(&self, ts: &str) -> bool {
        ts <= self.floor.as_str() || self.seen.contains(ts)
    }
    fn record(&mut self, ts: &str) {
        self.seen.insert(ts.into());
        if self.seen.len() > 512 {
            self.floor = self.seen.pop_first().unwrap();
        }
    }
}
fn contains_code(text: &str) -> bool {
    text.as_bytes().windows(39).any(|w| {
        w[..7].eq_ignore_ascii_case(b"saturn-") && w[7..].iter().all(u8::is_ascii_hexdigit)
    })
}
struct Inbox<'a> {
    team: &'a str,
    bot: &'a str,
    windows: BTreeMap<String, Window>,
    threads: BTreeMap<String, Window>,
    failed: BTreeMap<String, (String, String)>,
}
impl Binding<'_> {
    async fn slack_api(
        &self,
        s: &Session<'_>,
        hp: &HttpPollConfig,
        path: &str,
    ) -> Result<Value, String> {
        let url = format!("https://slack.com/api/{path}");
        #[cfg(test)]
        let url = self.fixture.map_or(url, |base| format!("{base}/{path}"));
        let raw = chat_request(
            self.chat,
            &url,
            Some(s.bot),
            &hp.request.headers,
            (path == "auth.test").then(|| json!({})),
            Duration::from_secs(8),
        )
        .await?;
        let data: Value = serde_json::from_str(&raw).map_err(|_| INVALID)?;
        if data["ok"] != true {
            return Err("Check Slack bot token, workspace and app scopes".into());
        }
        Ok(data)
    }
    pub(super) async fn slack_identity(
        &self,
        s: &Session<'_>,
        hp: &HttpPollConfig,
    ) -> Result<(String, String), String> {
        if !self.watcher.config["common_install"]["revision"].is_string() {
            return Err("Reinstall Slack to enable private code pairing".into());
        }
        let data = self.slack_api(s, hp, "auth.test").await?;
        let team = data["team_id"]
            .as_str()
            .filter(|t| valid_id(t, "T"))
            .ok_or(INVALID)?;
        let bot = data["user_id"]
            .as_str()
            .filter(|t| valid_id(t, "UW"))
            .ok_or(INVALID)?;
        Ok((team.into(), bot.into()))
    }
    pub(super) async fn slack_inbox(
        &self,
        s: &Session<'_>,
        hp: HttpPollConfig,
        mut rx: mpsc::Receiver<Event>,
    ) -> Result<(), String> {
        let (team, bot) = s.slack.as_ref().ok_or(INVALID)?;
        let mut inbox = Inbox {
            windows: Default::default(),
            threads: Default::default(),
            failed: Default::default(),
            team,
            bot,
        };
        if !matches!(rx.recv().await, Some(Event::Ready)) {
            return Err("Slack handshake failed".into());
        }
        let row = db::get_integration(self.ctx.pool, &self.watcher.id)
            .await
            .map_err(|_| UNAVAILABLE)?
            .ok_or(CHANGED)?;
        let routes = &row.config["slack_routes"];
        if !routes.is_null() {
            if routes["team"] != *team {
                return Err(CHANGED.into());
            }
            let dms = routes["dm"]
                .as_object()
                .filter(|m| m.len() <= 9)
                .ok_or(INVALID)?;
            for (user, channel) in dms {
                let channel = channel.as_str().filter(|c| dm(c)).ok_or(INVALID)?;
                let cursor = routes["cursors"][channel]
                    .as_str()
                    .filter(|v| timestamp(v))
                    .ok_or(INVALID)?;
                if !allowed(&row.config, user) || self.current().await?.is_none() {
                    return Err(CHANGED.into());
                }
                inbox.threads.entry(channel.into()).or_default().floor = routes["thread_cursors"]
                    [channel]
                    .as_str()
                    .unwrap_or(cursor)
                    .into();
                inbox
                    .failed
                    .insert(channel.into(), (user.clone(), cursor.into()));
            }
        }
        inbox.recover(self, s, &hp).await?;
        let mut check = tokio::time::interval(Duration::from_secs(15));
        let mut retry = tokio::time::interval(Duration::from_secs(60));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        retry.tick().await;
        loop {
            tokio::select! {
                _=check.tick()=>if self.current().await?.is_none(){return Err(CHANGED.into())},
                _=retry.tick(),if !inbox.failed.is_empty()=>inbox.recover(self,s,&hp).await?,
                event=rx.recv()=>match event{None=>return Ok(()),Some(Event::Message(item))=>inbox.accept(self,&item,None).await?,_=>return Err(INVALID.into())}
            }
        }
    }
    // Slack returns newest first. Read a bounded gap before committing any
    // of it; use the oldest timestamp as the exclusive upper bound.
    async fn history(
        &self,
        s: &Session<'_>,
        hp: &HttpPollConfig,
        channel: &str,
        cursor: &str,
    ) -> Result<Vec<Value>, String> {
        let mut result = Vec::new();
        let mut upper = String::new();
        let mut bytes = 0;
        for _ in 0..10 {
            self.current().await?.ok_or(CHANGED)?;
            let mut path =
                format!("conversations.history?channel={channel}&limit=100&oldest={cursor}");
            if !upper.is_empty() {
                path.push_str(&format!("&latest={upper}"));
            }
            let page = self.slack_api(s, hp, &path).await?;
            let more = page["has_more"].as_bool().ok_or(INVALID)?
                || page["response_metadata"]["next_cursor"]
                    .as_str()
                    .is_some_and(|v| !v.is_empty());
            let items = page["messages"].as_array().ok_or(INVALID)?;
            if more && items.is_empty() {
                return Err(INVALID.into());
            }
            for item in items {
                let ts = item["ts"]
                    .as_str()
                    .filter(|v| timestamp(v))
                    .ok_or(INVALID)?;
                if ts <= cursor || (!upper.is_empty() && ts >= upper.as_str()) {
                    return Err(INVALID.into());
                }
                upper = ts.into();
                bytes += item.to_string().len();
                if bytes > 4 * 1024 * 1024 {
                    return Err(INVALID.into());
                }
                result.push(item.clone());
            }
            if !more {
                return Ok(result);
            }
        }
        Err(INVALID.into())
    }
}
fn allowed(cfg: &Value, user: &str) -> bool {
    cfg["slack_routes"]["owner"] == user
        || cfg["common_install"]["allowed_user_ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == user))
}
impl Inbox<'_> {
    async fn recover(
        &mut self,
        b: &Binding<'_>,
        s: &Session<'_>,
        hp: &HttpPollConfig,
    ) -> Result<(), String> {
        for (channel, (user, cursor)) in self.failed.clone() {
            let Ok(items) = b.history(s, hp, &channel, &cursor).await else {
                continue;
            };
            self.failed.remove(&channel);
            let window = self.windows.entry(channel.clone()).or_default();
            window.floor = cursor;
            for item in items.iter().rev() {
                if item["user"] == user {
                    self.accept(b, item, Some(&channel)).await?;
                }
            }
        }
        b.connected(!self.failed.is_empty()).await
    }
    async fn accept(
        &mut self,
        b: &Binding<'_>,
        item: &Value,
        history: Option<&str>,
    ) -> Result<(), String> {
        let (Some(user), Some(ts), Some(text), Some(channel)) = (
            item["user"].as_str(),
            item["ts"].as_str(),
            item["text"].as_str(),
            history.or(item["channel"].as_str()),
        ) else {
            return Ok(());
        };
        let Some(root) = super::slack::thread(item) else {
            return Ok(());
        };
        if !valid_id(user, "UW")
            || user == self.bot
            || user == "USLACKBOT"
            || !timestamp(ts)
            || !dm(channel)
            || text.trim().is_empty()
            || item["type"] != "message"
            || item.get("channel").is_some_and(|c| c != channel)
            || item.get("hidden").is_some_and(|v| v != false)
            || ["team", "user_team", "source_team"]
                .iter()
                .any(|k| item.get(*k).is_some_and(|v| v != self.team))
            || ["subtype", "bot_id", "bot_profile", "app_id"]
                .iter()
                .any(|k| !item[*k].is_null())
            || (history.is_some() && root != ts)
            || b.credentials
                .iter()
                .any(|(_, secret)| !secret.is_empty() && text.contains(secret))
        {
            return Ok(());
        }
        // conversations.history cannot replay replies. A later recovered
        // top-level DM (or failed recovery) must not mask queued thread events.
        let threaded = root != ts;
        let windows = if threaded {
            &self.threads
        } else {
            &self.windows
        };
        if (!threaded && self.failed.contains_key(channel))
            || windows.get(channel).is_some_and(|w| w.duplicate(ts))
        {
            return Ok(());
        }
        if b.current().await?.is_none() {
            return Err(CHANGED.into());
        }
        let mut tx = b
            .ctx
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|_| UNAVAILABLE)?;
        let Json(cfg): Json<Value> =
            sqlx::query_scalar("SELECT config FROM integrations WHERE id=? AND kind='watcher'")
                .bind(&b.watcher.id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|_| UNAVAILABLE)?;
        if cfg["common_install"] != b.watcher.config["common_install"]
            || cfg["enabled"] != true
            || cfg["persistent"] != true
        {
            return Err(CHANGED.into());
        }
        let mut routes = cfg["slack_routes"].clone();
        let pairing = routes.is_null();
        if pairing {
            let pair = &cfg["slack_pair"];
            if root != ts
                || history.is_some()
                || !text.starts_with("saturn-")
                || text.len() != 39
                || pair["expires"].as_i64().is_none_or(|end| end <= now())
                || pair["issued"]
                    .as_i64()
                    .is_none_or(|start| ts[..10].parse::<i64>().unwrap_or_default() < start)
                || pair["digest"] != format!("{:x}", Sha256::digest(text.as_bytes()))
            {
                return Ok(());
            }
            routes = json!({"team":self.team,"owner":user,"dm":{},"cursors":{}});
        } else if routes["team"] != self.team
            || !allowed(&cfg, user)
            || cfg["http_poll"]["cursor"]
                .as_str()
                .is_none_or(|baseline| ts <= baseline)
            || contains_code(text)
            || routes["dm"]
                .as_object()
                .is_none_or(|m| m.iter().any(|(u, c)| (u == user) != (c == channel)))
        {
            return Ok(());
        }
        routes["dm"][user] = json!(channel);
        let cursors = if threaded {
            "thread_cursors"
        } else {
            "cursors"
        };
        if routes[cursors][channel]
            .as_str()
            .is_none_or(|last| ts > last)
        {
            routes[cursors][channel] = json!(ts);
        }
        if pairing {
            self.threads.entry(channel.into()).or_default().floor = ts.into();
            routes["thread_cursors"][channel] = json!(ts);
        } else if threaded && routes["cursors"][channel].is_null() {
            // A newly allowlisted user's first event can itself be threaded.
            routes["cursors"][channel] = json!(ts);
        }
        sqlx::query("UPDATE integrations SET config=json_set(json_remove(config,'$.slack_pair'),'$.slack_routes',json(?)),updated_at=unixepoch() WHERE id=?").bind(routes.to_string()).bind(&b.watcher.id).execute(&mut *tx).await.map_err(|_|UNAVAILABLE)?;
        let message = if pairing {
            None
        } else {
            Some(
                enqueue(
                    &mut tx,
                    b.watcher,
                    &cfg,
                    &b.target.id,
                    Incoming {
                        source: "DM",
                        slack_thread: Some(root),
                        sender: user,
                        channel,
                        text,
                    },
                )
                .await?,
            )
        };
        let message = message.map(|(msg, reply)| {
            (
                msg,
                crate::tools::mcp_catalog::slack_status::Reservation::new(reply),
            )
        });
        tx.commit().await.map_err(|_| UNAVAILABLE)?;
        let window = if threaded {
            &mut self.threads
        } else {
            &mut self.windows
        }
        .entry(channel.into())
        .or_default();
        if history.is_some() || pairing {
            window.floor = ts.into();
        } else {
            window.record(ts);
        }
        if let Some((message, reply)) = message {
            crate::tools::mcp_catalog::slack_status::start(
                &b.watcher.id,
                channel,
                root,
                reply,
                b.session()?.bot,
                #[cfg(test)]
                b.fixture,
            );
            notify(b, message)
        }
        Ok(())
    }
}

#[test]
fn replay_window_accepts_reordered_messages_but_not_replays() {
    let mut w = Window::default();
    for ts in ["1800000000.000003", "1800000000.000002"] {
        assert!(!w.duplicate(ts));
        w.record(ts);
        assert!(w.duplicate(ts));
    }
    assert!(!contains_code("check saturn-app-client"));
    assert!(contains_code(&format!(
        "quoted SATURN-{} in text",
        "a".repeat(32)
    )));
}
