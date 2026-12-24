//! A delivery names its original human input, never the sender's latest task.
use super::{scout, store, Changes, Input, Scope, Snapshot};
use crate::approval::plain;
use crate::db;
use crate::events::SystemEvent;
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use tokio::sync::broadcast;
use tokio::time::{sleep, Duration};

fn db_error(_: sqlx::Error) -> String {
    "authorization state unavailable".into()
}

pub(crate) async fn start(
    pool: &SqlitePool,
    agent: &str,
    ids: &[&str],
    native: bool,
    factory: impl FnOnce() -> scout::Factory,
) -> sqlx::Result<Vec<String>> {
    let (users, stopped) = bind(pool, agent, ids).await?;
    if !users.is_empty() {
        schedule(pool, users, native, factory());
    }
    Ok(stopped)
}

fn schedule(pool: &SqlitePool, users: HashMap<String, i64>, native: bool, factory: scout::Factory) {
    for (user, through) in users {
        let (pool, factory) = (pool.clone(), factory.clone());
        tokio::spawn(async move {
            if drain(&pool, &user, through, native, &factory)
                .await
                .is_err()
            {
                tracing::warn!("authorization scout could not settle pending input");
            }
        });
    }
}

// An idle, filtered or interrupted recipient must not strand unprocessed input.
pub async fn recover_authorization(
    pool: SqlitePool,
    mut events: broadcast::Receiver<SystemEvent>,
    native: bool,
    factory: scout::Factory,
) {
    loop {
        let users = sqlx::query_as::<_, (String, i64)>(
            "SELECT user_id,max(seq) FROM authorization_inputs WHERE task IS NULL GROUP BY user_id",
        )
        .fetch_all(&pool)
        .await;
        match users {
            Ok(rows) if !rows.is_empty() => {
                schedule(&pool, rows.into_iter().collect(), native, factory.clone())
            }
            Ok(_) => (),
            Err(_) => tracing::warn!("authorization recovery unavailable"),
        }
        loop {
            match events.recv().await {
                Ok(SystemEvent::MessageSent {
                    sender: db::MessageSender::User(_),
                    ..
                })
                | Err(broadcast::error::RecvError::Lagged(_)) => break,
                Err(broadcast::error::RecvError::Closed) => return,
                Ok(_) => (),
            }
        }
        // Give normal dispatch first claim and coalesce a burst of sends.
        sleep(Duration::from_millis(250)).await;
    }
}

pub(crate) async fn finish(pool: &SqlitePool, agent: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM authorization_turns WHERE agent=?")
        .bind(agent)
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Binding {
    message: String,
    user_id: String,
    conversation: String,
    seq: i64,
    task: Option<String>,
}

async fn bind(
    pool: &SqlitePool,
    agent: &str,
    ids: &[&str],
) -> sqlx::Result<(HashMap<String, i64>, Vec<String>)> {
    let mut stopped = Vec::new();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let mut origins = BTreeSet::new();
    let mut users: HashMap<String, i64> = HashMap::new();
    let mut latest = None;
    let mut limits_only = false;
    for id in ids {
        let row: Option<Binding> = sqlx::query_as(
            "SELECT coalesce(l.origin,i.message) AS message,i.user_id,i.conversation,i.seq,CASE WHEN a.status='terminated' THEN 'stopped' ELSE i.task END AS task FROM messages m
             LEFT JOIN authorization_links l ON l.message=m.id
             JOIN authorization_inputs i ON i.message=CASE WHEN l.origin LIKE 'limits:%' THEN substr(l.origin,8) ELSE COALESCE(l.origin,m.id) END
             LEFT JOIN agents a ON a.id=i.conversation
             WHERE m.id=? AND m.to_agent=?",
        )
        .bind(id)
        .bind(agent)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(Binding {
            message: origin,
            user_id: user,
            conversation,
            seq,
            task,
        }) = row
        {
            if task.as_deref() == Some("stopped") {
                stopped.push((*id).to_owned());
                continue;
            }
            limits_only |= origin.starts_with("limits:");
            let origin = origin.trim_start_matches("limits:").to_owned();
            if origin == *id && task.is_none() {
                users
                    .entry(user.clone())
                    .and_modify(|s| *s = (*s).max(seq))
                    .or_insert(seq);
            }
            // Independent delegations may straddle a rotation, even from one sender.
            let delegated = (origin != *id).then_some(origin.clone());
            origins.insert(Some((user, conversation, delegated, task)));
            latest = latest.max(Some((seq, origin)));
        } else {
            origins.insert(None);
            if sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM authorization_links WHERE message=?)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?
            {
                latest = Some((i64::MAX, String::new()));
            }
        }
    }
    // A mixed task may share limits but its grants cannot be attributed.
    // Keep this distinction through delegation; message IDs are UUIDs.
    let same_conversation = origins.iter().all(|origin| {
        matches!(
            (origin, origins.first()),
            (Some((u,c,..)),Some(Some((user,conversation,..)))) if u==user && c==conversation
        )
    });
    let origin = if origins.len() > 1 && !same_conversation {
        Some(String::new())
    } else if limits_only || origins.len() > 1 {
        latest.map(|(_, id)| format!("limits:{id}"))
    } else {
        latest.map(|(_, id)| id)
    };
    sqlx::query("DELETE FROM authorization_turns WHERE agent=?")
        .bind(agent)
        .execute(&mut *tx)
        .await?;
    if let Some(origin) = origin {
        sqlx::query("INSERT INTO authorization_turns(agent,origin) VALUES (?,?)")
            .bind(agent)
            .bind(origin)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok((users, stopped))
}

// Serialize per user in this process; revision checks also fence settings edits.
type Lock = tokio::sync::Mutex<()>;
fn lock(user: &str) -> Arc<Lock> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Weak<Lock>>>> = LazyLock::new(Mutex::default);
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, l| l.strong_count() > 0);
    if let Some(lock) = locks.get(user).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Lock::default());
    locks.insert(user.into(), Arc::downgrade(&lock));
    lock
}

