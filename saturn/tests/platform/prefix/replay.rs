//! History replays exactly as it was sent.

use super::kit::{call, calls, failure, search, text, Seen, Talk, Wire, World};
use super::{cause, verdict, Cause, Part, ALL_WIRES, LIFTING, WIRES};
use crate::common::{agent_row, create_test_message, exec, fork, say, Tap};
use crate::compaction_support::window;
use base64::prelude::{Engine, BASE64_STANDARD};
use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent};
use saturn::context::calibration::TokenRatio;
use saturn::db::{self, MessageSender, NewMessage};
use saturn::media_capabilities::Modalities;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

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

/// The wires that may refuse two user messages in a row, and so get one.
const STRICT: &[Wire] = &[Wire::DeepSeek, Wire::Moonshot];

/// What adding `text` to an unanswered message changes.
fn merged(text: &'static str) -> [Cause; 2] {
    let merged = |id| cause(id, Part::Merged, text);
    [merged("V11").on(&WIRES), merged("V11-strict").on(STRICT)]
}

#[tokio::test]
async fn s13_unanswered_messages_are_followed_by_another_v11() {
    for wire in ALL_WIRES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Interrupted").await;
        let late = text("late").after(talk.barge_in()).unkept();
        talk.turn("slow question", vec![late]).await;
        talk.answer_barge_in(text("on it")).await;
        verdict(&mut talk, &merged("urgent-news"));

        let mut talk = world.agent("Speechless").await;
        talk.turn("say something", vec![text("").bare().unkept()])
            .await;
        talk.turn("anything", vec![text("ok")]).await;
        verdict(&mut talk, &merged("anything"));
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
            cause("V11", Part::Merged, "a harmless one"),
            cause("V3", Part::System, "Provider error"),
        ],
    );

    let thinking = || text("");
    let nothing = || text("").bare();
    for (wire, cut) in [
        (Wire::Anthropic, thinking().stop("max_tokens")),
        (Wire::Chat, nothing().stop("length")),
        (Wire::DeepSeek, thinking().stop("length")),
        (Wire::DeepSeek, nothing().stop("length")),
        (Wire::Moonshot, thinking().stop("length")),
        (Wire::Moonshot, nothing().stop("length")),
    ] {
        let mut talk = World::new(wire).await.agent("Cut").await;
        let replies = vec![cut.unkept(), text("shorter")];
        talk.turn("a long question", replies).await;
        let sent = talk.canon();
        let roles: Vec<_> = sent.messages.iter().map(|row| &row["role"]).collect();
        let merges = STRICT.contains(&wire);
        assert_eq!(roles, vec!["user"; if merges { 1 } else { 2 }], "{wire:?}");
        for told in ["a long question", "output-token limit"] {
            assert_eq!(sent.text().matches(told).count(), 1, "{wire:?}");
        }
        talk.turn("thanks", vec![text("ok")]).await;
        verdict(&mut talk, &merged("output-token limit"));
    }
}

/// A crash can leave a message queued that later turns have already passed.
#[tokio::test]
async fn s27_an_answered_message_is_dispatched_again_v18() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Repeated").await;
        talk.turn("a question", vec![text("one")]).await;
        talk.turn("another", vec![text("two")]).await;
        let sql = "UPDATE messages SET processed = 0 \
                   WHERE to_agent = ? AND payload = 'a question'";
        exec(&world.state.pool, sql, &[&talk.id]).await;
        let ended = "previous turn ended";
        talk.resume(vec![failure(403)]).await.unwrap_err();
        assert_eq!(talk.canon().notices(ended), 1);
        talk.retry().await;
        talk.resume(vec![text("again")]).await.unwrap();
        assert_eq!(
            talk.canon().notices(ended),
            1,
            "the retry asks no second time"
        );
        talk.turn("next", vec![text("ok")]).await;
        assert_eq!(
            talk.canon().notices(ended),
            1,
            "it stays in the conversation"
        );
        verdict(&mut talk, &[cause("V18", Part::Messages, ended)]);
    }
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
pub(super) const PDF: &[u8] = b"%PDF-1.4\n%%EOF";

