//! What readers of a history see where the model gets a shorter or converted
//! form of it: the whole text, from this version and from older ones.

use super::forks::{made, with_workspaces};
use super::kit::{call, raw, search, text, Talk, World};
use super::replay::{attach, clean_up, FROM_BEFORE, PDF, PNG};
use super::{verdict, Wire, ALL_WIRES, WIRES};
use crate::common::{agent_row, exec, fork, say, scalar, Tap, ToolResultExt, ToolRig};
use axum::http::StatusCode;
use base64::prelude::{Engine, BASE64_STANDARD};
use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent, ToolCall, ToolResponse};
use saturn::config::DatabaseConfig;
use saturn::db;
use saturn::tools::{execute_tool, ToolContext};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

fn essay(topic: &str) -> String {
    (0..5_695).map(|n| format!("{topic} line {n}\n")).collect()
}

/// What a request carries of `text` for as long as the conversation goes on.
fn excerpt(world: &World, text: &str, workspace: &Path) -> String {
    let digest = hex::encode(Sha256::digest(text));
    let file = workspace.join(format!("context-{digest}.txt"));
    let header = format!(
        "[Bounded context excerpt; original {} bytes, sha256={digest}. Full original: {}. Use \
         read_file with current file authorization; if inaccessible, ask the owner to share for \
         a bounded read.]\n",
        text.len(),
        file.display()
    );
    let limit = (world.state.config.context.max_tokens / 4).min(64 * 1024);
    let room = limit - json!(header).to_string().len();
    format!("{header}{}", &text[..room / 6])
}

fn texts(entries: &Value) -> Vec<String> {
    let entries = entries.as_array().unwrap().iter();
    let parts = entries.flat_map(|entry| entry["content"].as_array().unwrap());
    let texts = parts.filter_map(|part| part["Text"].as_str());
    texts.map(str::to_owned).collect()
}

/// The texts that the app shows in the history of `id`.
async fn shown(world: &World, id: &str) -> Vec<String> {
    let uri = format!("/api/v1/agents/{id}/history?limit=500");
    let page = world.api.get(&uri).await.body;
    assert!(!page.to_string().contains("\"shown\""));
    texts(&page)
}

/// The history of `id` once this canvas was exported and imported elsewhere.
async fn reimported(world: &World, id: &str) -> Vec<String> {
    let path = |name: &str| world.dir.path().join(name).display().to_string();
    let beside = path("a.db");
    let export = saturn::backup::export_bundle(&world.state.pool, &beside, None, "default");
    let mut bundle = Vec::new();
    export.await.unwrap().0.read_to_end(&mut bundle).unwrap();
    let config = DatabaseConfig {
        path: path("b.db"),
        ..Default::default()
    };
    saturn::backup::stage_import(bundle, &config.path, None, 64 << 20)
        .await
        .unwrap();
    assert!(saturn::backup::apply_staged(&config.path).unwrap());
    let pool = db::create_pool(&config).await.unwrap();
    let entries = db::get_history_entries(&pool, id, 500, 0, db::HistoryOrder::Asc);
    texts(&json!(entries.await.unwrap()))
}