#[derive(sqlx::FromRow)]
struct Pending {
    message: String,
    conversation: String,
    reply_to: Option<String>,
    priority: bool,
    auto: Option<bool>,
    payload: String,
    callback: Option<String>,
}

async fn pending(
    conn: &mut SqliteConnection,
    user: &str,
    through: i64,
) -> Result<Vec<Pending>, String> {
    let mut rows: Vec<Pending> = sqlx::query_as(
        "SELECT i.message,i.conversation,i.reply_to,i.auto,m.urgency='priority' priority,
         m.payload,CASE WHEN m.msg_type='callback_response' THEN m.callback_id END callback
         FROM authorization_inputs i JOIN messages m ON m.id=i.message
         WHERE i.user_id=? AND i.task IS NULL AND i.seq<=? ORDER BY i.seq LIMIT 128",
    )
    .bind(user)
    .bind(through)
    .fetch_all(conn)
    .await
    .map_err(db_error)?;
    if let Some(first) = rows.first() {
        let count = rows
            .iter()
            .take_while(|r| {
                r.conversation == first.conversation
                    && r.auto == first.auto
                    && !stop(&r.payload)
                    && r.priority == first.priority
                    && r.callback.is_none()
            })
            .count();
        rows.truncate(count.max(1));
    }
    Ok(rows)
}

async fn inputs(conn: &mut SqliteConnection, rows: &[Pending]) -> Result<Vec<Input>, String> {
    let mut inputs = Vec::new();
    for row in rows {
        let mut input = Input {
            id: row.message.clone(),
            text: row.payload.clone(),
            question: None,
            priority: row.priority,
        };
        if let Some(id) = &row.callback {
            let callback = db::get_callback(&mut *conn, id)
                .await
                .map_err(db_error)?
                .ok_or("missing question")?;
            let (text, question) = answer(callback).ok_or("invalid answer")?;
            input.text = text;
            input.question = Some(question);
        }
        inputs.push(input);
    }
    Ok(inputs)
}

fn answer(callback: db::Callback) -> Option<(String, String)> {
    let response = callback.response_payload?;
    let (questions, answers) = match callback.sub_questions {
        Some(qs) => {
            let items: Vec<serde_json::Value> = serde_json::from_str(&response).ok()?;
            if items.len() != qs.len()
                || items.iter().zip(&qs).any(|(item, q)| {
                    item.get("question")
                        .is_some_and(|label| label.as_str() != Some(&q.question))
                })
            {
                return None;
            }
            let answers = items
                .iter()
                .map(|v| Some(v.get("answer")?.as_str()?.to_owned()))
                .collect::<Option<Vec<_>>>()?;
            (qs, answers)
        }
        None => (
            vec![db::SubQuestion {
                question: callback.question?,
                options: callback.options.unwrap_or_default(),
            }],
            vec![response],
        ),
    };
    if questions.len() != answers.len() || questions.is_empty() {
        return None;
    }
    let mut context = Vec::new();
    let mut typed = Vec::new();
    for (q, a) in questions.into_iter().zip(answers) {
        if std::iter::once(&q.question)
            .chain(&q.options)
            .chain([&a])
            .any(|s| plain::has_bidi(s) || plain::has_bidi(&plain::rendered(s)))
        {
            return None;
        }
        let picked = q.options.iter().any(|o| o.trim() == a.trim());
        context.push(serde_json::json!({
            "question": plain::visible_text(&q.question),
            "options": q.options.iter().map(|o| plain::visible_text(o)).collect::<Vec<_>>(),
            "selected": picked.then(|| plain::visible_text(&a)),
        }));
        typed.push((!picked).then_some(a));
    }
    let text = if typed.iter().all(Option::is_none) {
        "[selection]".into()
    } else if typed.len() == 1 {
        typed.pop()??
    } else {
        serde_json::to_string(&typed).ok()?
    };
    Some((text, serde_json::to_string(&context).ok()?))
}

