//! The output items of OpenAI's Responses API go back as they came.

use super::kit::{blocks, call, failure, refusal, search, text, Canon, Reply, Talk, Wire, World};
use super::{verdict, ALL_WIRES};
use crate::common::{agent_row, create_test_message, fork, scalar};
use crate::compaction_support::window;
use saturn::context::calibration::TokenRatio;
use saturn::db;
use serde_json::{json, Value};
use std::sync::Arc;

/// Arguments no serializer writes this way, with a number that is easy to
/// round.
pub(super) const LEFT: &str = r#"{"query" : "left",  "score":51.248178375505404}"#;
pub(super) const RIGHT: &str = r#"{ "limit":1.10, "query":"r\u0069ght" }"#;

pub(super) fn thought() -> Value {
    json!({"type":"reasoning", "summary":[]})
}

fn message(id: &str, part: Value) -> Value {
    json!({"type":"message", "id":id, "role":"assistant", "status":"completed", "content":[part]})
}

pub(super) fn said(id: &str, text: &str) -> Value {
    message(
        id,
        json!({"type":"output_text", "text":text, "annotations":[]}),
    )
}

pub(super) fn look(id: &str, arguments: &str) -> Value {
    json!({"type":"function_call", "id":id, "call_id":format!("call_{id}"),
        "name":"search_agents", "arguments":arguments, "status":"completed"})
}

/// The ids of the newest request's items, in order.
fn ids(talk: &Talk) -> Vec<String> {
    let sent = talk.canon();
    let ids = sent.messages.iter().filter_map(|item| item["id"].as_str());
    ids.filter(|id| !id.starts_with("rs-"))
        .map(str::to_string)
        .collect()
}

/// What the newest request says each call returned.
fn result(talk: &Talk, id: &str) -> String {
    let sent = talk.canon();
    let call_id = format!("call_{id}");
    let mut outputs = sent
        .messages
        .iter()
        .filter(|item| item["type"] == "function_call_output" && item["call_id"] == *call_id);
    let output = outputs.next().expect("no result")["output"].to_string();
    assert!(outputs.next().is_none(), "{id} has two results");
    output
}

#[tokio::test]
async fn o23_each_item_goes_back_once_in_order_and_unchanged() {
    keep_items(Wire::Responses, "gpt-5.6").await;
}

/// Codex may serve this name, so its summaries are streamed.
#[tokio::test]
async fn o23_a_namespaced_model_keeps_its_items_too() {
    keep_items(Wire::Responses, "openai_resp::gpt-5.6").await;
}

#[tokio::test]
async fn o24_codex_gets_its_items_back_the_same_way() {
    keep_items(Wire::Codex, Wire::Codex.model()).await;
}

async fn keep_items(wire: Wire, model: &'static str) {
    let world = World::new(wire).await;
    world.tune(move |ctx| ctx.model = Arc::new(model.into()));
    let pool = &world.state.pool;
    let mut talk = world.agent("Worker").await;
    let essay = "xzy ! ".repeat(8_000);
    talk.turn("an essay", vec![blocks(vec![said("essay", &essay)])])
        .await;
    let mut note = said("note", "Looking twice.");
    note["phase"] = json!("commentary");
    let calls = [look("left", LEFT), look("right", RIGHT)];
    let mut round = vec![thought(), note, thought()];
    round.extend(calls.clone());
    let answer = blocks(vec![thought(), said("answer", "Found both.")]);
    talk.turn("look", vec![blocks(round), answer]).await;
    for question in ["next", "and next"] {
        world.restart();
        talk.turn(question, vec![blocks(vec![said(question, "ok")])])
            .await;
    }
    let order = ["essay", "note", "left", "right", "answer", "next"];
    assert_eq!(ids(&talk), order);
    for call in &calls {
        assert!(talk.canon().messages.contains(call), "{call}");
    }
    verdict(&mut talk, &[]);

    let target = agent_row(pool, &talk.id).await;
    let last = db::get_latest_history_rowid(pool, &talk.id).await;
    let id = fork(pool, "Worker", &target, last.unwrap()).await.id;
    let mut forked = talk.continued_by(&id);
    forked.turn("start", vec![search(), text("started")]).await;
    assert_eq!(ids(&forked)[..order.len()], order);
    verdict(&mut forked, &[]);

    world.tune(|ctx| {
        ctx.token_ratio = TokenRatio::new(1.0);
        ctx.context_config = window(200_000, 40_000, 2_000);
    });
    world.expect_compaction();
    talk.turn("go on", vec![search(), text("ok")]).await;
    talk.turn("and on", vec![text("ok")]).await;
    let kept = ids(&talk);
    assert!(!kept.contains(&"essay".to_string()), "{kept:?}");
    for id in order {
        assert!(kept.iter().filter(|kept| *kept == id).count() < 2, "{id}");
    }
    verdict(&mut talk, &[]);

    // The fork and the compaction stay in the session of the parent.
    let session = (wire == Wire::Codex).then(|| talk.id.clone());
    let sessions = world.sessions();
    assert!(sessions.iter().all(|it| *it == session), "{sessions:?}");
}

