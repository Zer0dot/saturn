use std::collections::HashMap;

use dioxus::prelude::*;
use serde_json::Value;

use crate::scenes::SceneCard;

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct ScenePublication {
    pub scene_id: String,
    pub title: String,
    pub revision: i64,
    #[serde(skip)]
    pub reference: bool,
}

impl ScenePublication {
    pub fn from_result(payload: &Value) -> Option<Self> {
        let decoded;
        let value = if let Some(text) = payload.as_str() {
            decoded = serde_json::from_str(text).ok()?;
            &decoded
        } else {
            payload
        };
        if value.get("error").is_some_and(|e| !e.is_null())
            || value.get("is_error") == Some(&Value::Bool(true))
            || value.get("success") == Some(&Value::Bool(false))
        {
            return None;
        }
        let scene = <Self as serde::Deserialize>::deserialize(value).ok()?;
        (scene.revision > 0
            && scene.scene_id.len() == 36
            && scene.scene_id.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            })
            && !scene.title.trim().is_empty())
        .then_some(scene)
    }

    /// Keep the original card mounted as later publications arrive. Each
    /// projection covers a single agent's visible history in time order.
    pub fn fold_updates<'a>(scenes: impl Iterator<Item = &'a mut Self>) {
        let mut cards = HashMap::<String, &mut Self>::new();
        for scene in scenes {
            if let Some(card) = cards.get_mut(&scene.scene_id) {
                if scene.revision > card.revision {
                    card.title.clone_from(&scene.title);
                    card.revision = scene.revision;
                }
                scene.reference = true;
            } else {
                cards.insert(scene.scene_id.clone(), scene);
            }
        }
    }
}

#[component]
pub fn SceneRow(agent_id: String, scene: ScenePublication) -> Element {
    let ScenePublication {
        scene_id,
        title,
        revision,
        reference,
    } = scene;
    if reference {
        return rsx! { small { class: "chat-scene-reference", "{title} · v{revision}" } };
    }
    rsx! { SceneCard { key: "{agent_id}:{scene_id}", agent_id: agent_id.clone(), scene_id: scene_id.clone(), title, revision } }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    proptest! {
        #[test]
        fn scene_history_keeps_one_latest_card_at_each_first_publication(
            revisions in prop::collection::vec((0..4u8, 1..100i64), 1..30),
        ) {
            let mut scenes: Vec<_> = revisions.iter().map(|(id, revision)| {
                let payload = json!({
                    "scene_id": format!("431954bb-f8b8-41ef-86b6-c9f5039d2d6{id}"),
                    "title": format!("Draft {revision}"),
                    "revision": revision,
                });
                let scene = ScenePublication::from_result(&payload).unwrap();
                assert_eq!(ScenePublication::from_result(&Value::String(payload.to_string())).as_ref(), Some(&scene));
                scene
            }).collect();
            ScenePublication::fold_updates(scenes.iter_mut());
            for (index, (id, revision)) in revisions.iter().enumerate() {
                let first = !revisions[..index].iter().any(|(other, _)| other == id);
                prop_assert_eq!(scenes[index].reference, !first);
                let expected = if first {
                    revisions.iter().filter(|(other, _)| other == id).map(|(_, r)| r).max().unwrap()
                } else {
                    revision
                };
                prop_assert_eq!(scenes[index].revision, *expected);
                prop_assert_eq!(&scenes[index].title, &format!("Draft {expected}"));
            }
        }
    }
}
