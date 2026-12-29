//! A fork, copy or promotion continues the conversation it came from.

use super::kit::{call, quick_shells, search, text, Talk, Wire, World};
use super::replay::FROM_BEFORE;
use super::{cause, told, verdict, Cause, Part, LIFTING, WIRES};
use crate::common::{agent_row, exec, fork, say, scalar};
use crate::compaction_support::window;
use crate::support::attached_integration;
use base64::prelude::{Engine, BASE64_STANDARD};
use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent};
use saturn::agent_processes;
use saturn::context::calibration::TokenRatio;
use saturn::db::{self, GithubRepo, MessageSender, RepoPoolMode};
use saturn::fork_guidance::{self, SCHEDULE_FORK_GUIDANCE};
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
    verdict(&mut parent, &[cause("V4", Part::System, "running=true")]);
    (parent, leftover)
}

/// Posts to an action of `talk`'s agent that makes another; returns its `id`.
pub(super) async fn made(talk: &Talk, action: &str, id: &str) -> String {
    let body = json!({"question":"why?", "request_id":"r1"});
    talk.post(action, body).await[id]
        .as_str()
        .unwrap()
        .to_string()
}

pub(super) async fn answer_in(parent: &Talk, id: &str) -> Talk {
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

/// A run of the skill `notes` for `host`, which inherits the rows to `snapshot`.
pub(super) async fn skill_fork(host: &Talk, snapshot: Option<i64>) -> String {
    let state = &host.world.state;
    let workspace = &state.config.workspace;
    let params = SkillForkParams {
        skill_name: "notes",
        rendered_body: "Write notes.",
        allowed_tools: &[],
        asker: MessageSender::Agent(host.id.clone()),
        caller_label: host.id.clone(),
        parent_agent_id: &host.id,
        snapshot,
        model: None,
        model_tier: None,
        workstream: None,
        callback_ping_interval: 60,
        skills_dir: "/nonexistent",
        workspace_root: workspace.enabled.then_some(&*workspace.root),
        bash_user: None,
    };
    match spawn_skill_fork(&state.pool, &state.events, params).await {
        Ok((fork, _)) => fork.id,
        Err(error) => panic!("no skill fork: {}", error.message()),
    }
}

async fn last_seq(talk: &Talk) -> Option<i64> {
    let pool = &talk.world.state.pool;
    db::get_latest_history_rowid(pool, &talk.id).await.unwrap()
}

const fn seed(text: &'static str) -> Cause {
    cause("V5", Part::System, text).on(LIFTING)
}

const SCHEDULED: &str = "ephemeral schedule fork";
const ASKED: &str = "ephemeral fork answering one question";

#[tokio::test]
async fn s15_forks_continue_a_busy_parent_v4_v5_v6() {
    const GRANT: Cause = cause("V6", Part::System, "no repositories are open to you");
    const NOTE: Cause = cause("V6", Part::Messages, "Your background processes");
    /// The prompt names its parent's grant, which a fork does not have.
    fn told_its_own_state(fork: &Talk) {
        told(fork, &[], "Your GitHub access changed", 1);
        told(fork, &[], "the agent you were forked from", 1);
    }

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
            verdict(&mut fork, &[GRANT, NOTE, seed(guidance)]);
            told_its_own_state(&fork);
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
            verdict(&mut scout, &[GRANT, NOTE]);
            told_its_own_state(&scout);
        }

        let skill = skill_fork(&parent, last_seq(&parent).await).await;
        let mut fork = answer_in(&parent, &skill).await;
        let identity = cause("V6", Part::System, "notes (skill)");
        let guidance = seed("ephemeral fork executing a skill");
        verdict(&mut fork, &[GRANT, NOTE, identity, guidance]);
        told_its_own_state(&fork);
        told(&fork, &[], "You are 'notes (skill)'", 1);

        if wire == Wire::Gemini {
            // Its adapter signs calls whose signature an Ask removed.
            continue;
        }
        let id = made(&parent, "ask", "fork_id").await;
        let mut fork = answer_in(&parent.without_reasoning(), &id).await;
        // An Ask gets a copy of the rows, the process note included.
        verdict(&mut fork, &[GRANT, seed(ASKED)]);
        told_its_own_state(&fork);
    }
}

