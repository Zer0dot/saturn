//! What rows that are cut from a conversation take from its agent: its prompt
//! stays as it is, so only a notice, or what a tool of its own returned, states
//! what changed later. [`replay_on`] queues each such fact that the rows that
//! are left do not state as it is now.
//!
//! Tools, GitHub, environment and processes need no replay: every turn compares
//! them with what the rows that are left say. Events of a turn go with it.
use super::facts::{self, Loadout, Names};
use super::notice::{queue_on, quoted_name, TAGS};
use super::NoticeKind::{self, Identity, Pin, Skill, User, Workstream};
use crate::config::SkillsConfig;
use crate::db::{self, Agent};
use crate::tools::tool_package::passed_on;
use genai::chat::{ChatMessage, ContentPart, ToolCall};
use serde_json::Value;
use sqlx::SqliteConnection;
use std::collections::HashSet;

/// The agent's own tools that change a fact without a notice.
const CHANGERS: [&str; 7] = [
    "attach_skill",
    "detach_skill",
    "create_skill",
    "fork_skill",
    "delete_skill",
    "enter_workstream",
    "exit_workstream",
];

/// A notice to queue.
type News = (NoticeKind, String);

/// A conversation without the rows of a cut, as the [`statements`] around it.
struct Cut<'a> {
    /// `None` when there is none yet, so that the next request renders one.
    prompt: Option<String>,
    /// Of a new agent every fact counts, for the notices about one that its
    /// source had may be gone.
    is_new: bool,
    /// It is the prompt of the agent that this one is a copy of.
    inherited: bool,
    /// With the seq of each.
    kept: Vec<(i64, String)>,
    lost: &'a [String],
    /// Stored after the cut, or still queued.
    later: Vec<String>,
}

impl Cut<'_> {
    fn kept(&self) -> impl DoubleEndedIterator<Item = &String> {
        self.kept.iter().map(|(_, text)| text)
    }

    fn left(&self) -> impl DoubleEndedIterator<Item = &String> {
        self.kept().chain(&self.later)
    }

    /// Whether what is left says other than `now` of a fact, and the cut took a
    /// statement of it or the agent is new. `said` reads the fact from a
    /// statement; `before` is what holds where none is left.
    fn forgot(
        &self,
        now: &str,
        before: Option<String>,
        said: impl Fn(&str) -> Option<String>,
    ) -> bool {
        let told = self.left().rev().find_map(|text| said(text)).or(before);
        told.as_deref() != Some(now)
            && (self.is_new || self.lost.iter().any(|text| said(text).is_some()))
    }

    /// `now` if the prompt states it, as one yet to be rendered will.
    fn prompted(&self, now: &str, states: impl Fn(&str) -> bool) -> Option<String> {
        let states = self.prompt.as_deref().is_none_or(states);
        states.then(|| now.to_owned())
    }

    /// The newest lost notice that is `wanted`, unless a later one is, too.
    fn newest(&self, wanted: impl Fn(&str) -> bool) -> Option<&String> {
        let replaced = self.later.iter().any(|text| wanted(text));
        let mut lost = self.lost.iter().rev().filter(|_| !replaced);
        lost.find(|text| wanted(text))
    }

    /// The loadout `now`, if what is left says another one and the cut took a
    /// change of that or the agent is new. `known` is as for
    /// [`Loadout::in_prompt`]; `changes` reads what a statement adds and removes.
    fn loadout(
        &self,
        now: &Names,
        list: &Loadout,
        known: &[(String, String)],
        changes: impl Fn(&str) -> Vec<(String, bool)>,
    ) -> Option<String> {
        let prompt = self.prompt.as_deref();
        let mut told = prompt.map_or_else(|| now.clone(), |prompt| list.in_prompt(prompt, known));
        for text in self.left() {
            told = list.read(text).unwrap_or(told);
            for (name, added) in changes(text) {
                if added {
                    told.insert(name);
                } else {
                    told.remove(&name);
                }
            }
        }
        let differs = |(name, _): &(String, bool)| told.contains(name) != now.contains(name);
        let forgot = |text: &String| {
            list.read(text).is_some() && told != *now || changes(text).iter().any(differs)
        };
        let is_wrong = self.is_new && told != *now;
        (is_wrong || self.lost.iter().any(forgot)).then(|| list.say(now))
    }
}