/// Parsing can move the last digit of a number, but only before it is first
/// sent.
#[tokio::test]
async fn o23_a_reload_leaves_the_numbers_in_a_call_as_they_were_sent() {
    for wire in ALL_WIRES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Exact").await;
        let args = json!({"query":"left", "score":51.248178375505404});
        let look = call("search_agents", args).unkept();
        talk.turn("look", vec![look, search(), text("ok")]).await;
        assert!(talk.canon().text().contains("51.248178375505"));
        world.restart();
        talk.turn("next", vec![text("ok")]).await;
        verdict(&mut talk, &[]);
    }
}

#[tokio::test]
async fn o25_items_are_whole_whichever_event_leaves_something_out() {
    let edits: [fn(&mut Vec<Value>); 3] = [
        |events| events.last_mut().unwrap()["response"]["output"] = json!([]),
        // Only the end of the answer names the second call.
        |events| events.retain(|event| event["output_index"] != 3),
        |events| {
            for event in events {
                event.as_object_mut().unwrap().remove("output_index");
            }
        },
    ];
    for (case, edit) in edits.into_iter().enumerate() {
        let world = World::new(Wire::Responses).await;
        let mut talk = world.agent("Gateway").await;
        let round = vec![
            thought(),
            said("note", "Looking twice."),
            look("left", LEFT),
            look("right", RIGHT),
        ];
        let replies = vec![blocks(round).streamed(edit), text("done")];
        talk.turn("look", replies).await;
        for id in ["left", "right"] {
            assert!(result(&talk, id).contains("agents"), "case {case}: {id}");
        }
        talk.turn("next", vec![text("ok")]).await;
        verdict(&mut talk, &[]);
    }
}

/// Ends the stream of `reply` as cut short for `reason`.
fn cut(reply: Reply, reason: &'static str) -> Reply {
    reply.streamed(move |events| {
        let end = events.last_mut().unwrap();
        end["type"] = json!("response.incomplete");
        end["response"]["status"] = json!("incomplete");
        end["response"]["incomplete_details"] = json!({ "reason": reason });
    })
}

#[tokio::test]
async fn o26_a_refusal_or_a_cut_text_goes_back_as_it_came() {
    let refusal = || {
        message(
            "no",
            json!({"type":"refusal", "refusal":"I can't help with that."}),
        )
    };
    let mut half = said("half", "It starts");
    half["status"] = json!("incomplete");
    let half = || blocks(vec![thought(), half.clone()]);
    for (case, replies) in [
        vec![blocks(vec![refusal()])],
        vec![blocks(vec![thought(), refusal()])],
        vec![cut(half(), "content_filter")],
        vec![cut(half(), "max_output_tokens"), text("and ends")],
    ]
    .into_iter()
    .enumerate()
    {
        let world = World::new(Wire::Responses).await;
        let mut talk = world.agent("Cut").await;
        talk.turn("tell me", replies).await;
        talk.turn("next", vec![text("ok")]).await;
        assert!(!ids(&talk).is_empty(), "case {case}");
        verdict(&mut talk, &[]);
    }
}