#[tokio::test]
async fn s51_the_model_gets_an_excerpt_and_readers_all_of_a_long_text() {
    for wire in [Wire::Chat, Wire::Gemini] {
        let world = with_workspaces(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Author").await;
        let private = world.dir.path().join("work/agents").join(&talk.id);
        std::fs::create_dir_all(&private).unwrap();
        let own = private.clone();
        world.tune(move |ctx| ctx.workspace_dir = Some(own.clone()));
        let [old, new] = ["old", "new"].map(essay);
        say(pool, &talk.id, ChatRole::User, "write one").await;
        say(pool, &talk.id, ChatRole::Assistant, &old).await;
        exec(pool, FROM_BEFORE, &[&talk.id]).await;
        let mut tap = Tap::new(&world.state.events, &[&talk.id]);
        talk.turn("write another", vec![text(&new).unkept()]).await;
        assert!(texts(&json!(tap.drain_history())).contains(&new));
        // A running turn has its messages only, not their rows.
        let asked = Arc::new(OnceLock::new());
        let asks = {
            let (world, asked, id) = (world.clone(), asked.clone(), talk.id.clone());
            async move {
                let uri = format!("/api/v1/agents/{id}/ask");
                let ask = world.api.post(&uri, json!({"question":"why?"})).await;
                asked
                    .set(ask.body["fork_id"].as_str().unwrap().to_owned())
                    .unwrap();
            }
        };
        talk.turn("thanks", vec![text("ok").after(asks)]).await;
        let sent = talk.canon().text();
        for essay in [&old, &new] {
            let excerpt = json!(excerpt(&world, essay, &private)).to_string();
            assert!(sent.contains(excerpt.trim_matches('"')), "{excerpt:.500}");
            assert!(shown(&world, &talk.id).await.contains(essay));
        }

        let copies = [
            asked.get().unwrap().clone(),
            made(&talk, "ask", "fork_id").await,
            made(&talk, "duplicate", "id").await,
        ];
        for id in copies {
            let shown = shown(&world, &id).await;
            assert!(shown.contains(&old) && shown.contains(&new), "{id}");
        }

        talk.post("terminate", json!({})).await;
        assert!(!private.exists());
        talk.post("restore", json!({})).await;
        std::fs::create_dir_all(&private).unwrap();
        let file = format!("context-{}.txt", hex::encode(Sha256::digest(&new)));
        let read = call("read_file", json!({"path":private.join(file), "limit":2}));
        talk.turn("read it again", vec![read, text("ok")]).await;
        let sent = talk.canon().messages;
        let read = sent[sent.len() - 1].to_string();
        assert!(
            read.contains("new line 1") && read.contains("5695"),
            "{read}"
        );
        verdict(&mut talk, &[]);
        let history = shown(&world, &talk.id).await;
        assert!(history.contains(&old) && history.contains(&new));
        assert_eq!(reimported(&world, &talk.id).await, history);
    }
}

#[tokio::test]
async fn s59_an_interrupted_long_reply_is_cut_for_the_model_alone() {
    let said = essay("partial");
    for wire in [Wire::Responses, Wire::Chat, Wire::DeepSeek] {
        let world = World::new(wire).await;
        let mut talk = world.agent("Interrupted").await;
        let half = if wire == Wire::Responses {
            text(&said).streamed(|events| events.truncate(events.len() - 2))
        } else {
            let delta = json!({"reasoning_content":"private", "content":said});
            let choice = json!({"index":0, "delta":delta, "finish_reason":null});
            raw(format!("data: {}\n\n", json!({"choices":[choice]})))
        };
        let half = half.unkept().midway(talk.barge_in_after(&said));
        talk.turn("write one", vec![half]).await;
        talk.answer_barge_in(text("on it")).await;
        talk.turn("next", vec![text("ok")]).await;
        let sent = talk.canon().text();
        let cut = format!("[Bounded context excerpt; original {} bytes", said.len());
        let lines = [0, 5_000].map(|n| sent.contains(&format!("partial line {n}\\n")));
        assert!(sent.contains(&cut) && lines == [true, false], "{wire:?}");
        assert!(shown(&world, &talk.id).await.contains(&said), "{wire:?}");
        verdict(&mut talk, &[]);
    }
}

/// A file that a tool gave the parent is a row of its own under either label.
#[tokio::test]
async fn s60_a_fork_keeps_an_old_file_that_ended_the_rows_of_its_parent() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut parent = world.agent("Veteran").await;
        say(pool, &parent.id, ChatRole::User, "read it").await;
        say(pool, &parent.id, ChatRole::Assistant, "reading").await;
        let page = BASE64_STANDARD.encode(b"<p>");
        let page = ContentPart::from_binary_base64("text/html", page, Some("page.html".into()));
        let row = ChatMessage::user(MessageContent::from_parts(vec![page]));
        db::append_history_message(pool, &parent.id, &row, None, Some("self"))
            .await
            .unwrap();
        exec(pool, FROM_BEFORE, &[&parent.id]).await;
        let bound = db::get_latest_history_rowid(pool, &parent.id).await;
        let bound = bound.unwrap();
        parent.turn("go on", vec![text("ok")]).await;
        let sql = "SELECT from_label FROM agent_history WHERE seq = ?";
        let label = sqlx::query_scalar::<_, String>(sql).bind(bound);
        assert_eq!(label.fetch_one(pool).await.unwrap(), "self:delivered");

        let target = agent_row(pool, &parent.id).await;
        let id = fork(pool, "Parent", &target, bound).await.id;
        let mut fork = parent.continued_by(&id);
        fork.seen.truncate(1);
        fork.turn("start", vec![text("started")]).await;
        assert!(fork.canon().text().contains("page.html"), "{wire:?}");
        let copy = made(&fork, "continue", "id").await;
        let copied = shown(&world, &copy).await;
        assert!(
            copied.iter().any(|it| it.starts_with("[File: ")),
            "{copied:?}"
        );
    }
}

