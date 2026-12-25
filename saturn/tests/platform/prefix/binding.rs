//! The kit itself, and thinking bound to the prefix it was produced under.

use super::kit::{blocks, change, drifts, raw, search, text, Canon, Part, Talk, Wire, World};
use super::{cause, verdict};
use crate::common::exec;
use crate::compaction_support::window;
use axum::http::StatusCode;
use saturn::context::calibration::TokenRatio;
use serde_json::{json, Value};

const DROPPED: &str = r#""type":"thinking_dropped""#;

fn request(messages: Value) -> Value {
    json!({"tools":[{"name":"look", "description":"Looks."}], "messages":messages,
        "system":"Be brief.",
        "thinking":{"block_binding":{"prefix_mismatch_behavior":"error"}}})
}

type Edit = fn(&mut Value);

/// Edits to a request, the part they show in, and whether thinking after them
/// becomes invalid. Turns may be split, and the oldest thinking left out.
const EDITS: [(&str, Part, bool, Edit); 7] = [
    ("tool text", Part::Tools, true, |body| {
        body["tools"][0]["description"] = json!("Stares.")
    }),
    ("system text", Part::System, true, |body| {
        body["system"] = json!("Be long.")
    }),
    ("old message", Part::Messages, true, |body| {
        body["messages"][0]["content"] = json!("One")
    }),
    ("inserted row", Part::Messages, true, |body| {
        let row = json!({"role":"user", "content":"psst"});
        body["messages"].as_array_mut().unwrap().insert(1, row);
    }),
    (
        "thinking left out between others",
        Part::Messages,
        true,
        |body| {
            body["messages"][3]["content"]
                .as_array_mut()
                .unwrap()
                .remove(0);
        },
    ),
    ("oldest thinking left out", Part::Messages, false, |body| {
        body["messages"][1]["content"]
            .as_array_mut()
            .unwrap()
            .remove(0);
    }),
    ("split turn", Part::Messages, false, |body| {
        let messages = body["messages"].as_array_mut().unwrap();
        let text = messages[1]["content"].as_array_mut().unwrap().pop();
        messages.insert(2, json!({"role":"assistant", "content":[text]}));
    }),
];

#[tokio::test]
async fn an_append_only_conversation_passes_and_every_edit_is_caught() {
    let world = World::new(Wire::Anthropic).await;
    let marked = |text: &str| {
        json!({"role":"user", "content":[{"type":"text", "text":text,
            "cache_control":{"type":"ephemeral"}}]})
    };
    // Only the newest message carries the cache marker; the rest are strings.
    let mut turns: Vec<Value> = Vec::new();
    for question in ["one", "two", "three", "four"] {
        if let Some(asked) = turns.last_mut() {
            asked["content"] = asked["content"][0]["text"].clone();
            turns.push(world.reply().unwrap());
        }
        turns.push(marked(question));
        let (status, answer) = world.exchange(request(json!(turns)), text("fine")).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }
    let honest = world.recorded();
    assert_eq!(honest.len(), 4);
    assert!(drifts(&honest).is_empty(), "{:?}", drifts(&honest));

    for (edit, part, invalid, change) in EDITS {
        let mut body = request(json!(turns));
        let (status, _) = world.exchange(body.clone(), text("fine").unkept()).await;
        assert_eq!(status, StatusCode::OK, "{edit}");
        change(&mut body);
        let (status, answer) = world.exchange(body.clone(), text("fine").unkept()).await;
        assert_eq!(
            status == StatusCode::BAD_REQUEST,
            invalid,
            "{edit}: {answer}"
        );
        if invalid {
            assert!(
                answer.contains("bound to a different conversation"),
                "{answer}"
            );
            body["thinking"]["block_binding"]["prefix_mismatch_behavior"] = json!("drop_block");
            let (_, answer) = world.exchange(body, text("fine").unkept()).await;
            assert!(answer.contains(DROPPED), "{edit}: {answer}");
        }
        let found = drifts(&world.recorded());
        assert_eq!(found[0].part, part, "{edit}: {}", found[0]);
    }
}

#[test]
fn a_notice_is_a_user_message_of_its_own() {
    let told = |wire, body| Canon::of(wire, &body).notices("moved");
    let one = json!([{"role":"user", "content":"hello"}, {"role":"user", "content":"It moved."}]);
    let not_own = json!([
        {"role":"system", "content":"moved"},
        {"role":"assistant", "content":"moved"},
        {"role":"tool", "content":"moved"},
        {"role":"user", "content":[{"type":"tool_result", "content":"moved"}]},
        {"role":"user", "content":[{"type":"text", "text":"moved"}, {"type":"text", "text":"hi"}]},
    ]);
    for (wire, field) in [
        (Wire::Anthropic, "messages"),
        (Wire::Chat, "messages"),
        (Wire::Responses, "input"),
    ] {
        assert_eq!(told(wire, json!({ field: one })), 1, "{wire:?}");
        assert_eq!(told(wire, json!({ field: not_own })), 0, "{wire:?}");
    }
    let turns = json!([
        {"role":"user", "parts":[{"text":"It moved."}]},
        {"role":"user", "parts":[{"functionResponse":{"response":"moved"}}]},
        {"role":"model", "parts":[{"text":"moved"}]},
    ]);
    assert_eq!(told(Wire::Gemini, json!({ "contents": turns })), 1);
}