#[tokio::test]
async fn o26_an_unfinished_call_never_runs() {
    let whole = r#"{"query":"left"}"#;
    // Each cut call, and whether its item ends before the answer does.
    for reason in ["content_filter", "max_output_tokens"] {
        for (arguments, ends) in [(r#"{"query":"le"#, false), (whole, false), (whole, true)] {
            let case = format!("{reason} {arguments} ends={ends}");
            let world = World::new(Wire::Responses).await;
            let mut talk = world.agent("Cut").await;
            let mut half = look("half", arguments);
            half["status"] = json!("incomplete");
            let half = blocks(vec![thought(), half])
                .unkept()
                .streamed(move |events| {
                    let end = events.last_mut().unwrap();
                    end["type"] = json!("response.incomplete");
                    end["response"] = json!({"id":"fixture", "status":"incomplete",
                    "model":"gpt-5.6", "incomplete_details":{"reason":reason}, "output":[]});
                    if !ends {
                        events.remove(events.len() - 2);
                    }
                });
            talk.turn("look", vec![half, text("ok")]).await;
            let result = result(&talk, "half");
            assert!(
                result.contains("arguments were cut off"),
                "{case}: {result}"
            );
            let sent = talk.canon();
            let call = sent.messages.iter().find(|item| item["id"] == "half");
            assert_eq!(call.unwrap()["arguments"], "{}", "{case}");
            talk.turn("next", vec![text("ok")]).await;
            verdict(&mut talk, &[]);
        }
    }

    // Without its last event an answer is not one: the request is sent again.
    let world = World::new(Wire::Responses).await;
    let mut talk = world.agent("Lost").await;
    let lost = blocks(vec![thought(), look("lost", LEFT)]).unkept();
    let lost = lost.streamed(|events| {
        events.pop();
    });
    talk.turn("look", vec![lost, text("ok")]).await;
    assert_eq!(talk.seen.len(), 2);
    assert_eq!(talk.seen[0].body, talk.seen[1].body);
    talk.turn("next", vec![text("ok")]).await;
    assert!(!talk.canon().text().contains("call_lost"));
    verdict(&mut talk, &[]);
}

#[tokio::test]
async fn o27_a_priority_message_inside_a_call_leaves_no_half_of_it() {
    let world = World::new(Wire::Responses).await;
    let mut talk = world.agent("Interrupted").await;
    let note = "Looking. ".repeat(9);
    let round = vec![thought(), said("note", &note), look("half", LEFT)];
    let half = blocks(round).unkept().midway(talk.barge_in_after(&note));
    let half = half.streamed(|events| events.truncate(events.len() - 2));
    talk.turn("look", vec![half]).await;
    talk.answer_barge_in(text("on it")).await;
    let sent = talk.canon().text();
    assert!(sent.contains(&note), "{sent}");
    assert!(!sent.contains("call_half"), "{sent}");
    talk.turn("next", vec![search(), text("ok")]).await;
    verdict(&mut talk, &[]);
}

#[tokio::test]
async fn o26_an_answer_without_any_text_leaves_no_message() {
    let world = World::new(Wire::Responses).await;
    let mut talk = world.agent("Silent").await;
    let empty = blocks(vec![said("empty", "")]).unkept();
    talk.turn("say nothing", vec![empty]).await;
    let sql = "SELECT COUNT(*) FROM agent_history WHERE agent_id = ? \
               AND json_extract(message_json, '$.role') = 'Assistant'";
    let answers: i64 = scalar(&world.state.pool, sql, &[&talk.id]).await;
    assert_eq!(answers, 0);
    talk.turn("next", vec![text("ok")]).await;
    assert_eq!(ids(&talk), Vec::<String>::new());
    verdict(&mut talk, &[]);
}

/// The ids of the reasoning in the newest request.
fn thoughts(talk: &Talk) -> Vec<String> {
    let sent = talk.canon();
    let thoughts = sent
        .messages
        .iter()
        .filter(|row| row["type"] == "reasoning");
    thoughts
        .map(|row| row["id"].as_str().expect("an id").to_string())
        .collect()
}

#[tokio::test]
async fn o32_refused_reasoning_costs_one_resend_and_never_goes_back() {
    let unreadable = |_: &str| {
        let message = "The encrypted content could not be verified.";
        refusal(
            400,
            json!({"code":"invalid_encrypted_content", "message":message}),
        )
    };
    let missing = |id: &str| {
        let message = format!("Item with id '{id}' not found.");
        refusal(
            404,
            json!({"type":"invalid_request_error", "message":message}),
        )
    };
    for refuse in [&unreadable as &dyn Fn(&str) -> Reply, &missing] {
        let world = World::new(Wire::Responses).await;
        let mut talk = world.agent("Refused").await;
        talk.turn("one", vec![search(), text("1")]).await;
        talk.turn("two", vec![search(), text("2")]).await;
        let old = thoughts(&talk);
        assert_eq!(old.len(), 3);
        talk.turn("three", vec![refuse(&old[1]), search(), text("3")])
            .await;
        assert_eq!(talk.seen.len(), 4 + 3, "one resend");
        let new = thoughts(&talk);
        assert_eq!(new.len(), 1);
        assert!(!old.contains(&new[0]));
        world.restart();
        talk.turn("four", vec![search(), text("4")]).await;
        let new = thoughts(&talk);
        assert_eq!(new.len(), 3);
        assert!(new.iter().all(|id| !old.contains(id)));
        verdict(&mut talk, &[]);

        // What the reasoning did not cause, a resend cannot mend.
        create_test_message(&world.state.pool, &talk.id, "five").await;
        let refused = talk.resume(vec![refuse(&new[0]), refuse(&new[0])]).await;
        refused.unwrap_err();
        assert!(thoughts(&talk).is_empty());
    }
}

/// The API may forget an item that has no reasoning before it.
#[tokio::test]
async fn o32_a_refused_id_goes_alone_and_never_goes_back() {
    let gone = |id: &str| {
        let message = format!("Item with id '{id}' not found.");
        refusal(
            404,
            json!({"type":"invalid_request_error", "message":message}),
        )
    };
    for reasons in [false, true] {
        let world = World::new(Wire::Responses).await;
        let mut talk = world.agent("Forgotten").await;
        if reasons {
            talk.turn("think", vec![search(), text("thought")]).await;
        }
        let bare = vec![look("call", LEFT), said("note", "Looking.")];
        let answer = blocks(vec![said("answer", "Found it.")]);
        talk.turn("look", vec![blocks(bare), answer]).await;
        talk.turn("again", vec![text("ok").bare()]).await;
        let kept = thoughts(&talk);
        assert_eq!(kept.len(), if reasons { 2 } else { 0 });
        verdict(&mut talk, &[]);

        let at = talk.seen.len();
        let replies = vec![gone("answer"), search().bare(), text("ok").bare()];
        talk.turn("next", replies).await;
        assert_eq!(talk.seen.len(), at + 3, "one resend");
        let [mut expected, resent] =
            [at, at + 1].map(|at| Canon::of(Wire::Responses, &talk.seen[at].body));
        let mut reasoned = false;
        for item in &mut expected.messages {
            let answers = item["type"] == "function_call" || item["role"] == "assistant";
            reasoned = item["type"] == "reasoning" || (reasoned && answers);
            if let Some(item) = item.as_object_mut().filter(|_| !reasoned) {
                item.shift_remove("id");
            }
        }
        assert_eq!(resent, expected, "reasons={reasons}");
        assert_eq!(thoughts(&talk), kept, "reasons={reasons}");
        talk.judged = at + 2;
        world.restart();
        talk.turn("and on", vec![search(), text("ok")]).await;
        verdict(&mut talk, &[]);
    }
}

#[tokio::test]
async fn o33_a_reported_removal_changes_no_later_request() {
    for reason in [
        "turn_boundary",
        "model_mismatch",
        "prefix_mismatch",
        "organization_mismatch",
        "end_user_mismatch",
    ] {
        let world = World::new(Wire::Responses).await;
        let mut talk = world.agent("Reported").await;
        talk.turn("one", vec![search(), text("1")]).await;
        let old = thoughts(&talk);
        let removed = json!([{"type":"reasoning", "id":old[0], "action":"removed",
            "reason":reason}]);
        let report = |reply: Reply| {
            let removed = removed.clone();
            reply.streamed(move |events| {
                let end = events.last_mut().unwrap();
                end["response"]["input_transformations"] = removed.clone();
            })
        };
        talk.turn("two", vec![report(search()), report(text("2"))])
            .await;
        world.restart();
        talk.turn("three", vec![report(text("3"))]).await;
        assert_eq!(thoughts(&talk)[0], old[0], "{reason}");
        assert_eq!(talk.seen.len(), 5, "{reason}");
        verdict(&mut talk, &[]);
        let excluded = "SELECT COUNT(*) FROM thinking_exclusions WHERE agent_id = ?";
        let excluded: i64 = scalar(&world.state.pool, excluded, &[&talk.id]).await;
        assert_eq!(excluded, 0, "{reason}");
    }
}

type Trip = (fn(&World), fn(&World));

#[tokio::test]
async fn o28_reasoning_goes_only_to_who_issued_it() {
    let trips: [Trip; 3] = [
        (
            |world| world.switch(Wire::Responses),
            |world| world.switch(Wire::Codex),
        ),
        (
            |world| world.sign_in("acct-2", "token-2"),
            |world| world.sign_in("acct-1", "token-3"),
        ),
        (
            |world| world.move_to(Some("https://elsewhere.test/v1/".into())),
            |world| world.move_to(None),
        ),
    ];
    for (case, (leave, come_back)) in trips.into_iter().enumerate() {
        let world = World::new(Wire::Codex).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Traveller").await;
        talk.turn("one", vec![search(), text("1")]).await;
        talk.turn("two", vec![search(), text("2")]).await;
        let home = thoughts(&talk);
        let target = agent_row(pool, &talk.id).await;
        let last = db::get_latest_history_rowid(pool, &talk.id).await;
        let id = fork(pool, "Fork", &target, last.unwrap()).await.id;
        verdict(&mut talk, &[]);

        let forked = talk.continued_by(&id);
        for mut talk in [talk, forked] {
            leave(&world);
            talk.turn("three", vec![search(), text("3")]).await;
            let away = thoughts(&talk);
            assert_eq!(away.len(), 1, "case {case}");
            assert!(!home.contains(&away[0]), "case {case}");
            world.restart();
            come_back(&world);
            talk.turn("four", vec![search(), text("4")]).await;
            let back = thoughts(&talk);
            assert!(back.starts_with(&home), "case {case}: {back:?}");
            assert_eq!(back.len(), home.len() + 2, "case {case}");
            assert!(!back.contains(&away[0]), "case {case}");
            leave(&world);
            talk.turn("five", vec![text("5")]).await;
            assert_eq!(thoughts(&talk).len(), 2, "case {case}");
            assert_eq!(thoughts(&talk)[0], away[0], "case {case}");
            come_back(&world);
            talk.turn("six", vec![text("6")]).await;
            assert!(thoughts(&talk).starts_with(&back), "case {case}");
            verdict(&mut talk, &[]);
        }
    }
}

#[tokio::test]
async fn o29_a_new_token_changes_no_byte_of_the_conversation() {
    let world = World::new(Wire::Codex).await;
    let mut talk = world.agent("Refreshed").await;
    let renew = |token: &'static str| {
        let world = world.clone();
        async move { world.route(Wire::Codex, |entry| entry.resolved_key = Some(token.into())) }
    };
    talk.turn("one", vec![search().after(renew("token-2")), text("1")])
        .await;
    let refused = failure(401).after(renew("token-3"));
    talk.turn("two", vec![search(), refused, search(), text("2")])
        .await;
    assert_eq!(talk.seen[3].body, talk.seen[4].body);
    world.restart();
    renew("token-4").await;
    talk.turn("three", vec![text("3")]).await;
    assert_eq!(thoughts(&talk).len(), 5);
    verdict(&mut talk, &[]);
}

