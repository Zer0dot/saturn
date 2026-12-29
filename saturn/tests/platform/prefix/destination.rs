//! Private reasoning belongs to the destination that issued it: moving to
//! another one changes the prefix once, and moving back restores it.

use super::kit::{failure, search, text, Canon, Talk, Wire, World};
use super::replay::FROM_BEFORE;
use super::{verdict, ALL_WIRES};
use crate::common::{agent_row, create_test_message, exec, fork, say};
use crate::compaction_support::window;
use genai::chat::ChatRole;
use saturn::context::calibration::TokenRatio;
use saturn::db;
use serde_json::{json, Value};

/// Whether `messages` hold any private part the mock provider sent.
fn private(messages: &[Value]) -> bool {
    let sent = json!(messages).to_string();
    sent.contains("\"private\"") || sent.contains("\"encrypted_content\"")
}

/// A conversation with private reasoning in both of its turns.
async fn thinker(wire: Wire) -> Talk {
    let mut talk = World::new(wire).await.agent("Thinker").await;
    talk.turn("one", vec![search(), text("1")]).await;
    talk.turn("two", vec![search(), text("2")]).await;
    verdict(&mut talk, &[]);
    let uri = format!("/api/v1/agents/{}/history", talk.id);
    let shown = talk.world.api.get(&uri).await.ok().to_string();
    assert!(shown.contains("search_agents"), "{shown}");
    for hidden in ["ThoughtSignature", "thought_signatures", "Custom"] {
        assert!(!shown.contains(hidden), "{wire:?} {shown}");
    }
    talk
}

/// The requests that changed what an earlier one had sent.
fn changed(talk: &Talk) -> Vec<usize> {
    talk.drifts().iter().map(|drift| drift.at.0).collect()
}

fn endpoint(talk: &Talk, wire: Wire, url: Option<String>) -> Option<String> {
    let mut overrides = talk.world.state.models_overrides.write().unwrap();
    let entry = overrides.entry(wire.model().into());
    std::mem::replace(&mut entry.or_default().endpoint, url)
}

#[tokio::test]
async fn a_move_changes_the_prefix_once_and_moving_back_restores_it() {
    for wire in ALL_WIRES {
        let mut talk = thinker(wire).await;
        let home = talk.canon();
        assert_eq!(private(&home.messages), wire != Wire::Chat, "{wire:?}");

        let own = endpoint(&talk, wire, Some("https://elsewhere.test/v1/".into()));
        let away = talk.seen.len();
        talk.turn("three", vec![search(), text("3")]).await;
        let first = Canon::of(wire, &talk.seen[away].body);
        assert!(!private(&first.messages), "{wire:?} {:?}", first.messages);
        assert_eq!(first.system, home.system);
        talk.world.restart();
        talk.turn("four", vec![text("4")]).await;

        endpoint(&talk, wire, own);
        let back = talk.seen.len();
        talk.turn("five", vec![search(), text("5")]).await;
        let again = Canon::of(wire, &talk.seen[back].body);
        assert!(again.text().starts_with(&home.text()), "{wire:?}");
        talk.turn("six", vec![text("6")]).await;

        let moves = if wire == Wire::Chat {
            vec![]
        } else {
            vec![away, back]
        };
        assert_eq!(changed(&talk), moves, "{wire:?}");
        assert!(!talk.seen.iter().any(|request| request.rejected));
    }
}

#[tokio::test]
async fn a_move_between_two_tool_rounds_leaves_the_first_one_behind() {
    for wire in ALL_WIRES {
        let mut talk = World::new(wire).await.agent("Mover").await;
        let overrides = talk.world.state.models_overrides.clone();
        let elsewhere = async move {
            let mut overrides = overrides.write().unwrap();
            let entry = overrides.entry(wire.model().into()).or_default();
            entry.endpoint = Some("https://elsewhere.test/v1/".into());
        };
        let rounds = vec![search().after(elsewhere), search(), text("done")];
        talk.turn("one", rounds).await;
        let sent = talk.seen.iter().map(|it| Canon::of(wire, &it.body));
        let sent: Vec<bool> = sent.map(|sent| private(&sent.messages)).collect();
        assert_eq!(sent, [false, false, wire != Wire::Chat], "{wire:?}");
        // The kit follows the replies themselves only on these wires.
        let followed = wire == Wire::Anthropic || wire.is_responses();
        let lost = vec![1; followed as usize];
        assert_eq!(changed(&talk), lost, "{wire:?}");
    }
}