fn stop(text: &str) -> bool {
    let words = plain::one_line(text).to_ascii_lowercase();
    let command = words.trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace());
    let command = command.strip_prefix("please ").unwrap_or(command);
    matches!(
        command,
        "stop"
            | "pause"
            | "wait"
            | "stop now"
            | "pause now"
            | "stop please"
            | "wait please"
            | "pause please"
    )
}

pub(crate) async fn stop_on_input(
    conn: &mut SqliteConnection,
    interrupts: &crate::InterruptMap,
    message: &str,
    text: &str,
) -> sqlx::Result<db::StoppedRequests> {
    if !stop(text) {
        return Ok(Vec::new());
    }
    let origin = sqlx::query_as::<_,(String,String)>(
        "UPDATE authorization_inputs SET task='stopped' WHERE message=? RETURNING user_id,conversation",
    ).bind(message).fetch_optional(&mut *conn).await?;
    if let Some((user, conversation)) = origin {
        return store::stop(conn, interrupts, Some(&user), &conversation).await;
    }
    Ok(Vec::new())
}

async fn drain(
    pool: &SqlitePool,
    user: &str,
    through: i64,
    native: bool,
    factory: &scout::Factory,
) -> Result<(), String> {
    let _guard = lock(user).lock_owned().await;
    loop {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
        let rows = pending(&mut tx, user, through).await?;
        let Some(first) = rows.first() else {
            return Ok(());
        };
        let conversation = &first.conversation;
        if !first.auto.unwrap_or(native) {
            store::off(&mut tx, user, conversation).await?;
            settle(tx, &rows, "off").await?;
            continue;
        };
        let scope = store::current(&mut tx, user, conversation).await?;
        if let Some(origin) = &first.reply_to {
            let valid: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM authorization_inputs WHERE message=? AND task=? AND user_id=?)",
            )
            .bind(origin)
            .bind(&scope.task)
            .bind(user)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?;
            if !valid {
                // A late answer cannot grant here, but may withdraw standing consent.
                let batch = inputs(&mut tx, &rows).await.unwrap_or_default();
                store::apply(&mut tx, &scope, &batch, Err("expired question".into())).await?;
                settle(tx, &rows, "retired").await?;
                continue;
            }
        }
        let batch = inputs(&mut tx, &rows).await;
        if let Ok([input]) = batch.as_deref() {
            if stop(&input.text) {
                store::apply(
                    &mut tx,
                    &scope,
                    std::slice::from_ref(input),
                    Ok(Changes {
                        retire: true,
                        ..Default::default()
                    }),
                )
                .await?;
                settle(tx, &rows, "retired").await?;
                continue;
            }
        }
        // An autonomous question has no parent assignment. Start fresh under
        // its recipient so that Settings and Stop govern its descendants.
        let scope = if first.callback.is_some() && first.reply_to.is_none() {
            store::apply(
                &mut tx,
                &scope,
                batch.as_deref().unwrap_or_default(),
                Ok(Changes {
                    new_task: true,
                    ..Default::default()
                }),
            )
            .await?
        } else {
            scope
        };
        let mut agent = db::get_agent(&mut *tx, conversation)
            .await
            .map_err(db_error)?;
        // Snapshot the policy for this recipient, not the chat that started recovery.
        if let Some(chat) = agent.as_mut().filter(|a| a.approval_scout_model.is_none()) {
            chat.approval_scout_model =
                db::approval_scout_model(&mut *tx).await.map_err(db_error)?;
        }
        let before = store::snapshot(&mut tx, &scope).await;
        let prefilter = store::prefilter(&mut tx, user).await?;
        tx.commit().await.map_err(db_error)?;
        let changes = match (&before, &batch, agent) {
            (Ok(snapshot), Ok(inputs), Some(agent)) => {
                scout::run(&factory(&agent), snapshot, inputs, prefilter).await
            }
            _ => Err("authorization context unavailable".into()),
        };
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
        // A concurrent Stop, edit, deletion or change to Off wins over this result.
        let head = pending(&mut tx, user, through).await?;
        if !head
            .iter()
            .map(|r| (&r.message, r.auto))
            .eq(rows.iter().map(|r| (&r.message, r.auto)))
        {
            continue;
        }
        let now = store::current(&mut tx, user, conversation).await?;
        let task = if now != scope || store::snapshot(&mut tx, &now).await != before {
            store::apply(&mut tx, &now, &[], Err("concurrent edit".into())).await?;
            "retired".to_owned()
        } else {
            let batch = batch.unwrap_or_default();
            store::apply(&mut tx, &scope, &batch, changes).await?.task
        };
        settle(tx, &rows, &task).await?;
    }
}