/// The parent waits for the reply to a tool round when it is asked.
#[tokio::test]
async fn s57_an_ask_amid_a_turn_goes_on_from_its_finished_round_v4() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let mut parent = world.agent("Parent").await;
        let (tell, told) = tokio::sync::oneshot::channel();
        let asked = parent.continued_by(&parent.id);
        let ask = async move {
            let _ = tell.send(made(&asked, "ask", "fork_id").await);
        };
        // The fork never sees the answer.
        let answer = text("done").bare().unkept().after(ask);
        parent.turn("look", vec![search().bare(), answer]).await;
        let mut fork = answer_in(&parent, &told.await.unwrap()).await;
        verdict(&mut fork, &[seed(ASKED)]);
        assert!(!fork.canon().text().contains("Snapshot tool"));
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
    let id = fork(pool, "Parent", &target, last_seq(&parent).await)
        .await
        .id;
    let mut fork = parent.continued_by(&id);
    fork.turn("start", vec![text("started")]).await;
    verdict(&mut fork, &[]);
    (parent, fork)
}

/// Where the parent of [`forked`] reverts to: the fork inherited that row.
async fn second_topic(parent: &Talk) -> serde_json::Value {
    let sql = "SELECT seq FROM agent_history WHERE agent_id = ? \
               AND message_json LIKE '%second topic%'";
    let seq: i64 = scalar(&parent.world.state.pool, sql, &[&parent.id]).await;
    json!({ "from_seq": seq })
}

const SECOND_TOPIC_CUT: Cause = cause("V25-revert", Part::Messages, "second topic");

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
        verdict(&mut fork, &[compacted]);
    }
}

#[tokio::test]
async fn s16_a_parent_reverts_under_a_live_fork_v25() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let (parent, mut fork) = forked(&world).await;
        let before = fork.post("history/sync", json!({})).await;
        assert!(!before["rows"].to_string().contains("second topic"));
        parent.post("revert", second_topic(&parent).await).await;
        let since = json!({"checkpoint": before["checkpoint"]});
        let after = fork.post("history/sync", since).await;
        assert_eq!(after["mode"], "replace", "its rows have other numbers");
        assert!(after["rows"].to_string().contains("second topic"));
        fork.turn("continue", vec![text("continued")]).await;
        verdict(&mut fork, &[SECOND_TOPIC_CUT]);
        let uri = format!("/api/v1/agents/{}/history", fork.id);
        let listed = world.api.get(&uri).await.ok().to_string();
        assert!(listed.contains("second topic") && listed.contains("continued"));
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
        verdict(&mut fork, &[seed(SCHEDULED)]);
        let mut promoted = fork.continued_by(&made(&fork, "continue", "id").await);
        promoted.turn("stay", vec![search(), text("staying")]).await;
        verdict(
            &mut promoted,
            &[
                cause("V26", Part::System, "(continued)"),
                cause("V26", Part::Messages, SCHEDULED),
            ],
        );
        told(&promoted, &["V26"], "(continued)", 1);

        if wire == Wire::Gemini {
            continue;
        }
        let id = made(&parent, "ask", "fork_id").await;
        let mut first = answer_in(&parent.without_reasoning(), &id).await;
        verdict(&mut first, &[seed(ASKED)]);
        let id = made(&first, "follow_up", "fork_id").await;
        let mut again = answer_in(&first.without_reasoning(), &id).await;
        let lifted = cause("V26-ask", Part::System, ASKED).on(LIFTING);
        verdict(&mut again, &[lifted]);
    }
}

/// Every kind of copy gets a fact with the row that stated it: it hears again
/// only of what has changed since.
#[tokio::test]
async fn s38_a_copy_is_not_told_twice_v6_v26() {
    const DOCS: &str = "Host docs are mounted at /mnt/docs.";
    for wire in WIRES {
        let world = World::new(wire).await;
        let mut parent = world.agent("Original").await;
        parent.turn("hello", vec![text("hi")]).await;
        world.tune(|ctx| ctx.workspace_config.mounts_note = Some(DOCS.into()));
        parent.turn("look", vec![search(), text("seen")]).await;
        verdict(&mut parent, &[]);
        told(&parent, &[], DOCS, 1);
        let looked = parent.continued_by(&parent.id);
        let seq = last_seq(&parent).await;

        let fork = triggered(&parent, "schedule").await;
        let promoted = made(&fork, "continue", "id").await;
        let mut copies = vec![fork.continued_by(&promoted)];

        let (sender, asked) = std::sync::mpsc::channel();
        let (api, uri) = (
            world.api.clone(),
            format!("/api/v1/agents/{}/ask", parent.id),
        );
        let ask = async move {
            let ask = api.post(&uri, json!({"question":"why?"})).await;
            sender.send(ask.body["fork_id"].clone()).unwrap();
        };
        let replies = vec![search().after(ask), text("done")];
        parent.turn("work", replies).await;
        let body = json!({ "up_to_seq": seq });
        let copy = parent.post("duplicate", body).await;
        copies.push(looked.continued_by(copy["id"].as_str().unwrap()));
        for copy in &mut copies {
            copy.turn("go on", vec![search(), text("ok")]).await;
            verdict(copy, &[]);
            told(copy, &[], DOCS, 1);
        }

        if wire == Wire::Gemini {
            continue;
        }
        let id = asked.recv().unwrap();
        let mut ask = answer_in(&looked.without_reasoning(), id.as_str().unwrap()).await;
        verdict(&mut ask, &[]);
        told(&ask, &[], DOCS, 1);
        let id = made(&ask, "follow_up", "fork_id").await;
        let mut again = answer_in(&ask.without_reasoning(), &id).await;
        verdict(&mut again, &[]);
        told(&again, &[], DOCS, 1);
        let mut promoted = again.continued_by(&made(&again, "continue", "id").await);
        promoted.turn("stay", vec![search(), text("staying")]).await;
        verdict(&mut promoted, &[]);
        told(&promoted, &[], DOCS, 1);
        told(&promoted, &[], "(continued 2)", 1);
    }
}

