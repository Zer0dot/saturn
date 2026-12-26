//! The system prompt is rendered once per epoch.

use super::kit::{call, calls, failure, quick_shells, search, text, Canon, Talk, Wire, World};
use super::replay::{attach, carry, clean_up, IMAGES, PNG};
use super::tools::{http_tool, McpServer};
use super::{cause, pin_skill, told, verdict, Part, WIRES};
use crate::common::{
    agent_row, create_test_message, exec, fork, say, scalar, wait_until, WAIT_DEADLINE,
};
use crate::compaction_support::window;
use crate::support::{attached_integration, dispatcher_deps};
use base64::prelude::{Engine, BASE64_STANDARD};
use genai::chat::{ChatMessage, ChatRole, ContentPart, ToolCall, ToolResponse};
use saturn::approval::{self, rules::Rules, Mode};
use saturn::context::calibration::TokenRatio;
use saturn::db::{self, MessageSender, NewMessage};
use saturn::dispatcher::DispatcherDeps;
use saturn::events::SystemEvent;
use saturn::prefix::{notice, NoticeKind};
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
        let unread = format!("{SHELL_ENDED} AND processed = 0");
        scalar::<i64>(pool, &unread, &[&talk.id]).await == 1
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

/// The user's question ends the request; what changed comes right before it.
#[track_caller]
fn told_just_before(talk: &Talk, text: &str, question: &str) {
    let messages = talk.canon().messages;
    let [.., notice, asked] = &messages[..] else {
        panic!("no notice: {messages:?}")
    };
    assert!(asked.to_string().contains(question), "{asked}");
    assert!(notice.to_string().contains(text), "{notice}");
}

/// The first turn after a restart that took a shell down is not always a new
/// one: the turn that started the shell may still have to finish.
#[tokio::test]
async fn s34_a_resumed_turn_hears_of_the_shell_it_lost_v4() {
    for wire in WIRES {
        let world = World::with(wire, quick_shells).await;
        let mut talk = world.agent("Builder").await;
        create_test_message(&world.state.pool, &talk.id, "serve it").await;
        let serve = call("bash", json!({"command":"sleep 300"}));
        let cut_off = talk.resume(vec![serve, failure(403)]).await;
        cut_off.expect_err("a 403 is final");
        let handle = crash(&talk).await;
        let earlier = talk.canon().notices(&handle);
        talk.retry().await;
        talk.resume(vec![text("serving")]).await.unwrap();
        told(&talk, &[], &handle, earlier + 1);
        talk.turn("still there?", vec![text("no")]).await;
        told(&talk, &[], &handle, earlier + 1);
        let shells = cause("V4", Part::System, "running=true");
        verdict(&mut talk, &[shells]);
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
        told_just_before(&talk, "GitHub is authenticated", "connected");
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
        told_just_before(&talk, "no GitHub credential", "disconnected");
        verdict(
            &mut talk,
            &[cause("V12", Part::System, "GitHub is authenticated")],
        );
        // Connected and disconnected; the outage is not news.
        told(&talk, &["V12"], "GitHub", 2);
    }
}

#[tokio::test]
async fn s08_a_retry_is_told_of_access_granted_since_the_failure_v12() {
    for wire in WIRES {
        let world = World::new(wire).await;
        world.private_workspaces();
        let pool = &world.state.pool;
        let mut talk = world.agent("Stuck").await;
        talk.turn("hello", vec![text("hi")]).await;
        create_test_message(pool, &talk.id, "push it").await;
        talk.resume(vec![failure(403)]).await.unwrap_err();
        told(&talk, &[], "GitHub", 0);
        let token = saturn::credentials::encrypt(&world.state.credential_key, "ghp_fixture");
        db::save_github_pat(pool, &token, "octocat", Some(1), None)
            .await
            .unwrap();
        talk.retry().await;
        talk.resume(vec![text("pushed")]).await.unwrap();
        told(&talk, &[], "GitHub is authenticated", 1);
        talk.turn("thanks", vec![text("ok")]).await;
        told(&talk, &[], "GitHub is authenticated", 1);
        verdict(&mut talk, &[]);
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
            let edit = "UPDATE agents SET title = 'Concise', role = 'Editor' WHERE id = ?";
            exec(&pool, edit, &[&id]).await;
        };
        let essay = search().saying(&"xzy ! ".repeat(8_000));
        let replies = vec![essay.after(pending), text("compacted")];
        world.expect_compaction();
        talk.turn("write an essay", replies).await;
        // The rebuilt request itself must carry every change.
        let Canon { system, tools, .. } = talk.canon();
        let system = system.to_string();
        for now in ["You are 'Concise'", "Your role: Editor", "proofread"] {
            assert!(system.contains(now), "{now}: {system}");
        }
        assert!(tools.to_string().contains("ping_board"), "{tools}");
        talk.turn("next", vec![text("ok")]).await;
        verdict(
            &mut talk,
            &[
                cause("V14", Part::System, "proofread"),
                cause("V14-tools", Part::Tools, "ping_board"),
                // With no tail kept, the turn went on from the summary.
                cause("V18", Part::Messages, CONTINUE),
            ],
        );
        told(&talk, &[], CONTINUE, 1);
        assert_eq!(continue_rows(&talk).await, 1);
    }
}