/// Leaves `talk` as a version did that knew no epochs, destinations or item
/// headers; returns the messages such a version sent.
async fn downgrade(talk: &mut Talk) -> Vec<Value> {
    let pool = &talk.world.state.pool;
    let sql = "SELECT id, message_json FROM agent_history WHERE agent_id = ?";
    let rows: Vec<(String, String)> = sqlx::query_as(sql)
        .bind(&talk.id)
        .fetch_all(pool)
        .await
        .unwrap();
    let (mut bound, mut headed) = (0, false);
    for (id, row) in rows {
        let mut row: Value = serde_json::from_str(&row).unwrap();
        let Some(parts) = row["content"].as_array_mut() else {
            continue;
        };
        let is_header = |part: &mut Value| {
            let typ = part.pointer("/Custom/data/type");
            typ.is_some_and(|typ| typ == "openai_resp_item")
        };
        headed |= parts.extract_if(.., is_header).count() > 0;
        for part in parts {
            let Some(data) = part.pointer_mut("/Custom/data") else {
                continue;
            };
            if data["type"] == "reasoning" {
                *part = json!({"ThoughtSignature": data["encrypted_content"]});
            } else {
                bound += data.as_object_mut().unwrap().remove("binding").is_some() as usize;
            }
        }
        let sql = "UPDATE agent_history SET message_json = ? WHERE id = ?";
        exec(pool, sql, &[&row.to_string(), &id]).await;
    }
    assert_eq!(bound != 0, talk.last().wire != Wire::Chat);
    exec(pool, FROM_BEFORE, &[&talk.id]).await;

    let mut sent = talk.canon().messages;
    sent.extend(talk.last().reply.clone());
    if headed {
        for item in sent.iter_mut().filter_map(Value::as_object_mut) {
            item.retain(|key, _| !["id", "status", "phase"].contains(&key.as_str()));
            let content = item.get_mut("content").and_then(Value::as_array_mut);
            for text in content.into_iter().flatten() {
                text.as_object_mut().unwrap().remove("annotations");
            }
        }
        // The requests in the other form say nothing about later ones.
        talk.seen.clear();
        talk.judged = 0;
    }
    sent
}