/// A copy gets the news of a user's new name with the row that holds it. One
/// made while the news waits for its source, or promoted later, gets its own.
#[tokio::test]
async fn s65_copies_and_a_user_rename_v6_v26() {
    const FORMERLY: &str = "The user formerly called";
    for wire in WIRES {
        let world = World::new(wire).await;
        let mut parent = world.agent("Original").await;
        parent.user_turn("hello", vec![text("hi")]).await;
        verdict(&mut parent, &[]);
        let greeted = parent.continued_by(&parent.id);

        let (sender, copied) = std::sync::mpsc::channel();
        let (api, rename) = (world.api.clone(), world.rename_user("Captain"));
        let agent = format!("/api/v1/agents/{}", parent.id);
        let uri = format!("{agent}/duplicate");
        let news = async move {
            rename.await;
            api.put(&agent, json!({"title":"Omega"})).await.ok();
            let copy = api.post(&uri, json!({})).await;
            sender.send(copy.body["id"].clone()).unwrap();
        };
        let replies = vec![search().after(news), text("done")];
        parent.turn("work", replies).await;
        verdict(&mut parent, &[]);
        told(&parent, &[], FORMERLY, 1);

        let id = copied.recv().unwrap();
        let mut early = greeted.continued_by(id.as_str().unwrap());
        early.user_turn("me", vec![text("ok")]).await;
        verdict(&mut early, &[]);
        told(&early, &[], "\"operator\" is now called \"Captain\"", 1);
        told(&early, &[], "fork of 'Omega', now named 'Omega (copy)'", 1);
        told(&early, &[], "Your name ", 0);
        told(&early, &[], "From: Captain (human user:", 1);

        // Neither copy hears from the user itself before the renames.
        let mut late = parent.continued_by(&made(&parent, "duplicate", "id").await);
        let mut fork = triggered(&parent, "schedule").await;
        verdict(&mut fork, &[]);
        world.rename_user("Admiral").await;
        let waiting = "SELECT COUNT(*) FROM pending_notices WHERE agent_id = ?";
        for (id, count) in [(&late.id, 1), (&fork.id, 0)] {
            let queued: i64 = scalar(&world.state.pool, waiting, &[id]).await;
            assert_eq!(queued, count, "{wire:?}");
        }
        let mut promoted = fork.continued_by(&made(&fork, "continue", "id").await);
        world.rename_user("Commodore").await;
        for (copy, news) in [(&mut late, 3), (&mut promoted, 3)] {
            copy.turn("go on", vec![text("ok")]).await;
            copy.user_turn("me", vec![text("ok")]).await;
            verdict(copy, &[]);
            told(copy, &[], FORMERLY, news);
            told(copy, &[], "is now called \"Commodore\"", 1);
        }
    }
}

#[tokio::test]
async fn s39_an_edit_of_a_forks_instructions_is_its_own_v6() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let (mut parent, mut fork) = forked(&world).await;
        let uri = format!("/api/v1/agents/{}", fork.id);
        let edit = json!({"system_prompt":"Answer in haiku."});
        world.api.put(&uri, edit).await.ok();
        world.allow_new_prompt();
        fork.turn("continue", vec![search(), text("continued")])
            .await;
        fork.turn("finish", vec![text("finished")]).await;
        verdict(&mut fork, &[]);
        let system = fork.canon().system.to_string();
        assert!(system.contains("Answer in haiku.") && system.contains("You are 'Parent'"));
        parent.turn("third topic", vec![text("three")]).await;
        verdict(&mut parent, &[]);
    }
}

