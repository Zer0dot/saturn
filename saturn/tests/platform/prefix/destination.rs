//! Private reasoning belongs to the destination that issued it: moving to
//! another one changes the prefix once, and moving back restores it.

use super::kit::{search, text, Canon, Talk, Wire, World};
use super::{verdict, ALL_WIRES};
use crate::common::exec;
use serde_json::{json, Value};

/// Whether a request holds any private part the mock provider sent.
fn private(sent: &Canon) -> bool {
    json!(sent.messages).to_string().contains("\"private\"")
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

fn endpoint(talk: &Talk, url: Option<String>) -> Option<String> {
    let mut overrides = talk.world.state.models_overrides.write().unwrap();
    let entry = overrides.entry(talk.last().wire.model().into());
    std::mem::replace(&mut entry.or_default().endpoint, url)
}

#[tokio::test]
async fn a_move_changes_the_prefix_once_and_moving_back_restores_it() {
    for wire in ALL_WIRES {
        let mut talk = thinker(wire).await;
        let home = talk.canon();
        assert_eq!(private(&home), wire != Wire::Chat, "{wire:?}");

        let own = endpoint(&talk, Some("https://elsewhere.test/v1/".into()));
        let away = talk.seen.len();
        talk.turn("three", vec![search(), text("3")]).await;
        let first = Canon::of(wire, &talk.seen[away].body);
        assert!(!private(&first), "{wire:?} {:?}", first.messages);
        assert_eq!(first.system, home.system);
        talk.world.restart();
        talk.turn("four", vec![text("4")]).await;

        endpoint(&talk, own);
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
        let sent: Vec<bool> = sent.map(|sent| private(&sent)).collect();
        assert_eq!(sent, [false, false, wire != Wire::Chat], "{wire:?}");
        // Of the replies themselves, the kit follows only Anthropic's.
        let lost = vec![1; (wire == Wire::Anthropic) as usize];
        assert_eq!(changed(&talk), lost, "{wire:?}");
    }
}

/// Makes `agent`'s rows what they were before markers named a destination.
async fn forget_destinations(talk: &Talk) {
    let pool = &talk.world.state.pool;
    let sql = "SELECT id, message_json FROM agent_history WHERE agent_id = ?";
    let rows: Vec<(String, String)> = sqlx::query_as(sql)
        .bind(&talk.id)
        .fetch_all(pool)
        .await
        .unwrap();
    let mut bound = 0;
    for (id, row) in rows {
        let mut row: Value = serde_json::from_str(&row).unwrap();
        for part in row["content"].as_array_mut().into_iter().flatten() {
            let data = part.pointer_mut("/Custom/data");
            let marker = data.and_then(Value::as_object_mut);
            bound += marker.is_some_and(|it| it.remove("binding").is_some()) as usize;
        }
        let sql = "UPDATE agent_history SET message_json = ? WHERE id = ?";
        exec(pool, sql, &[&row.to_string(), &id]).await;
    }
    assert_ne!(bound, 0, "no row was bound");
}

/// Rows without a binding are trusted by protocol alone, so the first request
/// after an upgrade is the one the old runtime would have sent.
#[tokio::test]
async fn rows_from_before_bindings_keep_the_prefix() {
    for wire in ALL_WIRES.into_iter().filter(|wire| *wire != Wire::Chat) {
        let mut talk = thinker(wire).await;
        forget_destinations(&talk).await;
        talk.world.restart();
        talk.turn("three", vec![search(), text("3")]).await;
        talk.turn("four", vec![text("4")]).await;
        assert!(private(&talk.canon()), "{wire:?}");
        verdict(&mut talk, &[]);
    }
}