/// Once the summary stands for the note about it, only a new one names it.
#[tokio::test]
async fn s36_a_compaction_in_a_turn_restates_a_running_shell_v4() {
    for wire in WIRES {
        let world = World::with(wire, quick_shells).await;
        world.tune(|ctx| {
            ctx.token_ratio = TokenRatio::new(1.0);
            ctx.context_config = window(200_000, 40_000, 0);
        });
        let mut talk = world.agent("Builder").await;
        let serve = call("bash", json!({"command":"sleep 300"}));
        talk.turn("serve it", vec![serve, text("serving")]).await;
        talk.turn("next", vec![text("ok")]).await;
        assert_eq!(talk.canon().notices("Running shell handles"), 1);
        let essay = search().saying(&"xzy ! ".repeat(8_000));
        world.expect_compaction();
        talk.turn("write an essay", vec![essay, text("done")]).await;
        assert_eq!(talk.canon().notices("Running shell handles"), 1);
        talk.turn("next", vec![text("ok")]).await;
        assert_eq!(talk.canon().notices("Running shell handles"), 1);
        verdict(&mut talk, &[]);
    }
}

const CONTINUE: &str = "The previous turn ended without a reply";

/// The stored notices that ask `talk`'s agent to go on.
async fn continue_rows(talk: &Talk) -> i64 {
    let sql = "SELECT COUNT(*) FROM agent_history WHERE agent_id = ? \
               AND json_extract(notice, '$.kind') = 'continue' \
               AND json_extract(message_json, '$.role') = 'System'";
    scalar(&talk.world.state.pool, sql, &[&talk.id]).await
}

async fn next_question_follows_the_summary(mut talk: Talk) {
    talk.world.expect_compaction();
    talk.turn("next", vec![text("ok")]).await;
    assert_eq!(continue_rows(&talk).await, 0);
    let sent = talk.canon();
    assert_eq!(sent.messages.len(), 2);
    assert_eq!(sent.messages[0]["role"], "assistant", "the summary");
    assert_eq!(sent.notices("next"), 1);
    verdict(&mut talk, &[]);
}

/// Before a turn its question follows the summary, after it nothing is owed.
#[tokio::test]
async fn s26_a_compaction_between_turns_asks_for_nothing_v18() {
    let world = World::new(Wire::Anthropic).await;
    world.tune(|ctx| {
        ctx.token_ratio = TokenRatio::new(1.0);
        ctx.context_config = window(200_000, 40_000, 0);
    });
    let pool = &world.state.pool;
    let essay = "xzy ! ".repeat(16_000);
    let cut = |said: &str| text(said).stop("max_tokens");
    let cut_twice = vec![cut("It starts"), cut(&essay)];
    for (title, replies) in [("Finished", vec![text(&essay)]), ("Cut off", cut_twice)] {
        let mut talk = world.agent(title).await;
        talk.turn("write an essay", replies).await;
        let rows = db::get_history_messages(pool, &talk.id).await.unwrap();
        assert_eq!(rows.len(), 1, "{title}: only the summary: {rows:?}");
        next_question_follows_the_summary(talk).await;
    }

    // A fork that starts while its parent waits for a tool.
    let parent = world.agent("Parent").await;
    say(pool, &parent.id, ChatRole::User, "who can write?").await;
    let call = ToolCall {
        call_id: "call".into(),
        fn_name: "search_agents".into(),
        fn_arguments: json!({}),
        thought_signatures: None,
    };
    let mut called = vec![ContentPart::from_text("xzy ! ".repeat(4_000)); 4];
    called.push(ContentPart::ToolCall(call));
    let result = ToolResponse::new("call", "nobody");
    for row in [ChatMessage::assistant(called), result.into()] {
        let row = db::append_history_message(pool, &parent.id, &row, None, Some("self"));
        row.await.unwrap();
    }
    let last = db::get_latest_history_rowid(pool, &parent.id).await;
    let target = agent_row(pool, &parent.id).await;
    let fork = fork(pool, "Fork", &target, last.unwrap()).await;
    next_question_follows_the_summary(parent.continued_by(&fork.id)).await;
}