/// The edit lands once the fork has read its idle parent's epoch.
#[tokio::test]
async fn s40_an_instruction_edit_races_a_fork_that_starts_its_parents_epoch_v6() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut parent = world.agent("Parent").await;
        parent.turn("hello", vec![text("hi")]).await;
        let rule = "UPDATE agents SET system_prompt = ? WHERE id = ?";
        exec(pool, rule, &["First rule.", &parent.id]).await;
        let edit = format!(
            "CREATE TRIGGER edit BEFORE INSERT ON agent_prefix WHEN NEW.agent_id != '{0}'
             BEGIN UPDATE agents SET system_prompt = 'Second rule.' WHERE id = '{0}'; END",
            parent.id
        );
        exec(pool, &edit, &[]).await;
        world.allow_new_prompt();
        let mut fork = triggered(&parent, "schedule").await;
        verdict(&mut fork, &[]);
        exec(pool, "DROP TRIGGER edit", &[]).await;
        world.allow_new_prompt();
        parent.turn("next", vec![search(), text("ok")]).await;
        parent.turn("and on", vec![text("ok")]).await;
        verdict(&mut parent, &[]);
        for talk in [fork, parent] {
            let system = talk.canon().system.to_string();
            assert!(system.contains("Second rule.") && !system.contains("First rule."));
        }
    }
}

/// An isolated run has a prompt without the instructions its copy takes over.
#[tokio::test]
async fn s41_a_promoted_run_is_told_instructions_that_its_prompt_lacks_v26() {
    const RULE: &str = "Answer in haiku.";
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let host = world.agent("Host").await;
        let sql = "UPDATE agents SET system_prompt = ? WHERE id = ?";
        exec(pool, sql, &[RULE, &host.id]).await;
        let mut run = answer_in(&host, &skill_fork(&host, None).await).await;
        assert!(!run.canon().text().contains(RULE));
        verdict(&mut run, &[]);
        let mut promoted = run.continued_by(&made(&run, "continue", "id").await);
        promoted.turn("stay", vec![search(), text("staying")]).await;
        verdict(&mut promoted, &[]);
        told(&promoted, &[], RULE, 1);

        let uri = format!("/api/v1/agents/{}", promoted.id);
        let edit = json!({"system_prompt":"Answer in prose."});
        world.api.put(&uri, edit).await.ok();
        world.allow_new_prompt();
        promoted.turn("go on", vec![text("ok")]).await;
        verdict(&mut promoted, &[]);
        let system = promoted.canon().system.to_string();
        assert!(system.contains("Answer in prose.") && system.contains("(continued)"));
    }
}

/// The parent dropped rows that the ended fork's thinking is bound to.
#[tokio::test]
async fn s42_a_fork_promoted_after_its_parent_changed_gets_no_400_v26() {
    for reverts in [true, false] {
        let world = World::new(Wire::Anthropic).await;
        let (parent, fork) = forked(&world).await;
        fork.post("terminate", json!({})).await;
        if reverts {
            parent.post("revert", second_topic(&parent).await).await;
        } else {
            summarize(&parent).await;
        }
        let mut promoted = fork.continued_by(&made(&fork, "continue", "id").await);
        promoted.turn("stay", vec![text("staying")]).await;
        let sent = &promoted.seen[fork.seen.len()..];
        assert!(sent.len() == 1 && !sent[0].rejected);
        assert_eq!(promoted.canon().system, fork.canon().system);
        let text = promoted.canon().text();
        assert!(text.contains("started") && !text.contains("second topic"));
    }
}

/// Compacts all of `parent`'s history.
async fn summarize(parent: &Talk) {
    let summary = ChatMessage::system("[COMPACTED HISTORY - two topics]");
    let pool = &parent.world.state.pool;
    let compacted = db::replace_history_with_summary(pool, &parent.id, &summary);
    compacted.await.unwrap();
}

/// The promoted agent starts a new prompt, below which every row stays as sent.
#[tokio::test]
async fn s43_a_fork_promoted_after_an_instruction_edit_keeps_its_rows_v26() {
    const RULE: &str = "Answer in haiku.";
    for wire in WIRES {
        for edited in ["parent", "canvas", "fork"] {
            let world = World::new(wire).await;
            let pool = &world.state.pool;
            let mut parent = world.agent("Original").await;
            parent.turn("hello", vec![search(), text("hi")]).await;
            verdict(&mut parent, &[]);
            let target = agent_row(pool, &parent.id).await;
            let id = fork(pool, "Original", &target, last_seq(&parent).await)
                .await
                .id;
            say(pool, &id, ChatRole::System, SCHEDULE_FORK_GUIDANCE).await;
            let mut fork = parent.continued_by(&id);
            fork.turn("due", vec![search(), text("handled")]).await;
            verdict(&mut fork, &[]);

            let (uri, body) = match edited {
                "canvas" => (
                    "/api/v1/settings/system-prompt".into(),
                    json!({ "value": RULE }),
                ),
                "fork" => (
                    format!("/api/v1/agents/{}", fork.id),
                    json!({ "system_prompt": RULE }),
                ),
                _ => (
                    format!("/api/v1/agents/{}", parent.id),
                    json!({ "system_prompt": RULE }),
                ),
            };
            world.api.put(&uri, body).await.ok();
            let mut promoted = fork.continued_by(&made(&fork, "continue", "id").await);
            world.allow_new_prompt();
            promoted.turn("stay", vec![search(), text("staying")]).await;
            let cut = cause("V26", Part::Messages, SCHEDULED);
            verdict(&mut promoted, &[cut]);
            told(&promoted, &[], "(continued)", 1);
            // A promoted agent gets its source's instructions, not the fork's.
            let system = promoted.canon().system.to_string();
            assert_eq!(system.contains(RULE), edited != "fork", "{edited}");
        }
    }
}