/// Versions that stored no prompt kept long rows whole, also after they had
/// migrated the database.
#[tokio::test]
async fn s52_a_long_row_is_cut_whenever_an_old_version_stored_it() {
    for wire in ALL_WIRES {
        let mut sent = Vec::new();
        for migrated in [false, true] {
            let world = World::new(wire).await;
            let pool = &world.state.pool;
            let mut talk = world.agent("Author").await;
            say(pool, &talk.id, ChatRole::User, &essay("asked")).await;
            say(pool, &talk.id, ChatRole::Assistant, &essay("answered")).await;
            if !migrated {
                let sql = "UPDATE agent_history SET created_at = created_at - 60";
                exec(pool, sql, &[]).await;
            }
            talk.turn("go on", vec![search(), text("ok")]).await;
            talk.turn("and on", vec![text("ok")]).await;
            assert!(talk.seen.iter().all(|request| !request.rejected));
            verdict(&mut talk, &[]);
            sent.push(talk.canon().messages[..2].to_vec());
        }
        assert_eq!(sent[0], sent[1], "{wire:?}");
        let sent = json!(sent[0]).to_string();
        assert_eq!(sent.matches("[Bounded context excerpt").count(), 2);
        assert!(sent.len() < 64 * 1024);
    }
}

/// The fork starts its idle parent's prompt but does not see that row.
#[tokio::test]
async fn s53_an_early_fork_leaves_no_old_row_of_its_parent_whole_v6() {
    for wire in WIRES {
        let world = with_workspaces(wire).await;
        let pool = &world.state.pool;
        let mut parent = world.agent("Author").await;
        let private = world.dir.path().join("work/agents").join(&parent.id);
        std::fs::create_dir_all(&private).unwrap();
        say(pool, &parent.id, ChatRole::User, "one").await;
        let seen = say(pool, &parent.id, ChatRole::Assistant, "two").await;
        say(pool, &parent.id, ChatRole::User, &essay("late")).await;
        say(pool, &parent.id, ChatRole::Assistant, "three").await;
        let target = agent_row(pool, &parent.id).await;
        let early = fork(pool, "Early", &target, Some(seen.seq)).await;
        let mut early = parent.continued_by(&early.id);
        early.turn("due", vec![search(), text("ok")]).await;
        parent.turn("next", vec![search(), text("ok")]).await;
        assert_eq!(parent.canon().system, early.canon().system);
        assert!(parent.canon().text().contains("[Bounded context excerpt"));
        verdict(&mut parent, &[]);
        verdict(&mut early, &[]);
    }
}

/// Queues a message with the file `notes.md` and marks it as answered, to be
/// the source of a row that an old version stored; returns its id.
async fn answered_with_notes(talk: &Talk) -> String {
    let pool = &talk.world.state.pool;
    attach(talk, &[("notes.md", b"old notes")]).await;
    let asked = db::get_agent_inbox(pool, &talk.id, false).await.unwrap();
    let id = asked[0].id.clone();
    db::mark_messages_processed(pool, std::slice::from_ref(&id))
        .await
        .unwrap();
    id
}

const INLINE: &str = "\n--- File: notes.md ---\nold notes\n--- End file ---";