/// What an older version stored gets no 400, whatever happens to it next.
async fn goes_on_after_an_upgrade(wire: Wire, fork_is_first: bool) {
    let case = format!("{wire:?} fork_is_first={fork_is_first}");
    let mut talk = World::new(wire).await.agent("Veteran").await;
    let world = talk.world.clone();
    let pool = &world.state.pool;
    let essay = "xzy ! ".repeat(8_000);
    talk.turn("an essay", vec![text(&essay).bare()]).await;
    talk.turn("one", vec![search(), text("1")]).await;
    for row in ["Skill `old` attached.", "[Provider error: 503 busy]"] {
        say(pool, &talk.id, ChatRole::System, row).await;
    }
    talk.turn("two", vec![search(), text("2")]).await;
    downgrade(&mut talk).await;
    talk.seen.clear();
    talk.judged = 0;
    let rename = "UPDATE agents SET title = 'Older' WHERE id = ?";
    exec(pool, rename, &[&talk.id]).await;
    world.restart();
    world.demand_reasoning();

    let last = db::get_latest_history_rowid(pool, &talk.id).await.unwrap();
    let agent = agent_row(pool, &talk.id).await;
    let side = fork(pool, "Side", &agent, last).await;
    let mut side = talk.continued_by(&side.id);
    // Each of them continues the old rows under a new prompt.
    for turn in 0..2 {
        world.allow_new_prompt();
        if fork_is_first == (turn == 0) {
            side.turn("due", vec![search(), text("3")]).await;
        } else {
            talk.turn("the first request", vec![text("3")]).await;
        }
    }
    talk.turn("a tool round", vec![search(), text("4")]).await;
    side.turn("and then?", vec![search(), text("4")]).await;
    assert!(talk.canon().text().contains("Skill `old` attached."));
    assert!(!talk.canon().text().contains("503 busy"), "{case}");

    let uri = format!("/api/v1/agents/{}", talk.id);
    let edit = json!({"system_prompt":"Answer in haiku."});
    world.api.put(&uri, edit).await.ok();
    world.allow_new_prompt();
    talk.turn("after the edit", vec![search(), text("5")]).await;

    world.tune(|ctx| {
        ctx.token_ratio = TokenRatio::new(1.0);
        ctx.context_config = window(200_000, 40_000, 8_000);
    });
    world.expect_compaction();
    talk.turn("after a compaction", vec![search(), text("6")])
        .await;
    let sent = talk.canon().text();
    assert_eq!(sent.matches("COMPACTED HISTORY").count(), 1, "{case}");
    talk.turn("and on", vec![search(), text("7")]).await;
    for talk in [&mut talk, &mut side] {
        let refused = talk.seen.iter().filter(|request| request.rejected);
        assert_eq!(refused.count(), 0, "{case}");
        verdict(talk, &[]);
    }
}

#[tokio::test]
async fn s50_a_conversation_from_before_an_upgrade_goes_on_without_a_400() {
    for wire in ALL_WIRES {
        goes_on_after_an_upgrade(wire, false).await;
    }
}

#[tokio::test]
async fn s50_a_fork_of_an_upgraded_conversation_goes_on_without_a_400() {
    for wire in ALL_WIRES {
        goes_on_after_an_upgrade(wire, true).await;
    }
}

/// The wires that replay reasoning from before an upgrade.
const REPLAYING: [Wire; 5] = [
    Wire::Responses,
    Wire::Codex,
    Wire::Gemini,
    Wire::DeepSeek,
    Wire::Moonshot,
];

/// The first destination after an upgrade gets the reasoning whose issuer no
/// row names, as before it; any other does not.
#[tokio::test]
async fn o31_reasoning_from_before_bindings_belongs_to_the_first_destination() {
    for wire in REPLAYING {
        let mut talk = thinker(wire).await;
        let old = downgrade(&mut talk).await;
        assert!(private(&old), "{wire:?} {old:?}");
        let keeps_all = |talk: &Talk| {
            let sent = talk.canon().messages;
            let is_same = sent.starts_with(&old);
            assert!(is_same || !private(&sent[..old.len()]), "{wire:?} {sent:?}");
            is_same
        };
        talk.world.restart();
        talk.world.allow_new_prompt();
        let first = talk.seen.len();
        talk.turn("three", vec![search(), text("3")]).await;
        let sent = Canon::of(wire, &talk.seen[first].body).messages;
        assert_eq!(sent[..old.len()], old, "{wire:?}");
        talk.world.restart();
        talk.turn("four", vec![search(), text("4")]).await;
        assert!(keeps_all(&talk), "{wire:?}");
        verdict(&mut talk, &[]);
        let home = talk.canon();

        let away = Some("https://elsewhere.test/v1/".to_string());
        let own = endpoint(&talk, wire, away.clone());
        for (question, url, is_home) in [("five", away, false), ("seven", own, true)] {
            talk.world.move_to(url);
            talk.turn(question, vec![search(), text("ok")]).await;
            assert_eq!(keeps_all(&talk), is_home, "{wire:?} {question}");
            talk.turn("and then", vec![search(), text("ok")]).await;
            assert_eq!(keeps_all(&talk), is_home, "{wire:?} {question}");
            verdict(&mut talk, &[]);
        }
        assert!(talk.canon().text().starts_with(&home.text()), "{wire:?}");
        assert!(!talk.seen.iter().any(|request| request.rejected));
    }
}