pub(super) async fn with_workspaces(wire: Wire) -> Arc<World> {
    let configure = |config: &mut saturn::Config| {
        let uploads = std::path::Path::new(&config.uploads.dir);
        config.workspace.root = uploads.with_file_name("work").display().to_string();
        config.workspace.enabled = true;
    };
    World::with(wire, configure).await
}

/// The parent's turn begins once a fork found it idle, while the fork converts
/// an old row that it does not see: only that turn may start an epoch then.
#[tokio::test]
async fn s56_a_fork_starts_no_epoch_for_a_parent_whose_turn_began_v6() {
    let log = "log line 7\n".repeat(10_000);
    for wire in WIRES {
        let world = with_workspaces(wire).await;
        let pool = &world.state.pool;
        let mut parent = world.agent("Parent").await;
        let private = world.dir.path().join("work/agents").join(&parent.id);
        std::fs::create_dir_all(&private).unwrap();
        say(pool, &parent.id, ChatRole::User, "hello").await;
        say(pool, &parent.id, ChatRole::Assistant, "hi").await;
        let bound = last_seq(&parent).await.unwrap();
        let target = agent_row(pool, &parent.id).await;
        let id = fork(pool, "Parent", &target, Some(bound)).await.id;
        say(pool, &parent.id, ChatRole::User, &log).await;
        exec(pool, FROM_BEFORE, &[&parent.id]).await;
        let begin = format!(
            "CREATE TRIGGER begin_turn AFTER UPDATE ON agent_history
             WHEN NEW.agent_id = '{0}' AND NEW.seq > {bound}
             BEGIN UPDATE agents SET status = 'executing' WHERE id = '{0}'; END",
            parent.id
        );
        exec(pool, &begin, &[]).await;

        let mut fork = parent.continued_by(&id);
        fork.turn("start", vec![text("started")]).await;
        verdict(&mut fork, &[]);
        let status = "SELECT status FROM agents WHERE id = ?";
        let status: String = scalar(pool, status, &[&parent.id]).await;
        assert_eq!(status, "executing");
        let epochs = "SELECT COUNT(*) FROM agent_prefix WHERE agent_id = ?";
        let epochs: i64 = scalar(pool, epochs, &[&parent.id]).await;
        assert_eq!(epochs, 0);

        exec(pool, "DROP TRIGGER begin_turn", &[]).await;
        let idle = "UPDATE agents SET status = 'idle' WHERE id = ?";
        exec(pool, idle, &[&parent.id]).await;
        parent.turn("next", vec![search(), text("ok")]).await;
        parent.turn("and on", vec![text("ok")]).await;
        verdict(&mut parent, &[]);
    }
}

/// A part that an old version stored whole is cut for forks, too, and where the
/// parent sends the same row, it is cut the same way.
#[tokio::test]
async fn s44_forks_of_a_parent_from_before_the_upgrade_send_cut_parts_v6() {
    const EXCERPT: &str = "[Bounded context excerpt";
    let log = "log line 7\n".repeat(10_000);
    for wire in WIRES {
        for kind in ["schedule", "skill", "ask"] {
            let world = with_workspaces(wire).await;
            let pool = &world.state.pool;
            let mut parent = world.agent("Veteran").await;
            let private = world.dir.path().join("work/agents").join(&parent.id);
            std::fs::create_dir_all(&private).unwrap();
            say(pool, &parent.id, ChatRole::User, &log).await;
            say(pool, &parent.id, ChatRole::Assistant, &log).await;
            exec(pool, FROM_BEFORE, &[&parent.id]).await;

            let fork = match kind {
                "schedule" => triggered(&parent, kind).await,
                "skill" => {
                    let id = skill_fork(&parent, last_seq(&parent).await).await;
                    answer_in(&parent, &id).await
                }
                _ => answer_in(&parent, &made(&parent, "ask", "fork_id").await).await,
            };
            let sent = fork.canon();
            assert_eq!(
                sent.text().matches(EXCERPT).count(),
                usize::from(kind != "ask") + 1
            );
            assert!(sent.text().matches("log line 7").count() < 5_000, "{kind}");
            if kind == "ask" {
                assert!(sent.text().contains("[Ask snapshot: cut here"));
                continue;
            }
            let files = std::fs::read_dir(&private).unwrap();
            let files: Vec<_> = files.map(|file| file.unwrap().path()).collect();
            assert_eq!(files.len(), 1);
            assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), log);
            parent.turn("next", vec![search(), text("ok")]).await;
            let now = parent.canon();
            assert_eq!((&now.tools, &now.system), (&sent.tools, &sent.system));
            assert_eq!(now.messages[..2], sent.messages[..2], "{kind}");
            verdict(&mut parent, &[]);
        }
    }
}