/// A turn that died after storing its answer is over, even if the next one
/// has to compact first.
#[tokio::test]
async fn s28_a_compaction_does_not_reopen_an_answered_question_v18() {
    let world = World::new(Wire::Anthropic).await;
    let pool = &world.state.pool;
    let mut talk = world.agent("Answered").await;
    let essay = text(&"xzy ! ".repeat(16_000));
    talk.turn("write an essay", vec![essay]).await;
    talk.turn("a question", vec![text("an answer")]).await;
    let sql = "UPDATE messages SET processed = 0 \
               WHERE to_agent = ? AND payload = 'a question'";
    exec(pool, sql, &[&talk.id]).await;
    let (kind, events) = (NoticeKind::Identity, &world.state.events);
    let told = notice::post(pool, events, &talk.id, kind, "A late notice.").await;
    assert!(told.is_ok(), "it follows the answer");
    world.tune(|ctx| {
        ctx.token_ratio = TokenRatio::new(1.0);
        ctx.context_config = window(200_000, 40_000, 1_000);
    });
    let asked = talk.seen.len();
    talk.resume(vec![]).await.unwrap();
    assert_eq!(talk.seen.len(), asked, "the question was asked again");
    assert_eq!(continue_rows(&talk).await, 0);
    let sql = "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND processed = 0";
    assert_eq!(scalar::<i64>(pool, sql, &[&talk.id]).await, 0);
    let rows = db::get_history_messages(pool, &talk.id).await.unwrap();
    let [.., answer, late] = &rows[..] else {
        panic!("{rows:?}")
    };
    for (row, text) in [(answer, "an answer"), (late, "A late notice.")] {
        let said = row.content.joined_texts().unwrap();
        assert!(said.contains(text), "{rows:?}");
    }

    world.expect_compaction();
    talk.turn("next", vec![text("ok")]).await;
    verdict(&mut talk, &[]);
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
        verdict(&mut talk, &[]);
        told(&talk, &[], "mcp_notes_list", 0);

        let mut talk = world.agent("Mounted").await;
        talk.turn("hello", vec![text("hi")]).await;
        world.restart();
        world.private_workspaces();
        world.tune(|ctx| {
            ctx.workspace_config.mounts_note = Some("Host docs are mounted at /mnt/docs.".into());
            ctx.uploads_dir = "/srv/uploads".into();
        });
        talk.turn("after an upgrade", vec![text("ok")]).await;
        verdict(&mut talk, &[cause("V16", Part::System, "/mnt/docs")]);
        told(&talk, &["V16"], "/mnt/docs", 1);
        told_just_before(&talk, "/mnt/docs", "after an upgrade");
        let private = builtin_definitions(true).len() > builtin_definitions(false).len();
        told(&talk, &[], "recursive_remove", private.into());
    }
}

#[tokio::test]
async fn s14_context_that_cannot_fit_is_cut_once_v23_v24() {
    for wire in [Wire::Anthropic, Wire::Chat] {
        let world = World::new(wire).await;
        world.private_workspaces();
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
        assert!(talk.canon().system.to_string().contains("/context-"));
        clean_up(world.dir.path());
        talk.turn("next", vec![text("ok")]).await;
        verdict(&mut talk, &[again, cause("V23", Part::System, "context-")]);

        let mut talk = world.agent("Packed").await;
        exec(pool, sql, &[&rules[..30_000], &talk.id]).await;
        for row in 0..24 {
            let role = [ChatRole::User, ChatRole::Assistant][row % 2].clone();
            say(pool, &talk.id, role, &"xzy ! ".repeat(1_400)).await;
        }
        let old = BASE64_STANDARD.encode(b"\xff\xd8\xff a photo");
        let photo = ContentPart::from_binary_base64("image/jpeg", old.as_str(), None);
        let photo = ChatMessage::user(photo);
        db::append_history_message(pool, &talk.id, &photo, None, Some("user"))
            .await
            .unwrap();
        say(pool, &talk.id, ChatRole::Assistant, "seen").await;
        attach(&talk, &[("new.png", PNG)]).await;
        world.expect_compaction();
        talk.resume(vec![text("hi")]).await.unwrap();
        assert_eq!(talk.canon().messages.len(), 2, "the record and a notice");
        if IMAGES.contains(&wire) {
            carry(&talk.seen, PNG);
            assert!(!talk.last().body.to_string().contains(&old));
        }
        let stored = db::get_history_messages(pool, &talk.id).await.unwrap();
        let record = stored[0].content.first_text().unwrap();
        assert!(record.starts_with("[COMPACTED HISTORY - cut "), "{record}");
        assert!(record.contains("Latest user context:"), "{record}");
        assert!(record.contains("look at this"), "{record}");
        told(&talk, &[], CONTINUE, 1);
        talk.turn("next", vec![search(), text("ok")]).await;
        verdict(&mut talk, &[again]);
        told(&talk, &[], CONTINUE, 1);
        assert_eq!(continue_rows(&talk).await, 1);
    }
}

