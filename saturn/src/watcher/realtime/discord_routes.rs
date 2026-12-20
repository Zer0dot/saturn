use super::{discord_message::Text, Binding};
use crate::db;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const INVALID: &str = "Invalid Discord routes";
const CHANGED: &str = "Discord watcher or routes changed";
const UNAVAILABLE: &str = "Discord routes unavailable";

#[derive(Default, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Routes {
    pub(super) dm: BTreeMap<String, String>,
    pub(super) cursors: BTreeMap<String, String>,
}

fn id(raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .ok()
        .filter(|&n| n != 0 && n.to_string() == raw)
        .ok_or_else(|| INVALID.into())
}

impl Routes {
    pub(super) fn load(watcher: &db::Integration) -> Result<Self, String> {
        Self::decode(&watcher.config)
    }

    fn decode(config: &Value) -> Result<Self, String> {
        let Some(value) = config.get("discord_routes") else {
            return Ok(Self::default());
        };
        let routes: Self = serde_json::from_value(value.clone()).map_err(|_| INVALID)?;
        for (key, value) in routes.dm.iter().chain(&routes.cursors) {
            id(key)?;
            id(value)?;
        }
        if routes.dm.values().collect::<BTreeSet<_>>().len() != routes.dm.len() {
            return Err(INVALID.into());
        }
        Ok(routes)
    }

    #[cfg(test)]
    pub(super) async fn pair(
        &mut self,
        pool: &db::SqlitePool,
        watcher: &db::Integration,
        user: &str,
        channel: &str,
    ) -> Result<(), String> {
        id(user)?;
        id(channel)?;
        if self.dm.iter().any(|(u, c)| (u == user) != (c == channel)) {
            return Err("Discord DM already paired".into());
        }
        let mut updated = self.clone();
        updated.dm.insert(user.into(), channel.into());
        self.commit(pool, watcher, updated, None).await.map(|_| ())
    }

    pub(super) async fn advance(
        &mut self,
        pool: &db::SqlitePool,
        watcher: &db::Integration,
        channel: &str,
        next: &str,
    ) -> Result<(), String> {
        id(channel)?;
        let previous = self
            .cursors
            .get(channel)
            .map(|s| id(s))
            .transpose()?
            .unwrap_or(0);
        if id(next)? < previous {
            return Err("Discord cursor would move backwards".into());
        }
        let mut updated = self.clone();
        updated.cursors.insert(channel.into(), next.into());
        self.commit(pool, watcher, updated, None).await.map(|_| ())
    }

