use dioxus::prelude::*;

use super::items;
use super::render::{render_pending_text, BubbleShell};
use crate::helpers::format::relative_time;
use crate::models::{HistoryEntry, PendingSend, PendingSendsState};

/// Envelope-stripped body text of each own-user row, for matching optimistic
/// bubbles to their finalized rows by payload. Match-only passes leave
/// still-queued bubbles standing; fresh passes may fallback-release
/// (`PendingSendsState::reconcile_fresh`).
pub(super) fn user_row_texts<'a>(
    entries: impl IntoIterator<Item = &'a HistoryEntry>,
    own_id: Option<&str>,
) -> Vec<String> {
    entries
        .into_iter()
        .filter(|e| {
            e.from
                .as_deref()
                .is_some_and(|f| is_own_user_row(f, own_id))
        })
        // Text-less user rows (attachment-only) yield "" so a fresh one still
        // counts as a leftover and fallback-releases its bubble.
        .map(|e| user_row_body(&e.content).unwrap_or_default())
        .collect()
}

/// Reconcile evidence must be authored by this client's user: another user's
/// row never matches our bubbles, so as a leftover it would fallback-release
/// one wrongly. Bare "user" rows and an unknown own id stay permissive
/// (bootstrap window; single-player histories).
fn is_own_user_row(from: &str, own_id: Option<&str>) -> bool {
    let Some(id) = own_id else {
        return from.starts_with("user");
    };
    from == "user"
        || from
            .strip_prefix("user:")
            .and_then(|rest| rest.strip_prefix(id))
            .is_some_and(|rest| rest.starts_with(':'))
}

/// Card-open reconcile inputs: drained SSE rows (seq-deduped) are fresh and
/// may fallback-release bubbles; REST copies of rows the drain also returned
/// drop out (by seq, or struct equality for legacy seq-less rows) so one
/// physical row can't consume two bubbles — the rest are match-only.
pub(super) fn split_reconcile_texts<'a>(
    batch: &[HistoryEntry],
    pending: impl IntoIterator<Item = &'a HistoryEntry>,
    own_id: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    let deduped: Vec<&HistoryEntry> = pending
        .into_iter()
        .filter(|e| e.seq.is_none_or(|s| seen.insert(s)))
        .collect();
    // Each legacy drained row knocks out at most one equal REST copy.
    let mut legacy: Vec<&HistoryEntry> = deduped
        .iter()
        .copied()
        .filter(|e| e.seq.is_none())
        .collect();
    let stale_texts = user_row_texts(
        batch.iter().filter(|e| match e.seq {
            Some(s) => !seen.contains(&s),
            None => match legacy.iter().position(|p| *p == *e) {
                Some(i) => {
                    legacy.remove(i);
                    false
                }
                None => true,
            },
        }),
        own_id,
    );
    let fresh_texts = user_row_texts(deduped, own_id);
    (fresh_texts, stale_texts)
}

/// Extract a user row's message body: the first text part, stripped of the
/// `[timestamp]\nFrom: …\nType: …\n\n` framing so it matches the raw payload of
/// the optimistic bubble. `None` when the row carries no text.
fn user_row_body(content: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    let raw = match content {
        Value::Array(arr) => arr.iter().find_map(items::get_text)?,
        other => items::get_text(other)?,
    };
    Some(items::strip_envelope(raw).trim().to_string())
}

/// Split pending sends into (delivered, queued), each in send order. Delivered
/// bubbles render above the activity indicator, queued ones below it.
pub(super) fn partition_pending(sends: Vec<PendingSend>) -> (Vec<PendingSend>, Vec<PendingSend>) {
    sends.into_iter().partition(|s| !s.queued)
}

