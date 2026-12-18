use super::{Changes, Context, Edit, History, Input, Scope, Snapshot, View};
use sqlx::{SqliteConnection, SqlitePool};
use uuid::Uuid;

// Signal while the writer transaction excludes turn binding and teardown.
pub(crate) async fn interrupt_turns(
    conn: &mut SqliteConnection,
    interrupts: &crate::InterruptMap,
    user: Option<&str>,
    conversation: Option<&str>,
) -> sqlx::Result<()> {
    let agents = sqlx::query_scalar::<_, String>(
        "SELECT t.agent FROM authorization_turns t JOIN authorization_inputs i
         ON i.message=CASE WHEN t.origin LIKE 'limits:%' THEN substr(t.origin,8) ELSE t.origin END
         WHERE (?1 IS NULL OR i.user_id=?1) AND (?2 IS NULL OR i.conversation=?2)",
    )
    .bind(user)
    .bind(conversation)
    .fetch_all(conn)
    .await?;
    for agent in agents {
        crate::interrupt::signal(
            interrupts,
            &agent,
            crate::interrupt::InterruptCause::OperatorStop,
        );
    }
    Ok(())
}

pub(crate) async fn stop(
    conn: &mut SqliteConnection,
    interrupts: &crate::InterruptMap,
    user: Option<&str>,
    conversation: &str,
) -> sqlx::Result<crate::db::StoppedRequests> {
    sqlx::query(
        "DELETE FROM authorization_roots WHERE conversation_id=?1 AND (?2 IS NULL OR user_id=?2)",
    )
    .bind(conversation)
    .bind(user)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE authorization_inputs SET task='stopped'
        WHERE conversation=?1 AND (?2 IS NULL OR user_id=?2) AND task!='stopped'",
    )
    .bind(conversation)
    .bind(user)
    .execute(&mut *conn)
    .await?;
    let stopped = crate::db::stop_delegated_requests(conn, user, conversation).await?;
    interrupt_turns(conn, interrupts, user, Some(conversation)).await?;
    Ok(stopped)
}

pub(crate) async fn retire_conversation(
    pool: &SqlitePool,
    agent_id: &str,
    interrupts: &crate::InterruptMap,
) -> sqlx::Result<crate::db::StoppedRequests> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let stopped = stop(&mut tx, interrupts, None, agent_id).await?;
    tx.commit().await?;
    Ok(stopped)
}

pub(crate) async fn off(
    conn: &mut SqliteConnection,
    user: &str,
    conversation: &str,
) -> Result<Scope, String> {
    let mut scope = current(conn, user, conversation).await?;
    let mut state = load(conn, user, Some(conversation)).await?;
    state.check_task(&scope)?;
    let mut active = state.active.ok_or("missing task")?.0;
    record(conn, user, Some(&scope), "off", "retire", &encode(&active)).await?;
    state.global.grants.clear();
    active.grants.clear();
    scope.task = Uuid::new_v4().to_string();
    save_global(
        conn,
        user,
        &state.global,
        state.global_blocked,
        state.prefilter,
    )
    .await?;
    save_active(conn, &scope, &active, state.active_blocked).await?;
    Ok(scope)
}

async fn pending(conn: &mut SqliteConnection, user: &str) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM authorization_inputs WHERE user_id=? AND task IS NULL)",
    )
    .bind(user)
    .fetch_one(conn)
    .await
    .map_err(db_error)
}

fn validate_edit(context: &Context) -> Result<(), String> {
    validate(context)?;
    if context
        .grants
        .iter()
        .chain(&context.restrictions)
        .any(|text| crate::approval::redact::text(text) != *text)
    {
        return Err("authorization contains credentials".into());
    }
    Ok(())
}

fn db_error(_: sqlx::Error) -> String {
    "authorization storage unavailable".into()
}

fn encode(context: &Context) -> String {
    serde_json::to_string(context).expect("context contains only strings")
}