    async fn commit(
        &mut self,
        pool: &db::SqlitePool,
        watcher: &db::Integration,
        updated: Self,
        delivery: Option<(&str, &Text)>,
    ) -> Result<Option<db::Message>, String> {
        // Compare JSON structurally under a write lock, including for retries.
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|_| UNAVAILABLE)?;
        let raw = sqlx::query_scalar::<_, String>(
            "SELECT config FROM integrations WHERE id = ? AND kind = 'watcher'",
        )
        .bind(&watcher.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| UNAVAILABLE)?
        .ok_or(CHANGED)?;
        let current: Value = serde_json::from_str(&raw).map_err(|_| INVALID)?;
        if current["enabled"] != true
            || current["persistent"] != true
            || current["common_install"]["slug"] != "discord"
            || current["common_install"] != watcher.config["common_install"]
            || Self::decode(&current)? != *self
        {
            return Err(CHANGED.into());
        }
        if updated != *self {
            sqlx::query(
                "UPDATE integrations SET config = json_set(config, '$.discord_routes', json(?)),
                 updated_at = unixepoch() WHERE id = ?",
            )
            .bind(serde_json::to_string(&updated).map_err(|_| INVALID)?)
            .bind(&watcher.id)
            .execute(&mut *tx)
            .await
            .map_err(|_| UNAVAILABLE)?;
        }
        let message = if let Some((target, text)) = delivery {
            let source = if current["common_install"]["channel_id"] == text.channel {
                "server channel"
            } else {
                "DM"
            };
            Some(
                super::incoming::enqueue(
                    &mut tx,
                    watcher,
                    &current,
                    target,
                    super::incoming::Incoming {
                        slack_thread: None,
                        source,
                        sender: &text.sender,
                        channel: &text.channel,
                        text: &text.text,
                    },
                )
                .await?
                .0,
            )
        } else {
            None
        };
        tx.commit().await.map_err(|_| UNAVAILABLE)?;
        *self = updated;
        Ok(message)
    }

    pub(super) async fn deliver(
        &mut self,
        b: &Binding<'_>,
        updated: Self,
        text: &Text,
    ) -> Result<(), String> {
        let message = self
            .commit(b.ctx.pool, b.watcher, updated, Some((&b.target.id, text)))
            .await?
            .ok_or(CHANGED)?;
        super::incoming::notify(b, message);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    async fn fixture() -> (db::SqlitePool, db::Integration) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations(&pool).await.unwrap();
        let config = json!({"common_install":{"slug":"discord","revision":1},
            "enabled":true,"persistent":true,"http_poll":{"cursor":"100"}});
        let watcher = db::create_integration(
            &pool,
            "watcher",
            "watcher",
            "Discord",
            &config.to_string(),
            false,
            "self_only",
            "agent",
            "fixture",
        )
        .await
        .unwrap();
        (pool, watcher)
    }

    #[tokio::test]
    async fn discord_pairings_and_channel_cursors_survive_reconnect_without_rebinding() {
        let (pool, watcher) = fixture().await;
        let mut routes = Routes::load(&watcher).unwrap();
        routes.pair(&pool, &watcher, "1", "2").await.unwrap();
        routes.pair(&pool, &watcher, "1", "2").await.unwrap();
        assert!(routes.pair(&pool, &watcher, "1", "3").await.is_err());
        assert!(routes.pair(&pool, &watcher, "3", "2").await.is_err());
        routes.advance(&pool, &watcher, "2", "9").await.unwrap();
        routes.advance(&pool, &watcher, "2", "10").await.unwrap();
        routes.advance(&pool, &watcher, "2", "10").await.unwrap();
        assert!(routes.advance(&pool, &watcher, "2", "9").await.is_err());
        routes.advance(&pool, &watcher, "4", "5").await.unwrap();
        let row = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert!(Routes::load(&row).unwrap() == routes);
        assert_eq!(
            row.config["discord_routes"],
            json!({"dm":{"1":"2"},"cursors":{"2":"10","4":"5"}})
        );
        assert_eq!(row.config["http_poll"], watcher.config["http_poll"]);
    }

    #[tokio::test]
    async fn competing_sessions_and_stale_discord_policy_cannot_overwrite_routes() {
        let (pool, watcher) = fixture().await;
        let mut routes = Routes::load(&watcher).unwrap();
        let mut stale = routes.clone();
        routes.pair(&pool, &watcher, "1", "2").await.unwrap();
        assert!(stale.advance(&pool, &watcher, "2", "3").await.is_err());
        assert!(stale.cursors.is_empty());
        sqlx::query(
            "UPDATE integrations SET config = json_set(config, '$.common_install.revision', 2)",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(routes.pair(&pool, &watcher, "1", "2").await.is_err());
        assert!(routes.advance(&pool, &watcher, "2", "3").await.is_err());
        let row = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert!(Routes::load(&row).unwrap().cursors.is_empty());
        assert!(routes.cursors.is_empty());
    }

    #[tokio::test]
    async fn disabled_nonpersistent_or_deleted_watchers_reject_new_dm_routes() {
        let (pool, watcher) = fixture().await;
        let mut routes = Routes::load(&watcher).unwrap();
        for statement in [
            "UPDATE integrations SET config = json_set(config, '$.enabled', json('false'))",
            "UPDATE integrations SET config = json_set(config, '$.enabled', json('true'), '$.persistent', json('false'))",
            "DELETE FROM integrations",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
            assert!(routes.pair(&pool,&watcher,"1","2").await.is_err());
            assert!(routes.dm.is_empty());
        }
    }

    proptest! {
        #[test]
        fn discord_routes_require_canonical_nonzero_ids(raw in "[+0-9]{0,25}") {
            let config = json!({"discord_routes":{"dm":{},"cursors":{"2":raw}}});
            let valid = raw.parse::<u64>().is_ok_and(|n| n > 0) && !raw.starts_with(['0','+']);
            prop_assert_eq!(Routes::decode(&config).is_ok(),valid);
        }
    }
}
