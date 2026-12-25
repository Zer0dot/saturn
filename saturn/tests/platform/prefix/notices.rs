//! Whatever another task tells the agent is appended, never inserted or lifted.

use super::kit::{call, failure, search, text, Talk, World};
use super::{cause, pin_skill, told, verdict, Cause, Part};
use super::{ALL_WIRES, INLINE, JOINED, LIFTING, WIRES};
use crate::common::{agent_row, create_test_message, exec, ToolResultExt, ToolRig};
use axum::http::StatusCode;
use saturn::db;
use saturn::skills::scout::{spawn_scout_fork, Review};
use saturn::tools::{execute_tool, ToolContext};
use serde_json::json;
use std::future::Future;

const FAILURE: &str = "Provider error";

#[tokio::test]
async fn s03_provider_failures_and_operator_retry_v2_v3_v18() {
    for wire in ALL_WIRES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Patient").await;
        let replies = vec![failure(503), search(), text("found")];
        talk.turn("search", replies).await;
        talk.turn("thanks", vec![text("welcome")]).await;
        verdict(
            &mut talk,
            &[
                cause("V3", Part::System, FAILURE).on(LIFTING),
                // Gone as soon as error rows stop reaching the provider.
                cause("V2", Part::Messages, FAILURE).maskable(),
            ],
        );

        let mut talk = world.agent("Halted").await;
        create_test_message(&world.state.pool, &talk.id, "search").await;
        let halted = talk.resume(vec![search(), failure(403)]).await;
        halted.expect_err("a 403 is final");
        talk.retry().await;
        talk.resume(vec![search(), text("found")]).await.unwrap();
        talk.turn("thanks", vec![text("welcome")]).await;
        verdict(
            &mut talk,
            &[
                cause("V3", Part::System, FAILURE).on(LIFTING),
                // Only a trailing error row brings it about here.
                cause("V18", Part::Messages, "previous turn ended").maskable(),
            ],
        );
        told(&talk, &[], FAILURE, 0);
    }
}

/// Runs `news` before a turn, or during its first round when `busy`.
async fn while_talking(
    talk: &mut Talk,
    busy: bool,
    news: impl Future<Output = ()> + Send + 'static,
) {
    if busy {
        let replies = vec![search().after(news), text("done")];
        talk.turn("work on it", replies).await;
    } else {
        news.await;
    }
    talk.turn("next", vec![text("ok")]).await;
}

/// What becomes of a `System` row that holds `text`.
fn row(busy: bool, text: &'static str) -> Vec<Cause> {
    let mut causes = vec![cause("V3", Part::System, text).on(LIFTING), JOINED];
    if busy {
        let inserted = cause("V2", Part::Messages, text);
        // Until the row stops being lifted, only `system` shows it.
        causes.extend([inserted.on(INLINE), inserted.on(LIFTING).maskable()]);
    }
    causes
}

#[tokio::test]
async fn s04_notices_while_idle_and_while_executing_v2_v3_v19() {
    const ATTACHED: &str = "The user attached the skill `warmup`";
    const RECOMMENDED: &str = "[Skill scout] recommended `warmup`";
    const PINNED: &str = "[Tool loadout] Pinned `ruler`";
    const RENAMED: &str = "Your name has been changed";

    for (wire, busy) in WIRES.into_iter().flat_map(|w| [(w, false), (w, true)]) {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Alpha").await;
        talk.turn("hello", vec![text("hi")]).await;
        let agent = format!("/api/v1/agents/{}", talk.id);

        pin_skill(pool, &talk.id, "warmup").await;
        db::detach_skill(pool, &talk.id, "warmup").await.unwrap();
        let (api, uri) = (world.api.clone(), format!("{agent}/skills/warmup"));
        let attach = async move {
            let attached = api.post(&uri, json!({})).await;
            attached.is(StatusCode::CREATED);
        };
        while_talking(&mut talk, busy, attach).await;
        verdict(&mut talk, &row(busy, ATTACHED));

        let state = &world.state;
        let parent = agent_row(pool, &talk.id).await;
        let scout = spawn_scout_fork(
            Review::Skill,
            pool,
            &state.events,
            &state.interrupt_map,
            &state.config.workspace,
            &parent,
            60,
        );
        let (scout, parent, rig) = (scout.await.unwrap(), parent.id, ToolRig::new(pool));
        let recommend = async move {
            let ctx = ToolContext {
                ephemeral_parent_id: Some(&parent),
                is_skill_scout: true,
                ..rig.ctx(&scout)
            };
            let args = json!({"name":"warmup", "reason":"fits the task"});
            execute_tool(&ctx, "recommend_skill", &args).await.ok();
        };
        while_talking(&mut talk, busy, recommend).await;
        verdict(&mut talk, &row(busy, RECOMMENDED));

        if busy {
            exec(
                pool,
                "INSERT INTO tool_packages (name, revision, description, input_schema, \
                 requirements, idle_since, archive) \
                 VALUES ('ruler', 'r1', 'Measures.', '{}', '{}', unixepoch(), X'00')",
                &[],
            )
            .await;
            let pin = call("attach_tool", json!({"name":"ruler"}));
            talk.turn("pin it", vec![pin, search(), text("pinned")])
                .await;
            talk.turn("next", vec![text("ok")]).await;
            verdict(&mut talk, &row(busy, PINNED));
            told(&talk, &[], PINNED, 1);
        }

        let edit = |field: &str, value: &str| {
            let (api, uri, body) = (world.api.clone(), agent.clone(), json!({ field: value }));
            async move {
                api.put(&uri, body).await.ok();
            }
        };
        while_talking(&mut talk, busy, edit("role", "Keeper of rulers")).await;
        verdict(
            &mut talk,
            &[cause("V19", Part::System, "Your role: Keeper"), JOINED],
        );
        while_talking(&mut talk, busy, edit("title", "Omega")).await;
        let title = cause("V19", Part::System, "You are '");
        // This notice is a user row already.
        let inserted = busy.then_some(cause("V2", Part::Messages, RENAMED));
        let causes: Vec<_> = [title, JOINED].into_iter().chain(inserted).collect();
        verdict(&mut talk, &causes);

        talk.post("terminate", json!({})).await;
        world.agent("Omega").await;
        talk.post("restore", json!({})).await;
        talk.turn("welcome back", vec![text("ok")]).await;
        verdict(&mut talk, &[title, JOINED]);

        told(&talk, &[], ATTACHED, 1);
        told(&talk, &[], RECOMMENDED, 1);
        told(&talk, &[], RENAMED, 1);
        told(&talk, &["V19-notice"], "Keeper of rulers", 1);
        told(&talk, &["V19-notice"], "Omega (1)", 1);
    }
}
