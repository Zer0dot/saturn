//! History replays exactly as it was sent.

use super::kit::{call, calls, failure, search, text, Seen, Talk, Wire, World};
use super::{cause, known, verdict, Part, ALL_WIRES, JOINED, LIFTING, OPENAI, WIRES};
use crate::common::{create_test_message, scalar, wait_until, WAIT_DEADLINE};
use base64::prelude::{Engine, BASE64_STANDARD};
use genai::chat::{ChatMessage, ContentPart, MessageContent};
use saturn::db::{self, MessageSender, NewMessage};
use serde_json::json;
use std::path::PathBuf;

#[tokio::test]
async fn s01_thinking_and_parallel_calls_over_three_turns_v1() {
    for wire in ALL_WIRES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Reader").await;
        let look = |query: &str| ("search_agents", json!({ "query": query }));
        for turn in ["one", "two", "three"] {
            let (tool, args) = look(turn);
            let round = calls(vec![look("left"), look("right")]);
            let replies = vec![call(tool, args), round, text("done")];
            talk.turn(turn, replies).await;
        }
        let grouped = cause("V1", Part::Merged, "tool_use_id").on(&[Wire::Anthropic]);
        verdict(&mut talk, &[grouped]);
    }
}

#[tokio::test]
async fn s13_unanswered_messages_are_followed_by_another_v11() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Interrupted").await;
        let uri = format!("/api/v1/agents/{}/priority", talk.id);
        let api = world.api.clone();
        let barge_in = async move {
            // The interrupt cancels this answer, but must not cancel the post.
            tokio::spawn(async move { api.post(&uri, json!({"payload":"urgent-news"})).await });
            std::future::pending().await
        };
        let late = text("late").after(barge_in).unkept();
        talk.turn("slow question", vec![late]).await;
        let sql = "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND processed = 0";
        wait_until("the priority message", WAIT_DEADLINE, || async {
            scalar::<i64>(&world.state.pool, sql, &[&talk.id]).await == 1
        })
        .await;
        talk.resume(vec![text("on it")]).await.unwrap();
        verdict(
            &mut talk,
            &[cause("V11", Part::Merged, "urgent-news"), JOINED],
        );

        let mut talk = world.agent("Speechless").await;
        talk.turn("say something", vec![text("").bare().unkept()])
            .await;
        talk.turn("anything", vec![text("ok")]).await;
        verdict(&mut talk, &[cause("V11", Part::Merged, "anything"), JOINED]);
    }
}

#[tokio::test]
async fn s13_a_refused_and_a_cut_reply_leave_no_answer_v11() {
    let world = World::new(Wire::Anthropic).await;
    let mut talk = world.agent("Refused").await;
    let pool = &world.state.pool;
    create_test_message(pool, &talk.id, "a delicate question").await;
    // A refusal uses up the automatic retries before it halts the agent.
    let refusal = || text("").bare().stop("refusal").unkept();
    let refusals = vec![refusal(), refusal(), refusal(), refusal()];
    talk.resume(refusals).await.unwrap_err();
    create_test_message(pool, &talk.id, "a harmless one").await;
    talk.retry().await;
    talk.resume(vec![text("ok")]).await.unwrap();
    verdict(
        &mut talk,
        &[
            // The error row between the two messages keeps them apart.
            cause("V11", Part::Merged, "a harmless one").maskable(),
            cause("V3", Part::System, "Provider error"),
        ],
    );

    let mut talk = world.agent("Cut").await;
    let thinking_only = text("").stop("max_tokens").unkept();
    let replies = vec![thinking_only, text("shorter")];
    talk.turn("a long question", replies).await;
    talk.turn("thanks", vec![text("ok")]).await;
    verdict(
        &mut talk,
        &[cause("V11", Part::Merged, "output-token limit")],
    );
}

/// Writes `files` to the uploads directory and queues a message with them.
pub(super) async fn attach(talk: &Talk, files: &[(&str, &[u8])]) {
    let uploads = PathBuf::from(&talk.world.state.config.uploads.dir);
    let paths: Vec<String> = files
        .iter()
        .map(|(name, bytes)| {
            let path = uploads.join(name);
            std::fs::write(&path, bytes).unwrap();
            path.display().to_string()
        })
        .collect();
    let message = NewMessage {
        attachments: Some(&paths),
        ..NewMessage::new(&MessageSender::System, &talk.id, "look at this")
    };
    db::create_message(&talk.world.state.pool, message)
        .await
        .unwrap();
}