/// The first turn on this version: the agent has thought, but nothing says
/// what it was sent, and the prompt and tools are new.
#[tokio::test]
async fn s29_an_agent_from_an_older_version_is_adopted_without_a_400() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Veteran").await;
        talk.turn("hello", vec![search(), text("hi")]).await;
        exec(pool, "DELETE FROM agent_prefix", &[]).await;
        let rename = "UPDATE agents SET title = 'Older' WHERE id = ?";
        exec(pool, rename, &[&talk.id]).await;
        attached_integration(pool, &talk.id, "http", "ping", http_tool("ping_board")).await;
        world.allow_new_prompt();
        talk.turn("after the upgrade", vec![search(), text("ok")])
            .await;
        assert!(talk.canon().system.to_string().contains("'Older'"));
        let sql = "SELECT reason FROM agent_prefix WHERE agent_id = ?";
        assert_eq!(scalar::<String>(pool, sql, &[&talk.id]).await, "adopted");
        talk.turn("next", vec![text("ok")]).await;
        assert!(talk.seen.iter().all(|request| !request.rejected));
        verdict(&mut talk, &[]);
    }
}

/// Its wording is that of the version which started the epoch.
#[tokio::test]
async fn s61_a_version_with_another_prompt_renders_no_stored_one_again() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Steady").await;
        talk.turn("hello", vec![text("hi")]).await;
        let sql = "UPDATE prefix_blobs SET body = replace(body, '`[runtime]` opens', 'OLD')";
        exec(pool, sql, &[]).await;
        world.restart();
        for message in ["after the upgrade", "next"] {
            talk.turn(message, vec![search(), text("ok")]).await;
            let system = talk.canon().system.to_string();
            assert!(system.contains("- OLD Saturn's notices"), "{wire:?}");
            assert!(!system.contains("`[runtime]` opens"), "{wire:?}");
        }
    }
}

/// The excerpt still fits after the provider reports more tokens than before.
#[tokio::test]
async fn s14_an_excerpt_of_the_instructions_stays_as_sent_v24() {
    for wire in [Wire::Anthropic, Wire::Gemini] {
        let world = World::new(wire).await;
        world.tune(|ctx| ctx.context_config = window(50_000, 40_000, 36_000));
        let mut talk = world.agent("Verbose").await;
        let rules = "Follow every operator rule closely.\n".repeat(12_000);
        let sql = "UPDATE agents SET system_prompt = ? WHERE id = ?";
        exec(&world.state.pool, sql, &[&rules, &talk.id]).await;
        for ratio in [1.0, 1.3, 1.3] {
            talk.turn("go on", vec![text("ok").usage(ratio)]).await;
        }
        let excerpt = cause("V24", Part::System, "Follow every operator rule");
        verdict(&mut talk, &[excerpt]);
    }
}

/// The prompt and the tools alone are over this threshold.
#[tokio::test]
async fn a_compaction_runs_only_for_more_than_it_keeps() {
    let world = World::new(Wire::Anthropic).await;
    world.tune(|ctx| {
        ctx.token_ratio = TokenRatio::new(1.0);
        ctx.context_config = window(100_000, 2_000, 1_000);
    });
    let mut talk = world.agent("Tight").await;
    talk.turn("hello", vec![search(), text("hi")]).await;
    talk.turn("next", vec![text("ok")]).await;
    world.expect_compaction();
    let essay = "xzy ! ".repeat(1_000);
    talk.turn(&essay, vec![text("ok")]).await;
    talk.turn("and on", vec![search(), text("ok")]).await;
    verdict(&mut talk, &[]);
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
        let notice = "Your instructions were updated";
        let refused = talk.seen.iter().any(|request| request.rejected);
        assert!(!refused, "an edit cost a 400, busy={busy}");
        verdict(&mut talk, &[cause("V2", Part::Messages, notice)]);
        told(&talk, &[], notice, 2);
    }
}