/// The wires whose model takes images, and those whose model takes PDFs.
pub(super) const IMAGES: &[Wire] = &[
    Wire::Anthropic,
    Wire::Responses,
    Wire::Codex,
    Wire::Gemini,
    Wire::Moonshot,
];
const PDFS: &[Wire] = &[Wire::Anthropic, Wire::Responses, Wire::Codex, Wire::Gemini];

/// Requires the bytes of a file themselves, not a stand-in, in `requests`.
#[track_caller]
pub(super) fn carry(requests: &[Seen], bytes: &[u8]) {
    let data = BASE64_STANDARD.encode(bytes);
    for (index, request) in requests.iter().enumerate() {
        let carried = request.body.to_string().contains(&data);
        assert!(carried, "request #{index} lacks the file");
    }
}

/// Whether `rows` give a client the name of a file and nothing internal.
fn by_name(rows: &Value, name: &str) -> bool {
    let text = rows.to_string();
    let internal = ["saturn-media", "Binary", "Saturn did not send"];
    text.contains(&format!("[File: {name} (")) && !internal.iter().any(|it| text.contains(it))
}

pub(super) async fn shown_by_name(talk: &Talk, name: &str) {
    let uri = format!("/api/v1/agents/{}/history", talk.id);
    let page = talk.world.api.get(&uri).await.ok();
    let synced = talk.post("history/sync", json!({})).await;
    for rows in [&page, &synced["rows"]] {
        assert!(by_name(rows, name), "{rows}");
    }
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
            let mut tap = Tap::new(&world.state.events, &[&talk.id]);
            attach(&talk, &[(name, bytes)]).await;
            talk.resume(vec![text("seen")]).await.unwrap();
            talk.turn("thanks", vec![text("ok")]).await;
            verdict(&mut talk, &[gone(name)]);
            if native.contains(&wire) {
                carry(&talk.seen, bytes);
            }
            shown_by_name(&talk, name).await;
            let live = json!(tap.drain_history());
            assert!(by_name(&live, name), "{live}");
        }

        let mut talk = world.agent("Viewer").await;
        let read = call("read_upload", json!({"filename":"chart.png"}));
        talk.turn("open the chart", vec![read, text("seen")]).await;
        talk.turn("thanks", vec![text("ok")]).await;
        verdict(&mut talk, &[gone("chart.png")]);
        if IMAGES.contains(&wire) {
            carry(&talk.seen[1..], PNG);
        }
        shown_by_name(&talk, "chart.png").await;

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

/// An input setting is for new media; the built-in table serves other models.
#[tokio::test]
async fn s05_settings_and_models_change_after_the_media_was_sent_v7() {
    for &wire in IMAGES {
        let world = World::new(wire).await;
        let mut attached = world.agent("Attached").await;
        attach(&attached, &[("chart.png", PNG)]).await;
        attached.resume(vec![text("seen")]).await.unwrap();
        let mut viewer = world.agent("Viewer").await;
        let read = call("read_upload", json!({"filename":"chart.png"}));
        let replies = vec![read, text("seen")];
        viewer.turn("open the chart", replies).await;

        let blind = Modalities {
            image: Some(false),
            ..Default::default()
        };
        db::set_modality_override(&world.state.pool, wire.model(), blind)
            .await
            .unwrap();
        for (talk, first) in [(&mut attached, 0), (&mut viewer, 1)] {
            talk.turn("thanks", vec![text("ok")]).await;
            carry(&talk.seen[first..], PNG);
            world.switch(Wire::DeepSeek);
            talk.turn("and you?", vec![text("cannot see")]).await;
            let elsewhere = talk.last().body.to_string();
            assert!(elsewhere.contains("Saturn did not send this image/png natively"));
            world.switch(wire);
            talk.turn("back again", vec![text("ok")]).await;
            carry(&talk.seen[first + 3..], PNG);
            verdict(talk, &[cause("V7", Part::Messages, "chart.png")]);
        }
    }
}

#[tokio::test]
async fn s05_a_compaction_sends_the_media_it_keeps_v7() {
    for &wire in IMAGES {
        let world = World::new(wire).await;
        world.tune(|ctx| {
            ctx.token_ratio = TokenRatio::new(1.0);
            ctx.context_config = window(200_000, 40_000, 18_000);
        });
        let mut talk = world.agent("Longwinded").await;
        let essay = "xzy ! ".repeat(5_000);
        talk.turn("write an essay", vec![text(&essay)]).await;
        attach(&talk, &[("chart.png", PNG)]).await;
        world.expect_compaction();
        let replies = vec![search().saying(&essay), text("compacted")];
        talk.resume(replies).await.unwrap();
        talk.turn("thanks", vec![text("ok")]).await;
        let sent = talk.last().body.to_string();
        assert_eq!(sent.matches(&essay).count(), 1, "one essay was summarized");
        carry(&talk.seen[1..], PNG);
        verdict(&mut talk, &[]);
    }
}