/// Neither starts a new destination, and Moonshot answers a tool call without
/// its reasoning with a 400.
#[tokio::test]
async fn o31_an_edit_and_a_compaction_leave_old_reasoning_with_its_destination() {
    for wire in REPLAYING {
        let mut talk = World::new(wire).await.agent("Thinker").await;
        let essay = "xzy ! ".repeat(8_000);
        talk.turn("an essay", vec![text(&essay).bare()]).await;
        talk.turn("old question", vec![search(), text("1")]).await;
        downgrade(&mut talk).await;
        talk.world.demand_reasoning();
        let old_round = |talk: &Talk| {
            let rows = talk.canon().messages;
            let [from, to] = ["old question", "new question"].map(|text| {
                let mut rows = rows.iter();
                rows.position(|row| row.to_string().contains(text)).unwrap()
            });
            rows[from..to].to_vec()
        };
        talk.world.restart();
        talk.world.allow_new_prompt();
        talk.turn("new question", vec![search(), text("2")]).await;
        let old = old_round(&talk);
        assert!(private(&old), "{wire:?} {old:?}");
        verdict(&mut talk, &[]);

        let uri = format!("/api/v1/agents/{}", talk.id);
        let edit = json!({"system_prompt":"Answer in haiku."});
        talk.world.api.put(&uri, edit).await.ok();
        talk.world.allow_new_prompt();
        talk.turn("after the edit", vec![search(), text("3")]).await;
        assert_eq!(old_round(&talk), old, "{wire:?}");

        talk.world.tune(|ctx| {
            ctx.token_ratio = TokenRatio::new(1.0);
            ctx.context_config = window(200_000, 40_000, 8_000);
        });
        talk.world.expect_compaction();
        talk.turn("after a compaction", vec![search(), text("4")])
            .await;
        assert!(talk.canon().text().contains("Summary of"), "{wire:?}");
        // The compaction told the calls as text, and Gemini signs only those.
        let is_kept = private(&old_round(&talk));
        assert_eq!(is_kept, wire != Wire::Gemini, "{wire:?}");
        talk.turn("and on", vec![text("5")]).await;
        verdict(&mut talk, &[]);
    }
}

/// Whoever reads the rows of an upgraded agent, one destination takes them.
#[tokio::test]
async fn o31_copies_and_forks_take_no_old_reasoning_elsewhere() {
    for wire in REPLAYING {
        for fork_is_first in [false, true] {
            let mut talk = thinker(wire).await;
            downgrade(&mut talk).await;
            let world = talk.world.clone();
            let pool = &world.state.pool;
            let agent = agent_row(pool, &talk.id).await;
            let last = db::get_latest_history_rowid(pool, &talk.id).await.unwrap();
            let side = fork(pool, "Side", &agent, last).await;
            let mut side = talk.continued_by(&side.id);
            let first = if fork_is_first { &mut side } else { &mut talk };
            first.turn("three", vec![text("3")]).await;
            assert!(private(&first.canon().messages), "{wire:?}");

            let skills = &world.state.config.skills;
            let copy = db::duplicate_persistent_agent(pool, skills, &agent, "Copy", None);
            let mut copy = talk.continued_by(&copy.await.unwrap().id);
            endpoint(&talk, wire, Some("https://elsewhere.test/v1/".into()));
            for other in [&mut talk, &mut side, &mut copy] {
                other.turn("four", vec![text("4")]).await;
                let sent = other.canon().messages;
                assert!(!private(&sent), "{wire:?} {fork_is_first} {sent:?}");
            }
        }
    }
}