/// What one of [`CHANGERS`] returned, if `text` is that.
fn result(text: &str) -> Option<Value> {
    let result: Value = serde_json::from_str(text).ok()?;
    result.is_object().then_some(result)
}

fn own_skill_change(result: &Value) -> Option<(String, bool)> {
    let added = match result["status"].as_str()? {
        "attached" | "already_attached" => true,
        "detached" | "deleted" => false,
        "created" | "forked" if result["attached"] == true => true,
        _ => return None,
    };
    let name = result["skill"].as_str().or(result["name"].as_str())?;
    Some((quoted_name(name), added))
}

fn skill_changes(text: &str) -> Vec<(String, bool)> {
    let change = match result(text) {
        Some(result) => own_skill_change(&result),
        None => facts::skill_change(text),
    };
    change.into_iter().collect()
}

/// The workstream that `text` takes the agent out of, if it says so, and the
/// one it puts it in; empty for none.
fn moved(text: &str) -> Option<(Option<String>, String)> {
    let Some(result) = result(text) else {
        return facts::moved(text);
    };
    let name = |key: &str| result[key].as_str().map(quoted_name);
    match result["status"].as_str()? {
        "entered" => Some((Some(String::new()), name("workstream_id")?)),
        "exited" => Some((name("previous_workstream"), String::new())),
        _ => None,
    }
}

fn is_changer(call: &ToolCall) -> bool {
    let own = passed_on(&call.fn_name, &call.fn_arguments);
    CHANGERS.contains(&own.map_or(&*call.fn_name, |(name, _)| name))
}

/// The rows of the agent that may state a fact, oldest first: its notices, and
/// what [`CHANGERS`] returned.
async fn statements(
    conn: &mut SqliteConnection,
    agent_id: &str,
) -> Result<Vec<(i64, String)>, sqlx::Error> {
    let rows: Vec<(i64, String, bool)> = sqlx::query_as(
        "SELECT seq, message_json, from_label = 'system' FROM agent_history
         WHERE agent_id = ? AND message_id IS NULL AND from_label IN ('system', 'self')
         ORDER BY seq",
    )
    .bind(agent_id)
    .fetch_all(conn)
    .await?;
    let mut statements = Vec::new();
    let mut calls = HashSet::new();
    for (seq, json, is_notice) in rows {
        let Ok(message) = serde_json::from_str::<ChatMessage>(&json) else {
            continue;
        };
        if is_notice {
            let text = message.content.joined_texts().unwrap_or_default();
            // Older versions stored the tag.
            let tag = TAGS.iter().find_map(|tag| text.strip_prefix(tag));
            statements.push((seq, tag.map_or(&*text, str::trim_start).to_owned()));
            continue;
        }
        for part in message.content.into_parts() {
            match part {
                ContentPart::ToolCall(call) if is_changer(&call) => {
                    calls.insert(call.call_id);
                }
                ContentPart::ToolResponse(response) if calls.remove(&response.call_id) => {
                    statements.push((seq, response.content));
                }
                _ => {}
            }
        }
    }
    Ok(statements)
}

/// The notices that wait to become rows of the agent.
async fn waiting(
    conn: &mut SqliteConnection,
    canvas: &str,
    agent_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let mut texts = Vec::new();
    for sql in [
        "SELECT body FROM pending_notices WHERE agent_id = ?1 ORDER BY seq",
        // An applied one was queued already and only waits to be deleted.
        "SELECT body FROM tool_pin_notices WHERE agent = ?1 AND canvas = ?2
         AND id NOT IN (SELECT id FROM main.tool_applied_notices) ORDER BY seq",
    ] {
        let query = sqlx::query_scalar(sql).bind(agent_id).bind(canvas);
        texts.extend(query.fetch_all(&mut *conn).await?);
    }
    Ok(texts)
}

