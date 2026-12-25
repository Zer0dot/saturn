//! The system prompt is rendered once per epoch.

use super::kit::{call, quick_shells, search, text, Talk, Wire, World};
use super::tools::{http_tool, McpServer};
use super::{cause, known, pin_skill, told, verdict, Part, JOINED, WIRES};
use crate::common::{agent_row, exec, say, scalar, wait_until, WAIT_DEADLINE};
use crate::compaction_support::window;
use crate::support::{attached_integration, dispatcher_deps};
use genai::chat::ChatRole;
use saturn::approval::{self, rules::Rules, Mode};
use saturn::context::calibration::TokenRatio;
use saturn::db::{self, MessageSender, NewMessage};
use saturn::dispatcher::DispatcherDeps;
use saturn::events::SystemEvent;
use saturn::tools::builtin_definitions;
use serde_json::json;

const SHELL_ENDED: &str =
    "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND payload LIKE 'Shell completion:%'";

/// Restarts as a crash does, with nothing left to report the shell it takes
/// down; returns the handle of that shell.
async fn crash(talk: &Talk) -> String {
    let pool = &talk.world.state.pool;
    talk.world.restart();
    wait_until("the shell to die", WAIT_DEADLINE, || async {
        scalar::<i64>(pool, SHELL_ENDED, &[&talk.id]).await == 2
    })
    .await;
    let sql = "DELETE FROM messages WHERE to_agent = ? AND processed = 0 \
               AND payload LIKE 'Shell completion:%' RETURNING payload";
    let report: String = scalar(pool, sql, &[&talk.id]).await;
    report.split_whitespace().nth(2).unwrap().to_string()
}

#[tokio::test]
async fn s02_background_shell_starts_ends_and_is_lost_at_restart_v4() {
    for wire in WIRES {
        let world = World::with(wire, quick_shells).await;
        let mut talk = world.agent("Builder").await;
        let stop = world.dir.path().join("stop");
        let build = format!("until [ -e {} ]; do sleep 0.02; done", stop.display());
        let (pool, id) = (world.state.pool.clone(), talk.id.clone());
        let ended = async move {
            std::fs::write(&stop, "").unwrap();
            wait_until("the shell to end", WAIT_DEADLINE, || async {
                scalar::<i64>(&pool, SHELL_ENDED, &[&id]).await == 1
            })
            .await;
        };
        let replies = vec![
            call("bash", json!({ "command": build })),
            search().after(ended),
            text("built"),
        ];
        talk.turn("build it", replies).await;
        let replies = vec![
            call("bash", json!({"command":"sleep 300"})),
            text("serving"),
        ];
        talk.turn("now serve it", replies).await;
        let handle = crash(&talk).await;
        let earlier = talk.canon().notices(&handle);
        talk.turn("still there?", vec![text("no")]).await;
        verdict(&mut talk, &[cause("V4", Part::System, "running=true")]);
        told(&talk, &["V4-notice"], &handle, earlier + 1);
    }
}

#[tokio::test]
async fn s08_github_connects_fails_once_and_disconnects_v12() {
    for wire in WIRES {
        let world = World::new(wire).await;
        world.private_workspaces();
        let mut talk = world.agent("Shipper").await;
        talk.turn("hello", vec![text("hi")]).await;
        let pool = &world.state.pool;
        let token = saturn::credentials::encrypt(&world.state.credential_key, "ghp_fixture");
        db::save_github_pat(pool, &token, "octocat", Some(1), None)
            .await
            .unwrap();
        talk.turn("connected", vec![text("good")]).await;
        db::save_github_pat(pool, b"unreadable", "octocat", Some(1), None)
            .await
            .unwrap();
        talk.turn("during an outage", vec![text("hm")]).await;
        db::save_github_pat(pool, &token, "octocat", Some(1), None)
            .await
            .unwrap();
        talk.turn("after it", vec![text("good")]).await;
        db::clear_github_pat(pool).await.unwrap();
        talk.turn("disconnected", vec![text("ok")]).await;
        verdict(
            &mut talk,
            &[cause("V12", Part::System, "GitHub is authenticated")],
        );
        // Connected and disconnected; the outage is not news.
        told(&talk, &["V12"], "GitHub", 2);
    }
}

/// Queues a message tagged with `workstream`, the only kind its members see.
async fn queue_in(talk: &Talk, workstream: &str) {
    let message = NewMessage {
        workstream: Some(workstream),
        ..NewMessage::new(&MessageSender::System, &talk.id, "next step")
    };
    let pool = &talk.world.state.pool;
    db::create_message(pool, message).await.unwrap();
}