/// Such as one whose key was wrong at first.
#[tokio::test]
async fn o31_a_destination_that_never_answered_does_not_count_as_the_first() {
    for wire in REPLAYING {
        let mut talk = thinker(wire).await;
        let old = downgrade(&mut talk).await;
        let own = endpoint(&talk, wire, Some("https://elsewhere.test/v1/".into()));
        create_test_message(&talk.world.state.pool, &talk.id, "three").await;
        talk.resume(vec![failure(401)]).await.unwrap_err();
        endpoint(&talk, wire, own);
        talk.retry().await;
        talk.world.restart();
        talk.resume(vec![search(), text("3")]).await.unwrap();
        for question in ["four", "five"] {
            talk.turn(question, vec![text("ok")]).await;
            let sent = talk.canon().messages;
            assert!(sent.starts_with(&old), "{wire:?} {question} {sent:?}");
            talk.world.restart();
        }
    }
}

/// The summary may quote it, too. The rows it leaves are not sent with it.
#[tokio::test]
async fn o31_a_compaction_where_it_was_adopted_reads_the_old_reasoning() {
    for wire in [Wire::DeepSeek, Wire::Moonshot] {
        for (moves, quotes) in [(false, 2), (true, 0)] {
            let mut talk = World::new(wire).await.agent("Thinker").await;
            talk.turn("one", vec![search(), text("1")]).await;
            downgrade(&mut talk).await;
            talk.world.restart();
            talk.world.allow_new_prompt();
            talk.turn("two", vec![text("2")]).await;
            let essay = "xzy ! ".repeat(8_000);
            talk.turn("an essay", vec![text(&essay).bare()]).await;
            verdict(&mut talk, &[]);
            if moves {
                // Then the answer from after the upgrade is foreign as well.
                talk.world
                    .move_to(Some("https://elsewhere.test/v1/".into()));
            }
            talk.world.tune(|ctx| {
                ctx.token_ratio = TokenRatio::new(1.0);
                ctx.context_config = window(200_000, 40_000, 2_000);
            });
            talk.world.expect_compaction();
            talk.turn("go on", vec![search(), text("ok")]).await;
            let summarized = talk.world.summarized();
            let quoted = summarized.matches("private").count();
            assert_eq!(quoted, quotes, "{wire:?} {summarized}");
            talk.turn("and on", vec![text("ok")]).await;
            verdict(&mut talk, &[]);
        }
    }
}

/// An upgrade starts a new prompt, which the old thinking is not bound to.
#[tokio::test]
async fn o31_claude_gets_no_thinking_from_before_an_upgrade_and_no_400() {
    let mut talk = thinker(Wire::Anthropic).await;
    let signed = |talk: &Talk| {
        let sent = json!(talk.canon().messages).to_string();
        sent.matches("\"signature\"").count()
    };
    assert_eq!(signed(&talk), 3);
    downgrade(&mut talk).await;
    talk.world.restart();
    talk.world.allow_new_prompt();
    talk.turn("three", vec![text("3")]).await;
    assert_eq!(signed(&talk), 0);
    talk.world.restart();
    talk.turn("four", vec![search(), text("4")]).await;
    assert_eq!(signed(&talk), 2);
    assert!(!talk.seen.iter().any(|request| request.rejected));
    verdict(&mut talk, &[]);
}

/// A move starts one new prefix, which differs in private reasoning alone.
#[tokio::test]
async fn s37_a_move_takes_or_returns_private_reasoning_and_nothing_else() {
    for wire in ALL_WIRES {
        let mut talk = thinker(wire).await;
        let away = Some("https://elsewhere.test/v1/".to_string());
        for (step, endpoint) in [away.clone(), None, away].into_iter().enumerate() {
            talk.world.move_to(endpoint);
            let at = talk.seen.len();
            let question = format!("moved {step}");
            talk.turn(&question, vec![search(), text("ok")]).await;
            talk.turn("and then", vec![search(), text("ok")]).await;

            let mut other = talk.continued_by(&talk.id);
            let mut body = other.seen[at].body.to_string();
            assert!(body.contains("two"), "{wire:?} {body}");
            body = body.replace("two", "2");
            other.seen[at].body = serde_json::from_str(&body).unwrap();
            assert_eq!(changed(&other)[0], at, "{wire:?}");
            verdict(&mut talk, &[]);
        }
        assert!(!talk.seen.iter().any(|request| request.rejected));
    }
}
