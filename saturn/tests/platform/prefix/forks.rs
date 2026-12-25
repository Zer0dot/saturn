//! A fork, copy or promotion continues the conversation it came from.

use super::kit::{call, quick_shells, search, text, Talk, Wire, World};
use super::{cause, told, verdict, Cause, Part, INLINE, JOINED, LIFTING, WIRES};
use crate::common::{agent_row, fork, scalar};
use crate::compaction_support::window;
use crate::support::attached_integration;
use saturn::agent_processes;
use saturn::context::calibration::TokenRatio;
use saturn::db::{self, GithubRepo, MessageSender, RepoPoolMode};
use saturn::skills::run::{spawn_skill_fork, SkillForkParams};
use saturn::skills::scout::{spawn_scout_fork, Review};
use saturn::trigger_fork::{spawn_trigger_fork, TriggerForkContext};
use serde_json::json;
use std::sync::Arc;
use tokio::process::{Child, Command};

/// A canvas whose GitHub App covers only what each agent was granted, and
/// cannot mint: a grant shows as an outage, no grant as "no repositories".
async fn world(wire: Wire) -> Arc<World> {
    let world = World::with(wire, |config| {
        quick_shells(config);
        config.github.app_id = Some("1".into());
        config.github.app_slug = Some("app".into());
        config.github.private_key = Some("not a key".into());
    })
    .await;
    let pool = &world.state.pool;
    db::save_github_installation(pool, 1, "acme", None, "app", "app[bot]", None, None, None)
        .await
        .unwrap();
    let scoped = db::set_repo_scope(pool, 1, RepoPoolMode::None, &[]).await;
    assert!(scoped.unwrap());
    world.private_workspaces();
    world
}

/// A parent with thinking, a live shell, a process note and its own grant.
/// The returned process is the one noted.
async fn busy_parent(world: &Arc<World>) -> (Talk, Child) {
    let pool = &world.state.pool;
    let mut parent = world.agent("Parent").await;
    let repo = GithubRepo {
        id: 7,
        full_name: "acme/site".into(),
    };
    db::add_agent_repo_extra(pool, &parent.id, &repo)
        .await
        .unwrap();
    let owner = agent_processes::marker(pool, &parent.id).await.unwrap();
    // A process with a display is taken for the user's own.
    let leftover = Command::new("sleep")
        .arg("300")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env(agent_processes::OWNER_ENV, owner)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let serve = call("bash", json!({"command":"exec sleep 300"}));
    parent.turn("serve it", vec![serve, text("started")]).await;
    parent.turn("carry on", vec![text("fine")]).await;
    verdict(
        &mut parent,
        &[cause("V4", Part::System, "running=true"), JOINED],
    );
    (parent, leftover)
}

/// Posts to an action of `talk`'s agent that makes another; returns its `id`.
async fn made(talk: &Talk, action: &str, id: &str) -> String {
    let body = json!({"question":"why?", "request_id":"r1"});
    talk.post(action, body).await[id]
        .as_str()
        .unwrap()
        .to_string()
}

async fn answer_in(parent: &Talk, id: &str) -> Talk {
    let mut fork = parent.continued_by(id);
    fork.resume(vec![search(), text("answer")]).await.unwrap();
    fork
}

/// The fork that `parent`'s trigger of `kind` spawns when it comes due.
async fn triggered(parent: &Talk, kind: &str) -> Talk {
    let state = &parent.world.state;
    let pool = &state.pool;
    let trigger = attached_integration(pool, &parent.id, kind, kind, json!({})).await;
    let ctx = TriggerForkContext {
        pool,
        events: &state.events,
        interrupt_map: &state.interrupt_map,
        workspace: &state.config.workspace,
    };
    let target = agent_row(pool, &parent.id).await;
    let id = spawn_trigger_fork(ctx, &trigger, "due", "due", &target).await;
    answer_in(parent, &id.unwrap()).await
}

const fn seed(text: &'static str) -> Cause {
    cause("V5", Part::System, text).on(LIFTING)
}

const SCHEDULED: &str = "ephemeral schedule fork";
const ASKED: &str = "ephemeral fork answering one question";