pub(super) const PNG: &[u8] = include_bytes!("../../fixtures/media/static.png");
const PDF: &[u8] = b"%PDF-1.4\n%%EOF";

/// The wires whose model takes images, and those whose model takes PDFs.
const IMAGES: &[Wire] = &[
    Wire::Anthropic,
    Wire::Responses,
    Wire::Gemini,
    Wire::Moonshot,
];
const PDFS: &[Wire] = &[Wire::Anthropic, Wire::Responses, Wire::Gemini];

/// Requires the bytes of a file themselves, not a stand-in, in the first of
/// `requests` and, once V7 is fixed, in all of them.
#[track_caller]
fn carry(requests: &[Seen], bytes: &[u8]) {
    let data = BASE64_STANDARD.encode(bytes);
    let mut carried = requests
        .iter()
        .map(|it| it.body.to_string().contains(&data));
    assert_eq!(carried.next(), Some(true), "the model never saw the file");
    assert!(
        known("V7").is_some() || carried.all(|it| it),
        "the file is gone"
    );
}

#[tokio::test]
async fn s05_media_stays_as_sent_v7() {
    for wire in ALL_WIRES {
        let world = World::new(wire).await;
        let gone = |name| cause("V7", Part::Messages, name);
        for (name, bytes, native) in [
            ("chart.png", PNG, IMAGES),
            ("paper.pdf", PDF, PDFS),
            ("tone.mp3", b"ID3", &[Wire::Gemini]),
        ] {
            let mut talk = world.agent(name).await;
            attach(&talk, &[(name, bytes)]).await;
            talk.resume(vec![text("seen")]).await.unwrap();
            talk.turn("thanks", vec![text("ok")]).await;
            verdict(&mut talk, &[gone(name)]);
            if native.contains(&wire) {
                carry(&talk.seen, bytes);
            }
        }

        let mut talk = world.agent("Viewer").await;
        let read = call("read_upload", json!({"filename":"chart.png"}));
        talk.turn("open the chart", vec![read, text("seen")]).await;
        talk.turn("thanks", vec![text("ok")]).await;
        verdict(&mut talk, &[gone("chart.png")]);
        if IMAGES.contains(&wire) {
            carry(&talk.seen[1..], PNG);
        }

        let mut talk = world.agent("Retried").await;
        attach(&talk, &[("chart.png", PNG)]).await;
        talk.resume(vec![failure(403)]).await.unwrap_err();
        talk.retry().await;
        talk.resume(vec![text("seen")]).await.unwrap();
        verdict(
            &mut talk,
            &[
                gone("chart.png"),
                cause("V3", Part::System, "Provider error").on(LIFTING),
            ],
        );
        if IMAGES.contains(&wire) {
            carry(&talk.seen, PNG);
        }
    }
}

/// Empties the uploads directory, where Saturn also archives what it cuts.
fn clean_up_uploads(world: &World) {
    for file in std::fs::read_dir(&world.state.config.uploads.dir).unwrap() {
        std::fs::remove_file(file.unwrap().path()).unwrap();
    }
}