/// Optimistic-send bubble styled as a self-sent row until the finalized row
/// swaps in; failed sends show Dismiss (they never reconcile).
#[component]
pub(super) fn PendingSendBubble(
    send: PendingSend,
    sender_name: String,
    sender_color: String,
) -> Element {
    let mut pending_sends = use_context::<Signal<PendingSendsState>>();
    let id = send.id;
    let queued = send.queued;
    rsx! {
        div {
            if send.failed {
                div {
                    class: "flex justify-end",
                    div {
                        class: "max-w-[85%] px-3 py-2 rounded-2xl rounded-tr-sm bg-red-900/20 border border-red-900/40 text-xs",
                        div { class: "text-gray-200 break-words", {render_pending_text(&send.payload, &send.attachments)} }
                        div {
                            class: "flex items-center justify-end gap-2 mt-1",
                            span { class: "text-red-400 text-[10px]", "Failed to send" }
                            button {
                                class: "text-red-400/80 hover:text-red-400 text-[10px] underline",
                                onclick: move |_| {
                                    pending_sends.write().dismiss(id);
                                },
                                "Dismiss"
                            }
                        }
                    }
                }
            } else {
                BubbleShell {
                    mine: true,
                    dim: queued,
                    accent: format!("border-right: 3px solid {sender_color};"),
                    div {
                        class: "text-[10px] font-medium mb-0.5",
                        style: "color: {sender_color};",
                        "{sender_name}"
                    }
                    div { class: "text-gray-200 break-words", {render_pending_text(&send.payload, &send.attachments)} }
                    div {
                        class: "text-right mt-1",
                        if queued {
                            span {
                                class: "text-gray-500 text-[10px] italic animate-pulse",
                                "Sending…"
                            }
                        } else {
                            span {
                                class: "text-gray-500 text-[10px]",
                                "{relative_time(js_sys::Date::now() / 1000.0)}"
                            }
                        }
                    }
                }
            }
            // Matches a finalized row's action-row height so swaps don't shift.
            div { class: "h-4" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::HistoryStreamState;
    use serde_json::json;

    // Matches `row`'s author `user:u1:Alice`.
    const OWN: Option<&str> = Some("u1");
    const CREDENTIAL: &str = "Question: token?\n\nAnswer: [credential provided]";
    const MASKED: &str = "\u{1F512} \u{2022}\u{2022}";

    fn row_from(from: &str, seq: Option<i64>, text: &str) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "user".to_string(),
            content: json!([{ "Text": text }]),
            created_at: 100.0,
            seq,
            from: Some(from.to_string()),
        }
    }

    fn row(seq: Option<i64>, text: &str) -> HistoryEntry {
        row_from("user:u1:Alice", seq, text)
    }

    fn env(body: &str, priority: bool) -> String {
        let flag = if priority {
            "*** PRIORITY MESSAGE ***\n"
        } else {
            ""
        };
        format!("[t]\nFrom: Alice (human user:1a2b3c4d)\nType: Standard\n{flag}\n{body}")
    }

    fn texts(v: &[&str]) -> Vec<String> {
        v.iter().map(|t| t.to_string()).collect()
    }

    // Pins the reserved h-4 spacer under optimistic bubbles: finalized rows
    // carry an action row of that height, so without it the swap shifts 16px.
    // Queued branch only — the delivered footer calls js_sys::Date off-wasm.
    #[test]
    fn pending_bubble_reserves_action_row_height() {
        #[component]
        fn Root() -> Element {
            use_context_provider(|| Signal::new(PendingSendsState::default()));
            rsx! {
                PendingSendBubble {
                    send: PendingSend {
                        id: 1,
                        agent_id: "a".to_string(),
                        payload: "hi".to_string(),
                        priority: false,
                        failed: false,
                        queued: true,
                        attachments: Vec::new(),
                    },
                    sender_name: "Me".to_string(),
                    sender_color: "#fff".to_string(),
                }
            }
        }
        let mut dom = VirtualDom::new(Root);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("class=\"h-4\""), "{html}");
        assert!(html.contains("text-xs opacity-60"), "{html}");
    }

    #[test]
    fn partition_splits_on_stored_queued_flag_preserving_send_order() {
        let send = |id, queued| PendingSend {
            id,
            agent_id: "a".to_string(),
            payload: "p".to_string(),
            priority: false,
            failed: false,
            queued,
            attachments: Vec::new(),
        };
        let sends = vec![send(0, false), send(1, true), send(2, false), send(3, true)];
        let (delivered, queued) = partition_pending(sends);
        let ids = |v: &[PendingSend]| v.iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(&delivered), vec![0, 2]);
        assert_eq!(ids(&queued), vec![1, 3]);
        assert_eq!(partition_pending(Vec::new()), (vec![], vec![]));
    }

    #[test]
    fn user_row_texts_strips_the_message_envelope() {
        let batch = vec![row(
            Some(1),
            "[2026-07-04 10:00:00]\nFrom: Alice (human user)\nType: Standard\n\nhello world",
        )];
        assert_eq!(user_row_texts(&batch, OWN), texts(&["hello world"]));
    }

    #[test]
    fn foreign_user_rows_are_not_reconcile_evidence() {
        let batch = vec![
            row(Some(1), &env("mine", false)),
            row_from("user:u2:Bob", Some(1), &env("theirs", false)),
            row_from("user", Some(1), &env("legacy", false)),
            // Prefix-colliding id (u1 vs u12) must not match.
            row_from("user:u12:Eve", Some(1), &env("collide", false)),
        ];
        assert_eq!(user_row_texts(&batch, OWN), texts(&["mine", "legacy"]));
        // Unknown identity stays permissive (bootstrap window, single-player).
        assert_eq!(user_row_texts(&batch, None).len(), 4);
    }

    #[test]
    fn foreign_fresh_row_does_not_fallback_release_own_bubble() {
        // A foreign leftover row would fallback-release our delivered bubble.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "my pending".into(), true, false);
        let fresh = [row_from(
            "user:u2:Bob",
            Some(1),
            &env("something else", false),
        )];
        let texts = user_row_texts(&fresh, OWN);
        assert!(texts.is_empty());
        assert_eq!(sends.reconcile_fresh("a", &texts), 0);
        assert_eq!(sends.for_agent("a").len(), 1);
    }

    #[test]
    fn queued_bubble_survives_reopen_when_its_row_is_absent() {
        // A whole-batch count would clear the still-queued bubble on reopen.
        let texts = user_row_texts(&[row(Some(1), &env("earlier message", false))], OWN);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "queued message".into(), false, false);
        assert_eq!(sends.reconcile_initial("a", &[], &texts), 0);
        assert_eq!(sends.for_agent("a").len(), 1);
    }

    #[test]
    fn drain_releases_the_delivered_bubble_not_the_older_queued_one() {
        // Count-based FIFO released the queued bubble instead of the delivered.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "queued first".into(), false, true);
        sends.push("a".into(), "delivered second".into(), true, false);
        let fresh = [
            row(Some(1), &env("delivered second", true)),
            row_from("self", Some(1), "not a user row"),
        ];
        let texts = user_row_texts(&fresh, OWN);
        assert_eq!(texts.len(), 1, "non-user rows don't release bubbles");
        assert_eq!(sends.reconcile_fresh("a", &texts), 1);
        let left = sends.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].payload, "queued first");
        assert!(left[0].queued, "the still-queued bubble keeps Sending…");
    }

    // Marker text is split server-side and credential rows are redacted and
    // reframed, so neither equals its bubble; the drain's fallback releases it.
    #[test]
    fn drain_releases_unmatchable_bubbles_via_fallback() {
        for (payload, body) in [("see [attachment:1] please", "see"), (MASKED, CREDENTIAL)] {
            let mut sends = PendingSendsState::default();
            sends.push("a".into(), payload.into(), true, false);
            let texts = user_row_texts(&[row(Some(1), &env(body, true))], OWN);
            assert_eq!(sends.reconcile_fresh("a", &texts), 1, "{payload}");
            assert!(sends.for_agent("a").is_empty());
        }
    }

    #[test]
    fn reopen_releases_reframed_answer_row_drained_while_card_closed() {
        // A match-only pass would ghost the masked bubble forever.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), MASKED.into(), true, false);
        let stale = user_row_texts(&[row(Some(1), &env("earlier message", false))], OWN);
        let fresh = user_row_texts(&[row(Some(1), &env(CREDENTIAL, true))], OWN);
        assert_eq!(sends.reconcile_initial("a", &fresh, &stale), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    // REST rows are stale and drained rows fresh; a REST copy of a drained row
    // (same seq) and same-seq drain duplicates drop out, so one physical row
    // can't consume two bubbles. None-seq drained rows have no identity.
    #[test]
    fn split_reconcile_texts_dedups_by_seq() {
        let cases = [
            (
                vec![row(Some(1), "old row")],
                vec![row(Some(2), "new row")],
                vec!["new row"],
                vec!["old row"],
            ),
            (
                vec![],
                vec![row(Some(7), "hi"), row(Some(7), "hi")],
                vec!["hi"],
                vec![],
            ),
            (
                vec![row(None, "old")],
                vec![row(None, "new"), row(None, "new")],
                vec!["new", "new"],
                vec!["old"],
            ),
        ];
        for (i, (batch, pending, fresh, stale)) in cases.into_iter().enumerate() {
            let (got_fresh, got_stale) = split_reconcile_texts(&batch, &pending, OWN);
            assert_eq!(got_fresh, texts(&fresh), "case {i}");
            assert_eq!(got_stale, texts(&stale), "case {i}");
        }
        let batch = [row(Some(5), "hello"), row(Some(1), "old")];
        let (fresh, stale) = split_reconcile_texts(&batch, &[row(Some(5), "hello")], OWN);
        assert_eq!(fresh, texts(&["hello"]));
        assert_eq!(stale, texts(&["old"]));
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "hello".into(), true, false);
        sends.push("a".into(), "hello".into(), false, true);
        assert_eq!(sends.reconcile_initial("a", &fresh, &stale), 1);
        let left = sends.for_agent("a");
        assert_eq!(left.len(), 1);
        assert!(left[0].queued, "the still-queued duplicate survives");
    }

    #[test]
    fn split_drops_rest_copy_of_a_legacy_row_the_drain_also_returned() {
        // Seq-less runtime: each drained copy knocks out one equal REST row.
        let hello = row(None, "hello");
        let batch = vec![hello.clone(), hello.clone(), row(None, "old")];
        let (fresh, stale) = split_reconcile_texts(&batch, &[hello], OWN);
        assert_eq!(fresh, texts(&["hello"]));
        assert_eq!(
            stale,
            texts(&["hello", "old"]),
            "only one REST copy is knocked out per drained row"
        );
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "hello".into(), true, false);
        sends.push("a".into(), "hello".into(), false, true);
        assert_eq!(sends.reconcile_initial("a", &fresh, &texts(&["old"])), 1);
        assert!(
            sends.for_agent("a")[0].queued,
            "the still-queued duplicate bubble survives"
        );
    }

    #[test]
    fn reopen_releases_reframed_bubble_invalidated_while_card_closed() {
        // A cleared SSE buffer must keep the reframed row's evidence via
        // lost_fresh, or the masked bubble ghosts forever (no Dismiss).
        let mut stream = HistoryStreamState::default();
        stream.push("a".into(), row(Some(42), &env(CREDENTIAL, true)));
        stream.invalidate("a");
        let pending = stream.take("a");
        assert!(pending.is_empty(), "invalidation cleared the buffer");
        let evidence: Vec<HistoryEntry> = stream
            .take_lost_fresh("a")
            .into_iter()
            .chain(pending)
            .collect();
        // Post-compaction REST no longer contains the reframed row.
        let batch = [row(Some(50), &env("earlier message", false))];
        let (fresh, stale) = split_reconcile_texts(&batch, &evidence, OWN);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), MASKED.into(), true, false);
        assert_eq!(sends.reconcile_initial("a", &fresh, &stale), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn user_row_without_text_part_still_counts_and_reconciles() {
        // Attachment-only rows have no text part but must still count.
        let mut entry = row(Some(9), "");
        entry.content = json!([{ "Binary": { "filename": "shot.png" } }]);
        let texts = user_row_texts(&[entry], OWN);
        assert_eq!(texts, vec![String::new()]);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "[attachment:1]".into(), true, false);
        assert_eq!(sends.reconcile_fresh("a", &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn delivered_bubble_reconciles_legacy_priority_envelope() {
        // Old rows persist `Type: Priority`; reconcile stays shape-agnostic.
        let batch = [row(
            Some(1),
            "[t]\nFrom: Alice (human user)\nType: Priority\n*** PRIORITY MESSAGE ***\n\nhi there",
        )];
        let texts = user_row_texts(&batch, OWN);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "hi there".into(), true, false);
        assert_eq!(sends.reconcile_initial("a", &[], &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }
}