/// The rows still hold it, also those of copies, whose references name the
/// workspace of another agent.
#[tokio::test]
async fn s58_what_was_cut_can_be_read_once_its_file_is_gone() {
    for private in [false, true] {
        let world = match private {
            true => with_workspaces(Wire::Chat).await,
            false => World::new(Wire::Chat).await,
        };
        let (pool, config) = (&world.state.pool, &world.state.config);
        let mut talk = world.agent("Author").await;
        let mut dir = PathBuf::from(&config.uploads.dir);
        if private {
            dir = world.dir.path().join("work/agents").join(&talk.id);
            std::fs::create_dir_all(&dir).unwrap();
            let own = dir.clone();
            world.tune(move |ctx| ctx.workspace_dir = Some(own.clone()));
        }

        let notes = answered_with_notes(&talk).await;
        let [asked, said, found] = ["asked", "said", "found"].map(essay);
        let args = json!({"path":"book.txt", "content":essay("written")});
        let write = ToolCall {
            call_id: "call".into(),
            fn_name: "write_file".into(),
            fn_arguments: args.clone(),
            thought_signatures: None,
        };
        let reply = vec![
            ContentPart::Text(said.clone()),
            ContentPart::ToolCall(write),
        ];
        for (row, message, label) in [
            (ChatMessage::user(asked.as_str()), None, "user:u:Ada"),
            (ChatMessage::user(INLINE), Some(&notes), "user:u:Ada"),
            (
                ChatMessage::assistant(MessageContent::from_parts(reply)),
                None,
                "self",
            ),
            (
                ChatMessage::from(ToolResponse::new("call", found.as_str())),
                None,
                "tool",
            ),
            (ChatMessage::assistant("done"), None, "self"),
        ] {
            let message = message.map(String::as_str);
            db::append_history_message(pool, &talk.id, &row, message, Some(label))
                .await
                .unwrap();
        }
        talk.turn("go on", vec![text("ok")]).await;
        verdict(&mut talk, &[]);
        let sent = talk.canon().text();
        let readers = [
            talk.id.clone(),
            made(&talk, "duplicate", "id").await,
            made(&talk, "ask", "fork_id").await,
        ];

        clean_up(&dir);
        let rig = ToolRig::with_config(pool, (**config).clone());
        for whole in [&asked, &said, &found, &args.to_string(), "old notes"] {
            let digest = hex::encode(Sha256::digest(whole));
            let name = format!("context-{digest}.txt");
            let path = dir.join(&name).display().to_string();
            let reference = if private { &path } else { &name };
            assert!(sent.contains(reference), "{whole:.20}");
            for reader in &readers {
                let ctx = ToolContext {
                    uploads_dir: &config.uploads.dir,
                    ..rig.ctx(reader)
                };
                if private {
                    let args = json!({"path":path, "limit":1});
                    let read = execute_tool(&ctx, "read_file", &args).await.ok();
                    assert_eq!(read["file_hash"], digest, "{whole:.20}");
                } else {
                    let args = json!({"filename":name});
                    let read = execute_tool(&ctx, "read_upload", &args).await.ok();
                    let file = format!("\n--- File: {name} ---\n{whole}\n--- End file ---");
                    assert_eq!(read["content"], file);
                }
            }
        }
    }
}

/// The first turn converts the rows, but no reader of the history sees that.
#[tokio::test]
async fn s54_files_that_old_versions_embedded_stay_readable() {
    let embedded = |mime: &str, bytes: &[u8], name: &str| {
        ContentPart::from_binary_base64(mime, BASE64_STANDARD.encode(bytes), Some(name.into()))
    };
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Veteran").await;
        let asked = answered_with_notes(&talk).await;
        let asked = asked.as_str();
        for (part, message, label) in [
            (ContentPart::Text(INLINE.into()), Some(asked), "user:u:Ada"),
            (embedded("image/png", PNG, "old.png"), None, "user:u:Ada"),
            (embedded("application/pdf", PDF, "paper.pdf"), None, "self"),
            (embedded("text/html", b"<p>", "page.html"), None, "self"),
        ] {
            let row = ChatMessage::user(MessageContent::from_parts(vec![part]));
            db::append_history_message(pool, &talk.id, &row, message, Some(label))
                .await
                .unwrap();
        }
        say(pool, &talk.id, ChatRole::Assistant, "read them").await;
        let uri = format!("/api/v1/agents/{}/history?limit=500&order=asc", talk.id);
        let before = world.api.get(&uri).await.ok();
        clean_up(&world.state.config.uploads.dir);
        talk.turn("go on", vec![search(), text("ok")]).await;
        verdict(&mut talk, &[]);
        let sql = "SELECT count(*) FROM agent_history WHERE instr(message_json, 'Base64')";
        assert_eq!(scalar::<i64>(pool, sql, &[]).await, 0);

        let after = world.api.get(&uri).await.ok();
        for row in 0..5 {
            assert_eq!(after[row], before[row], "{wire:?}");
        }
        assert_eq!(after[0]["content"][0]["Text"], INLINE);
        assert_eq!(after[2]["from"], "self:delivered");
        for (row, bytes) in [(1, PNG), (2, PDF), (3, b"<p>")] {
            let label = after[row]["content"][0]["Text"].as_str().unwrap();
            let name = label.strip_prefix("[File: ").unwrap();
            let (name, _) = name.split_once(" (").unwrap();
            let uploads = Path::new(&world.state.config.uploads.dir);
            assert_eq!(std::fs::read(uploads.join(name)).unwrap(), bytes);
            let uri = format!("/api/v1/files/{name}");
            world.api.get(&uri).await.is(StatusCode::OK);
        }
    }
}