/// Runs the dispatcher, with no slot for a turn, until its housekeeping
/// dissolves a workstream.
async fn dissolve(talk: &Talk) {
    let state = &talk.world.state;
    let mut events = state.events.subscribe();
    let ctx = talk.world.context(&agent_row(&state.pool, &talk.id).await);
    let deps = DispatcherDeps {
        dispatcher_cap: Default::default(),
        ..dispatcher_deps(state, &ctx, (*state.config).clone())
    };
    tokio::spawn(saturn::dispatcher::run_dispatcher(deps));
    let dissolved = async {
        while !matches!(
            events.recv().await.unwrap(),
            SystemEvent::WorkstreamDissolved { .. }
        ) {}
    };
    let dissolved = tokio::time::timeout(WAIT_DEADLINE, dissolved).await;
    dissolved.expect("the workstream was not dissolved");
    // Paused, not aborted: a query cut off loses the in-memory database.
    let api = &talk.world.api;
    api.post("/api/v1/dispatcher/pause", json!({})).await.ok();
}

#[tokio::test]
async fn s09_workstream_and_approval_mode_change_v13_v20() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Releaser").await;
        let enter = call("enter_workstream", json!({"workstream_id":"release-42"}));
        talk.turn("join the release", vec![enter, text("joined")])
            .await;
        queue_in(&talk, "release-42").await;
        talk.resume(vec![text("done")]).await.unwrap();
        dissolve(&talk).await;
        talk.turn("back to normal", vec![text("ok")]).await;
        verdict(&mut talk, &[cause("V13", Part::System, "release-42")]);
        told(&talk, &["V13-notice"], "release-42", 1);

        let mut talk = world.agent("Careful").await;
        let mode = |mode| async move {
            let saved = approval::save_settings(pool, mode, &Rules::default(), None).await;
            saved.unwrap();
        };
        talk.turn("hello", vec![text("hi")]).await;
        mode(Mode::Auto).await;
        talk.turn("auto mode", vec![text("ok")]).await;
        mode(Mode::Off).await;
        talk.turn("manual again", vec![text("ok")]).await;
        // An unreadable mode is judged as auto.
        exec(
            pool,
            "UPDATE settings SET value = 'corrupt' WHERE key = 'tool_approval_mode'",
            &[],
        )
        .await;
        talk.turn("unreadable mode", vec![text("ok")]).await;
        verdict(
            &mut talk,
            &[cause("V20", Part::System, "Auto mode reviews")],
        );
    }
}

#[tokio::test]
async fn s10_mid_turn_compaction_takes_pending_changes_v14_v18() {
    for wire in WIRES {
        let world = World::new(wire).await;
        world.tune(|ctx| {
            ctx.token_ratio = TokenRatio::new(1.0);
            ctx.context_config = window(200_000, 40_000, 0);
        });
        let mut talk = world.agent("Longwinded").await;
        talk.turn("hello", vec![text("hi")]).await;
        let (pool, id) = (world.state.pool.clone(), talk.id.clone());
        let pending = async move {
            pin_skill(&pool, &id, "proofread").await;
            attached_integration(&pool, &id, "http", "ping", http_tool("ping_board")).await;
        };
        let essay = search().saying(&"xzy ! ".repeat(8_000));
        let replies = vec![essay.after(pending), text("compacted")];
        world.expect_compaction();
        talk.turn("write an essay", replies).await;
        // The rebuilt request itself must carry both changes.
        let rebuilt = talk.last().body.to_string();
        for (id, change) in [("V14", "proofread"), ("V14-tools", "ping_board")] {
            let fixed = known(id).is_none();
            assert_eq!(rebuilt.contains(change), fixed, "{id}: {change}");
        }
        talk.turn("next", vec![text("ok")]).await;
        verdict(
            &mut talk,
            &[
                cause("V14", Part::System, "proofread"),
                cause("V14-tools", Part::Tools, "ping_board"),
                // With no tail kept, the turn went on from the summary.
                cause("V18", Part::Messages, "previous turn ended"),
            ],
        );
    }
}