fn validate(context: &Context) -> Result<(), String> {
    if context
        .grants
        .iter()
        .chain(&context.restrictions)
        .any(|text| text.trim().is_empty())
    {
        return Err("empty authorization entry".into());
    }
    let json = encode(context);
    if json.len() > 64_000 || crate::context::count_tokens(&json) > 500 {
        return Err("authorization context exceeds 500 tokens".into());
    }
    Ok(())
}

async fn initialize(conn: &mut SqliteConnection, user: &str) -> Result<(), String> {
    sqlx::query("INSERT INTO authorization_global(user_id) VALUES (?) ON CONFLICT DO NOTHING")
        .bind(user)
        .execute(conn)
        .await
        .map_err(db_error)?;
    Ok(())
}

pub(crate) async fn current(
    conn: &mut SqliteConnection,
    user: &str,
    conversation: &str,
) -> Result<Scope, String> {
    initialize(conn, user).await?;
    sqlx::query(
        "INSERT INTO authorization_conversation(user_id,conversation_id,task_id)
         VALUES (?,?,?) ON CONFLICT(user_id,conversation_id) DO NOTHING",
    )
    .bind(user)
    .bind(conversation)
    .bind(Uuid::new_v4().to_string())
    .execute(&mut *conn)
    .await
    .map_err(db_error)?;
    let task = sqlx::query_scalar(
        "SELECT task_id FROM authorization_conversation WHERE user_id=? AND conversation_id=?",
    )
    .bind(user)
    .bind(conversation)
    .fetch_one(conn)
    .await
    .map_err(db_error)?;
    Ok(Scope {
        user: user.into(),
        conversation: conversation.into(),
        task,
    })
}

pub(crate) async fn prefilter(conn: &mut SqliteConnection, user: &str) -> Result<bool, String> {
    Ok(
        sqlx::query_scalar("SELECT prefilter FROM authorization_global WHERE user_id=?")
            .bind(user)
            .fetch_optional(conn)
            .await
            .map_err(db_error)?
            .unwrap_or(false),
    )
}

#[derive(Default, sqlx::FromRow)]
struct State {
    ingress: i64,
    revision: i64,
    prefilter: bool,
    global_blocked: bool,
    active_blocked: bool,
    global: sqlx::types::Json<Context>,
    active: Option<sqlx::types::Json<Context>>,
    task_id: Option<String>,
}

async fn load(
    conn: &mut SqliteConnection,
    user: &str,
    conversation: Option<&str>,
) -> Result<State, String> {
    Ok(sqlx::query_as(
        "SELECT g.revision,g.ingress,g.prefilter,g.blocked AS global_blocked,g.context AS global,
        coalesce(c.blocked,0) AS active_blocked,c.context AS active,c.task_id
        FROM authorization_global g LEFT JOIN authorization_conversation c
        ON g.user_id=c.user_id AND c.conversation_id=? WHERE g.user_id=?",
    )
    .bind(conversation)
    .bind(user)
    .fetch_optional(conn)
    .await
    .map_err(db_error)?
    .unwrap_or_default())
}

impl State {
    fn check_task(&self, scope: &Scope) -> Result<(), String> {
        if self.task_id.as_ref() != Some(&scope.task) {
            return Err("expired task".into());
        }
        Ok(())
    }
}

// Scout only: a blocked scope can still receive restrictions and revocations.
pub(super) async fn snapshot(
    conn: &mut SqliteConnection,
    scope: &Scope,
) -> Result<Snapshot, String> {
    let state = load(conn, &scope.user, Some(&scope.conversation)).await?;
    state.check_task(scope)?;
    let global = state.global.0;
    let active = state.active.ok_or("missing task")?.0;
    validate(&global)?;
    validate(&active)?;
    Ok(Snapshot {
        scope: scope.clone(),
        global,
        active,
        revision: state.revision,
    })
}