/// Neither a fork nor its parent sends a medium that an old version embedded
/// in another form than before, whichever converts it.
#[tokio::test]
async fn s49_forks_and_their_parent_keep_the_old_media_that_they_sent_v6_v29() {
    let photo = BASE64_STANDARD.encode(b"\xff\xd8\xff a photo");
    let photo = ContentPart::from_binary_base64("image/jpeg", photo, Some("old.jpg".into()));
    let photo = ChatMessage::user(MessageContent::from_parts(vec![photo]));
    for wire in WIRES {
        for status in ["idle", "executing"] {
            let world = with_workspaces(wire).await;
            let pool = &world.state.pool;
            let mut parent = world.agent("Veteran").await;
            let private = world.dir.path().join("work/agents").join(&parent.id);
            std::fs::create_dir_all(&private).unwrap();
            let sql = "UPDATE agents SET model = ?, status = ? WHERE id = ?";
            exec(pool, sql, &[wire.model(), status, &parent.id]).await;
            let seen = ChatMessage::assistant("seen");
            for row in [&photo, &seen] {
                db::append_history_message(pool, &parent.id, row, None, Some("self"))
                    .await
                    .unwrap();
            }
            exec(pool, FROM_BEFORE, &[&parent.id]).await;

            let target = agent_row(pool, &parent.id).await;
            let fork = fork(pool, "Run", &target, last_seq(&parent).await).await;
            let mut fork = parent.continued_by(&fork.id);
            fork.turn("due", vec![search(), text("ok")]).await;
            let sql = "UPDATE agents SET status = 'idle' WHERE id = ?";
            exec(pool, sql, &[&parent.id]).await;
            parent.turn("next", vec![search(), text("ok")]).await;
            fork.turn("go on", vec![search(), text("ok")]).await;
            if status == "idle" {
                assert_eq!(parent.canon().messages[..2], fork.canon().messages[..2]);
            }
            verdict(&mut fork, &[]);
            verdict(&mut parent, &[]);
        }
    }
}

/// The fork's own rows are stored anew while its turn goes on.
#[tokio::test]
async fn s45_changes_during_a_forks_turn_do_not_reach_what_it_sent_v6_v25() {
    for wire in WIRES {
        for change in ["revert", "compaction", "edit"] {
            let world = World::new(wire).await;
            let (parent, mut fork) = forked(&world).await;
            let (api, uri) = (world.api.clone(), format!("/api/v1/agents/{}", fork.id));
            let work = async move {
                match change {
                    "revert" => {
                        parent.post(change, second_topic(&parent).await).await;
                    }
                    "compaction" => summarize(&parent).await,
                    _ => {
                        let edit = json!({"system_prompt":"Answer in haiku."});
                        api.put(&uri, edit).await.ok();
                    }
                }
            };
            let replies = vec![search().after(work), search(), text("continued")];
            fork.turn("continue", replies).await;
            if change == "edit" {
                world.allow_new_prompt();
            }
            fork.turn("finish", vec![search(), text("finished")]).await;
            let compacted = cause("V25", Part::Messages, "COMPACTED HISTORY");
            verdict(&mut fork, &[SECOND_TOPIC_CUT, compacted]);
            let system = fork.canon().system.to_string();
            assert_eq!(system.contains("Answer in haiku."), change == "edit");
        }
    }
}

/// The seed that states them is summarized away with the rest.
#[tokio::test]
async fn s46_a_contextual_run_that_compacts_keeps_its_hosts_instructions_v6() {
    const RULE: &str = "Answer in haiku.";
    for wire in WIRES {
        let world = World::new(wire).await;
        world.tune(|ctx| {
            ctx.token_ratio = TokenRatio::new(1.0);
            ctx.context_config = window(200_000, 40_000, 2_000);
        });
        let mut host = world.agent("Host").await;
        let sql = "UPDATE agents SET system_prompt = ? WHERE id = ?";
        exec(&world.state.pool, sql, &[RULE, &host.id]).await;
        host.turn("hello", vec![text("hi")]).await;
        let id = skill_fork(&host, last_seq(&host).await).await;
        let mut run = host.continued_by(&id);
        let essay = search().saying(&"xzy ! ".repeat(8_000));
        world.expect_compaction();
        run.resume(vec![essay, text("noted")]).await.unwrap();
        verdict(&mut run, &[]);
        let sent = run.canon();
        assert!(sent.text().contains("COMPACTED HISTORY"));
        let system = sent.system.to_string();
        assert!(system.contains(RULE) && system.contains("You are 'Host'"));
    }
}