/// What a cut of the agent's rows from `seq` on takes; read it before that.
/// With `queued`, also what waits, for a copy does not get that.
pub(crate) async fn lost_from(
    conn: &mut SqliteConnection,
    canvas: &str,
    agent_id: &str,
    seq: i64,
    queued: bool,
) -> Result<Vec<String>, sqlx::Error> {
    let mut rows = statements(conn, agent_id).await?;
    rows.retain(|(at, _)| *at >= seq);
    let mut lost: Vec<String> = rows.into_iter().map(|(_, text)| text).collect();
    if queued {
        lost.extend(waiting(conn, canvas, agent_id).await?);
    }
    Ok(lost)
}

/// Queues what still holds of `lost`, statements that a conversation had from
/// `seq` on and has no more, in the transaction that cuts them. An agent that
/// `is_new` hears whatever its rows and inherited prompt have wrong. Facts that the
/// prompt, a row that is left or a queued notice states as they are stay out.
/// Agents of an imported canvas have the ids of the original, whose store they
/// share: only the canvas of `config` tells their pins apart.
pub(crate) async fn replay_on(
    conn: &mut SqliteConnection,
    config: &SkillsConfig,
    agent_id: &str,
    seq: i64,
    lost: &[String],
    is_new: bool,
) -> Result<(), sqlx::Error> {
    let canvas = config.canvas_id.as_str();
    let agent = db::get_agent(&mut *conn, agent_id).await?;
    let agent = &agent.ok_or(sqlx::Error::RowNotFound)?;
    // Even one that an edit of the instructions has ended: undone, it is back.
    let epoch: Option<(String, bool)> = sqlx::query_as(
        "SELECT s.body, p.reason = 'inherited' FROM agent_prefix p
         JOIN prefix_blobs s ON s.digest = p.system_digest WHERE p.agent_id = ?",
    )
    .bind(agent_id)
    .fetch_optional(&mut *conn)
    .await?;
    let (prompt, inherited) = epoch.unzip();
    let rows = statements(conn, agent_id).await?;
    let (kept, later): (Vec<_>, Vec<_>) = rows.into_iter().partition(|(at, _)| *at < seq);
    let mut cut = Cut {
        is_new: is_new && prompt.as_deref().is_none_or(facts::is_readable),
        prompt,
        inherited: inherited.unwrap_or_default(),
        kept,
        lost,
        later: later.into_iter().map(|(_, text)| text).collect(),
    };
    cut.later.extend(waiting(conn, canvas, agent_id).await?);

    let mut news = origin(agent, &cut);
    // What a copy is told of its origin names it, too.
    cut.later.extend(news.iter().map(|(_, text)| text.clone()));
    news.extend(name(agent, &cut));
    news.extend(role(agent, &cut));
    if config.enabled {
        news.extend(skills(conn, agent, &cut).await?);
    }
    news.extend(pins(conn, canvas, agent, &cut).await?);
    news.extend(workstream(agent, &cut));
    news.extend(users(conn, agent_id, &cut).await?);
    for (kind, text) in news {
        queue_on(conn, agent_id, kind, &text).await?;
    }
    Ok(())
}

/// What a copy or promoted fork is, and its instructions if its prompt has
/// those of another agent.
fn origin(agent: &Agent, cut: &Cut) -> Vec<News> {
    let origin = cut.newest(facts::is_origin);
    let mut news: Vec<_> = origin
        .map(|text| facts::retold_origin(text))
        .into_iter()
        .collect();
    if cut.inherited && cut.newest(facts::is_instructed).is_some() {
        news.push(facts::instructed(
            agent.system_prompt.as_deref().unwrap_or_default(),
        ));
    }
    news.into_iter().map(|text| (Identity, text)).collect()
}

