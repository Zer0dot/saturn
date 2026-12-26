//! The one way to get an agent's system prompt and tools for a request.
use super::ToolSet;
use crate::db::{self, Committed, Instructions, NewPrefix, PrefixRow};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::sync::Arc;

/// Facts rendered into an epoch, by [`super::NoticeKind::as_str`].
pub type Baked = Map<String, Value>;

/// How strictly the provider must treat thinking bound to another prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingMode {
    Strict,
    DropBlock,
}

impl BindingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::DropBlock => "drop_block",
        }
    }
}

/// An agent's current epoch.
#[derive(Clone)]
pub struct Prefix {
    /// Increases with every bump of any agent; compare for equality only.
    pub epoch: i64,
    pub system: Arc<str>,
    pub tools: Arc<ToolSet>,
    pub binding: BindingMode,
    pub baked: Baked,
    /// What this epoch's last turn sent.
    pub sent: Option<Sent>,
}

/// The last request an epoch sent, digested, to detect a prefix that changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub adapter: String,
    /// Projected messages the chain covers.
    pub len: i64,
    /// Rolling digest over the tools and those messages, the prompt first.
    pub chain: String,
}

/// A prefix built from live state, to be stored.
pub struct Rendered {
    pub system: String,
    pub tools: ToolSet,
    pub baked: Baked,
}

impl Sent {
    /// Hex digits of the rolling digest kept for the tools and each message.
    const LINK: usize = 8;

    /// Of a request to `adapter`, from the digests of its tools and messages.
    pub(crate) fn of<'a>(adapter: String, parts: impl Iterator<Item = &'a [u8; 32]>) -> Self {
        let (mut rolling, mut chain, mut len) = (Sha256::new(), String::new(), -1);
        for part in parts {
            rolling.update(part);
            chain.push_str(&hex::encode(rolling.clone().finalize())[..Self::LINK]);
            len += 1;
        }
        Self {
            adapter,
            len,
            chain,
        }
    }

    /// The first part of this that `now` changes or lacks. Other adapters get
    /// other bytes, so nothing is said about them.
    pub(crate) fn changed_in(&self, now: &Self) -> Option<String> {
        if self.adapter != now.adapter || now.chain.starts_with(&self.chain) {
            return None;
        }
        let [was, is] = [self, now].map(|sent| sent.chain.as_bytes().chunks(Self::LINK));
        let links = was.zip(is);
        let kept = links.take_while(|(was, is)| was == is).count();
        let message = kept.checked_sub(1);
        Some(message.map_or("tools".into(), |index| format!("message {index}")))
    }
}

impl Prefix {
    /// The agent's epoch as it stands; none when it has no readable one.
    pub(crate) async fn stored(
        pool: &SqlitePool,
        agent_id: &str,
    ) -> Result<Option<Self>, sqlx::Error> {
        let row = db::get_prefix(pool, agent_id).await?;
        Ok(row.and_then(|row| Self::from_row(row).ok()))
    }

    fn from_row(row: PrefixRow) -> std::io::Result<Self> {
        let sent = match (row.sent_adapter, row.sent_len, row.sent_chain) {
            (Some(adapter), Some(len), Some(chain)) => Some(Sent {
                adapter,
                len,
                chain,
            }),
            _ => None,
        };
        let binding = match row.binding.as_str() {
            "drop_block" => BindingMode::DropBlock,
            _ => BindingMode::Strict,
        };
        Ok(Self {
            epoch: row.epoch,
            system: row.system.into(),
            tools: ToolSet::from_body(&row.tools_digest, &row.tools).map_err(|error| {
                std::io::Error::other(format!(
                    "stored tool list is unreadable ({error}); \
                     editing the agent's instructions rebuilds it"
                ))
            })?,
            binding,
            baked: row.baked.0,
            sent,
        })
    }
}

/// The agent's stored prefix. `render` runs only when there is none or the
/// user's instructions changed; it must build from those it is given.
pub async fn ensure<E, F, Fut>(pool: &SqlitePool, agent_id: &str, render: F) -> Result<Prefix, E>
where
    E: From<sqlx::Error> + From<std::io::Error>,
    F: Fn(Instructions) -> Fut,
    Fut: std::future::Future<Output = Result<Rendered, E>>,
{
    let ensured = ensure_if(pool, agent_id, false, render).await?;
    Ok(ensured.expect("no turn keeps its own epoch from starting"))
}

/// [`ensure`], which with `idle` serves another agent: `None` when it needs a
/// new epoch but a turn of `agent_id` runs, which will start that itself.
pub(crate) async fn ensure_if<E, F, Fut>(
    pool: &SqlitePool,
    agent_id: &str,
    idle: bool,
    render: F,
) -> Result<Option<Prefix>, E>
where
    E: From<sqlx::Error> + From<std::io::Error>,
    F: Fn(Instructions) -> Fut,
    Fut: std::future::Future<Output = Result<Rendered, E>>,
{
    loop {
        let row = db::get_prefix(pool, agent_id).await?;
        let instructions = db::prefix_instructions(pool, agent_id).await?;
        let seen = row.as_ref().map(|row| row.epoch);
        if let Some(row) = row.filter(|row| row.instructions_digest == instructions.digest()) {
            return Ok(Some(Prefix::from_row(row)?));
        }
        let rendered = render(instructions.clone()).await?;
        let new = NewPrefix {
            instructions: &instructions,
            system: &rendered.system,
            tools: &rendered.tools.to_body().map_err(std::io::Error::from)?,
            baked: &rendered.baked,
            idle,
        };
        if db::commit_prefix(pool, agent_id, seen, new).await? == Committed::Busy {
            return Ok(None);
        }
    }
}

