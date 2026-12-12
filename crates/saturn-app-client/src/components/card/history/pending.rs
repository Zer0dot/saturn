use dioxus::prelude::*;

use super::items;
use super::render::{render_pending_text, BubbleAlign, BubbleShell, BubbleTone};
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
                    align: BubbleAlign::End,
                    tone: BubbleTone::Mine,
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
mod pending_bubble_tests {
    use super::*;
    use crate::models::PendingSendsState;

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
}

#[cfg(test)]
mod pending_partition_tests {
    use super::partition_pending;
    use crate::models::PendingSend;

    fn send(id: u64, queued: bool) -> PendingSend {
        PendingSend {
            id,
            agent_id: "a".to_string(),
            payload: "p".to_string(),
            priority: false,
            failed: false,
            queued,
            attachments: Vec::new(),
        }
    }

    #[test]
    fn partition_splits_on_stored_queued_flag_preserving_send_order() {
        let sends = vec![send(0, false), send(1, true), send(2, false), send(3, true)];
        let (delivered, queued) = partition_pending(sends);
        let ids = |v: &[PendingSend]| v.iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(&delivered), vec![0, 2]);
        assert_eq!(ids(&queued), vec![1, 3]);
        assert_eq!(partition_pending(Vec::new()), (vec![], vec![]));
    }
}

#[cfg(test)]
mod reconcile_match_tests {
    use super::{split_reconcile_texts, user_row_texts, HistoryEntry};
    use crate::models::{HistoryStreamState, PendingSendsState};
    use serde_json::json;

    // Matches user_entry's `from: user:u1:Alice`.
    const OWN: Option<&str> = Some("u1");