fn name(agent: &Agent, cut: &Cut) -> Option<News> {
    let now = quoted_name(&agent.title);
    let prompted = cut.prompted(&now, |prompt| facts::opens_with(prompt, &agent.title));
    let said = |text: &str| facts::name_in(text).map(String::from);
    cut.forgot(&now, prompted, said)
        .then(|| (Identity, facts::named(&agent.title)))
}

/// Notices of the same role read the same.
fn role(agent: &Agent, cut: &Cut) -> Option<News> {
    let role = agent.role.as_deref().unwrap_or_default();
    let now = facts::role(role);
    let prompted = cut.prompted(&now, |prompt| facts::prompted_role(prompt) == Some(role));
    let said = |text: &str| facts::is_role(text).then(|| text.to_owned());
    cut.forgot(&now, prompted, said).then_some((Identity, now))
}

/// No prompt states it. The first change that was lost shows what held before;
/// a new agent was in none.
fn workstream(agent: &Agent, cut: &Cut) -> Option<News> {
    let name = agent.workstream.as_deref().unwrap_or_default();
    let before = cut.lost.iter().find_map(|text| moved(text));
    let before = match before {
        Some((from, _)) => from,
        None => cut.is_new.then(String::new),
    };
    let said = |text: &str| moved(text).map(|(_, to)| to);
    cut.forgot(&quoted_name(name), before, said)
        .then(|| (Workstream, facts::in_workstream(name)))
}

async fn skills(
    conn: &mut SqliteConnection,
    agent: &Agent,
    cut: &Cut<'_>,
) -> Result<Option<News>, sqlx::Error> {
    let sql = "SELECT s.name FROM agent_skills a JOIN skills s ON s.name = a.skill_name
               WHERE a.agent_id = ?";
    let found = sqlx::query_scalar(sql).bind(&agent.id);
    let now = quoted_names(found.fetch_all(&mut *conn).await?);
    type Row = (String, String, Option<String>, Option<String>);
    let sql = "SELECT name, description, when_to_use, argument_hint FROM skills";
    let known: Vec<Row> = sqlx::query_as(sql).fetch_all(conn).await?;
    let known = known.into_iter().map(|(name, description, when, hint)| {
        let item = facts::skill_item(&name, &description, when.as_deref(), hint.as_deref());
        (name, item)
    });
    let known: Vec<_> = known.collect();
    let text = cut.loadout(&now, &facts::SKILLS, &known, skill_changes);
    Ok(text.map(|text| (Skill, text)))
}

async fn pins(
    conn: &mut SqliteConnection,
    canvas: &str,
    agent: &Agent,
    cut: &Cut<'_>,
) -> Result<Option<News>, sqlx::Error> {
    let sql = "SELECT p.name FROM tool_pins h JOIN tool_packages p ON p.revision = h.revision
               WHERE h.agent = ? AND h.canvas = ?";
    let found = sqlx::query_scalar(sql).bind(&agent.id).bind(canvas);
    let now = quoted_names(found.fetch_all(conn).await?);
    let text = cut.loadout(&now, &facts::PINS, &[], facts::pin_changes);
    Ok(text.map(|text| (Pin, text)))
}

fn quoted_names(names: Vec<String>) -> Names {
    names.iter().map(|name| quoted_name(name)).collect()
}

