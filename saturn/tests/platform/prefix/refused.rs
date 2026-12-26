//! A refused request gives up the media that no answered request carried.

use super::kit::{call, failure, search, text, Part, Seen, Wire, World};
use super::replay::{attach, carry, shown_by_name, IMAGES, PNG};
use super::{cause, verdict};
use crate::common::{create_test_message, scalar};
use base64::prelude::{Engine, BASE64_STANDARD};
use serde_json::json;

const OTHER: &[u8] = include_bytes!("../../fixtures/media/static-marker.png");

/// Requires the text that stands in for `bytes`, not the file, in `requests`.
#[track_caller]
fn lack(requests: &[Seen], bytes: &[u8]) {
    let data = BASE64_STANDARD.encode(bytes);
    for (index, request) in requests.iter().enumerate() {
        let body = request.body.to_string();
        assert!(!body.contains(&data), "request #{index} has the file");
        let stand_in = "Saturn did not send this image/png natively";
        assert_eq!(body.matches(stand_in).count(), 1, "request #{index}");
    }
}

#[tokio::test]
async fn a_refused_new_image_is_text_from_the_retry_on() {
    for &wire in IMAGES {
        for status in [400, 413] {
            // The refused request must not use up a round.
            let world = World::with(wire, |config| config.tools.max_tool_rounds = 2).await;
            let mut attached = world.agent("Attached").await;
            attach(&attached, &[("chart.png", PNG)]).await;
            let replies = vec![failure(status), text("cannot see")];
            attached.resume(replies).await.unwrap();
            let mut viewer = world.agent("Viewer").await;
            let read = call("read_upload", json!({"filename":"chart.png"}));
            let replies = vec![read, failure(status), text("cannot see")];
            viewer.turn("open the chart", replies).await;

            for (talk, first) in [(&mut attached, 0), (&mut viewer, 1)] {
                assert_eq!(talk.seen.len(), first + 2, "one retry");
                // A refused request is no prefix that later ones must keep.
                carry(&[talk.seen.remove(first)], PNG);
                talk.turn("thanks", vec![search(), text("ok")]).await;
                lack(&talk.seen[first..], PNG);
                verdict(talk, &[]);
                shown_by_name(talk, "chart.png").await;
            }
            let sql =
                "SELECT COUNT(*) FROM agent_history WHERE message_json LIKE '%Provider error%'";
            let told: i64 = scalar(&world.state.pool, sql, &[]).await;
            assert_eq!(told, 0, "the turn went on");
        }
    }
}

#[tokio::test]
async fn a_new_image_stays_when_its_text_is_refused_too() {
    for &wire in IMAGES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Patient").await;
        attach(&talk, &[("chart.png", PNG)]).await;
        let replies = vec![failure(400), failure(400)];
        talk.resume(replies).await.unwrap_err();
        let refused: Vec<Seen> = talk.seen.drain(..).collect();
        carry(&refused[..1], PNG);
        lack(&refused[1..], PNG);
        talk.retry().await;
        talk.resume(vec![text("seen")]).await.unwrap();
        talk.turn("thanks", vec![text("ok")]).await;
        carry(&talk.seen, PNG);
        verdict(&mut talk, &[]);
    }
}

#[tokio::test]
async fn an_image_that_was_answered_outlives_a_later_refusal() {
    for &wire in IMAGES {
        // An empty answer leaves no row, but its request was accepted.
        for answer in ["seen", ""] {
            let world = World::new(wire).await;
            let mut talk = world.agent("Viewer").await;
            attach(&talk, &[("chart.png", PNG)]).await;
            let answer = match answer {
                "" => text("").bare().unkept(),
                said => text(said),
            };
            talk.resume(vec![answer]).await.unwrap();
            create_test_message(&world.state.pool, &talk.id, "go on").await;
            talk.resume(vec![failure(400)]).await.unwrap_err();
            assert_eq!(talk.seen.len(), 2, "no retry");
            talk.retry().await;
            talk.resume(vec![text("ok")]).await.unwrap();

            attach(&talk, &[("other.png", OTHER)]).await;
            let replies = vec![failure(400), text("cannot see")];
            talk.resume(replies).await.unwrap();
            assert_eq!(talk.seen.len(), 5);
            carry(&[talk.seen.remove(3)], OTHER);
            talk.turn("thanks", vec![text("ok")]).await;
            carry(&talk.seen, PNG);
            lack(&talk.seen[3..], OTHER);
            // Only the empty answer leaves two user messages in a row.
            let merged = cause("V11-strict", Part::Merged, "go on");
            verdict(&mut talk, &[merged.on(&[Wire::Moonshot]).maskable()]);
        }
    }
}

#[tokio::test]
async fn an_image_stays_after_any_other_failure() {
    for &wire in IMAGES {
        for (status, retries) in [(401, false), (403, false), (429, true), (503, true)] {
            let world = World::new(wire).await;
            let mut talk = world.agent("Viewer").await;
            attach(&talk, &[("chart.png", PNG)]).await;
            if retries {
                let replies = vec![failure(status), text("seen")];
                talk.resume(replies).await.unwrap();
            } else {
                talk.resume(vec![failure(status)]).await.unwrap_err();
                talk.retry().await;
                talk.resume(vec![text("seen")]).await.unwrap();
            }
            talk.turn("thanks", vec![text("ok")]).await;
            assert_eq!(talk.seen.len(), 3, "{status}");
            carry(&talk.seen, PNG);
            verdict(&mut talk, &[]);
        }
    }
}