/// Assigns `rows` to `task` and commits.
async fn settle(
    mut tx: sqlx::Transaction<'_, sqlx::Sqlite>,
    rows: &[Pending],
    task: &str,
) -> Result<(), String> {
    for row in rows {
        let changed =
            sqlx::query("UPDATE authorization_inputs SET task=? WHERE message=? AND task IS NULL")
                .bind(task)
                .bind(&row.message)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
        if changed.rows_affected() != 1 {
            return Err("authorization input changed".into());
        }
    }
    tx.commit().await.map_err(db_error)
}

pub(crate) async fn snapshot(pool: &SqlitePool, agent: &str) -> Option<Snapshot> {
    let mut tx = pool.begin().await.ok()?;
    let (user, conversation, task) = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT i.user_id,i.conversation,CASE WHEN t.origin LIKE 'limits:%' THEN 'mixed' ELSE i.task END
         FROM authorization_turns t
         JOIN authorization_inputs i ON i.message=CASE
         WHEN t.origin LIKE 'limits:%' THEN substr(t.origin,8) ELSE t.origin END WHERE t.agent=?",
    )
    .bind(agent)
    .fetch_optional(&mut *tx)
    .await
    .ok()??;
    store::evidence(
        &mut tx,
        Scope {
            user,
            conversation,
            task: task.unwrap_or_default(),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::classifier::{CallError, Completer, Prompt};
    use crate::authorization::{Context, Edit};
    use crate::db::{MessageSender, MessageType, Urgency};
    use futures::future::BoxFuture;

    /// Scout reply that grants the input, once `during` has run.
    struct Grant<F>(F);
    impl<F: Fn() -> BoxFuture<'static, ()> + Send + Sync> Completer for Grant<F> {
        fn model(&self) -> &str {
            "test"
        }
        fn context_tokens(&self) -> usize {
            32000
        }
        fn complete(&self, _: Prompt) -> BoxFuture<'_, Result<String, CallError>> {
            Box::pin(async {
                (self.0)().await;
                Ok(r#"[{"source":0,"task":"same","add":"grant","revoke_active":[],"revoke_global":[]}]"#.into())
            })
        }
    }
    fn granting(
        during: impl Fn() -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> scout::Factory {
        let model = Arc::new(Grant(during));
        Arc::new(move |_| scout::Source {
            model: Some(model.clone()),
            jev: None,
        })
    }

    async fn setup() -> (SqlitePool, String, String) {
        let pool = crate::test_support::pool().await;
        let root = crate::test_support::agent(&pool, "root").await.id;
        let child = crate::test_support::agent(&pool, "helper").await.id;
        (pool, root, child)
    }
    /// User `u` answers callback `cb`, delivered to `root`'s inbox.
    async fn answer_as_u(pool: &SqlitePool, cb: &str, root: &str, text: &str) {
        let delivery = db::CallbackInboxDelivery {
            sender: &MessageSender::User("u".into()),
            recipient: root,
            payload: "frame",
            workstream: None,
            attachments: None,
        };
        let interrupts = Default::default();
        db::publish_callback_answer(pool, cb, text, Some(delivery), &interrupts, None)
            .await
            .unwrap();
    }
    async fn ask(pool: &SqlitePool, agent: &str, question: &str) -> String {
        let asker = MessageSender::Agent(agent.into());
        let cb = db::NewCallback {
            question: Some(question),
            ..db::NewCallback::new(&asker, None, 60)
        };
        db::create_callback(pool, cb).await.unwrap().id
    }
    /// User `u` saves settings from an up-to-date view.
    async fn edit_as_u(
        pool: &SqlitePool,
        conversation: Option<&str>,
        global: Option<Context>,
        active: Option<Context>,
        interrupts: &crate::InterruptMap,
    ) {
        let view = store::view(pool, "u", conversation).await.unwrap();
        let edit = Edit {
            owner: "u".into(),
            conversation: conversation.map(Into::into),
            revision: view.revision,
            global,
            active,
            prefilter: None,
        };
        store::edit_settings(pool, "u", edit, interrupts)
            .await
            .unwrap();
    }
    async fn send(pool: &SqlitePool, from: MessageSender, to: &str) -> String {
        db::create_message(pool, db::NewMessage::new(&from, to, "request"))
            .await
            .unwrap()
            .id
    }
    async fn accept(pool: &SqlitePool, agent: &str, rotate: bool) -> Scope {
        let mut tx = pool.begin().await.unwrap();
        let scope = store::current(&mut tx, "u", agent).await.unwrap();
        let rows = pending(&mut tx, "u", i64::MAX).await.unwrap();
        let inputs = inputs(&mut tx, &rows).await.unwrap();
        let next = store::apply(
            &mut tx,
            &scope,
            &inputs,
            Ok(Changes {
                new_task: rotate,
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        settle(tx, &rows, &next.task).await.unwrap();
        next
    }

    #[tokio::test]
    async fn delegation_sent_before_scout_completion_tracks_only_that_generation() {
        let (pool, root, child) = setup().await;
        let human = MessageSender::User("u".into());
        let request = send(&pool, human.clone(), &root).await;
        bind(&pool, &root, &[&request]).await.unwrap();
        let delegated = send(&pool, MessageSender::Agent(root.clone()), &child).await;
        assert!(bind(&pool, &child, &[&delegated])
            .await
            .unwrap()
            .0
            .is_empty());
        assert!(snapshot(&pool, &child).await.is_none());
        let first = accept(&pool, &root, true).await;
        let old = snapshot(&pool, &child).await;
        assert_eq!(old.as_ref().unwrap().scope, first);
        let next = send(&pool, human, &root).await;
        assert_eq!(snapshot(&pool, &child).await, old);
        bind(&pool, &root, &[&next]).await.unwrap();
        let second = accept(&pool, &root, true).await;
        assert_ne!(first, second);
        assert!(snapshot(&pool, &child).await.is_none());
        let automated = send(&pool, MessageSender::System, &child).await;
        bind(&pool, &child, &[&automated]).await.unwrap();
        assert_eq!(snapshot(&pool, &child).await, None);
        let replacement = send(&pool, MessageSender::Agent(root.clone()), &child).await;
        bind(&pool, &child, &[&replacement]).await.unwrap();
        assert_eq!(snapshot(&pool, &child).await.unwrap().scope, second);
    }

    #[tokio::test]
    async fn pending_turn_uses_standing_grants_and_limits_but_not_previous_task_grants() {
        let (pool, root, child) = setup().await;
        let human = MessageSender::User("u".into());
        let first = send(&pool, human.clone(), &root).await;
        bind(&pool, &root, &[&first]).await.unwrap();
        accept(&pool, &root, false).await;
        let global = Context {
            grants: vec!["inspect".into()],
            ..Default::default()
        };
        let active = Context {
            grants: vec!["publish".into()],
            restrictions: vec!["no deletes".into()],
        };
        let (new_global, new_active) = (Some(global.clone()), Some(active.clone()));
        edit_as_u(
            &pool,
            Some(&root),
            new_global,
            new_active,
            &Default::default(),
        )
        .await;
        let job = send(&pool, MessageSender::Agent(root.clone()), &child).await;
        bind(&pool, &child, &[&job]).await.unwrap();
        let next = send(&pool, human, &root).await;
        bind(&pool, &root, &[&next]).await.unwrap();
        assert_eq!(snapshot(&pool, &child).await.unwrap().active, active);
        let pending = snapshot(&pool, &root).await.unwrap();
        assert_eq!(pending.global, global);
        assert!(pending.active.grants.is_empty());
        assert_eq!(pending.active.restrictions, active.restrictions);
        bind(&pool, &root, &[&first, &next]).await.unwrap();
        let mixed = snapshot(&pool, &root).await.unwrap();
        assert!(mixed.global.grants.is_empty() && mixed.active.grants.is_empty());
        assert_eq!(mixed.active.restrictions, active.restrictions);
        let delegated = send(&pool, MessageSender::Agent(root.clone()), &child).await;
        bind(&pool, &child, &[&delegated]).await.unwrap();
        assert_eq!(snapshot(&pool, &child).await.unwrap(), mixed);
        accept(&pool, &root, true).await;
        assert!(snapshot(&pool, &child)
            .await
            .unwrap()
            .active
            .grants
            .is_empty());
    }

    #[tokio::test]
    async fn scene_and_credential_answers_never_enter_scout_input() {
        let (pool, root, _) = setup().await;
        let scene = db::publish_scene(
            &pool,
            &root,
            None,
            db::ScenePatch {
                title: Some("plot".into()),
                source: Some("plot".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
        db::send_scene_result(
            &pool,
            &root,
            &scene.scene_id,
            scene.revision,
            "u",
            "req",
            "scene",
        )
        .await
        .unwrap();
        for purpose in [Some("credential"), None] {
            let cb = db::create_callback(
                &pool,
                db::NewCallback {
                    question: Some("question"),
                    options: Some(&["Allow".into()]),
                    purpose,
                    ..db::NewCallback::new(&MessageSender::Agent(root.clone()), None, 60)
                },
            )
            .await
            .unwrap();
            answer_as_u(&pool, &cb.id, &root, "Allow").await;
        }
        let mut conn = pool.acquire().await.unwrap();
        let rows = pending(&mut conn, "u", i64::MAX).await.unwrap();
        assert_eq!(rows[0].conversation, root);
        assert!(rows[0].reply_to.is_none());
        let batch = inputs(&mut conn, &rows).await.unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].text, "[selection]");
        assert!(batch[0].question.is_some());
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM authorization_inputs")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn standalone_answer_starts_a_fresh_task_that_stop_also_retires() {
        let (pool, root, child) = setup().await;
        send(&pool, MessageSender::User("u".into()), &root).await;
        let previous = accept(&pool, &root, false).await;
        let cb = ask(&pool, &root, "Publish report?").await;
        answer_as_u(&pool, &cb, &root, "Publish the weekly report").await;
        let msg = pending(&mut pool.acquire().await.unwrap(), "u", i64::MAX)
            .await
            .unwrap()
            .pop()
            .unwrap();
        bind(&pool, &root, &[&msg.message]).await.unwrap();
        let factory = granting(|| Box::pin(async {}));
        drain(&pool, "u", i64::MAX, true, &factory).await.unwrap();
        let delegated = send(&pool, MessageSender::Agent(root.clone()), &child).await;
        bind(&pool, &child, &[&delegated]).await.unwrap();
        let active = snapshot(&pool, &child).await.unwrap();
        assert_ne!(active.scope, previous);
        assert_eq!(active.active.grants.len(), 1);
        assert_eq!(
            store::view(&pool, "u", Some(&root)).await.unwrap().active,
            active.active
        );
        store::retire_conversation(&pool, &root, &Default::default())
            .await
            .unwrap();
        assert!(snapshot(&pool, &child).await.is_none());
    }

    #[tokio::test]
    async fn a_change_while_the_scout_thinks_withholds_its_grant() {
        for (change, denied_as) in [
            ("none", None),
            ("settings edit in another chat", Some("retired")),
            ("stop", Some("stopped")),
        ] {
            let (pool, root, child) = setup().await;
            let request = send(&pool, MessageSender::User("u".into()), &root).await;
            bind(&pool, &root, &[&request]).await.unwrap();
            let job = send(&pool, MessageSender::Agent(root.clone()), &child).await;
            bind(&pool, &child, &[&job]).await.unwrap();
            let during = (pool.clone(), root.clone());
            let factory = granting(move || {
                let (pool, root) = during.clone();
                Box::pin(async move {
                    let map = Default::default();
                    if change == "stop" {
                        store::retire_conversation(&pool, &root, &map)
                            .await
                            .unwrap();
                    } else if change != "none" {
                        let empty = || Some(Context::default());
                        edit_as_u(&pool, Some("other"), empty(), empty(), &map).await;
                    }
                })
            });
            drain(&pool, "u", i64::MAX, true, &factory).await.unwrap();
            let task: String = sqlx::query_scalar("SELECT task FROM authorization_inputs")
                .fetch_one(&pool)
                .await
                .unwrap();
            let view = store::view(&pool, "u", Some(&root)).await.unwrap();
            let delegate = snapshot(&pool, &child).await;
            if let Some(denied_as) = denied_as {
                assert_eq!(task, denied_as, "{change}");
                assert!(
                    view.blocked && view.active.grants.is_empty() && delegate.is_none(),
                    "{change}: {view:?} {delegate:?}"
                );
            } else {
                assert!(!view.blocked);
                assert_eq!(view.active.grants, ["request"]);
                assert_eq!(delegate.unwrap().active, view.active);
            }
        }
    }

    #[tokio::test]
    async fn mixed_users_cannot_share_a_turn_or_authority() {
        let (pool, agent, helper) = setup().await;
        let a = send(&pool, MessageSender::User("a".into()), &agent).await;
        let b = send(&pool, MessageSender::User("b".into()), &agent).await;
        let users = bind(&pool, &agent, &[&a, &b]).await.unwrap();
        assert_eq!(users.0.len(), 2);
        let job = send(&pool, MessageSender::Agent(agent.clone()), &helper).await;
        bind(&pool, &helper, &[&job]).await.unwrap();
        assert!(snapshot(&pool, &helper).await.is_none());
        assert!(snapshot(&pool, &agent).await.is_none());
        finish(&pool, &agent).await.unwrap();
        assert_eq!(snapshot(&pool, &agent).await, None);
    }

    #[tokio::test]
    async fn reordered_answers_cannot_grant_for_another_question() {
        let (pool, root, _) = setup().await;
        let questions = ["publish?", "preview?"].map(|text| db::SubQuestion {
            question: text.into(),
            options: vec![],
        });
        let mut cb = db::create_callback(
            &pool,
            db::NewCallback {
                sub_questions: Some(&questions),
                ..db::NewCallback::new(&MessageSender::Agent(root), None, 60)
            },
        )
        .await
        .unwrap();
        cb.response_payload = Some(
            r#"[{"question":"preview?","answer":"Yes"},{"question":"publish?","answer":"No"}]"#
                .into(),
        );
        assert!(answer(cb.clone()).is_none());
        cb.response_payload = Some(
            r#"[{"question":"publish?","answer":"No"},{"question":"preview?","answer":"Yes"}]"#
                .into(),
        );
        assert_eq!(answer(cb).unwrap().0, r#"["No","Yes"]"#);
    }

    #[tokio::test]
    async fn a_late_answer_cannot_silently_lose_a_standing_revocation() {
        let (pool, root, _) = setup().await;
        let human = MessageSender::User("u".into());
        let request = send(&pool, human.clone(), &root).await;
        bind(&pool, &root, &[&request]).await.unwrap();
        accept(&pool, &root, false).await;
        let cb = ask(&pool, &root, "Publish?").await;
        let next = send(&pool, human, &root).await;
        bind(&pool, &root, &[&next]).await.unwrap();
        accept(&pool, &root, true).await;
        let standing = Context {
            grants: vec!["Publish reports".into()],
            ..Default::default()
        };
        edit_as_u(&pool, None, Some(standing), None, &Default::default()).await;
        answer_as_u(&pool, &cb, &root, "Never publish reports again").await;
        drain(
            &pool,
            "u",
            i64::MAX,
            true,
            &(Arc::new(|_: &db::Agent| scout::Source::default()) as scout::Factory),
        )
        .await
        .unwrap();
        let after = store::view(&pool, "u", None).await.unwrap();
        assert!(after.blocked && !after.pending && after.global.grants.is_empty());
        assert!(snapshot(&pool, &root).await.is_none());
    }

    #[tokio::test]
    async fn direct_stops_interrupt_delegates_and_exclude_only_stopped_deliveries() {
        use crate::interrupt::InterruptCause;
        for text in [None, Some("STOP!"), Some("please pause"), Some("Wait.")] {
            let (pool, root, helper) = setup().await;
            let human = MessageSender::User("u".into());
            let request = send(&pool, human.clone(), &root).await;
            bind(&pool, &root, &[&request]).await.unwrap();
            let job = send(&pool, MessageSender::Agent(root.clone()), &helper).await;
            bind(&pool, &helper, &[&job]).await.unwrap();
            let interrupts: crate::InterruptMap = Default::default();
            let (tx, rx) = tokio::sync::watch::channel(None);
            interrupts.lock().unwrap().insert(helper.clone(), tx.into());
            if let Some(text) = text {
                let (stop, _) = db::publish_user_message(
                    &pool,
                    None,
                    Urgency::Normal,
                    &human,
                    &root,
                    text,
                    None,
                    &interrupts,
                )
                .await
                .unwrap();
                assert_eq!(bind(&pool, &root, &[&stop.id]).await.unwrap().1, [stop.id]);
            } else {
                store::retire_conversation(&pool, &root, &interrupts)
                    .await
                    .unwrap();
            }
            assert_eq!(*rx.borrow(), Some(InterruptCause::OperatorStop));
            let fresh = send(&pool, human, &helper).await;
            assert_eq!(
                bind(&pool, &helper, &[&job, &fresh]).await.unwrap().1,
                [job]
            );
        }
    }

    #[tokio::test]
    async fn stopped_requests_settle_once_without_disturbing_other_obligations() {
        let (pool, root, helper) = setup().await;
        let asker = MessageSender::Agent(root.clone());
        let ask = || {
            db::create_callback_request_message(
                &pool,
                &asker,
                &helper,
                60,
                None,
                Urgency::Normal,
                "work",
                None,
            )
        };
        let unrelated = ask().await.unwrap().0.id;
        let request = send(&pool, MessageSender::User("u".into()), &root).await;
        bind(&pool, &root, &[&request]).await.unwrap();
        let pending = ask().await.unwrap().0.id;
        let racing = ask().await.unwrap().0.id;
        let completed = ask().await.unwrap().0.id;
        assert!(db::fulfill_callback(&pool, &completed).await.unwrap());
        for id in [&pending, &unrelated] {
            db::create_message(
                &pool,
                db::NewMessage {
                    msg_type: MessageType::System,
                    callback_id: Some(id),
                    ..db::NewMessage::new(&MessageSender::System, &helper, "reminder")
                },
            )
            .await
            .unwrap();
        }
        let map = Default::default();
        let (stop, answer) = tokio::join!(
            store::retire_conversation(&pool, &root, &map),
            db::fulfill_callback(&pool, &racing)
        );
        let stopped = stop.unwrap();
        assert!(stopped.contains(&(pending.clone(), helper.clone())));
        assert!(!db::fulfill_callback(&pool, &pending).await.unwrap());
        use db::CallbackStatus::*;
        for (id, status) in [
            (&unrelated, Pending),
            (&pending, Failed),
            (&completed, Fulfilled),
            (&racing, if answer.unwrap() { Fulfilled } else { Failed }),
        ] {
            assert_eq!(
                db::get_callback(&pool, id).await.unwrap().unwrap().status,
                status
            );
        }
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT callback_id FROM messages WHERE msg_type='system'"
            )
            .fetch_all(&pool)
            .await
            .unwrap(),
            [unrelated]
        );
    }

    #[tokio::test]
    async fn only_manual_revocation_interrupts_the_affected_turns() {
        let (pool, root, helper) = setup().await;
        let human = MessageSender::User("u".into());
        let request = send(&pool, human.clone(), &root).await;
        bind(&pool, &root, &[&request]).await.unwrap();
        accept(&pool, &root, false).await;
        let other = send(&pool, human, &helper).await;
        bind(&pool, &helper, &[&other]).await.unwrap();
        accept(&pool, &helper, false).await;
        let interrupts: crate::InterruptMap = Default::default();
        let listen = |id: &str| {
            let (tx, rx) = tokio::sync::watch::channel(None);
            interrupts.lock().unwrap().insert(id.into(), tx.into());
            rx
        };
        let (root_rx, other_rx) = (listen(&root), listen(&helper));
        for grants in [vec!["Publish the report".into()], vec![]] {
            assert!(root_rx.borrow().is_none());
            let active = Context {
                grants,
                ..Default::default()
            };
            edit_as_u(&pool, Some(&root), None, Some(active), &interrupts).await;
        }
        assert_eq!(
            *root_rx.borrow(),
            Some(crate::interrupt::InterruptCause::OperatorStop)
        );
        assert!(other_rx.borrow().is_none());
    }

    #[tokio::test]
    async fn a_user_message_wakes_recovery_through_a_token_flood() {
        use tokio::time::timeout;
        let deadline = Duration::from_secs(10);
        let (pool, root, _) = setup().await;
        db::set_setting(&pool, crate::approval::MODE_KEY, "auto")
            .await
            .unwrap();
        let (events, rx) = crate::events::EventBus::channel(8);
        let (scouted, mut scout) = tokio::sync::mpsc::unbounded_channel();
        let factory: scout::Factory = Arc::new(move |_| {
            let _ = scouted.send(());
            scout::Source::default()
        });
        send(&pool, MessageSender::User("scanned at start".into()), &root).await;
        let recovery = tokio::spawn(recover_authorization(pool.clone(), rx, true, factory));
        let scanned = timeout(deadline, scout.recv()).await;
        scanned.expect("the startup scan").unwrap();
        let sender = MessageSender::User("flooded".into());
        let new = db::NewMessage::new(&sender, &root, "request");
        let message = db::create_message(&pool, new).await.unwrap();
        for _ in 0..10_000 {
            events.emit(SystemEvent::AgentStreamChunk {
                agent_id: root.clone(),
                content: "token".into(),
            });
        }
        let woken = timeout(Duration::from_millis(500), scout.recv()).await;
        assert!(woken.is_err(), "tokens never wake recovery");
        crate::events::emit_message_sent(&events, &message);
        let woken = timeout(deadline, scout.recv()).await;
        woken.expect("recovery wakes on the message").unwrap();
        recovery.abort();
    }

    #[tokio::test]
    async fn restart_forgets_turns_and_never_scouts_queued_off_messages() {
        let (pool, root, _) = setup().await;
        // The per-user lock is process-wide; other tests hold the one for `u`.
        let user = "restarted";
        db::set_setting(&pool, crate::approval::MODE_KEY, "off")
            .await
            .unwrap();
        let message = send(&pool, MessageSender::User(user.into()), &root).await;
        bind(&pool, &root, &[&message]).await.unwrap();
        db::reset_stuck_executing_agents(&pool).await.unwrap();
        assert_eq!(snapshot(&pool, &root).await, None);
        db::set_setting(&pool, crate::approval::MODE_KEY, "auto")
            .await
            .unwrap();
        let (tx, rx) = crate::events::EventBus::channel(1);
        drop(tx);
        recover_authorization(
            pool.clone(),
            rx,
            true,
            Arc::new(|_| scout::Source::default()),
        )
        .await;
        bind(&pool, &root, &[&message]).await.unwrap();
        assert!(snapshot(&pool, &root).await.is_none());
        let view = store::view(&pool, user, Some(&root)).await.unwrap();
        assert!(!view.pending && !view.blocked);
        assert!(view.active.grants.is_empty());
    }
}