#[tokio::test]
async fn s15_forks_continue_a_busy_parent_v4_v5_v6() {
    // Gone as soon as no prompt lists shells.
    const SHELL: Cause = cause("V6", Part::System, "running=true").maskable();
    const GRANT: Cause = cause("V6", Part::System, "no repositories are open to you");
    const NOTE: Cause = cause("V6", Part::Messages, "Your background processes");

    for wire in WIRES {
        let world = world(wire).await;
        let (parent, _leftover) = busy_parent(&world).await;
        let state = &world.state;
        let (pool, events) = (&state.pool, &state.events);

        for (kind, guidance) in [
            ("schedule", SCHEDULED),
            ("watcher", "ephemeral watcher fork"),
        ] {
            let mut fork = triggered(&parent, kind).await;
            verdict(&mut fork, &[SHELL, GRANT, NOTE, JOINED, seed(guidance)]);
        }

        let target = agent_row(pool, &parent.id).await;
        for review in [Review::Skill, Review::Tool { pins: Vec::new() }] {
            let id = spawn_scout_fork(
                review,
                pool,
                events,
                &state.interrupt_map,
                &state.config.workspace,
                &target,
                60,
            );
            let mut scout = answer_in(&parent, &id.await.unwrap()).await;
            verdict(&mut scout, &[SHELL, GRANT, NOTE, JOINED]);
        }

        let snapshot = db::get_latest_history_rowid(pool, &parent.id).await;
        let skill = SkillForkParams {
            skill_name: "notes",
            rendered_body: "Write notes.",
            allowed_tools: &[],
            asker: MessageSender::Agent(parent.id.clone()),
            caller_label: parent.id.clone(),
            parent_agent_id: &parent.id,
            snapshot: snapshot.unwrap(),
            model: None,
            model_tier: None,
            workstream: None,
            callback_ping_interval: 60,
            skills_dir: "/nonexistent",
            workspace_root: None,
            bash_user: None,
        };
        let Ok((skill, _)) = spawn_skill_fork(pool, events, skill).await else {
            panic!("no skill fork")
        };
        let mut fork = answer_in(&parent, &skill.id).await;
        let identity = cause("V6", Part::System, "notes (skill)");
        let guidance = seed("ephemeral fork executing a skill");
        verdict(&mut fork, &[SHELL, GRANT, NOTE, JOINED, identity, guidance]);

        if wire == Wire::Gemini {
            // Its adapter signs calls whose signature an Ask removed.
            continue;
        }
        let id = made(&parent, "ask", "fork_id").await;
        let mut fork = answer_in(&parent.without_reasoning(), &id).await;
        // An Ask gets a copy of the rows, the process note included.
        verdict(&mut fork, &[SHELL, GRANT, JOINED, seed(ASKED)]);
    }
}

/// A parent with two turns, and a fork that continued it for one.
async fn forked(world: &Arc<World>) -> (Talk, Talk) {
    let pool = &world.state.pool;
    let mut parent = world.agent("Parent").await;
    parent.turn("first topic", vec![text("one")]).await;
    parent.turn("second topic", vec![text("two")]).await;
    verdict(&mut parent, &[]);
    let target = agent_row(pool, &parent.id).await;
    let snapshot = db::get_latest_history_rowid(pool, &parent.id).await;
    let id = fork(pool, "Parent", &target, snapshot.unwrap()).await.id;
    let mut fork = parent.continued_by(&id);
    fork.turn("start", vec![text("started")]).await;
    verdict(&mut fork, &[]);
    (parent, fork)
}

#[tokio::test]
async fn s16_a_parent_compacts_under_a_live_fork_v25() {
    for wire in WIRES {
        let world = World::new(wire).await;
        world.tune(|ctx| {
            ctx.token_ratio = TokenRatio::new(1.0);
            ctx.context_config = window(200_000, 40_000, 2_000);
        });
        let (mut parent, mut fork) = forked(&world).await;
        let essay = search().saying(&"xzy ! ".repeat(8_000));
        world.expect_compaction();
        parent.turn("an essay", vec![essay, text("done")]).await;
        verdict(&mut parent, &[]);
        fork.turn("continue", vec![text("continued")]).await;
        fork.turn("finish", vec![text("finished")]).await;
        let compacted = cause("V25", Part::Messages, "COMPACTED HISTORY");
        verdict(&mut fork, &[compacted, JOINED]);
    }
}

#[tokio::test]
async fn s16_a_parent_reverts_under_a_live_fork_v25() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let (parent, mut fork) = forked(&world).await;
        // The fork inherited this row and everything after it.
        let sql = "SELECT seq FROM agent_history WHERE agent_id = ? \
                   AND message_json LIKE '%second topic%'";
        let second: i64 = scalar(&world.state.pool, sql, &[&parent.id]).await;
        parent.post("revert", json!({"from_seq":second})).await;
        fork.turn("continue", vec![text("continued")]).await;
        let cut = cause("V25-revert", Part::Messages, "second topic");
        verdict(&mut fork, &[cut, JOINED]);
    }
}

#[tokio::test]
async fn s17_duplicate_promote_and_ask_again_v5_v26() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let mut parent = world.agent("Original").await;
        parent.turn("hello", vec![search(), text("hi")]).await;
        verdict(&mut parent, &[]);

        let mut copy = parent.continued_by(&made(&parent, "duplicate", "id").await);
        copy.turn("who are you?", vec![search(), text("a copy")])
            .await;
        verdict(&mut copy, &[cause("V26", Part::System, "(copy)")]);
        told(&copy, &["V26"], "(copy)", 1);

        let mut fork = triggered(&parent, "schedule").await;
        verdict(&mut fork, &[seed(SCHEDULED), JOINED]);
        let mut promoted = fork.continued_by(&made(&fork, "continue", "id").await);
        promoted.turn("stay", vec![search(), text("staying")]).await;
        verdict(
            &mut promoted,
            &[
                cause("V26", Part::System, "(continued)"),
                cause("V26", Part::Messages, SCHEDULED).on(INLINE),
                cause("V26", Part::Messages, SCHEDULED).maskable(),
                JOINED,
            ],
        );
        told(&promoted, &["V26"], "(continued)", 1);

        if wire == Wire::Gemini {
            continue;
        }
        let id = made(&parent, "ask", "fork_id").await;
        let mut first = answer_in(&parent.without_reasoning(), &id).await;
        verdict(&mut first, &[seed(ASKED), JOINED]);
        let id = made(&first, "follow_up", "fork_id").await;
        let mut again = answer_in(&first.without_reasoning(), &id).await;
        let lifted = cause("V26-ask", Part::System, ASKED).on(LIFTING);
        verdict(&mut again, &[lifted, JOINED]);
    }
}