#[tokio::test]
async fn o30_a_new_effort_changes_neither_prompt_nor_messages() {
    for (wire, model) in [
        (Wire::Responses, "gpt-6.2-sol"),
        (Wire::Codex, Wire::Codex.model()),
        (Wire::Anthropic, Wire::Anthropic.model()),
    ] {
        let world = World::new(wire).await;
        world.tune(move |ctx| ctx.model = Arc::new(model.into()));
        let mut talk = world.agent("Thinker").await;
        for effort in ["high", "low", "medium"] {
            world.tune(move |ctx| ctx.reasoning_effort = Arc::new(effort.into()));
            talk.turn(effort, vec![search(), text("ok")]).await;
            // Not judged: on GPT-6+ a new request-level effort is itself a drift.
            let sent = talk.last().body.to_string();
            let named = format!(r#""effort":"{effort}""#);
            assert!(sent.contains(&named), "{wire:?}");
        }
        verdict(&mut talk, &[]);
    }
}

#[tokio::test]
async fn o34_a_refused_summary_leaves_the_input_as_it_was() {
    for wire in [Wire::Responses, Wire::Codex] {
        let world = World::new(wire).await;
        // Refusals are remembered per key, for the whole process.
        let key = format!("unverified-{wire:?}");
        world.route(wire, |entry| entry.resolved_key = Some(key));
        let mut talk = world.agent("Unverified").await;
        talk.turn("one", vec![search(), text("1")]).await;
        let refused = refusal(
            400,
            json!({"code":"unsupported_value", "param":"reasoning.summary",
                "message":"Your organization must be verified."}),
        );
        talk.turn("two", vec![refused, search(), text("2")]).await;
        let [asked, resent] = [2, 3].map(|at| &talk.seen[at].body);
        assert_eq!(asked["reasoning"]["summary"], "detailed", "{wire:?}");
        assert!(resent["reasoning"].get("summary").is_none(), "{wire:?}");
        for part in ["input", "tools"] {
            let [asked, resent] = [asked, resent].map(|body| body[part].to_string());
            assert_eq!(asked, resent, "{wire:?} {part}");
        }
        assert_eq!(thoughts(&talk).len(), 3, "{wire:?}");
        verdict(&mut talk, &[]);
    }
}
