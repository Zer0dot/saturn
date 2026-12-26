//! The kit itself, and thinking bound to the prefix it was produced under.

use super::kit::{
    blocks, call, calls, change, drifts, failure, quick_shells, raw, search, text, Canon, Part,
    Talk, Wire, World,
};
use super::replay::{attach, FROM_BEFORE, PNG};
use super::{cause, verdict};
use crate::common::{agent_row, exec, fork, say};
use crate::compaction_support::window;
use axum::http::StatusCode;
use genai::chat::{ChatMessage, ContentPart};
use saturn::context::calibration::TokenRatio;
use saturn::db;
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
    let said = |role: &str, text: &str| json!({"role":role, "content":[{"text":text}]});
    let one = json!([said("user", "hello"), said("user", "It moved.")]);
    let not_own = json!([
        said("system", "moved"),
        said("assistant", "moved"),
        said("tool", "moved"),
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
            Canon::of(Wire::DeepSeek, &request).messages.remove(0)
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

/// Versions that stored no prompt sent these rows in another form, and the
/// thinking that followed is bound to that.
#[tokio::test]
async fn an_upgraded_conversation_is_not_rejected() {
    const NOTICE: &str = "[runtime] The skill was renamed.";
    let user = |text: &str| json!({"role":"user", "content":text});
    let part = |text: &str| json!({"type":"text", "text":text});
    let noticed = [ChatMessage::system(NOTICE), ChatMessage::user("and then?")];
    let asked_twice = ["one", "two"].map(ChatMessage::user);
    let joined = json!({"role":"user", "content":[part("one"), part("two")]});
    // The rows between two answers, what stood for them, and whether the
    // provider refuses the second answer's thinking without that.
    for (rows, lifted, stood, refused, forks) in [
        (&noticed[..], true, user("and then?"), true, false),
        (&noticed, true, user("and then?"), true, true),
        (&asked_twice, false, joined, false, false),
        // After a compaction: the turn that asked to go on was never stored.
        (&[], false, user("[runtime] Continue."), true, false),
    ] {
        for upgraded in [true, false] {
            let case = format!("{rows:?} forks={forks} upgraded={upgraded}");
            let world = World::new(Wire::Anthropic).await;
            let pool = &world.state.pool;
            let mut talk = world.agent("Upgraded").await;
            talk.turn("a question", vec![text("an answer")]).await;
            let history = db::get_history_messages(pool, &talk.id).await.unwrap();
            let answered = history.last().unwrap();
            let signature = answered.content.parts().iter().find_map(|part| match part {
                ContentPart::ThoughtSignature(signature) => Some(signature.as_str()),
                _ => None,
            });
            let signature = signature.unwrap();

            let mut old = talk.last().body.clone();
            if lifted {
                old["system"].as_array_mut().unwrap().push(part(NOTICE));
            }
            let answer = json!({"role":"assistant", "content":[
                {"type":"thinking", "thinking":"private", "signature":signature},
                part("an answer"),
            ]});
            let messages = old["messages"].as_array_mut().unwrap();
            messages.extend([answer, stood.clone()]);
            // Rejected for its older thinking, as it was then.
            old["thinking"]["block_binding"]["prefix_mismatch_behavior"] = json!("drop_block");
            let (status, answer) = world.exchange(old, text("a later answer")).await;
            assert_eq!(status, StatusCode::OK, "{case}: {answer}");
            let bound = world.reply().unwrap()["content"][0]["signature"].clone();
            let bound = bound.as_str().unwrap();
            world.recorded();

            let later = serde_json::to_string(answered).unwrap();
            let later = later.replace(signature, bound);
            let later = later.replace("an answer", "a later answer");
            for row in rows {
                let text = row.content.first_text().unwrap();
                say(pool, &talk.id, row.role.clone(), text).await;
            }
            let later = serde_json::from_str(&later).unwrap();
            let row = db::append_history_message(pool, &talk.id, &later, None, Some("self"));
            row.await.unwrap();
            if upgraded {
                exec(pool, FROM_BEFORE, &[&talk.id]).await;
                world.allow_new_prompt();
            }
            if forks {
                let target = agent_row(pool, &talk.id).await;
                let last = db::get_latest_history_rowid(pool, &talk.id).await;
                let fork = fork(pool, "Upgraded", &target, last.unwrap()).await;
                talk = talk.continued_by(&fork.id);
            }

            talk.turn("after the upgrade", vec![search(), text("ok")])
                .await;
            talk.turn("next", vec![text("ok")]).await;
            let rejected = talk.seen.iter().filter(|seen| seen.rejected).count();
            assert_eq!(rejected, usize::from(refused && !upgraded), "{case}");
            assert_eq!(talk.canon().notices(NOTICE), usize::from(lifted), "{case}");
            if upgraded {
                verdict(&mut talk, &[]);
                let sent = talk.canon().text();
                assert!(!sent.contains(signature) && !sent.contains(bound), "{case}");
                assert!(sent.contains("a later answer"), "{case}");
            }
        }
    }
}

#[tokio::test]
async fn s23_a_mid_stream_fallback_comes_back_as_returned_v30() {
    let world = World::new(Wire::Anthropic).await;
    let mut talk = world.agent("Declined").await;
    let look = |id: &str| {
        json!({"type":"tool_use", "id":id, "name":"search_agents",
            "input":{}})
    };
    let answer = blocks(vec![
        json!({"type":"thinking", "thinking":"private"}),
        json!({"type":"redacted_thinking", "data":"declined"}),
        json!({"type":"text", "text":"It starts"}),
        look("call_declined"),
        json!({"type":"fallback", "from":{"model":"claude-opus-5-6"},
            "to":{"model":"claude-opus-4-8"}}),
        json!({"type":"thinking", "thinking":"private"}),
        json!({"type":"text", "text":" and ends."}),
        look("call_kept"),
    ]);
    talk.turn("tell me", vec![answer, text("ok")]).await;
    talk.turn("thanks", vec![text("ok")]).await;
    let sent = talk.canon().text();
    assert!(!sent.contains("call_declined"), "{sent}");
    assert_eq!(
        sent.matches("call_kept").count(),
        2,
        "a call and its result"
    );
    verdict(&mut talk, &[cause("V30", Part::Messages, "fallback")]);
}

/// genai copies a reply's signatures onto its first call.
#[tokio::test]
async fn s23_a_kept_call_does_not_bring_declined_thinking_back() {
    let world = World::new(Wire::Anthropic).await;
    let mut talk = world.agent("Declined").await;
    let answer = blocks(vec![
        json!({"type":"thinking", "thinking":"private"}),
        json!({"type":"text", "text":"It starts"}),
        json!({"type":"fallback", "from":{"model":"claude-opus-5-6"},
            "to":{"model":"claude-opus-4-8"}}),
        json!({"type":"tool_use", "id":"call_kept", "name":"search_agents", "input":{}}),
    ]);
    talk.turn("tell me", vec![answer, text("ok")]).await;
    world.restart();
    talk.turn("thanks", vec![text("ok")]).await;
    verdict(&mut talk, &[]);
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

#[tokio::test]
async fn s24_calls_that_a_gateway_gave_one_id_or_none_keep_their_results_v28() {
    let call = |index: usize, id: &str, query: &str| {
        let args = json!({ "query": query }).to_string();
        json!({"index":index, "id":id, "type":"function",
            "function":{"name":"search_agents", "arguments":args}})
    };
    for wire in [Wire::Chat, Wire::DeepSeek, Wire::Moonshot] {
        for id in ["same", ""] {
            let world = World::new(wire).await;
            let mut talk = world.agent("Gateway").await;
            world.agent("Colleague").await;
            let both = json!([call(0, id, "Colleague"), call(1, id, "nobody")]);
            let both = json!({"role":"assistant", "tool_calls":both, "reasoning_content":"why"});
            let both = json!({"choices":[{"index":0, "delta":both}]});
            let end = json!({"choices":[{"index":0, "delta":{}, "finish_reason":"tool_calls"}]});
            let both = raw(format!("data: {both}\n\ndata: {end}\n\ndata: [DONE]\n\n"));
            talk.turn("search twice", vec![both, text("ok")]).await;
            talk.turn("next", vec![text("ok")]).await;
            let sent = talk.canon().messages;
            let results = sent.iter().filter(|message| message["role"] == "tool");
            let results: Vec<_> = results.collect();
            assert_eq!(results.len(), 2, "{wire:?} {id:?}");
            assert_ne!(results[0]["tool_call_id"], results[1]["tool_call_id"]);
            assert_ne!(results[0]["content"], results[1]["content"]);
            verdict(&mut talk, &[]);
        }
    }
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

/// Recovery is for conversations that broke; ordinary use must not need it.
#[tokio::test]
async fn s38_an_ordinary_claude_conversation_never_gets_the_400() {
    let world = World::with(Wire::Anthropic, quick_shells).await;
    world.private_workspaces();
    world.tune(|ctx| {
        ctx.token_ratio = TokenRatio::new(1.0);
        ctx.context_config = window(200_000, 40_000, 2_000);
    });
    let mut talk = world.agent("Ordinary").await;
    for round in ["first", "second"] {
        let look = |query| ("search_agents", json!({ "query": query }));
        let both = calls(vec![look("left"), look("right")]);
        talk.turn("look around", vec![both, search(), text("both")])
            .await;
        attach(&talk, &[("chart.png", PNG)]).await;
        let (api, uri) = (world.api.clone(), format!("/api/v1/agents/{}", talk.id));
        let rename = async move {
            api.put(&uri, json!({ "title": round })).await.ok();
        };
        let replies = vec![search().after(rename), text("seen")];
        talk.resume(replies).await.unwrap();
        let serve = call("bash", json!({"command":"exec sleep 300"}));
        talk.turn("serve it", vec![serve, text("serving")]).await;
        world.restart();
        let replies = vec![failure(503), search(), text("found")];
        talk.turn("is it up?", replies).await;
        let essay = search().saying(&"xzy ! ".repeat(8_000));
        world.expect_compaction();
        talk.turn("write an essay", vec![essay, text("done")]).await;
        assert!(talk.last().body.to_string().contains("COMPACTED HISTORY"));
    }
    talk.turn("thanks", vec![search(), text("ok")]).await;
    verdict(&mut talk, &[]);
    for (index, request) in talk.seen.iter().enumerate() {
        let mode = &request.body["thinking"]["block_binding"]["prefix_mismatch_behavior"];
        assert_eq!(
            (request.rejected, mode),
            (false, &json!("error")),
            "#{index}"
        );
    }
}