pub(super) async fn evidence(conn: &mut SqliteConnection, scope: Scope) -> Option<Snapshot> {
    let state = load(conn, &scope.user, Some(&scope.conversation))
        .await
        .ok()?;
    let matched = state.check_task(&scope).is_ok();
    let blocked = state.global_blocked || state.active_blocked;
    let mut global = state.global.0;
    let mut active = state.active.unwrap_or_default().0;
    // An unassigned input can use standing consent, never another task's grants.
    if blocked || (!matched && !scope.task.is_empty()) {
        global.grants.clear();
    }
    if blocked || !matched {
        active.grants.clear();
    }
    if global == Context::default() && active == Context::default() && (!matched || blocked) {
        return None;
    }
    Some(Snapshot {
        scope,
        global,
        active,
        revision: state.revision,
    })
}

async fn read_view(
    conn: &mut SqliteConnection,
    user: &str,
    conversation: Option<&str>,
) -> Result<View, String> {
    let state = load(conn, user, conversation).await?;
    // Show the first source of each global block, before limiting history.
    let rows: Vec<(String, String, bool, String)> = sqlx::query_as(
        "SELECT source,text,conversation_id IS NULL,kind
         FROM authorization_history h
         WHERE user_id=? AND (conversation_id IS NULL OR conversation_id=?)
           AND (kind!='blocked' OR conversation_id IS NOT NULL OR NOT coalesce((
               SELECT prev.kind='blocked' AND prev.text=h.text
               FROM authorization_history prev
               WHERE prev.user_id=h.user_id AND prev.conversation_id IS NULL AND prev.id<h.id
               ORDER BY prev.id DESC LIMIT 1
           ),0))
         ORDER BY id DESC LIMIT 100",
    )
    .bind(user)
    .bind(conversation)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_error)?;
    Ok(View {
        owner: user.into(),
        pending: pending(conn, user).await?,
        global: state.global.0,
        active: state.active.map(|a| a.0).unwrap_or_default(),
        revision: state.revision + state.ingress,
        prefilter: state.prefilter,
        blocked: state.global_blocked || state.active_blocked,
        history: rows
            .into_iter()
            .map(|(source, text, global, kind)| History {
                source,
                text,
                global,
                kind,
            })
            .collect(),
    })
}

pub(crate) async fn view(
    pool: &SqlitePool,
    user: &str,
    conversation: Option<&str>,
) -> Result<View, String> {
    let mut tx = pool.begin().await.map_err(db_error)?;
    let result = read_view(&mut tx, user, conversation).await?;
    tx.commit().await.map_err(db_error)?;
    Ok(result)
}

async fn record(
    conn: &mut SqliteConnection,
    user: &str,
    scope: Option<&Scope>,
    source: &str,
    kind: &str,
    text: &str,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO authorization_history(user_id,conversation_id,task_id,source,kind,text)
         VALUES (?,?,?,?,?,?)",
    )
    .bind(user)
    .bind(scope.map(|s| &s.conversation))
    .bind(scope.map(|s| &s.task))
    .bind(source)
    .bind(kind)
    .bind(text)
    .execute(conn)
    .await
    .map_err(db_error)?;
    Ok(())
}

async fn save_global(
    conn: &mut SqliteConnection,
    user: &str,
    context: &Context,
    blocked: bool,
    prefilter: bool,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE authorization_global
         SET context=?,blocked=?,prefilter=?,revision=revision+1 WHERE user_id=?",
    )
    .bind(encode(context))
    .bind(blocked)
    .bind(prefilter)
    .bind(user)
    .execute(conn)
    .await
    .map_err(db_error)?;
    Ok(())
}