/// The fork's turn has begun, but not sent anything yet.
#[tokio::test]
async fn s47_a_parent_changes_before_a_forks_first_request_v25() {
    for reverts in [false, true] {
        let world = World::new(Wire::Anthropic).await;
        let pool = &world.state.pool;
        let mut parent = world.agent("Parent").await;
        parent.turn("first topic", vec![text("one")]).await;
        parent.turn("second topic", vec![text("two")]).await;
        verdict(&mut parent, &[]);
        let target = agent_row(pool, &parent.id).await;
        let id = fork(pool, "Parent", &target, last_seq(&parent).await);
        let mut fork = parent.continued_by(&id.await.id);

        let status = "UPDATE agents SET status = ? WHERE id = ?";
        exec(pool, status, &["executing", &fork.id]).await;
        if reverts {
            parent.post("revert", second_topic(&parent).await).await;
            let edit = "UPDATE agents SET system_prompt = 'Answer in haiku.' WHERE id = ?";
            exec(pool, edit, &[&parent.id]).await;
        } else {
            summarize(&parent).await;
            world.tune(|ctx| ctx.workspace_config.mounts_note = Some("Docs are mounted.".into()));
        }
        parent.turn("next", vec![text("ok")]).await;
        assert_ne!(parent.canon().system, fork.canon().system);
        exec(pool, status, &["idle", &fork.id]).await;

        world.allow_new_prompt();
        fork.turn("start", vec![search(), text("started")]).await;
        verdict(&mut fork, &[]);
        assert_eq!(fork.canon().system, parent.canon().system);
        assert!(fork.canon().text().contains("second topic"));
    }
}

/// What a copy reads of its source's processes is no news about its own.
#[tokio::test]
async fn s48_no_copy_is_told_that_its_sources_processes_exited_v6() {
    const NOTE: &str = "Your background processes";
    let world = world(Wire::Anthropic).await;
    let pool = &world.state.pool;
    let (parent, _leftover) = busy_parent(&world).await;
    let target = agent_row(pool, &parent.id).await;
    let seq = last_seq(&parent).await;

    let ask = made(&parent, "ask", "fork_id").await;
    let ask = answer_in(&parent.without_reasoning(), &ask).await;
    let promoted = ask.continued_by(&made(&ask, "continue", "id").await);
    let copy = parent.continued_by(&made(&parent, "duplicate", "id").await);
    let id = fork(pool, "Parent", &target, seq).await.id;
    let guidance = fork_guidance::seed(SCHEDULE_FORK_GUIDANCE);
    say(pool, &id, ChatRole::System, &guidance).await;
    let mut detached = parent.continued_by(&id);
    detached.turn("start", vec![text("started")]).await;
    summarize(&parent).await;

    let mut heard = vec![ask];
    for mut talk in [promoted, copy, detached] {
        talk.turn("go on", vec![text("ok")]).await;
        heard.push(talk);
    }
    for (kind, talk) in heard.iter().enumerate() {
        let sent = talk.canon();
        assert_eq!(sent.notices("have all exited"), 0, "{kind}");
        assert_eq!(sent.notices(NOTE), parent.canon().notices(NOTE), "{kind}");
    }
}

/// A parent whose history is over the threshold in counted tokens and well
/// under it at the reading that it drifted to in small steps.
async fn low_reading(world: &Arc<World>) -> Talk {
    let pool = &world.state.pool;
    world.tune(|ctx| ctx.context_config = window(200_000, 70_000, 2_000));
    let mut parent = world.agent("Original").await;
    parent.turn("hello", vec![text("hi").usage(0.95)]).await;
    let model = Wire::Gemini.model();
    let ratio = TokenRatio::for_agent(&parent.id, model);
    for real in (5_500..9_500).rev().step_by(50) {
        let id = Some(parent.id.as_str());
        ratio.record(pool, id, model, real, 10_000).await;
    }
    let words = "word ".repeat(4_000);
    for _ in 0..10 {
        say(pool, &parent.id, ChatRole::User, &words).await;
        say(pool, &parent.id, ChatRole::Assistant, &words).await;
    }
    parent.turn("go on", vec![text("ok").usage(0.55)]).await;
    verdict(&mut parent, &[]);
    parent
}

