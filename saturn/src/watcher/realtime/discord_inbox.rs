//! One receiving agent; independent replay windows and source-pinned reply
//! references for each channel. No Discord sender gains Saturn user authority.
use super::{
    discord_message::{parse, Text},
    discord_routes::Routes,
    *,
};
use crate::tools::mcp_catalog::{
    discord::{snowflake, verified_channel},
    discord_policy::Policy,
};
use std::collections::{BTreeMap, BTreeSet};

struct Inbox {
    policy: Policy,
    routes: Routes,
    bot_id: String,
    since: u64,
    floors: BTreeMap<String, u64>,
    seen: BTreeMap<String, BTreeSet<u64>>,
    acknowledged: BTreeSet<String>,
}

impl Binding<'_> {
    pub(super) async fn discord_rest(
        &self,
        s: &Session<'_>,
        hp: &HttpPollConfig,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, String> {
        let url = format!("https://discord.com/api/v10/channels/{path}");
        #[cfg(test)]
        let url = self.fixture.map_or(url, |base| format!("{base}/{path}"));
        let raw = chat_request(
            Chat::Discord,
            &url,
            Some(s.bot),
            &hp.request.headers,
            body,
            Duration::from_secs(8),
        )
        .await?;
        if raw.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&raw).map_err(|_| "Invalid Discord response".into())
    }
    pub(super) async fn discord_inbox(
        &self,
        s: &Session<'_>,
        mut hp: HttpPollConfig,
        mut rx: mpsc::Receiver<Event>,
        receipts: mpsc::Sender<String>,
        policy: Policy,
    ) -> Result<(), String> {
        let Some(Event::DiscordReady(bot_id)) = rx.recv().await else {
            return Err("Missing Discord handshake".into());
        };
        let since = snowflake(
            self.watcher.config["common_install"]["since"]
                .as_str()
                .unwrap_or_default(),
        )?;
        let mut inbox = Inbox {
            policy,
            routes: Routes::load(self.watcher)?,
            bot_id,
            since,
            floors: BTreeMap::new(),
            seen: BTreeMap::new(),
            acknowledged: BTreeSet::new(),
        };
        let mut channels: Vec<_> = inbox.policy.channel_id.iter().cloned().collect();
        channels.extend(inbox.routes.dm.values().cloned());
        self.recover_routes(s, &mut hp, &mut inbox, &receipts, channels)
            .await?;
        let mut retry = tokio::time::interval(Duration::from_secs(60));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        retry.tick().await;
        let mut check = tokio::time::interval(Duration::from_secs(15));
        loop {
            tokio::select! {
            _=retry.tick()=>{
              let failed:Vec<_>=inbox.floors.iter().filter(|(_,n)|**n==u64::MAX).map(|(c,_)|c.clone()).collect();
              if !failed.is_empty(){self.recover_routes(s,&mut hp,&mut inbox,&receipts,failed).await?;}
            },
            _=check.tick()=>{self.current().await?.ok_or("Chat session changed")?;},
            event=rx.recv()=>match event{
            None=>return Ok(()),
            Some(Event::Message(item))=>if let Some(text)=parse(&item,&inbox.bot_id){inbox.receive(self,s,&mut hp,&receipts,text,true).await?;},
            _=>return Err("Unexpected Discord handshake".into()),
            }
            }
        }
    }
    async fn recover_routes(
        &self,
        s: &Session<'_>,
        hp: &mut HttpPollConfig,
        inbox: &mut Inbox,
        receipts: &mpsc::Sender<String>,
        channels: Vec<String>,
    ) -> Result<(), String> {
        // Quarantine a failed route until retry. Never advance its cursor
        // from queued live events over an unverified gap.
        'route: for channel in channels {
            inbox.floors.insert(channel.clone(), u64::MAX);
            if inbox.policy.channel_id.as_ref() == Some(&channel)
                && !self
                    .discord_rest(s, hp, &channel, None)
                    .await
                    .is_ok_and(|info| verified_channel(&info, &channel, None))
            {
                tracing::warn!("Discord server channel unavailable; skipping this route");
                continue;
            }
            inbox.acknowledged.remove(&channel);
            let mut after = inbox.cursor(&channel)?;
            inbox.floors.insert(channel.clone(), after);
            loop {
                self.current().await?.ok_or("Chat session changed")?;
                let Ok(page) = self
                    .discord_rest(
                        s,
                        hp,
                        &format!("{channel}/messages?limit=100&after={after}"),
                        None,
                    )
                    .await
                else {
                    tracing::warn!("Discord history unavailable; skipping this route");
                    inbox.floors.insert(channel, u64::MAX);
                    continue 'route;
                };
                let items = page.as_array().ok_or("Invalid Discord history")?;
                let mut ordered = BTreeMap::new();
                for item in items {
                    if item["channel_id"] != channel {
                        return Err("Unexpected Discord channel".into());
                    }
                    let id = snowflake(item["id"].as_str().unwrap_or_default())?;
                    if id > after {
                        ordered.insert(id, item);
                    }
                }
                if ordered.is_empty() {
                    break;
                }
                for (id, item) in ordered {
                    after = id;
                    if let Some(text) = parse(item, &inbox.bot_id) {
                        inbox.receive(self, s, hp, receipts, text, false).await?;
                    }
                }
                inbox
                    .routes
                    .advance(&self.ctx.pool, self.watcher, &channel, &after.to_string())
                    .await?;
                if items.len() < 100 {
                    break;
                }
            }
            inbox.floors.insert(channel, after);
        }
        let degraded = inbox.floors.values().any(|n| *n == u64::MAX);
        let can_pair = inbox.policy.dms()
            && (inbox.policy.allow_all
                || inbox.routes.dm.len() < 1 + inbox.policy.allowed_user_ids.len());
        if degraded && !can_pair && inbox.floors.values().all(|n| *n == u64::MAX) {
            return Err("Discord channel unavailable; check server permissions".into());
        }
        self.connected(degraded).await
    }
}
impl Inbox {
    fn cursor(&self, channel: &str) -> Result<u64, String> {
        self.routes
            .cursors
            .get(channel)
            .map(|n| snowflake(n))
            .unwrap_or(Ok(self.since))
    }
    async fn receive(
        &mut self,
        b: &Binding<'_>,
        s: &Session<'_>,
        hp: &mut HttpPollConfig,
        receipts: &mpsc::Sender<String>,
        text: Text,
        live: bool,
    ) -> Result<(), String> {
        let channel = &text.channel;
        if text.id <= *self.floors.get(channel).unwrap_or(&self.since)
            || self
                .seen
                .get(channel)
                .is_some_and(|ids| ids.contains(&text.id))
        {
            return Ok(());
        }
        let dm = self.policy.channel_id.as_ref() != Some(channel);
        if dm {
            if !self.policy.dms() || !self.policy.allowed(&text.sender) {
                return Ok(());
            }
            match self.routes.dm.get(&text.sender) {
                Some(bound) if bound == channel => (),
                None if live => {
                    if !b
                        .discord_rest(s, hp, channel, None)
                        .await
                        .is_ok_and(|info| verified_channel(&info, channel, Some(&text.sender)))
                    {
                        return Ok(());
                    }
                    if self.routes.dm.values().any(|c| c == channel) {
                        return Ok(());
                    }
                }
                _ => return Ok(()),
            }
        } else if !self.policy.shared() || !text.mentions_bot || !self.policy.allowed(&text.sender)
        {
            return Ok(());
        }
        if b.credentials
            .iter()
            .any(|(_, token)| !token.is_empty() && text.text.contains(token))
        {
            return Ok(());
        }
        b.current().await?.ok_or("Chat session changed")?;
        let mut updated = self.routes.clone();
        if dm && !updated.dm.contains_key(&text.sender) {
            // Only eight additional wildcard channels are recovered. Keep
            // explicitly selected users and owner regardless of fan-out.
            let listed =
                |u: &str| u == self.policy.user_id || self.policy.allowed_user_ids.contains(u);
            if !listed(&text.sender) {
                let mut unknown: Vec<_> = updated
                    .dm
                    .iter()
                    .filter(|(u, _)| !listed(u))
                    .map(|(u, c)| (self.cursor(c).unwrap_or_default(), u.clone(), c.clone()))
                    .collect();
                if unknown.len() >= 8 {
                    unknown.sort();
                    let (_, user, old) = unknown.remove(0);
                    updated.dm.remove(&user);
                    updated.cursors.remove(&old);
                    self.seen.remove(&old);
                    self.floors.remove(&old);
                    self.acknowledged.remove(&old);
                }
            }
            updated.dm.insert(text.sender.clone(), channel.clone());
            self.floors.insert(channel.clone(), self.since);
        }
        updated.cursors.insert(
            channel.clone(),
            text.id.max(self.cursor(channel)?).to_string(),
        );
        self.routes.deliver(b, updated, &text).await?;
        if live || self.acknowledged.insert(channel.clone()) {
            let _ = receipts.try_send(channel.clone());
        }
        if live {
            self.record(channel, text.id);
        }
        Ok(())
    }
    fn record(&mut self, channel: &str, id: u64) {
        let seen = self.seen.entry(channel.into()).or_default();
        seen.insert(id);
        if seen.len() > 1024 {
            let floor = self.floors.entry(channel.into()).or_insert(self.since);
            *floor = (*floor).max(seen.pop_first().unwrap_or_default());
        }
    }
}
#[test]
fn discord_busy_channel_never_moves_another_routes_recovery_boundary() {
    let mut inbox = Inbox {
        policy: Policy::parse(&json!({"discord_mode":"both","channel_id":"123","user_id":"456"}))
            .unwrap(),
        routes: Routes::default(),
        bot_id: "55".into(),
        since: 100,
        floors: BTreeMap::from([("444".into(), 101)]),
        seen: BTreeMap::new(),
        acknowledged: BTreeSet::new(),
    };
    for id in 200..1300 {
        inbox.record("123", id)
    }
    assert_eq!(inbox.floors["123"], 275);
    assert_eq!(inbox.floors["444"], 101);
    assert_eq!(inbox.since, 100);
    assert_eq!(inbox.cursor("555").unwrap(), 100);
}