async fn save_active(
    conn: &mut SqliteConnection,
    scope: &Scope,
    context: &Context,
    blocked: bool,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE authorization_conversation SET context=?,blocked=?,task_id=?
         WHERE user_id=? AND conversation_id=?",
    )
    .bind(encode(context))
    .bind(blocked)
    .bind(&scope.task)
    .bind(&scope.user)
    .bind(&scope.conversation)
    .execute(conn)
    .await
    .map_err(db_error)?;
    Ok(())
}

#[cfg(test)]
pub(crate) async fn edit(pool: &SqlitePool, user: &str, edit: Edit) -> Result<View, String> {
    edit_settings(pool, user, edit, &Default::default()).await
}

fn revokes(old: &Context, new: &Context) -> bool {
    old.grants.iter().any(|g| !new.grants.contains(g))
        || new
            .restrictions
            .iter()
            .any(|r| !old.restrictions.contains(r))
}

pub(crate) async fn edit_settings(
    pool: &SqlitePool,
    user: &str,
    edit: Edit,
    interrupts: &crate::InterruptMap,
) -> Result<View, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
    initialize(&mut tx, user).await?;
    let conversation = edit.conversation.as_deref();
    let mut state = load(&mut tx, user, conversation).await?;
    if edit.owner != user || state.revision + state.ingress != edit.revision {
        return Err("stale".into());
    }
    if edit.active.is_some() && edit.global.is_some() {
        sqlx::query(
            "UPDATE authorization_inputs SET task='retired'
                     WHERE user_id=? AND conversation=? AND task IS NULL",
        )
        .bind(user)
        .bind(conversation)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    } else if pending(&mut tx, user).await? {
        return Err("stale".into());
    }
    let global_revoke = edit
        .global
        .as_ref()
        .is_some_and(|new| revokes(&state.global, new));
    let task_revoke = edit
        .active
        .as_ref()
        .is_some_and(|new| revokes(&state.active.unwrap_or_default(), new));
    if let Some(global) = edit.global {
        validate_edit(&global)?;
        record(&mut tx, user, None, "settings", "replace", &encode(&global)).await?;
        state.global.0 = global;
        state.global_blocked = false;
    }
    if let Some(active) = edit.active {
        validate_edit(&active)?;
        let scope = current(&mut tx, user, conversation.ok_or("missing conversation")?).await?;
        record(
            &mut tx,
            user,
            Some(&scope),
            "settings",
            "replace",
            &encode(&active),
        )
        .await?;
        save_active(&mut tx, &scope, &active, false).await?;
    }
    save_global(
        &mut tx,
        user,
        &state.global,
        state.global_blocked,
        edit.prefilter.unwrap_or(state.prefilter),
    )
    .await?;
    let result = read_view(&mut tx, user, conversation).await?;
    if global_revoke || task_revoke {
        interrupt_turns(
            &mut tx,
            interrupts,
            Some(user),
            if global_revoke { None } else { conversation },
        )
        .await
        .map_err(db_error)?;
    }
    tx.commit().await.map_err(db_error)?;
    Ok(result)
}

// Only a paired, verbatim task instruction may be replaced by a refinement.
fn refinement(changes: &Changes, inputs: &[Input], active: &Context) -> bool {
    let [original] = active.restrictions.as_slice() else {
        return false;
    };
    let [a, b] = changes.revoke.as_slice() else {
        return false;
    };
    let [input] = inputs else {
        return false;
    };
    let updated = format!("{original}\n{}", crate::approval::redact::text(&input.text));
    !changes.retire
        && input.question.is_none()
        && !changes.new_task
        && active.grants == active.restrictions
        && a.restriction != b.restriction
        && changes
            .revoke
            .iter()
            .all(|e| !e.global && e.source == input.id && e.text == *original)
        && matches!(changes.add.as_slice(), [left,right] if left.restriction != right.restriction)
        && changes
            .add
            .iter()
            .all(|e| !e.global && e.source == input.id && e.text == updated)
}