/// More than 20 files call for a compaction, and so do the tokens files take.
/// It keeps what no reply followed yet and, with room, the newest of the others.
#[tokio::test]
async fn s05_media_that_piles_up_is_compacted_once() {
    const NAMED: &str = "did not send this file again after a compaction";
    let photo = b"\xff\xd8\xff a photo";
    let data = BASE64_STANDARD.encode(photo);
    // How many the last request carries, and how many it only names.
    let photos = |talk: &Talk| {
        let count = |text: &str| talk.last().body.to_string().matches(text).count();
        (count(&data), count(NAMED))
    };
    let send = async |talk: &mut Talk, files: std::ops::Range<usize>, replies| {
        let names: Vec<_> = files.map(|n| format!("{n}.jpg")).collect();
        let files: Vec<_> = names.iter().map(|it| (it.as_str(), &photo[..])).collect();
        attach(talk, &files).await;
        talk.resume(replies).await.unwrap();
    };
    for wire in [Wire::Anthropic, Wire::Responses, Wire::Codex] {
        let world = World::new(wire).await;
        world.tune(|ctx| ctx.token_ratio = TokenRatio::new(1.0));
        let mut talk = world.agent("Photographer").await;
        send(&mut talk, 0..17, vec![search(), text("seen")]).await;
        send(&mut talk, 17..19, vec![text("seen")]).await;
        assert_eq!(photos(&talk), (19, 0));
        world.expect_compaction();
        send(&mut talk, 19..21, vec![search(), text("seen")]).await;
        assert_eq!(photos(&talk), (4, 17));
        let uploads = &world.state.config.uploads.dir;
        let sent = talk.canon().text();
        for name in (0..17).map(|n| format!("{n}.jpg")) {
            let text = format!("[File: {name} (image/jpeg) at {uploads}/{name} ");
            assert_eq!(sent.matches(&text).count(), 1, "{sent}");
        }
        shown_by_name(&talk, "0.jpg").await;
        send(&mut talk, 21..37, vec![text("seen")]).await;
        assert_eq!(photos(&talk), (20, 17));
        verdict(&mut talk, &[]);
    }

    // Both the files and the room for them are provider tokens.
    for ratio in [1.0, 2.0] {
        let world = World::new(Wire::Anthropic).await;
        world.tune(move |ctx| {
            ctx.token_ratio = TokenRatio::new(ratio);
            ctx.context_config = window(200_000, 40_000, 18_000);
        });
        let mut talk = world.agent("Steady").await;
        for n in 0..5 {
            send(&mut talk, n..n + 1, vec![text("seen")]).await;
        }
        world.expect_compaction();
        send(&mut talk, 5..6, vec![text("seen")]).await;
        assert_eq!(photos(&talk), (2, 4), "{ratio}");
        verdict(&mut talk, &[]);
    }

    let world = World::new(Wire::Anthropic).await;
    world.tune(|ctx| {
        ctx.token_ratio = TokenRatio::new(1.0);
        ctx.context_config = window(200_000, 40_000, 18_000);
    });
    let mut talk = world.agent("Heavy").await;
    send(&mut talk, 0..7, vec![text("seen")]).await;
    assert_eq!(photos(&talk), (7, 0), "no reply followed them yet");
    world.expect_compaction();
    send(&mut talk, 7..8, vec![search(), text("seen")]).await;
    assert_eq!(photos(&talk), (1, 7));
    talk.turn("next", vec![text("ok")]).await;
    verdict(&mut talk, &[]);
}