/// Starts a fork that inherits history on its parent's prefix; call it before
/// the fork's first turn. `false` when the parent has no epoch to share.
pub async fn for_fork(pool: &SqlitePool, parent: &str, fork: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let copied = db::copy_prefix_on(&mut tx, parent, fork).await?;
    tx.commit().await?;
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::ExecutorError;
    use crate::prefix::Route;
    use crate::test_support;
    use genai::chat::{ChatMessage, Tool};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn rendered(system: &str) -> Rendered {
        let routes = [("ping".to_string(), Route::Builtin)].into();
        let tools = vec![Tool::new("ping").with_description(system)];
        Rendered {
            system: system.into(),
            tools: ToolSet::new(tools, routes, Default::default()).unwrap(),
            baked: serde_json::from_value(serde_json::json!({"github": ["a/b"]})).unwrap(),
        }
    }

    /// Ensures with a renderer that states its instructions and call number.
    async fn ensure_counting(pool: &SqlitePool, id: &str, calls: &AtomicUsize) -> Prefix {
        ensure(pool, id, |instructions| async move {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            let Instructions { global, agent } = instructions;
            Ok::<_, ExecutorError>(rendered(&format!("{global}|{agent}|{call}")))
        })
        .await
        .unwrap()
    }

    /// A fork renders for `id`, whose status is `status` by the time it is done.
    async fn ensure_for_fork(pool: &SqlitePool, id: &str, status: &str) -> Option<Prefix> {
        let ensured = ensure_if(pool, id, true, |_| async {
            sqlx::query("UPDATE agents SET status = ? WHERE id = ?")
                .bind(status)
                .bind(id)
                .execute(pool)
                .await?;
            Ok::<_, ExecutorError>(rendered("shared"))
        });
        ensured.await.unwrap()
    }

    #[tokio::test]
    async fn no_epoch_is_started_for_another_agent_whose_turn_began() {
        let pool = test_support::pool().await;
        let id = &test_support::agent(&pool, "parent").await.id;
        assert!(ensure_for_fork(&pool, id, "executing").await.is_none());
        assert!(db::get_prefix(&pool, id).await.unwrap().is_none());
        let first = ensure_for_fork(&pool, id, "idle").await.unwrap();

        db::set_setting(&pool, "system_prompt_addendum", "edited")
            .await
            .unwrap();
        assert!(ensure_for_fork(&pool, id, "executing").await.is_none());
        let kept = db::get_prefix(&pool, id).await.unwrap().unwrap();
        assert_eq!(kept.epoch, first.epoch);
        let edited = ensure_for_fork(&pool, id, "idle").await.unwrap();
        assert!(edited.epoch > first.epoch);
    }

    #[tokio::test]
    async fn only_changed_instructions_or_compaction_render_again() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let calls = AtomicUsize::new(0);
        let first = ensure_counting(&pool, &id, &calls).await;
        assert_eq!(&*first.system, "||0");
        assert_eq!(
            first.tools.definitions()[0].description.as_deref(),
            Some("||0")
        );
        assert_eq!(first.tools.routes["ping"], Route::Builtin);
        assert_eq!(first.baked["github"], serde_json::json!(["a/b"]));
        assert_eq!((first.binding, &first.sent), (BindingMode::Strict, &None));

        let say = ChatMessage::user("hi");
        db::append_history_message(&pool, &id, &say, None, None)
            .await
            .unwrap();
        // An edit undone before the next request changes nothing.
        db::set_setting(&pool, "system_prompt_addendum", "edited")
            .await
            .unwrap();
        db::set_setting(&pool, "system_prompt_addendum", "")
            .await
            .unwrap();
        let same = ensure_counting(&pool, &id, &calls).await;
        assert_eq!((same.epoch, &*same.system), (first.epoch, "||0"));
        assert!(Arc::ptr_eq(&same.tools, &first.tools));

        db::set_setting(&pool, "system_prompt_addendum", "global")
            .await
            .unwrap();
        let edited = ensure_counting(&pool, &id, &calls).await;
        assert!(edited.epoch > first.epoch);
        assert_eq!(&*edited.system, "global||1");

        db::replace_history_with_summary(&pool, &id, &say)
            .await
            .unwrap();
        assert!(db::get_prefix(&pool, &id).await.unwrap().is_none());
        let compacted = ensure_counting(&pool, &id, &calls).await;
        assert!(compacted.epoch > edited.epoch, "an epoch is never reused");
        assert_eq!(&*compacted.system, "global||2");
        let row = db::get_prefix(&pool, &id).await.unwrap().unwrap();
        assert_eq!(row.reason, "compaction");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn concurrent_callers_and_late_edits_agree_on_one_epoch() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let calls = AtomicUsize::new(0);
        let (left, right) = tokio::join!(
            ensure_counting(&pool, &id, &calls),
            ensure_counting(&pool, &id, &calls)
        );
        assert_eq!((left.epoch, &left.system), (right.epoch, &right.system));

        // Instructions edited while the prompt renders are rendered again.
        let id = test_support::agent(&pool, "b").await.id;
        let (pool, calls) = (&pool, &AtomicUsize::new(0));
        let prefix = ensure(pool, &id, |instructions| async move {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                db::set_setting(pool, "system_prompt_addendum", "late").await?;
            }
            Ok::<_, ExecutorError>(rendered(&instructions.global))
        });
        assert_eq!(&*prefix.await.unwrap().system, "late");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_unreadable_epoch_is_never_rebuilt_and_a_failed_render_stores_nothing() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let failed = ensure(&pool, &id, |_| async {
            Err::<Rendered, _>(ExecutorError::Tool("offline".into()))
        });
        assert!(matches!(failed.await, Err(ExecutorError::Tool(_))));
        assert!(db::get_prefix(&pool, &id).await.unwrap().is_none());

        let calls = AtomicUsize::new(0);
        let first = ensure_counting(&pool, &id, &calls).await;
        sqlx::raw_sql(
            "INSERT INTO prefix_blobs VALUES ('older-format', '[]');
             UPDATE agent_prefix SET tools_digest = 'older-format'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let unread = ensure(&pool, &id, |_| async {
            Err::<Rendered, _>(ExecutorError::Tool("rendered".into()))
        });
        let error = unread.await.err().unwrap().to_string();
        assert!(error.contains("stored tool list is unreadable"), "{error}");
        let kept = db::get_prefix(&pool, &id).await.unwrap().unwrap();
        assert_eq!(kept.epoch, first.epoch);

        db::set_setting(&pool, "system_prompt_addendum", "edited")
            .await
            .unwrap();
        let edited = ensure_counting(&pool, &id, &calls).await;
        assert_eq!(&*edited.system, "edited||1");
    }

    #[test]
    fn the_first_part_that_changed_is_named() {
        let digest = |text: &str| Sha256::digest(text).into();
        let sent = |adapter: &str, tool: &str, texts: &[&str]| {
            let texts = texts.iter().copied();
            let parts: Vec<_> = std::iter::once(tool).chain(texts).map(digest).collect();
            Sent::of(adapter.into(), parts.iter())
        };
        let last = sent("a", "ping", &["one", "two"]);
        assert_eq!(last.len, 2);
        for (now, changed) in [
            (sent("a", "ping", &["one", "two"]), None),
            (sent("a", "ping", &["one", "two", "three"]), None),
            (sent("a", "ping", &["one", "2", "three"]), Some("message 1")),
            (sent("a", "ping", &["one"]), Some("message 1")),
            (sent("a", "pong", &["one", "two"]), Some("tools")),
            (sent("b", "pong", &["2"]), None),
        ] {
            assert_eq!(last.changed_in(&now).as_deref(), changed, "{now:?}");
        }
    }

    #[tokio::test]
    async fn a_fork_on_inherited_history_shares_its_parents_prefix() {
        let pool = test_support::pool().await;
        let parent = test_support::agent(&pool, "parent").await;
        let calls = AtomicUsize::new(0);
        let first = ensure_counting(&pool, &parent.id, &calls).await;
        let binding = BindingMode::DropBlock;
        db::set_prefix_binding(&pool, first.epoch, binding)
            .await
            .unwrap();
        let sent = Sent {
            adapter: "Anthropic".into(),
            len: 3,
            chain: "chain".into(),
        };
        db::record_sent_prefix(&pool, first.epoch, &sent)
            .await
            .unwrap();
        let resumed = ensure_counting(&pool, &parent.id, &calls).await;
        assert_eq!(resumed.sent, Some(sent));
        let (role, persona) = (Some("reviewer"), Some("persona"));
        let fork = db::create_ephemeral_agent(
            &pool,
            "skill",
            role,
            None,
            persona,
            None,
            None,
            None,
            &parent.id,
            Some(0),
        );
        let fork = fork.await.unwrap();
        assert!(for_fork(&pool, &parent.id, &fork.id).await.unwrap());

        let shared = ensure_counting(&pool, &fork.id, &calls).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the fork renders nothing");
        assert_ne!(shared.epoch, first.epoch);
        assert_eq!(shared.system, first.system);
        assert!(Arc::ptr_eq(&shared.tools, &first.tools));
        assert_eq!((shared.binding, shared.baked), (binding, first.baked));
        assert_eq!(shared.sent, None, "it has sent nothing itself");

        assert!(
            !for_fork(&pool, &parent.id, &fork.id).await.unwrap(),
            "kept"
        );
        let bare = test_support::agent(&pool, "bare").await;
        assert!(!for_fork(&pool, &bare.id, &fork.id).await.unwrap(), "none");
    }
}
