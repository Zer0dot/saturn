use super::{discord::snowflake, discord_policy::Policy};
use crate::db::{Integration, SqlitePool};
use serde_json::Value;
use sqlx::types::Json;

const INVALID: &str = "Chat sender requires its original active watcher and bot credential";
const INVALID_REPLY: &str = "Use a fresh reply_to ID from the source message";
const UNAVAILABLE: &str = "Chat destination unavailable";

fn canonical_uuid(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|uuid| !uuid.is_nil() && uuid.to_string() == id)
}

fn slack_id(id: &str, prefixes: &[u8]) -> bool {
    (2..=32).contains(&id.len())
        && prefixes.contains(&id.as_bytes()[0])
        && id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn slack_route(watcher: &Value, sender: &str, channel: &str) -> Option<(String, Option<String>)> {
    let routes = &watcher["slack_routes"];
    let owner = routes["owner"].as_str()?;
    let allowed = watcher["common_install"]["allowed_user_ids"].as_array()?;
    let pairs = routes["dm"].as_object()?;
    if watcher.get("slack_pair").is_some()
        || !slack_id(routes["team"].as_str()?, b"T")
        || !slack_id(owner, b"UW")
        || !slack_id(channel, b"D")
        || allowed.len() > 8
        || allowed
            .iter()
            .any(|id| id.as_str().is_none_or(|s| !slack_id(s, b"UW")))
        || (sender != owner && !allowed.iter().any(|id| id == sender))
        || pairs.get(sender)?.as_str()? != channel
        || pairs
            .iter()
            .any(|(user, dm)| user != sender && dm == channel)
    {
        return None;
    }
    Some((channel.into(), None))
}

fn reply_route(
    policy: Option<&Policy>,
    watcher: &Value,
    reply: &Value,
) -> Option<(String, Option<String>)> {
    let channel = reply["channel"].as_str()?;
    let sender = reply["sender"].as_str()?;
    let revision = reply["revision"].as_str()?;
    if !canonical_uuid(revision)
        || watcher["common_install"]["revision"] != revision
        || reply["expires"].as_i64()? <= chrono::Utc::now().timestamp()
    {
        return None;
    }
    let Some(policy) = policy else {
        let (channel, _) = slack_route(watcher, sender, channel)?;
        // Pre-threading one-use routes remain valid until their normal expiry.
        let thread = match reply.get("thread_ts") {
            None => None,
            Some(value) => Some(
                value
                    .as_str()
                    .filter(|v| super::slack::timestamp(v))?
                    .to_owned(),
            ),
        };
        return Some((channel, thread));
    };
    snowflake(channel).ok()?;
    snowflake(sender).ok()?;
    if !policy.allowed(sender) {
        return None;
    }
    if policy.channel_id.as_deref() == Some(channel) {
        return policy.shared().then(|| (channel.into(), None));
    }
    if !policy.dms() {
        return None;
    }
    let routes = &watcher["discord_routes"]["dm"];
    let listed = sender == policy.user_id || policy.allowed_user_ids.contains(sender);
    if (listed && routes[sender] != channel)
        || routes.as_object().is_some_and(|pairs| {
            pairs
                .iter()
                .any(|(user, dm)| (user == sender) != (dm == channel))
        })
    {
        return None;
    }
    Some((channel.into(), Some(sender.into())))
}

pub(crate) async fn destination(
    pool: &SqlitePool,
    node: &Integration,
    agent: &str,
    reply_to: Option<&str>,
) -> Result<(String, Option<String>), String> {
    if node.kind != "http"
        || node.created_by_kind != "agent"
        || node.created_by_id != agent
        || node.credential_id.is_some()
    {
        return Err(INVALID.into());
    }
    let install = &node.config["common_install"];
    let (policy, bot, replies) = match install["slug"].as_str() {
        Some("discord") => (
            Some(Policy::parse(install)?),
            "DISCORD_BOT_TOKEN",
            "discord_replies",
        ),
        Some("slack")
            if install.get("channel_id").is_none()
                && install["revision"].as_str().is_some_and(canonical_uuid) =>
        {
            (None, "SLACK_BOT_TOKEN", "slack_replies")
        }
        Some("slack") => return Err("Reinstall Slack to pair your account".into()),
        _ => return Err(INVALID.into()),
    };
    let lookup = node.config["credential_lookup_name"]
        .as_str()
        .ok_or(INVALID)?;
    let watcher_id = lookup
        .strip_prefix("watcher:")
        .and_then(|name| name.strip_suffix(bot)?.strip_suffix(':'))
        .filter(|id| !id.is_empty() && !id.contains(':'))
        .ok_or(INVALID)?;

    let token = match (
        policy.as_ref().is_none_or(|p| p.shared() || p.dms()),
        reply_to,
    ) {
        (true, Some(token)) if canonical_uuid(token) => Some(token),
        (false, None) => None,
        (false, Some(_)) => return Err("Omit reply_to for private Discord channels".into()),
        _ => return Err(INVALID_REPLY.into()),
    };
    // Keep policy, credential, attachment and route stable until consumption.
    let mut tx = if token.is_some() {
        pool.begin_with("BEGIN IMMEDIATE").await
    } else {
        pool.begin().await
    }
    .map_err(|_| UNAVAILABLE)?;
    let (Json(sender), Json(watcher), credential): (Json<Value>, Json<Value>, String) = sqlx::query_as(
        "SELECT s.config, w.config, c.id
         FROM integrations s JOIN integrations w ON w.created_by_id = s.created_by_id
         JOIN agent_integrations a ON a.integration_id = w.id AND a.agent_id = w.created_by_id
         JOIN credentials c ON c.name = ?
         WHERE s.id = ? AND s.kind = 'http' AND s.credential_id IS NULL
           AND w.id = ? AND w.kind = 'watcher' AND w.created_by_id = ?
           AND w.created_by_kind = 'agent' AND s.created_by_kind = 'agent'
           AND NOT EXISTS (SELECT 1 FROM credentials other WHERE other.name = c.name AND other.id != c.id)"
    )
    .bind(lookup)
    .bind(&node.id)
    .bind(watcher_id)
    .bind(agent)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| UNAVAILABLE)?
    .ok_or(INVALID)?;
    let refs = watcher["credential_refs"].as_array().ok_or(INVALID)?;
    if sender["credential_lookup_name"] != lookup
        || sender["common_install"] != *install
        || watcher["common_install"] != *install
        || watcher["enabled"] != true
        || watcher["persistent"] != true
        || refs.len() != if policy.is_some() { 1 } else { 2 }
        || !refs.iter().any(|r| {
            r["name"] == bot
                && r["source_credential_id"] == credential
                && r["source_credential_name"] == lookup
        })
    {
        return Err(INVALID.into());
    }
    if policy.is_none() {
        let app_name = format!("watcher:{watcher_id}:SLACK_APP_TOKEN");
        let app_id = sqlx::query_scalar::<_, String>(
            "SELECT id FROM credentials WHERE name = ? GROUP BY name HAVING COUNT(*) = 1",
        )
        .bind(&app_name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| UNAVAILABLE)?
        .ok_or(INVALID)?;
        if !refs.iter().any(|r| {
            r["name"] == "SLACK_APP_TOKEN"
                && r["source_credential_id"] == app_id
                && r["source_credential_name"] == app_name
        }) {
            return Err(INVALID.into());
        }
    }
    let route = if let Some(token) = token {
        let route = reply_route(policy.as_ref(), &watcher, &watcher[replies][token])
            .ok_or(INVALID_REPLY)?;
        let path = format!(r#"$.{replies}."{token}""#);
        let consumed = sqlx::query(
            "UPDATE integrations SET config = json_remove(config, ?), updated_at = unixepoch()
             WHERE id = ? AND json_extract(config, ?) > unixepoch()",
        )
        .bind(&path)
        .bind(watcher_id)
        .bind(format!("{path}.expires"))
        .execute(&mut *tx)
        .await
        .map_err(|_| UNAVAILABLE)?;
        if consumed.rows_affected() != 1 {
            return Err(INVALID_REPLY.into());
        }
        route
    } else {
        (policy.and_then(|p| p.channel_id).ok_or(INVALID)?, None)
    };
    tx.commit().await.map_err(|_| UNAVAILABLE)?;
    Ok(route)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use serde_json::json;

    struct Pair {
        pool: SqlitePool,
        agent: String,
        sender: Integration,
        watcher: Integration,
    }

    impl Pair {
        async fn new(mode: &str, allow_all: bool) -> Self {
            let mut install = json!({"slug":"discord","prefix":"discord","user_id":"456","discord_mode":mode,
                "revision":"ad541e59-a418-4aca-b025-0153b251a7dc","since":"100","allow_all":allow_all,"allowed_user_ids":[]});
            if mode != "dm" {
                install["channel_id"] = json!("123");
            }
            if mode != "private" && !allow_all {
                install["allowed_user_ids"] = json!(["789"]);
            }
            Self::install(install).await
        }

        async fn install(install: Value) -> Self {
            let slug = install["slug"].as_str().unwrap();
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap();
            db::run_migrations(&pool).await.unwrap();
            let agent = db::create_agent(&pool, "chat", None, None, None, None, None, None, false)
                .await
                .unwrap()
                .id;
            let owner = db::create_user(&pool, "owner").await.unwrap().id;
            let mut watcher = db::create_attached_integration(
                &pool,
                &db::NewAttachedIntegration::by_agent(
                    "watcher",
                    &format!("{slug}-watcher"),
                    "{}",
                    &agent,
                ),
            )
            .await
            .unwrap();
            let bot = if slug == "slack" {
                "SLACK_BOT_TOKEN"
            } else {
                "DISCORD_BOT_TOKEN"
            };
            let name = format!("watcher:{}:{bot}", watcher.id);
            let token = db::create_credential(&pool, &owner, &name, vec![0])
                .await
                .unwrap()
                .id;
            watcher.config = json!({"enabled":true,"persistent":true,"common_install":install,
                "credential_refs":[{"name":bot,"source_credential_name":name,"source_credential_id":token}]});
            if slug == "slack" {
                let app = format!("watcher:{}:SLACK_APP_TOKEN", watcher.id);
                let app_id = db::create_credential(&pool, &owner, &app, vec![1])
                    .await
                    .unwrap()
                    .id;
                watcher.config["credential_refs"].as_array_mut().unwrap().insert(0,json!({"name":"SLACK_APP_TOKEN","source_credential_name":app,"source_credential_id":app_id}));
            }
            let config = json!({"credential_lookup_name":name,"common_install":install});
            let sender = db::create_attached_integration(
                &pool,
                &db::NewAttachedIntegration::by_agent(
                    "http",
                    &format!("{slug}-tool"),
                    &config.to_string(),
                    &agent,
                ),
            )
            .await
            .unwrap();
            Pair {
                pool,
                agent,
                sender,
                watcher,
            }
        }

        async fn store(&self, config: &Value) {
            db::update_integration(
                &self.pool,
                &self.watcher.id,
                None,
                Some(&config.to_string()),
                None,
            )
            .await
            .unwrap();
        }

        async fn send(&self, token: Option<&str>) -> Result<(String, Option<String>), String> {
            destination(&self.pool, &self.sender, &self.agent, token).await
        }

        async fn resolve(&self, config: &Value) -> Result<(String, Option<String>), String> {
            self.store(config).await;
            self.send(None).await
        }
    }

    #[tokio::test]
    async fn private_sender_requires_the_active_attached_creator_pair() {
        let pair = Pair::new("private", false).await;
        let original = &pair.watcher.config;
        assert_eq!(pair.resolve(original).await.unwrap(), ("123".into(), None));
        assert!(pair.send(Some(TOKEN)).await.is_err());
        assert!(destination(&pair.pool, &pair.sender, "guest", None)
            .await
            .is_err());
        for (path, value) in [
            ("/enabled", json!(false)),
            ("/persistent", json!(false)),
            ("/common_install/channel_id", json!("999")),
            ("/credential_refs/0/source_credential_id", json!("other")),
            (
                "/credential_refs/0/source_credential_name",
                json!("watcher:other:DISCORD_BOT_TOKEN"),
            ),
            ("/credential_refs/0/name", json!("OTHER")),
        ] {
            let mut invalid = original.clone();
            *invalid.pointer_mut(path).unwrap() = value;
            assert!(pair.resolve(&invalid).await.is_err(), "{path}");
        }
        sqlx::query("DELETE FROM agent_integrations WHERE integration_id = ?")
            .bind(&pair.watcher.id)
            .execute(&pair.pool)
            .await
            .unwrap();
        assert!(pair.resolve(original).await.is_err());
    }

    const TOKEN: &str = "c309a156-b585-4d37-8233-bbecf2765486";
    const OTHER: &str = "81916baf-37a2-41d3-84ca-06f7c122586a";

    fn reply(channel: &str, sender: &str) -> Value {
        json!({"channel":channel,"sender":sender,"expires":chrono::Utc::now().timestamp()+3600,
            "revision":"ad541e59-a418-4aca-b025-0153b251a7dc"})
    }

    #[tokio::test]
    async fn concurrent_replies_consume_only_the_selected_source_once() {
        let pair = Pair::new("both", false).await;
        let mut config = pair.watcher.config.clone();
        config["discord_routes"] = json!({"dm":{"456":"222","789":"333"},"cursors":{}});
        config["discord_replies"][TOKEN] = reply("333", "789");
        config["discord_replies"][OTHER] = reply("123", "456");
        pair.store(&config).await;
        for invalid in [
            None,
            Some("123"),
            Some("*"),
            Some("00000000-0000-4000-8000-000000000000"),
        ] {
            assert!(pair.send(invalid).await.is_err());
        }
        let (a, b) = tokio::join!(pair.send(Some(TOKEN)), pair.send(Some(TOKEN)));
        assert_ne!(a.is_ok(), b.is_ok());
        assert_eq!(a.or(b).unwrap(), ("333".into(), Some("789".into())));
        assert_eq!(pair.send(Some(OTHER)).await.unwrap(), ("123".into(), None));
        assert!(pair.send(Some(OTHER)).await.is_err());
    }

    #[tokio::test]
    async fn replies_require_live_policy_and_the_original_allowed_pair() {
        let pair = Pair::new("dm", false).await;
        let mut config = pair.watcher.config.clone();
        config["discord_routes"] = json!({"dm":{"456":"222","789":"333","888":"444"}});
        let mut stale = reply("222", "456");
        stale["revision"] = json!(OTHER);
        let mut expired = reply("222", "456");
        expired["expires"] = json!(0);
        for invalid in [
            stale,
            expired,
            reply("333", "456"),
            reply("444", "888"),
            reply("222", "0456"),
            reply("000", "789"),
        ] {
            config["discord_replies"][TOKEN] = invalid;
            pair.store(&config).await;
            assert!(pair.send(Some(TOKEN)).await.is_err());
        }
        config["discord_replies"][TOKEN] = reply("222", "456");
        pair.store(&config).await;
        assert_eq!(
            pair.send(Some(TOKEN)).await.unwrap(),
            ("222".into(), Some("456".into()))
        );
    }

    #[tokio::test]
    async fn open_dms_allow_unlisted_sources_but_still_require_owner_pairing() {
        let pair = Pair::new("dm", true).await;
        let mut config = pair.watcher.config.clone();
        config["discord_replies"][TOKEN] = reply("222", "456");
        config["discord_replies"][OTHER] = reply("333", "999");
        pair.store(&config).await;
        assert!(pair.send(Some(TOKEN)).await.is_err());
        assert_eq!(
            pair.send(Some(OTHER)).await.unwrap(),
            ("333".into(), Some("999".into()))
        );
    }

    #[tokio::test]
    async fn shared_only_never_replies_to_dms_or_ambiguous_credentials() {
        let pair = Pair::new("shared", false).await;
        let mut config = pair.watcher.config.clone();
        config["discord_replies"][TOKEN] = reply("222", "456");
        config["discord_replies"][OTHER] = reply("123", "789");
        pair.store(&config).await;
        assert!(pair.send(Some(TOKEN)).await.is_err());
        let other = db::create_user(&pair.pool, "other").await.unwrap();
        let name = pair.sender.config["credential_lookup_name"]
            .as_str()
            .unwrap();
        db::create_credential(&pair.pool, &other.id, name, vec![1])
            .await
            .unwrap();
        assert!(pair.send(Some(OTHER)).await.is_err());
    }
    proptest::proptest! {
        #[test]
        fn slack_user_pairs_never_authorize_another_dm(user in "[UW][A-Z0-9]{1,31}", dm in "D[A-Z0-9]{1,30}") {
            let watcher = json!({"common_install":{"allowed_user_ids":[]},
                "slack_routes":{"team":"T1","owner":user,"dm":{(user.clone()):dm}}});
            proptest::prop_assert!(slack_route(&watcher,&user,&dm).is_some());
            let other = format!("{dm}X");
            proptest::prop_assert!(slack_route(&watcher,&user,&other).is_none());
        }
    }

    #[tokio::test]
    async fn slack_uses_each_authenticated_sender_route_once_in_either_credential_order() {
        let pair = Pair::install(json!({"slug":"slack","prefix":"slack","revision":"ad541e59-a418-4aca-b025-0153b251a7dc","allowed_user_ids":["W222"]})).await;
        let mut config = pair.watcher.config.clone();
        config["slack_routes"] =
            json!({"team":"T1","owner":"U111","dm":{"U111":"D1","W222":"D2"},"cursors":{}});
        config["slack_replies"][TOKEN] = reply("D1", "U111");
        config["slack_replies"][TOKEN]["thread_ts"] = json!("1710000000.000001");
        config["slack_replies"][OTHER] = reply("D2", "W222");
        for _ in 0..2 {
            pair.store(&config).await;
            assert!(pair.send(None).await.is_err());
            assert!(pair.send(Some("D1")).await.is_err());
            assert_eq!(
                pair.send(Some(TOKEN)).await.unwrap(),
                ("D1".into(), Some("1710000000.000001".into()))
            );
            assert!(pair.send(Some(TOKEN)).await.is_err());
            assert_eq!(pair.send(Some(OTHER)).await.unwrap(), ("D2".into(), None));
            config["credential_refs"].as_array_mut().unwrap().reverse();
        }
        for (path, value) in [
            ("/slack_routes/team", json!("U111")),
            ("/slack_routes/owner", json!("U333")),
            ("/slack_routes/dm/U111", json!("D9")),
            ("/slack_routes/dm/W222", json!("D1")),
            ("/credential_refs/0/source_credential_id", json!("other")),
            (&format!("/slack_replies/{TOKEN}/thread_ts"), json!("bad")),
            (&format!("/slack_replies/{TOKEN}"), reply("D2", "U111")),
        ] {
            let mut invalid = config.clone();
            *invalid.pointer_mut(path).unwrap() = value;
            pair.store(&invalid).await;
            assert!(pair.send(Some(TOKEN)).await.is_err(), "{path}");
        }
    }

    #[tokio::test]
    async fn slack_never_uses_a_legacy_manual_channel_or_an_unlisted_sender() {
        for install in [
            json!({"slug":"slack","prefix":"slack","channel_id":"D12345678"}),
            json!({"slug":"slack","prefix":"slack","revision":"ad541e59-a418-4aca-b025-0153b251a7dc","allowed_user_ids":[]}),
        ] {
            let pair = Pair::install(install).await;
            let mut config = pair.watcher.config.clone();
            config["slack_routes"] = json!({"team":"T1","owner":"U111","dm":{"U111":"D1","U222":"D12345678"},"cursors":{}});
            config["slack_replies"][TOKEN] = reply("D12345678", "U222");
            pair.store(&config).await;
            assert!(pair.send(None).await.is_err());
            assert!(pair.send(Some(TOKEN)).await.is_err());
        }
    }
}