#[tokio::test]
async fn s11_restart_with_new_skills_servers_and_environment_v9_v15_v16() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Writer").await;
        talk.turn("hello", vec![text("hi")]).await;
        pin_skill(&world.state.pool, &talk.id, "proofread").await;
        talk.turn("same process", vec![text("ok")]).await;
        world.restart();
        talk.turn("after a restart", vec![text("ok")]).await;
        verdict(&mut talk, &[cause("V15", Part::System, "proofread")]);

        let mut talk = world.agent("Wired").await;
        let server = McpServer::attached_to(&talk, "notes").await;
        server.connect(&world, Some(&["list"])).await;
        talk.turn("hello", vec![text("hi")]).await;
        world.restart();
        // Servers reconnect after the first turns of a new process.
        world.state.mcp.deregister(&server.row.id).await;
        talk.turn("after a restart", vec![text("ok")]).await;
        verdict(&mut talk, &[cause("V9", Part::Tools, "mcp_notes_list")]);
        told(&talk, &["V9"], "mcp_notes_list", 0);

        let mut talk = world.agent("Mounted").await;
        talk.turn("hello", vec![text("hi")]).await;
        world.restart();
        world.private_workspaces();
        world.tune(|ctx| {
            ctx.workspace_config.mounts_note = Some("Host docs are mounted at /mnt/docs.".into());
            ctx.uploads_dir = "/srv/uploads".into();
        });
        talk.turn("after an upgrade", vec![text("ok")]).await;
        let prompt = cause("V16", Part::System, "/mnt/docs");
        let private = builtin_definitions(true).len() > builtin_definitions(false).len();
        let tools = private.then_some(cause("V16-tools", Part::Tools, "recursive_remove"));
        let causes: Vec<_> = [prompt].into_iter().chain(tools).collect();
        verdict(&mut talk, &causes);
        told(&talk, &["V16"], "/mnt/docs", 1);
        told(&talk, &["V16-tools"], "recursive_remove", private.into());
    }
}

#[tokio::test]
async fn s14_context_that_cannot_fit_is_cut_once_v24() {
    for wire in [Wire::Anthropic, Wire::Chat] {
        let world = World::new(wire).await;
        // The largest tail a user can set, with the prompt and tools, is over
        // the window: what a compaction keeps has to be cut as well.
        world.tune(|ctx| {
            ctx.token_ratio = TokenRatio::new(1.0);
            ctx.context_config = window(50_000, 40_000, 36_000);
        });
        let pool = &world.state.pool;
        let again = cause("V24", Part::Rebuild, "compacted");
        let mut talk = world.agent("Verbose").await;
        let rules = "Follow every operator rule closely.\n".repeat(12_000);
        let sql = "UPDATE agents SET system_prompt = ? WHERE id = ?";
        exec(pool, sql, &[&rules, &talk.id]).await;
        talk.turn("hello", vec![text("hi")]).await;
        talk.turn("next", vec![text("ok")]).await;
        verdict(&mut talk, &[again]);

        let mut talk = world.agent("Packed").await;
        for row in 0..24 {
            let role = [ChatRole::User, ChatRole::Assistant][row % 2].clone();
            say(pool, &talk.id, role, &"xzy ! ".repeat(1_400)).await;
        }
        world.expect_compaction();
        talk.turn("hello", vec![text("hi")]).await;
        let sent = talk.canon().messages.len();
        assert!(sent < 3, "{sent} messages: the history was not cut");
        talk.turn("next", vec![text("ok")]).await;
        verdict(&mut talk, &[again]);
    }
}

#[tokio::test]
async fn s18_instruction_edits_rebuild_once_v2_v27() {
    for (wire, busy) in WIRES.into_iter().flat_map(|w| [(w, false), (w, true)]) {
        let world = World::new(wire).await;
        let mut talk = world.agent("Follower").await;
        talk.turn("hello", vec![text("hi")]).await;
        for (uri, body) in [
            (
                format!("/api/v1/agents/{}", talk.id),
                json!({"system_prompt":"Answer in haiku."}),
            ),
            (
                "/api/v1/settings/system-prompt".into(),
                json!({"value":"Never use emoji."}),
            ),
        ] {
            let rule = body.as_object().unwrap().values().next().unwrap().clone();
            let api = world.api.clone();
            let edit = async move {
                api.put(&uri, body).await.ok();
            };
            if busy {
                let replies = vec![search().after(edit), text("ok")];
                talk.turn("meanwhile", replies).await;
            } else {
                edit.await;
            }
            world.allow_new_prompt();
            talk.turn("under the new rule", vec![text("ok")]).await;
            let system = talk.canon().system.to_string();
            assert!(system.contains(rule.as_str().unwrap()), "{system}");
            talk.turn("and again", vec![text("ok")]).await;
        }
        // A rebuild must exclude the thinking bound to the old prefix.
        let bound = cause("V27", Part::Thinking, "think-").on(&[Wire::Anthropic]);
        let notice = "Your instructions were updated";
        let inserted = busy.then_some(cause("V2", Part::Messages, notice));
        let causes: Vec<_> = [bound, JOINED].into_iter().chain(inserted).collect();
        verdict(&mut talk, &causes);
        told(&talk, &[], notice, 2);
    }
}