/// Removes the files of a directory where Saturn archives what it cuts.
pub(super) fn clean_up(dir: impl AsRef<Path>) {
    for file in std::fs::read_dir(dir).unwrap() {
        let path = file.unwrap().path();
        if path.is_file() {
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[tokio::test]
async fn s12_oversized_parts_are_cut_once_v17() {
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

        // No limit lets this one through, so it is cut before it is sent back.
        let mut talk = world.agent("Novelist").await;
        let book = write("book.txt", 20_000).unkept();
        let written = text("written").bare().usage(3.0);
        talk.turn("write a book", vec![book, written]).await;
        talk.turn("next", vec![text("ok").bare()]).await;
        clean_up(&world.state.config.uploads.dir);
        talk.turn("after a cleanup", vec![text("ok").bare()]).await;
        assert!(talk.last().body.to_string().contains("[File: context-"));
        let recut = cause("V17", Part::Messages, "chapter chapter");
        verdict(&mut talk, &[recut]);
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

/// A model with a smaller window must not cut what an old version left whole.
#[tokio::test]
async fn s19_a_smaller_window_in_between_cuts_nothing_v17() {
    let world = World::new(Wire::Anthropic).await;
    world.tune(|ctx| {
        if ctx.model.as_str() == Wire::DeepSeek.model() {
            ctx.context_config = window(100_000, 60_000, 10_000);
        }
    });
    let pool = &world.state.pool;
    let mut talk = world.agent("Traveller").await;
    say(pool, &talk.id, ChatRole::User, &"chapter ".repeat(5_000)).await;
    say(pool, &talk.id, ChatRole::Assistant, "read it").await;
    exec(pool, FROM_BEFORE, &[&talk.id]).await;
    for wire in [Wire::Anthropic, Wire::DeepSeek, Wire::Anthropic] {
        world.switch(wire);
        talk.turn("go on", vec![search(), text("done")]).await;
    }
    verdict(&mut talk, &[cause("V17", Part::Messages, "chapter")]);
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
        verdict(&mut talk, &[cause("V10", Part::Joined, "part-0.txt")]);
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
            clean_up(&world.state.config.uploads.dir);
            talk.turn("after a cleanup", vec![text("ok")]).await;
            verdict(&mut talk, &[cause("V29", Part::Messages, shows)]);
        }
    }
}

/// Leaves an agent as versions did that stored no prompt.
pub(super) const FROM_BEFORE: &str = "DELETE FROM agent_prefix WHERE agent_id = ?";

/// Old versions sent an embedded file as a receipt and an oversized part as an
/// excerpt, both with a new archive name in each process. The thinking that
/// followed is bound to that.
#[tokio::test]
async fn s21_thinking_after_an_adopted_row_is_not_rejected_v17_v29() {
    let user = |text: &str| json!({"role":"user", "content":text});
    let receipt = "[Historical text attachment: ";
    let excerpt = "[Bounded context excerpt; ";
    let essay = |words| "chapter ".repeat(words);
    let inline = "\n--- File: old.txt ---\nold notes\n--- End file ---";
    // Now as before, except that the short essays are sent whole.
    for (row, stood, now) in [
        (ChatMessage::user(inline), receipt, receipt),
        (ChatMessage::assistant(essay(20_000)), excerpt, excerpt),
        (ChatMessage::assistant(essay(4_000)), excerpt, &essay(4_000)),
        (ChatMessage::assistant(essay(1_300)), excerpt, &essay(1_300)),
    ] {
        let world = World::new(Wire::Anthropic).await;
        world.tune(|ctx| ctx.context_config = window(200_000, 136_000, 10_000));
        let pool = &world.state.pool;
        let mut talk = world.agent("Veteran").await;
        talk.turn("a question", vec![text("an answer")]).await;
        let mut old = talk.last().body.clone();
        old["thinking"]["block_binding"]["prefix_mismatch_behavior"] = json!("drop_block");
        let messages = old["messages"].as_array_mut().unwrap();
        messages.push(json!({"role":"assistant", "content":"an answer"}));
        messages.push(user("the old row follows"));
        let role = row.role.to_string().to_lowercase();
        messages.push(json!({"role":role, "content":format!("{stood}context-<random>.txt]")}));
        messages.push(user("and then?"));
        let (status, answer) = world.exchange(old, text("later")).await;
        assert_eq!(status, 200, "{answer}");
        let bound = world.reply().unwrap()["content"][0]["signature"].clone();
        world.recorded();

        // The first answer, with the thinking of the later one.
        let history = db::get_history_messages(pool, &talk.id).await.unwrap();
        let mut later = json!(history.last().unwrap());
        for part in later["content"].as_array_mut().unwrap() {
            if part["ThoughtSignature"].is_string() {
                part["ThoughtSignature"] = bound.clone();
            }
        }
        let paths = ["/uploads/old.txt".to_string()];
        let file = NewMessage {
            attachments: Some(&paths),
            ..NewMessage::new(&MessageSender::System, &talk.id, "look at this")
        };
        let file = db::create_message(pool, file).await.unwrap().id;
        db::mark_messages_processed(pool, std::slice::from_ref(&file))
            .await
            .unwrap();
        for (row, id, label) in [
            (ChatMessage::user("the old row follows"), None, "user"),
            (row, Some(file.as_str()), "self"),
            (ChatMessage::user("and then?"), None, "user"),
            (serde_json::from_value(later).unwrap(), None, "self"),
        ] {
            db::append_history_message(pool, &talk.id, &row, id, Some(label))
                .await
                .unwrap();
        }
        exec(pool, FROM_BEFORE, &[&talk.id]).await;

        world.allow_new_prompt();
        talk.turn("after the upgrade", vec![search(), text("ok")])
            .await;
        // More room for the input than any request had before.
        world.tune(|ctx| ctx.max_output_override = Some(8_000));
        talk.turn("next", vec![text("ok")]).await;
        let sent = talk.canon().text();
        assert!(sent.contains(now), "{sent:.2000}");
        assert!(!sent.contains(bound.as_str().unwrap()), "{stood}");
        verdict(&mut talk, &[]);
    }
}

/// How an embedded file is stored depends on the model of its agent alone,
/// whichever model or fork loads it first.
#[tokio::test]
async fn s21_another_model_does_not_change_an_embedded_file_v29() {
    let photo = b"\xff\xd8\xff a photo";
    let (sees, blind) = (Wire::Anthropic, Wire::DeepSeek);
    for (home, away) in [(sees, blind), (blind, sees)] {
        for forks in [None, Some("before"), Some("between")] {
            let world = World::new(home).await;
            let pool = &world.state.pool;
            let mut talk = world.agent("Veteran").await;
            let sql = "UPDATE agents SET model = ? WHERE id = ?";
            exec(pool, sql, &[home.model(), &talk.id]).await;
            let old = BASE64_STANDARD.encode(photo);
            let old = ContentPart::from_binary_base64("image/jpeg", old, Some("old.jpg".into()));
            let old = ChatMessage::user(MessageContent::from_parts(vec![old]));
            for (row, label) in [
                (old, "self"),
                (ChatMessage::assistant("seen"), "self"),
                (ChatMessage::system("Skill `old` attached."), "system"),
            ] {
                db::append_history_message(pool, &talk.id, &row, None, Some(label))
                    .await
                    .unwrap();
            }
            exec(pool, FROM_BEFORE, &[&talk.id]).await;

            let scout = async |talk: &Talk| {
                let target = agent_row(pool, &talk.id).await;
                let last = db::get_latest_history_rowid(pool, &talk.id).await;
                let id = fork(pool, "Scout", &target, last.unwrap()).await.id;
                let mut scout = talk.continued_by(&id);
                world.switch(away);
                scout.turn("scout", vec![search(), text("ok")]).await;
                verdict(&mut scout, &[]);
                world.switch(home);
            };
            if forks == Some("before") {
                scout(&talk).await;
            }
            talk.turn("after the upgrade", vec![search(), text("ok")])
                .await;
            if forks == Some("between") {
                scout(&talk).await;
            }
            for wire in [away, home] {
                world.switch(wire);
                talk.turn("go on", vec![search(), text("ok")]).await;
            }
            let sent: Vec<Seen> = talk
                .seen
                .iter()
                .filter(|it| it.wire == home)
                .cloned()
                .collect();
            if home == sees {
                carry(&sent, photo);
            } else {
                // The model can still open the file, or hand it to another.
                let text = sent[0].body.to_string();
                let (_, path) = text.split_once("[File: old.jpg (image/jpeg) at ").unwrap();
                let (path, _) = path.split_once(" — ").unwrap();
                assert_eq!(std::fs::read(path).unwrap(), photo);
            }
            verdict(&mut talk, &[]);
        }
    }
}