    fn user_entry(body_with_envelope: &str) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "user".to_string(),
            content: json!([{ "Text": body_with_envelope }]),
            created_at: 100.0,
            seq: Some(1),
            from: Some("user:u1:Alice".to_string()),
        }
    }

    fn user_entry_seq(body: &str, seq: i64) -> HistoryEntry {
        HistoryEntry {
            origin: None,
            msg_type: None,
            seq: Some(seq),
            ..user_entry(body)
        }
    }

    #[test]
    fn user_row_texts_strips_the_message_envelope() {
        let batch = vec![user_entry(
            "[2026-07-04 10:00:00]\nFrom: Alice (human user)\nType: Standard\n\nhello world",
        )];
        assert_eq!(user_row_texts(&batch, OWN), vec!["hello world".to_string()]);
    }

    #[test]
    fn foreign_user_rows_are_not_reconcile_evidence() {
        let batch = vec![
            user_entry("[t]\nFrom: Alice (human user)\nType: Standard\n\nmine"),
            HistoryEntry {
                origin: None,
                msg_type: None,
                from: Some("user:u2:Bob".to_string()),
                ..user_entry("[t]\nFrom: Bob (human user)\nType: Standard\n\ntheirs")
            },
            HistoryEntry {
                origin: None,
                msg_type: None,
                from: Some("user".to_string()),
                ..user_entry("[t]\nFrom: ? (human user)\nType: Standard\n\nlegacy")
            },
            // Prefix-colliding id (u1 vs u12) must not match.
            HistoryEntry {
                origin: None,
                msg_type: None,
                from: Some("user:u12:Eve".to_string()),
                ..user_entry("[t]\nFrom: Eve (human user)\nType: Standard\n\ncollide")
            },
        ];
        assert_eq!(
            user_row_texts(&batch, OWN),
            vec!["mine".to_string(), "legacy".to_string()]
        );
        // Unknown identity stays permissive (bootstrap window, single-player).
        assert_eq!(user_row_texts(&batch, None).len(), 4);
    }

    #[test]
    fn foreign_fresh_row_does_not_fallback_release_own_bubble() {
        // Another user's message to the same agent never text-matches ours; as
        // a leftover it would wrongly fallback-release our delivered bubble.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "my pending".into(), true, false);
        let fresh = vec![HistoryEntry {
            origin: None,
            msg_type: None,
            from: Some("user:u2:Bob".to_string()),
            ..user_entry("[t]\nFrom: Bob (human user)\nType: Standard\n\nsomething else")
        }];
        let texts = user_row_texts(&fresh, OWN);
        assert!(texts.is_empty());
        assert_eq!(sends.reconcile_fresh("a", &texts), 0);
        assert_eq!(sends.for_agent("a").len(), 1);
    }

    #[test]
    fn queued_bubble_survives_reopen_when_its_row_is_absent() {
        // Re-open mid-turn: the batch has a prior user row but NOT the still-queued
        // send's row. Content-matching leaves the "Sending…" bubble standing, where
        // a whole-batch count would have wrongly cleared it.
        let batch = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n\nearlier message",
        )];
        let texts = user_row_texts(&batch, OWN);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "queued message".into(), false, false);
        assert_eq!(sends.reconcile_initial("a", &[], &texts), 0);
        assert_eq!(sends.for_agent("a").len(), 1);
    }

    #[test]
    fn drain_releases_the_delivered_bubble_not_the_older_queued_one() {
        // SSE drain regression: a priority send lands its row mid-turn while an
        // older queued send is still in the inbox. Text matching must release
        // the delivered bubble; count-based FIFO dropped the queued one.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "queued first".into(), false, true);
        sends.push("a".into(), "delivered second".into(), true, false);
        let fresh = vec![
            user_entry(
                "[t]\nFrom: Alice (human user)\nType: Standard\n*** PRIORITY MESSAGE ***\n\ndelivered second",
            ),
            HistoryEntry {
                origin: None,
                msg_type: None,
                from: Some("self".to_string()),
                ..user_entry("not a user row")
            },
        ];
        let texts = user_row_texts(&fresh, OWN);
        assert_eq!(texts.len(), 1, "non-user rows don't release bubbles");
        assert_eq!(sends.reconcile_fresh("a", &texts), 1);
        let left = sends.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].payload, "queued first");
        assert!(left[0].queued, "the still-queued bubble keeps Sending…");
    }

    #[test]
    fn drain_releases_attachment_marker_bubble_via_fallback() {
        // The runtime splits marker-bearing text into parts with the markers
        // removed, so the finalized row's first text part is only the
        // pre-marker prefix — the drain's fallback releases the bubble.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "see [attachment:1] please".into(), true, false);
        let fresh = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n*** PRIORITY MESSAGE ***\n\nsee",
        )];
        let texts = user_row_texts(&fresh, OWN);
        assert_eq!(sends.reconcile_fresh("a", &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn drain_releases_masked_credential_bubble_via_fallback() {
        // Credential rows are redacted + Q/A-framed server-side and never
        // equal the masked bubble; the drain must still reconcile it.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "\u{1F512} \u{2022}\u{2022}".into(), true, false);
        let fresh = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n*** PRIORITY MESSAGE ***\n\nQuestion: token?\n\nAnswer: [credential provided]",
        )];
        let texts = user_row_texts(&fresh, OWN);
        assert_eq!(sends.reconcile_fresh("a", &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn reopen_releases_reframed_answer_row_drained_while_card_closed() {
        // Card-closed answer: on reopen the reframed row comes out of the SSE
        // buffer (fresh) amid old REST rows (stale). reconcile_initial must
        // release the masked bubble; a match-only pass would ghost it forever.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "\u{1F512} \u{2022}\u{2022}".into(), true, false);
        let rest_batch = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n\nearlier message",
        )];
        let drained = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n*** PRIORITY MESSAGE ***\n\nQuestion: token?\n\nAnswer: [credential provided]",
        )];
        let stale = user_row_texts(&rest_batch, OWN);
        let fresh = user_row_texts(&drained, OWN);
        assert_eq!(sends.reconcile_initial("a", &fresh, &stale), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn split_partitions_rest_rows_stale_and_drained_rows_fresh() {
        let batch = vec![user_entry_seq("old row", 1)];
        let pending = vec![user_entry_seq("new row", 2)];
        let (fresh, stale) = split_reconcile_texts(&batch, &pending, OWN);
        assert_eq!(fresh, vec!["new row".to_string()]);
        assert_eq!(stale, vec!["old row".to_string()]);
    }

    #[test]
    fn split_drops_rest_copy_of_a_row_the_drain_also_returned() {
        // REST already holds the drained row (same seq): only the fresh copy
        // survives, so one physical row can't consume two identical bubbles.
        let batch = vec![user_entry_seq("hello", 5), user_entry_seq("old", 1)];
        let pending = vec![user_entry_seq("hello", 5)];
        let (fresh, stale) = split_reconcile_texts(&batch, &pending, OWN);
        assert_eq!(fresh, vec!["hello".to_string()]);
        assert_eq!(stale, vec!["old".to_string()]);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "hello".into(), true, false);
        sends.push("a".into(), "hello".into(), false, true);
        assert_eq!(sends.reconcile_initial("a", &fresh, &stale), 1);
        let left = sends.for_agent("a");
        assert_eq!(left.len(), 1);
        assert!(left[0].queued, "the still-queued duplicate survives");
    }

    #[test]
    fn split_dedups_same_seq_duplicates_within_the_drain() {
        // Double-emitted SSE row: one fresh copy, so a replay can't trigger an
        // extra fallback release of an unrelated bubble.
        let pending = vec![user_entry_seq("hi", 7), user_entry_seq("hi", 7)];
        let (fresh, stale) = split_reconcile_texts(&[], &pending, OWN);
        assert_eq!(fresh, vec!["hi".to_string()]);
        assert!(stale.is_empty());
    }

    #[test]
    fn split_keeps_distinct_none_seq_rows_on_both_sides() {
        // None-seq drained duplicates (older runtimes) have no identity to
        // dedup on: both stay fresh; a non-equal REST row stays stale.
        let batch = vec![HistoryEntry {
            origin: None,
            msg_type: None,
            seq: None,
            ..user_entry("old")
        }];
        let pending = vec![
            HistoryEntry {
                origin: None,
                msg_type: None,
                seq: None,
                ..user_entry("new")
            },
            HistoryEntry {
                origin: None,
                msg_type: None,
                seq: None,
                ..user_entry("new")
            },
        ];
        let (fresh, stale) = split_reconcile_texts(&batch, &pending, OWN);
        assert_eq!(fresh, vec!["new".to_string(), "new".to_string()]);
        assert_eq!(stale, vec!["old".to_string()]);
    }

    #[test]
    fn split_drops_rest_copy_of_a_legacy_row_the_drain_also_returned() {
        // Legacy seq-less runtime: the same physical row in REST and the drain
        // must yield one fresh text — one row consumed by equality per drained
        // copy, so identical bubbles can't be double-consumed.
        let row = HistoryEntry {
            origin: None,
            msg_type: None,
            seq: None,
            ..user_entry("hello")
        };
        let batch = vec![
            row.clone(),
            row.clone(),
            HistoryEntry {
                origin: None,
                msg_type: None,
                seq: None,
                ..user_entry("old")
            },
        ];
        let pending = vec![row.clone()];
        let (fresh, stale) = split_reconcile_texts(&batch, &pending, OWN);
        assert_eq!(fresh, vec!["hello".to_string()]);
        assert_eq!(
            stale,
            vec!["hello".to_string(), "old".to_string()],
            "only one REST copy is knocked out per drained row"
        );
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "hello".into(), true, false);
        sends.push("a".into(), "hello".into(), false, true);
        assert_eq!(
            sends.reconcile_initial("a", &fresh, &["old".to_string()]),
            1
        );
        assert!(
            sends.for_agent("a")[0].queued,
            "the still-queued duplicate bubble survives"
        );
    }

    #[test]
    fn reopen_releases_reframed_bubble_invalidated_while_card_closed() {
        // Compaction with the card closed clears the SSE buffer; the reframed
        // row's fresh evidence must survive via lost_fresh or the masked
        // bubble ghosts forever (not failed, so no Dismiss).
        let mut stream = HistoryStreamState::default();
        stream.push(
            "a".into(),
            user_entry_seq(
                "[t]\nFrom: Alice (human user)\nType: Standard\n*** PRIORITY MESSAGE ***\n\nQuestion: token?\n\nAnswer: [credential provided]",
                42,
            ),
        );
        stream.invalidate("a");
        let pending = stream.take("a");
        assert!(pending.is_empty(), "invalidation cleared the buffer");
        let evidence: Vec<HistoryEntry> = stream
            .take_lost_fresh("a")
            .into_iter()
            .chain(pending)
            .collect();
        // Post-compaction REST no longer contains the reframed row.
        let batch = vec![user_entry_seq(
            "[t]\nFrom: Alice (human user)\nType: Standard\n\nearlier message",
            50,
        )];
        let (fresh, stale) = split_reconcile_texts(&batch, &evidence, OWN);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "\u{1F512} \u{2022}\u{2022}".into(), true, false);
        assert_eq!(sends.reconcile_initial("a", &fresh, &stale), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn user_row_without_text_part_still_counts_and_reconciles() {
        // Attachment-only rows have no text part; they must still count as a
        // fresh row so their bubble releases instead of ghosting.
        let entry = HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "user".to_string(),
            content: json!([{ "Binary": { "filename": "shot.png" } }]),
            created_at: 100.0,
            seq: Some(9),
            from: Some("user:u1:Alice".to_string()),
        };
        let texts = user_row_texts(&[entry], OWN);
        assert_eq!(texts, vec![String::new()]);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "[attachment:1]".into(), true, false);
        assert_eq!(sends.reconcile_fresh("a", &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn delivered_bubble_reconciles_when_its_row_is_present() {
        // Legacy envelope shape (pre-urgency `Type: Priority`) — old history
        // rows persist it, so reconcile must stay shape-agnostic.
        let batch = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Priority\n*** PRIORITY MESSAGE ***\n\nhi there",
        )];
        let texts = user_row_texts(&batch, OWN);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "hi there".into(), true, false);
        assert_eq!(sends.reconcile_initial("a", &[], &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }
}