fn admissible(changes: &Changes, inputs: &[Input], active: &Context) -> bool {
    changes
        .add
        .iter()
        .chain(&changes.revoke)
        .all(|entry| !entry.text.trim().is_empty() && inputs.iter().any(|i| i.id == entry.source))
        && changes
            .add
            .iter()
            .all(|e| e.restriction || (!e.global && !changes.retire))
        && (changes.revoke.iter().all(|e| !e.restriction) || refinement(changes, inputs, active))
}

// The caller holds the revision-checked write transaction through lineage updates.
pub(crate) async fn apply(
    conn: &mut SqliteConnection,
    scope: &Scope,
    inputs: &[Input],
    changes: Result<Changes, String>,
) -> Result<Scope, String> {
    let mut state = load(conn, &scope.user, Some(&scope.conversation)).await?;
    state.check_task(scope)?;
    let mut next = scope.clone();
    let global = &mut state.global.0;
    let mut active = state.active.ok_or("missing task")?.0;
    let source = inputs.last().map_or("scout", |input| input.id.as_str());
    if let Some(mut changes) = changes.ok().filter(|c| admissible(c, inputs, &active)) {
        if state.global_blocked || state.active_blocked {
            changes.add.retain(|entry| entry.restriction);
            changes.revoke.retain(|entry| !entry.restriction);
        }
        if changes.new_task || changes.retire {
            record(
                conn,
                &scope.user,
                Some(scope),
                source,
                "retire",
                &encode(&active),
            )
            .await?;
            active.grants.clear();
            next.task = Uuid::new_v4().to_string();
        }
        for entry in changes.add {
            let ctx = if entry.global {
                &mut *global
            } else {
                &mut active
            };
            let (entries, kind) = if entry.restriction {
                (&mut ctx.restrictions, "restriction")
            } else {
                (&mut ctx.grants, "grant")
            };
            record(
                conn,
                &scope.user,
                (!entry.global).then_some(&next),
                &entry.source,
                kind,
                &entry.text,
            )
            .await?;
            if !entries.contains(&entry.text) {
                entries.push(entry.text);
            }
        }
        for entry in changes.revoke {
            let ctx = if entry.global {
                &mut *global
            } else {
                &mut active
            };
            if entry.restriction {
                ctx.restrictions.retain(|text| text != &entry.text);
            } else {
                ctx.grants.retain(|text| text != &entry.text);
            }
            record(
                conn,
                &scope.user,
                (!entry.global).then_some(scope),
                &entry.source,
                if entry.restriction {
                    "refine"
                } else {
                    "revoke"
                },
                &entry.text,
            )
            .await?;
        }
        state.global_blocked |= validate(global).is_err();
        state.active_blocked |= validate(&active).is_err();
    } else {
        // The missed instruction could revoke either scope.
        if !state.global_blocked {
            record(
                conn,
                &scope.user,
                None,
                source,
                "blocked",
                "Authorization update could not be verified",
            )
            .await?;
        }
        state.global_blocked = true;
        state.active_blocked = true;
    }
    if state.global_blocked {
        global.grants.clear();
    }
    if state.active_blocked {
        active.grants.clear();
    }
    save_global(
        conn,
        &scope.user,
        global,
        state.global_blocked,
        state.prefilter,
    )
    .await?;
    save_active(conn, &next, &active, state.active_blocked).await?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authorization::Entry;

    async fn setup() -> (SqlitePool, Scope) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let scope = current(&mut pool.acquire().await.unwrap(), "user", "agent")
            .await
            .unwrap();
        (pool, scope)
    }

    fn settings(revision: i64) -> Edit {
        Edit {
            owner: "user".into(),
            conversation: Some("agent".into()),
            revision,
            global: Some(Context::default()),
            active: Some(Context::default()),
            prefilter: None,
        }
    }

    async fn ingest(pool: &SqlitePool, scope: &Scope, changes: Result<Changes, String>) -> Scope {
        let mut tx = pool.begin().await.unwrap();
        let input = Input {
            id: "msg".into(),
            text: "request".into(),
            question: None,
            priority: false,
        };
        let next = apply(&mut tx, scope, &[input], changes).await.unwrap();
        tx.commit().await.unwrap();
        next
    }

    fn entry(text: &str, global: bool, restriction: bool) -> Entry {
        Entry {
            source: "msg".into(),
            text: text.into(),
            global,
            restriction,
        }
    }

    #[tokio::test]
    async fn replacement_task_preserves_limits_and_expires_old_lineage() {
        let (pool, scope) = setup().await;
        let mut initial = settings(0);
        initial.global.as_mut().unwrap().grants.push("fetch".into());
        initial
            .active
            .as_mut()
            .unwrap()
            .grants
            .push("publish".into());
        edit(&pool, "user", initial.clone()).await.unwrap();
        let next = ingest(
            &pool,
            &scope,
            Ok(Changes {
                new_task: true,
                add: vec![entry("local only", false, true)],
                revoke: vec![entry("fetch", true, false)],
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(edit(&pool, "user", initial).await.unwrap_err(), "stale");
        let mut conn = pool.acquire().await.unwrap();
        assert!(snapshot(&mut conn, &scope).await.is_err());
        let snap = snapshot(&mut conn, &next).await.unwrap();
        assert!(snap.active.grants.is_empty());
        assert_eq!(snap.active.restrictions, ["local only"]);
        assert!(snap.global.grants.is_empty());
        assert!(!prefilter(&mut conn, "user").await.unwrap());
        drop(conn);
        let history = view(&pool, "user", Some("agent")).await.unwrap().history;
        assert!(history
            .iter()
            .any(|h| h.kind == "revoke" && h.text == "fetch" && h.source == "msg"));
        assert!(view(&pool, "other", Some("agent"))
            .await
            .unwrap()
            .history
            .is_empty());
    }

    #[tokio::test]
    async fn missed_revocation_and_unauthorized_expansion_require_settings_recovery() {
        for changes in [
            Err("provider failure".into()),
            Ok(Changes {
                add: vec![entry("publish", true, false)],
                ..Default::default()
            }),
        ] {
            let (pool, scope) = setup().await;
            ingest(&pool, &scope, changes).await;
            ingest(&pool, &scope, Ok(Changes::default())).await;
            assert!(evidence(&mut pool.acquire().await.unwrap(), scope.clone())
                .await
                .is_none());
            let state = view(&pool, "user", Some("agent")).await.unwrap();
            assert!(state.blocked);
            assert!(state.global.grants.is_empty());
            let result = edit(&pool, "user", settings(state.revision)).await.unwrap();
            assert!(!result.blocked);
            ingest(
                &pool,
                &scope,
                Ok(Changes {
                    add: vec![entry("local only", false, true)],
                    ..Default::default()
                }),
            )
            .await;
            let reviewed = view(&pool, "user", Some("agent")).await.unwrap();
            assert!(!reviewed.blocked);
            assert_eq!(reviewed.active.restrictions, ["local only"]);
        }
    }

    #[tokio::test]
    async fn blocked_task_still_accepts_restrictions_and_standing_revocations() {
        let (pool, scope) = setup().await;
        ingest(&pool, &scope, Err("missed input".into())).await;
        let mut review = settings(view(&pool, "user", None).await.unwrap().revision);
        review.active = None;
        review
            .global
            .as_mut()
            .unwrap()
            .grants
            .push("publish".into());
        assert!(edit(&pool, "user", review).await.unwrap().blocked);
        let scout = snapshot(&mut pool.acquire().await.unwrap(), &scope)
            .await
            .unwrap();
        assert_eq!(scout.global.grants, ["publish"]);
        assert!(evidence(&mut pool.acquire().await.unwrap(), scope.clone())
            .await
            .is_none());
        ingest(
            &pool,
            &scope,
            Ok(Changes {
                add: vec![
                    entry("write", false, false),
                    entry("local only", false, true),
                ],
                revoke: vec![entry("publish", true, false)],
                ..Default::default()
            }),
        )
        .await;
        let state = view(&pool, "user", Some("agent")).await.unwrap();
        assert!(state.blocked);
        assert!(!view(&pool, "user", None).await.unwrap().blocked);
        assert_eq!(state.active.restrictions, ["local only"]);
        assert!(state.active.grants.is_empty() && state.global.grants.is_empty());
        assert!(!state.history.iter().any(|h| h.kind == "grant"));
    }

    #[tokio::test]
    async fn failed_updates_record_only_the_transition_to_blocked() {
        let (pool, scope) = setup().await;
        for _ in 0..2 {
            ingest(&pool, &scope, Err("provider failure".into())).await;
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM authorization_history")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let state = view(&pool, "user", Some("agent")).await.unwrap();
        edit(&pool, "user", settings(state.revision)).await.unwrap();
        ingest(&pool, &scope, Err("provider failure".into())).await;
        let history = view(&pool, "user", None).await.unwrap().history;
        assert_eq!(
            history.iter().map(|h| h.kind.as_str()).collect::<Vec<_>>(),
            ["blocked", "replace", "blocked"]
        );
    }

    #[tokio::test]
    async fn legacy_block_repeats_do_not_hide_earlier_instructions() {
        let (pool, scope) = setup().await;
        let mut conn = pool.acquire().await.unwrap();
        record(
            &mut conn,
            "user",
            Some(&scope),
            "msg",
            "restriction",
            "local only",
        )
        .await
        .unwrap();
        for i in 0..101 {
            record(
                &mut conn,
                "user",
                None,
                &i.to_string(),
                "blocked",
                "Scout unavailable",
            )
            .await
            .unwrap();
        }
        drop(conn);
        let history = view(&pool, "user", Some("agent")).await.unwrap().history;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].source, "0");
        assert_eq!(history[1].text, "local only");
    }

    #[tokio::test]
    async fn overflow_never_drops_a_restriction_or_reinstates_a_grant() {
        let (pool, scope) = setup().await;
        let limit = "do not publish ".repeat(500);
        ingest(
            &pool,
            &scope,
            Ok(Changes {
                add: vec![entry("write", false, false), entry(&limit, false, true)],
                ..Default::default()
            }),
        )
        .await;
        let state = view(&pool, "user", Some("agent")).await.unwrap();
        assert!(state.blocked);
        assert!(state.active.grants.is_empty());
        assert!(state.history.iter().any(|h| h.text == limit));
        assert!(snapshot(&mut pool.acquire().await.unwrap(), &scope)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn global_review_cannot_revive_grants_after_inbox_cancellation() {
        let (pool, scope) = setup().await;
        let mut initial = settings(0);
        initial
            .active
            .as_mut()
            .unwrap()
            .grants
            .push("publish".into());
        edit(&pool, "user", initial).await.unwrap();
        sqlx::query("INSERT INTO agents(id,title,status,last_activity,created_at) VALUES('agent','Scheduler','idle',1,1)").execute(&pool).await.unwrap();
        let msg = crate::db::create_message(
            &pool,
            &crate::db::MessageSender::User("user".into()),
            "agent",
            crate::db::MessageType::Standard,
            crate::db::Urgency::Normal,
            None,
            "stop",
            None,
            None,
        )
        .await
        .unwrap();
        assert!(crate::db::delete_unprocessed_message(&pool, &msg.id)
            .await
            .unwrap());
        let global = view(&pool, "user", None).await.unwrap();
        let mut review = settings(global.revision);
        review.conversation = None;
        review.active = None;
        assert!(!edit(&pool, "user", review).await.unwrap().blocked);
        assert!(evidence(&mut pool.acquire().await.unwrap(), scope.clone())
            .await
            .is_none());
        assert!(view(&pool, "user", Some("agent"))
            .await
            .unwrap()
            .active
            .grants
            .is_empty());
    }

    #[tokio::test]
    async fn termination_expires_delegated_scope_and_pending_work() {
        let (pool, scope) = setup().await;
        let mut initial = settings(0);
        initial.active = Some(Context {
            grants: vec!["write".into()],
            restrictions: vec!["local only".into()],
        });
        edit(&pool, "user", initial).await.unwrap();
        sqlx::query("INSERT INTO agents(id,title,status,last_activity,created_at) VALUES('agent','Scheduler','idle',1,1)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO authorization_inputs(message,user_id,conversation) VALUES ('pending','user','agent')").execute(&pool).await.unwrap();
        assert!(view(&pool, "user", None).await.unwrap().pending);
        sqlx::query("UPDATE agents SET status='terminated' WHERE id='agent'")
            .execute(&pool)
            .await
            .unwrap();
        let after = view(&pool, "user", Some("agent")).await.unwrap();
        assert!(!after.pending);
        assert!(after.blocked);
        assert!(after.active.grants.is_empty());
        assert_eq!(after.active.restrictions, ["local only"]);
        let mut conn = pool.acquire().await.unwrap();
        assert_ne!(current(&mut conn, "user", "agent").await.unwrap(), scope);
        assert!(apply(&mut conn, &scope, &[], Ok(Changes::default()))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn settings_never_store_credential_text_even_in_history() {
        let (pool, _) = setup().await;
        let mut bad = settings(0);
        bad.active
            .as_mut()
            .unwrap()
            .grants
            .push("Bearer fixture".into());
        assert_eq!(
            edit(&pool, "user", bad).await.unwrap_err(),
            "authorization contains credentials"
        );
        let state = view(&pool, "user", Some("agent")).await.unwrap();
        assert!(state.history.is_empty());
        assert_eq!(state.revision, 0);
    }

    #[tokio::test]
    async fn refinement_preserves_original_words_and_requires_paired_revocation() {
        let (pool, _) = setup().await;
        let mut initial = settings(0);
        initial.active = Some(Context {
            grants: vec!["draft only".into()],
            restrictions: vec!["draft only".into()],
        });
        edit(&pool, "user", initial).await.unwrap();
        let scope = current(&mut pool.acquire().await.unwrap(), "user", "agent")
            .await
            .unwrap();
        let mut refinement = Changes {
            add: vec![
                entry("draft only\nrequest", false, false),
                entry("draft only\nrequest", false, true),
            ],
            revoke: vec![
                entry("draft only", false, false),
                entry("draft only", false, true),
            ],
            ..Default::default()
        };
        ingest(&pool, &scope, Ok(refinement.clone())).await;
        let fresh = view(&pool, "user", Some("agent")).await.unwrap();
        assert_eq!(fresh.active.grants, ["draft only\nrequest"]);
        assert_eq!(fresh.active.restrictions, fresh.active.grants);
        refinement.revoke.remove(0);
        ingest(&pool, &scope, Ok(refinement)).await;
        assert!(view(&pool, "user", None).await.unwrap().blocked);
    }

    #[tokio::test]
    async fn pending_revocation_invalidates_older_settings_draft() {
        let (pool, _) = setup().await;
        let prior = view(&pool, "user", Some("agent")).await.unwrap();
        sqlx::query("INSERT INTO authorization_inputs(message,user_id,conversation) VALUES ('pending','user','agent')").execute(&pool).await.unwrap();
        assert_eq!(
            edit(&pool, "user", settings(prior.revision))
                .await
                .unwrap_err(),
            "stale"
        );
        let current = view(&pool, "user", Some("agent")).await.unwrap();
        let saved = edit(&pool, "user", settings(current.revision))
            .await
            .unwrap();
        assert!(!saved.pending);
    }
}