/// Cutting the question instead would repeat on every turn.
#[tokio::test]
async fn s30_instructions_that_all_but_fill_the_window_leave_room_for_a_question() {
    let world = World::new(Wire::Anthropic).await;
    world.tune(|ctx| {
        ctx.token_ratio = TokenRatio::new(1.0);
        ctx.context_config = window(50_000, 40_000, 0);
    });
    let pool = &world.state.pool;
    let question = format!("ASKED {}", "xzy ! ".repeat(1_000));
    let mut whole = Vec::new();
    for lines in (500..4_500).step_by(250) {
        let mut talk = world.agent(&format!("Agent {lines}")).await;
        let rules = "Follow every operator rule closely.\n".repeat(lines);
        let sql = "UPDATE agents SET system_prompt = ? WHERE id = ?";
        exec(pool, sql, &[&rules, &talk.id]).await;
        talk.turn(&question, vec![text("ok")]).await;
        assert_eq!(talk.canon().notices(question.trim()), 1, "{lines} lines");
        verdict(&mut talk, &[]);
        let system = talk.canon().system.to_string();
        whole.push(!system.contains("Bounded"));
    }
    let kept = whole.iter().take_while(|whole| **whole).count();
    assert!(0 < kept && kept < whole.len(), "{whole:?}");
}

#[tokio::test]
async fn s31_a_fork_on_a_smaller_model_gets_a_prompt_that_fits() {
    for wire in [Wire::Anthropic, Wire::Chat] {
        let world = World::new(wire).await;
        world.tune(|ctx| ctx.token_ratio = TokenRatio::new(1.0));
        let pool = &world.state.pool;
        let mut parent = world.agent("Parent").await;
        let rules = format!("FIRST {}LAST", "xzy ! ".repeat(12_000));
        let sql = "UPDATE agents SET system_prompt = ? WHERE id = ?";
        exec(pool, sql, &[&rules, &parent.id]).await;
        parent.turn("hello", vec![text("hi")]).await;
        assert!(parent.canon().system.to_string().contains("LAST"));
        verdict(&mut parent, &[]);

        let target = agent_row(pool, &parent.id).await;
        let last = db::get_latest_history_rowid(pool, &parent.id).await;
        let fork = fork(pool, "Cheap", &target, last.unwrap()).await;
        let sql = "UPDATE agents SET model = 'cheap' WHERE id = ?";
        exec(pool, sql, &[&fork.id]).await;
        world.tune(|ctx| ctx.context_config = window(50_000, 40_000, 2_000));
        world.allow_new_prompt();
        let mut fork = parent.continued_by(&fork.id);
        fork.turn("review it", vec![search(), text("done")]).await;
        let system = fork.canon().system.to_string();
        assert!(system.contains("You are 'Parent'") && system.contains("FIRST"));
        assert!(!system.contains("LAST"));
        verdict(&mut fork, &[]);
    }
}

#[tokio::test]
async fn s32_each_turn_remembers_what_it_sent_and_notices_a_changed_row() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Guarded").await;
        let chain = async |talk: &Talk| {
            let sql = "SELECT sent_chain FROM agent_prefix WHERE agent_id = ?";
            scalar::<String>(pool, sql, &[&talk.id]).await
        };
        let mut last = String::new();
        for question in ["alpha", "beta", "gamma"] {
            attach(&talk, &[("chart.png", PNG)]).await;
            let look = |query| ("search_agents", json!({ "query": query }));
            let both = calls(vec![look("left"), look("right")]);
            talk.turn(question, vec![both, text("ok")]).await;
            let sent = chain(&talk).await;
            assert!(sent.len() > last.len(), "{question}");
            assert!(sent.starts_with(&last), "{question}: false alarm");
            last = sent;
            world.restart();
        }
        // This one ends in an error after an answered request.
        create_test_message(pool, &talk.id, "again").await;
        talk.resume(vec![search(), failure(403)]).await.unwrap_err();
        let sent = chain(&talk).await;
        assert!(sent.len() > last.len() && sent.starts_with(&last));
        assert_eq!(talk.alarms(), 0);
        talk.retry().await;
        let sql = "UPDATE agent_history SET message_json = \
                   replace(message_json, 'alpha', 'omega') WHERE agent_id = ?";
        exec(pool, sql, &[&talk.id]).await;
        talk.turn("delta", vec![text("ok")]).await;
        assert!(!chain(&talk).await.starts_with(&last));
        assert_eq!(talk.alarms(), 1);
    }
}