async fn reading(talk: &Talk) -> Option<String> {
    let key = format!("token_ratio:{}", talk.id);
    let stored = db::get_setting(&talk.world.state.pool, &key).await;
    stored.unwrap()
}

#[tokio::test]
async fn copies_start_from_the_token_reading_of_their_source() {
    let world = World::new(Wire::Gemini).await;
    let mut parent = low_reading(&world).await;
    let earlier = parent.continued_by(&parent.id);
    let up_to = json!({ "up_to_seq": last_seq(&parent).await });
    parent
        .turn("harpsichord", vec![text("ok").usage(0.55)])
        .await;
    verdict(&mut parent, &[]);
    let model = Wire::Gemini.model();
    let used = TokenRatio::for_agent(&parent.id, model).get();
    let stored = reading(&parent).await;
    assert_eq!(stored, Some(json!([model, used]).to_string()));

    let pool = &world.state.pool;
    let target = agent_row(pool, &parent.id).await;
    let side = fork(pool, "Side", &target, last_seq(&parent).await).await;
    let mut side = parent.continued_by(&side.id);
    side.turn("look", vec![text("seen").usage(0.7)]).await;
    verdict(&mut side, &[]);
    assert_eq!(reading(&side).await, None, "a fork stores no reading");
    assert_eq!(reading(&parent).await, stored);

    let mut run = triggered(&parent, "schedule").await;
    verdict(&mut run, &[]);

    let ask = made(&parent, "ask", "fork_id").await;
    let ask = answer_in(&parent, &ask).await;
    let cut = parent.post("duplicate", up_to).await;
    let cut = cut["id"].as_str().unwrap().to_string();
    for (kind, source, id) in [
        ("duplicate", &parent, made(&parent, "duplicate", "id").await),
        ("from message", &earlier, cut),
        ("continued run", &run, made(&run, "continue", "id").await),
        ("continued ask", &ask, made(&ask, "continue", "id").await),
    ] {
        let mut copy = source.continued_by(&id);
        assert_eq!(reading(&copy).await, stored, "{kind}");
        copy.turn("carry on", vec![text("done").usage(0.55)]).await;
        verdict(&mut copy, &[]);
        let later = copy.last().body.to_string().contains("harpsichord");
        assert_eq!(later, kind != "from message", "{kind}");
    }
    assert_eq!(reading(&parent).await, stored);
}

#[tokio::test]
async fn no_copy_is_made_without_its_token_reading() {
    let world = World::new(Wire::Gemini).await;
    let pool = &world.state.pool;
    let mut parent = world.agent("Original").await;
    parent.turn("hello", vec![text("hi").usage(0.55)]).await;
    let run = triggered(&parent, "schedule").await;
    let refuse = "CREATE TRIGGER refuse BEFORE INSERT ON settings
         WHEN NEW.key LIKE 'token_ratio:%' BEGIN SELECT RAISE(ABORT, 'refused'); END";
    exec(pool, refuse, &[]).await;
    let count = "SELECT COUNT(*) FROM agents";
    let agents = scalar::<i64>(pool, count, &[]).await;
    for (id, action) in [(&parent.id, "duplicate"), (&run.id, "continue")] {
        let uri = format!("/api/v1/agents/{id}/{action}");
        let reply = world.api.post(&uri, json!({})).await;
        assert!(reply.status.is_server_error(), "{action}: {}", reply.text);
        assert_eq!(scalar::<i64>(pool, count, &[]).await, agents, "{action}");
    }
}

#[tokio::test]
async fn a_copy_on_another_model_starts_from_its_default_ratio() {
    let world = World::new(Wire::Gemini).await;
    let parent = low_reading(&world).await;
    let mut copy = parent.continued_by(&made(&parent, "duplicate", "id").await);
    world.switch(Wire::Chat);
    world.expect_compaction();
    copy.turn("carry on", vec![text("done")]).await;
}

/// The guard before the next request corrects a reading too low for the copy.
#[tokio::test]
async fn a_copy_compacts_once_its_own_usage_is_over_the_threshold() {
    let world = World::new(Wire::Gemini).await;
    let parent = low_reading(&world).await;
    let mut copy = parent.continued_by(&made(&parent, "duplicate", "id").await);
    copy.turn("first", vec![text("one")]).await;
    verdict(&mut copy, &[]);
    world.expect_compaction();
    let replies = vec![search().usage(1.2), text("done")];
    copy.turn("carry on", replies).await;
    let requests = copy.seen[copy.judged..].iter();
    let sizes: Vec<usize> = requests.map(|it| it.body.to_string().len()).collect();
    assert!(sizes.len() == 2 && sizes[1] < sizes[0] / 2, "{sizes:?}");
}