#[tokio::test]
async fn s12_oversized_parts_are_cut_once_v17_v23() {
    for wire in [Wire::Anthropic, Wire::Gemini] {
        let world = World::new(wire).await;
        let mut talk = world.agent("Author").await;
        let write = |name: &str, words| {
            let path = world.dir.path().join(name);
            let args = json!({"path":path, "content":"chapter ".repeat(words)});
            call("write_file", args).bare().usage(0.7)
        };
        // Low, then high provider usage moves the size limit across the part.
        let hello = text("ready").bare().usage(0.7);
        talk.turn("hello", vec![hello]).await;
        let written = text("written").bare().usage(3.0);
        let replies = vec![write("chapter.txt", 5_000), written];
        talk.turn("write a chapter", replies).await;
        talk.turn("next", vec![text("ok").bare()]).await;
        verdict(
            &mut talk,
            &[cause("V17", Part::Messages, "bounded_arguments")],
        );
        clean_up_uploads(&world);
        talk.turn("after a cleanup", vec![text("ok").bare()]).await;
        let renamed = cause("V23", Part::Messages, "[File: context-");
        verdict(&mut talk, &[renamed]);

        // No limit lets this one through, so it is cut before it is sent back.
        let mut talk = world.agent("Novelist").await;
        let book = write("book.txt", 20_000).unkept();
        let written = text("written").bare().usage(3.0);
        talk.turn("write a book", vec![book, written]).await;
        talk.turn("next", vec![text("ok").bare()]).await;
        let recut = cause("V17", Part::Messages, "chapter chapter");
        verdict(&mut talk, &[recut]);
        clean_up_uploads(&world);
        talk.turn("after a cleanup", vec![text("ok").bare()]).await;
        assert!(talk.last().body.to_string().contains("[File: context-"));
        verdict(&mut talk, &[renamed]);
    }
}

#[tokio::test]
async fn s19_switching_provider_and_back_restores_the_bytes() {
    let world = World::new(Wire::Anthropic).await;
    let mut talk = world.agent("Traveller").await;
    for wire in [
        Wire::Anthropic,
        Wire::Responses,
        Wire::Gemini,
        Wire::Anthropic,
    ] {
        world.switch(wire);
        talk.turn("go on", vec![search(), text("done")]).await;
    }
    verdict(&mut talk, &[]);
}

#[tokio::test]
async fn s19_a_revert_is_a_pure_cut() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Regretful").await;
        talk.turn("keep this", vec![search(), text("kept")]).await;
        let kept = talk.seen.len();
        let pool = &world.state.pool;
        let last = db::get_latest_history_rowid(pool, &talk.id).await;
        talk.turn("undo this", vec![search(), text("undone")]).await;
        let from = json!({"from_seq":last.unwrap().unwrap() + 1});
        talk.post("revert", from).await;
        talk.seen.truncate(kept);
        talk.turn("instead", vec![text("ok")]).await;
        verdict(&mut talk, &[]);
    }
}

#[tokio::test]
async fn s20_text_parts_leave_the_marker_window_v10() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Reader").await;
        let names: Vec<String> = (0..8).map(|n| format!("part-{n}.txt")).collect();
        let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"notes"[..])).collect();
        attach(&talk, &files).await;
        let rounds = vec![search(), search(), search(), search(), text("read")];
        talk.resume(rounds).await.unwrap();
        verdict(
            &mut talk,
            &[cause("V10", Part::Joined, "part-0.txt").on(OPENAI)],
        );
    }
}

#[tokio::test]
async fn s21_rows_from_old_versions_are_adopted_once_v29() {
    let inline = "\n--- File: old.png ---\nold notes\n--- End file ---";
    let image = ContentPart::from_binary_base64("image/png", "b2xk", Some("old.png".into()));
    for (part, shows) in [
        (ContentPart::Text(inline.into()), "context-"),
        (image, "old.png"),
    ] {
        for wire in WIRES {
            let world = World::new(wire).await;
            let pool = &world.state.pool;
            let mut talk = world.agent("Veteran").await;
            attach(&talk, &[("old.png", b"old")]).await;
            let old = db::get_agent_inbox(pool, &talk.id, false).await.unwrap();
            let id = old[0].id.clone();
            db::mark_messages_processed(pool, std::slice::from_ref(&id))
                .await
                .unwrap();
            let parts = MessageContent::from_parts(vec![part.clone()]);
            for (message, id, label) in [
                (ChatMessage::user(parts), Some(id.as_str()), "user"),
                (ChatMessage::assistant("read it"), None, "self"),
                (ChatMessage::system("Skill `old` attached."), None, "system"),
            ] {
                db::append_history_message(pool, &talk.id, &message, id, Some(label))
                    .await
                    .unwrap();
            }
            talk.turn("after the upgrade", vec![text("ok")]).await;
            clean_up_uploads(&world);
            talk.turn("after a cleanup", vec![text("ok")]).await;
            verdict(&mut talk, &[cause("V29", Part::Messages, shows), JOINED]);
        }
    }
}