/// Users whom the rows that are left show under a former name, or whom only
/// lost notices renamed though the agent still knows them.
async fn users(
    conn: &mut SqliteConnection,
    agent_id: &str,
    cut: &Cut<'_>,
) -> Result<Vec<News>, sqlx::Error> {
    // `user:<id>:<name>`, with the name of its time.
    let labels: Vec<(i64, String)> = sqlx::query_as(
        "SELECT MAX(seq), from_label FROM agent_history
         WHERE agent_id = ? AND from_label LIKE 'user:%' GROUP BY from_label",
    )
    .bind(agent_id)
    .fetch_all(&mut *conn)
    .await?;
    // What a side conversation holds of its target has no label.
    let unlabelled: Vec<(i64, String)> = sqlx::query_as(
        "SELECT seq, message_json FROM agent_history
         WHERE agent_id = ? AND from_label IS NULL AND instr(message_json, 'From: ')",
    )
    .bind(agent_id)
    .fetch_all(&mut *conn)
    .await?;
    let unlabelled: Vec<(i64, String)> = unlabelled
        .into_iter()
        .filter_map(|(at, json)| {
            let message: ChatMessage = serde_json::from_str(&json).ok()?;
            Some((at, message.content.joined_texts()?))
        })
        .collect();
    let named = |label: &str, id: &str| {
        let name = label.strip_prefix("user:")?.strip_prefix(id)?;
        Some(facts::quoted_user(name.strip_prefix(':')?))
    };
    let mut news = Vec::new();
    for (id, name) in db::user_names(&mut *conn).await? {
        let short = db::short_user_id(&id);
        let said = |text: &str| {
            let renamed = facts::user_in(text).filter(|[.., it]| *it == short);
            renamed.map(|[old, new, _]| (old.to_owned(), new.to_owned()))
        };
        let shown = labels
            .iter()
            .filter_map(|(at, it)| Some((*at, named(it, &id)?)));
        let kept = cut
            .kept
            .iter()
            .filter_map(|(at, it)| Some((*at, said(it)?.1)));
        let sent = unlabelled
            .iter()
            .filter_map(|(at, it)| Some((*at, facts::sender_in(it, short)?)));
        let later = cut.later.iter().rev().find_map(|it| Some(said(it)?.1));
        let mut told = later.or_else(|| Some(shown.chain(sent).chain(kept).max()?.1));
        if let (None, Some((old, _))) = (&told, cut.lost.iter().find_map(|it| said(it))) {
            let knows = db::knows_user(&mut *conn, agent_id, &id).await?;
            told = knows.then_some(old);
        }
        if let Some(told) = told.filter(|told| *told != facts::quoted_user(&name)) {
            news.push((User, facts::user_renamed(&told, &name, short)));
        }
    }
    Ok(news)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_catalog::PinAction;
    use genai::chat::ToolResponse;
    use serde_json::json;

    fn config(canvas: &str) -> SkillsConfig {
        SkillsConfig {
            canvas_id: canvas.into(),
            ..Default::default()
        }
    }

    fn prompt() -> String {
        let opening = facts::opening("Al", Some("Clerk"));
        let (run, ruler) = (
            facts::item("run", "Runs `x`."),
            facts::item("ruler", "Measures."),
        );
        format!(
            "{opening}\nWork.\n\n{}\n\n{}\n{run}\n\n{}\n{ruler}",
            facts::HOW_TO_WORK,
            facts::SKILLS_SECTION,
            facts::PINS_SECTION
        )
    }

    fn cut<'a>(prompt: Option<&str>, kept: &[&str], lost: &'a [String]) -> Cut<'a> {
        Cut {
            prompt: prompt.map(String::from),
            is_new: false,
            inherited: false,
            kept: kept.iter().map(|text| (1, text.to_string())).collect(),
            lost,
            later: Vec::new(),
        }
    }

    fn set(names: &[&str]) -> Names {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[tokio::test]
    async fn the_last_statement_left_decides() {
        let pool = crate::test_support::pool().await;
        let mut agent = crate::test_support::agent(&pool, "a").await;
        let lost = [facts::named("Cy")];
        let renamed = &*facts::renamed("Al", "Bo");
        let prompt = &*prompt();
        let unread = Some("Another prompt");
        for (prompt, kept, now, forgot) in [
            (Some(prompt), &[][..], "Al", false),
            (Some(prompt), &[], "Cy", true),
            (Some(prompt), &[renamed], "Bo", false),
            (Some(prompt), &[renamed], "Al", true),
            (unread, &[], "Cy", true),
            // The next request renders the prompt.
            (None, &[], "Cy", false),
            (None, &[renamed], "Cy", true),
        ] {
            agent.title = now.into();
            let news = name(&agent, &cut(prompt, kept, &lost));
            assert_eq!(news.is_some(), forgot, "{prompt:?} {kept:?} {now}");
        }
    }

    #[tokio::test]
    async fn a_copy_that_has_worked_is_told_of_its_origin_as_it_stands() {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "B").await;
        let copied = facts::copied("A", "B");
        let news = origin(&agent, &cut(None, &[], &[copied]));
        let [(Identity, text)] = news.as_slice() else {
            panic!("{news:?}");
        };
        assert_eq!(facts::name_in(text), Some("B"));
        assert!(text.contains(crate::fork_guidance::FRESH_START) && !text.contains("on disk"));
        // Cut again, it stays as it is.
        let again = origin(&agent, &cut(None, &[], std::slice::from_ref(text)));
        assert_eq!(again, news);
    }

    #[test]
    fn a_list_is_told_again_for_what_the_cut_changed() {
        let now = set(&["gauge"]);
        let gauge = facts::PINS.say(&now);
        for (kept, lost, told) in [
            (None, "[Tool scout] Swapped `ruler` for `gauge`", true),
            (None, "[Tool loadout] Unpinned `ruler`", true),
            (None, "[Tool scout] Suggested `ruler`", false),
            (None, "[Tool loadout] Unpinned `level`", false),
            (None, &facts::PINS.say(&set(&[])), true),
            (Some(&*gauge), "[Tool loadout] Unpinned `ruler`", false),
        ] {
            let lost = [lost.to_string()];
            let prompt = prompt();
            let cut = cut(Some(&prompt), kept.as_slice(), &lost);
            let text = cut.loadout(&now, &facts::PINS, &[], facts::pin_changes);
            assert_eq!(text, told.then(|| gauge.clone()), "{kept:?} {lost:?}");
        }
    }

    #[test]
    fn a_change_by_its_own_tool_is_read_in_every_form() {
        let skill = |added| vec![("run".to_string(), added)];
        for (text, changes) in [
            (
                r#"{"status":"already_attached","skill":"run"}"#,
                skill(true),
            ),
            (r#"{"status":"detached","skill":"run"}"#, skill(false)),
            (r#"{"status":"deleted","name":"run"}"#, skill(false)),
            (
                r#"{"status":"forked","name":"run","attached":true}"#,
                skill(true),
            ),
            (
                r#"{"status":"created","name":"run","attached":false}"#,
                vec![],
            ),
            (r#"{"error":"Skill 'run' is not attached."}"#, vec![]),
        ] {
            assert_eq!(skill_changes(text), changes, "{text}");
        }
    }

    #[tokio::test]
    async fn only_results_of_its_own_tools_state_a_fact() {
        let pool = crate::test_support::pool().await;
        let id = crate::test_support::agent(&pool, "a").await.id;
        let attached = r#"{"status":"attached","skill":"run"}"#;
        let own = json!({"name":"tool:attach_skill", "arguments":{"name":"run"}});
        for (tool, args) in [
            ("attach_skill", json!({"name":"run"})),
            ("use_tool", own),
            ("mcp_echo", json!({"name":"skill"})),
        ] {
            let call = ToolCall {
                call_id: "call_0".into(),
                fn_name: tool.into(),
                fn_arguments: args,
                thought_signatures: None,
            };
            let result = ToolResponse::new("call_0", attached);
            for row in [ChatMessage::from(vec![call]), ChatMessage::from(result)] {
                let stored = db::append_history_message(&pool, &id, &row, None, Some("self"));
                stored.await.unwrap();
            }
        }
        let mut conn = pool.acquire().await.unwrap();
        let read = statements(&mut conn, &id).await.unwrap();
        let read: Vec<_> = read.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(read, [attached; 2]);
    }

    /// An imported canvas has the agent ids of the one it was exported from.
    #[tokio::test]
    async fn only_pins_and_intents_of_its_own_canvas_count() {
        let pool = crate::test_support::pool().await;
        let id = crate::test_support::agent(&pool, "a").await.id;
        for (intent, canvas, name) in [("i1", "c", "a"), ("i2", "c", "b"), ("i3", "other", "x")] {
            let sql =
                "INSERT INTO tool_pin_notices(id,canvas,agent,body,created_at) VALUES(?,?,?,?,1)";
            let insert = sqlx::query(sql).bind(intent).bind(canvas).bind(&id);
            let body = facts::pin_changed(true, PinAction::Attach(name));
            insert.bind(body).execute(&pool).await.unwrap();
            let package = "INSERT INTO tool_packages (name, revision, description, input_schema, \
                           requirements, idle_since) VALUES (?1, ?1, '', '{}', '{}', 0)";
            sqlx::query(package)
                .bind(name)
                .execute(&pool)
                .await
                .unwrap();
            let pin = "INSERT INTO tool_pins (canvas, agent, revision) VALUES (?, ?, ?)";
            let pin = sqlx::query(pin).bind(canvas).bind(&id).bind(name);
            pin.execute(&pool).await.unwrap();
        }
        // It was queued already and only waits to be deleted.
        let applied = "INSERT INTO tool_applied_notices(id) VALUES('i1')";
        sqlx::query(applied).execute(&pool).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let texts = waiting(&mut conn, "c", &id).await.unwrap();
        assert_eq!(texts, ["[Tool scout] Pinned `b`"]);

        drop(conn);

        let pinned = ChatMessage::system(facts::PINS.say(&set(&["a", "b"])));
        db::append_history_message(&pool, &id, &pinned, None, Some("system"))
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let lost = [facts::pin_changed(true, PinAction::Attach("x"))];
        replay_on(&mut conn, &config("c"), &id, i64::MAX, &lost, false)
            .await
            .unwrap();
        let told = "SELECT COUNT(*) FROM pending_notices";
        let told: i64 = sqlx::query_scalar(told)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(told, 0);
    }

    #[tokio::test]
    async fn a_user_of_an_open_ask_is_known_without_a_row() {
        let pool = crate::test_support::pool().await;
        let id = crate::test_support::agent(&pool, "a").await.id;
        let ada = db::create_user(&pool, "Ada").await.unwrap().id;
        let asker = db::MessageSender::Agent(id.clone());
        let ask = db::NewCallback {
            target_user: Some(&ada),
            ..db::NewCallback::new(&asker, None, 60)
        };
        let ask = db::create_callback(&pool, ask).await.unwrap().id;
        for name in ["Bea", "Cy"] {
            let renamed = db::set_user_display_name(&pool, &ada, name).await;
            assert!(renamed.unwrap());
        }
        let mut conn = pool.acquire().await.unwrap();
        let lost = waiting(&mut conn, "c", &id).await.unwrap();
        assert_eq!(lost.len(), 2);
        replay_on(&mut conn, &config("c"), &id, 1, &lost, false)
            .await
            .unwrap();
        let queued = waiting(&mut conn, "c", &id).await.unwrap();
        assert_eq!(queued, lost, "the newest of them says it all");
        drop(conn);
        let clear = "DELETE FROM pending_notices";
        for open in [true, false] {
            let mut conn = pool.acquire().await.unwrap();
            sqlx::query(clear).execute(&mut *conn).await.unwrap();
            for _again in 0..2 {
                replay_on(&mut conn, &config("c"), &id, 1, &lost, false)
                    .await
                    .unwrap();
            }
            let told = waiting(&mut conn, "c", &id).await.unwrap();
            let news = facts::user_renamed("Ada", "Cy", db::short_user_id(&ada));
            assert_eq!(told, if open { vec![news] } else { vec![] });
            drop(conn);
            assert_eq!(db::fulfill_callback(&pool, &ask).await.unwrap(), open);
        }
    }
}