#[test]
fn a_change_beside_the_text_is_neither_a_join_nor_a_merge() {
    let part = |sent: Value, now: Value| {
        let row = |row| {
            let request = json!({ "messages": [row] });
            Canon::of(Wire::Chat, &request).messages.remove(0)
        };
        change(&row(sent), &row(now))
    };
    let reply = |text: &str, why: &str, args: &str| {
        let call = json!({"id":"call_0", "function":{"name":"look", "arguments":args}});
        json!({"role":"assistant", "content":text, "reasoning_content":why, "tool_calls":[call]})
    };
    let result = |id: &str| json!({"role":"tool", "content":"found", "tool_call_id":id});
    for (sent, now) in [
        (reply("", "why", "{}"), reply("", "why", "[]")),
        (reply("", "why", "{}"), reply("", "how", "{}")),
        (reply("a", "why", "{}"), reply("a\n\nb", "why", "[]")),
        (result("call_0"), result("call_1")),
    ] {
        assert_eq!(part(sent, now.clone()), Part::Messages, "{now}");
    }
    let user = |content: Value| json!({"role":"user", "content":content});
    let two = user(json!([{"type":"text", "text":"one"}, {"type":"text", "text":"two"}]));
    let joined = user(json!("one\n\ntwo"));
    assert_eq!(part(two.clone(), joined), Part::Joined);
    let merged = user(json!("one\n\ntwo\n\nthree"));
    assert_eq!(part(two, merged), Part::Merged);
}

#[tokio::test]
async fn a_broken_prefix_is_rejected_once_and_recovered() {
    let world = World::new(Wire::Anthropic).await;
    let mut talk = world.agent("Tampered").await;
    talk.turn("alpha question", vec![search(), text("ok")])
        .await;
    let sql = "UPDATE agent_history SET message_json = \
               replace(message_json, 'alpha', 'omega') WHERE agent_id = ?";
    exec(&world.state.pool, sql, &[&talk.id]).await;
    talk.turn("next", vec![search(), text("ok")]).await;
    talk.turn("last", vec![text("ok")]).await;
    let rejected: Vec<bool> = talk.seen.iter().map(|seen| seen.rejected).collect();
    assert_eq!(rejected, [false, false, true, false, false, false]);
    let parts: Vec<Part> = talk.drifts().iter().map(|drift| drift.part).collect();
    assert_eq!(parts, [Part::Messages, Part::Thinking]);
}

#[tokio::test]
async fn s23_a_mid_stream_fallback_comes_back_as_returned_v30() {
    let world = World::new(Wire::Anthropic).await;
    let mut talk = world.agent("Declined").await;
    let answer = blocks(vec![
        json!({"type":"thinking", "thinking":"private"}),
        json!({"type":"text", "text":"It starts"}),
        json!({"type":"fallback", "from":{"model":"claude-opus-5-6"},
            "to":{"model":"claude-opus-4-8"}}),
        json!({"type":"text", "text":" and ends."}),
    ]);
    talk.turn("tell me", vec![answer]).await;
    talk.turn("thanks", vec![text("ok")]).await;
    verdict(&mut talk, &[cause("V30", Part::Messages, "fallback")]);
}

#[tokio::test]
async fn s24_tool_call_ids_replay_as_sent_v28() {
    let world = World::new(Wire::Anthropic).await;
    let mut talk = world.agent("Gateway").await;
    // Gateways that translate other models hand out ids Anthropic refuses.
    let id = "functions.search_agents:0";
    let search = json!({"type":"tool_use", "id":id, "name":"search_agents", "input":{}});
    let search = blocks(vec![search]).unkept();
    talk.turn("search", vec![search, text("ok")]).await;
    talk.turn("next", vec![text("ok")]).await;
    verdict(&mut talk, &[cause("V28", Part::Messages, id)]);

    let world = World::new(Wire::Gemini).await;
    let mut talk = world.agent("Parallel").await;
    let chunk = |query: &str| {
        let search = json!({"name":"search_agents", "args":{"query":query}});
        let content = json!({"role":"model", "parts":[{"functionCall":search}]});
        format!("data: {}\n\n", json!({"candidates":[{"content":content}]}))
    };
    let both = raw(chunk("Parallel") + &chunk("nobody"));
    talk.turn("search twice", vec![both, text("ok")]).await;
    talk.turn("next", vec![text("ok")]).await;
    verdict(
        &mut talk,
        &[cause("V28-gemini", Part::Messages, "no recorded result")],
    );
}

/// A compaction changes the prefix that the thinking in its tail is bound to.
#[tokio::test]
async fn s25_a_compaction_keeps_turns_without_their_thinking() {
    let world = World::new(Wire::Anthropic).await;
    let mut talk = world.agent("Thinker").await;
    let essay = "xzy ! ".repeat(8_000);
    for (question, answer) in [
        ("an essay", essay.as_str()),
        ("a question", "a kept answer"),
        ("another", "fine"),
    ] {
        talk.turn(question, vec![text(answer)]).await;
    }
    let thoughts = |talk: &Talk| {
        let sent = talk.canon().text();
        assert!(sent.contains("a kept answer"), "the answer is gone");
        sent.matches(r#""type":"thinking""#).count()
    };
    assert_eq!(thoughts(&talk), 2);
    world.tune(|ctx| {
        ctx.token_ratio = TokenRatio::new(1.0);
        ctx.context_config = window(200_000, 40_000, 2_000);
    });
    world.expect_compaction();
    talk.turn("go on", vec![text("ok")]).await;
    assert_eq!(thoughts(&talk), 0, "thinking bound to the old prefix");
    talk.turn("and on", vec![search(), text("ok")]).await;
    verdict(&mut talk, &[]);
}
