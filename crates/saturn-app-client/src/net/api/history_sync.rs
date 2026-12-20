use std::collections::HashMap;

use dioxus::prelude::{Signal, WritableExt};
use futures_util::future::{select, Either};
use gloo_timers::future::TimeoutFuture;
use serde::{de, Deserialize};
use serde_json::json;
use web_sys::{AbortController, RequestRedirect};

use super::{fetch_me, post, AuthError, BASE_URL};
use crate::models::{
    history_now_ms, CurrentUserState, HistoryCheckpoint, HistoryEntry, HistoryMode,
    HistorySyncError, HistorySyncRequest, HistorySyncResponse, ReceiptStatus, User,
};
use HistorySyncError::{Denied, Invalid, Transient};

pub fn history_sync_enabled(session: &CurrentUserState) -> bool {
    session
        .user
        .as_ref()
        .is_some_and(|user| session.history_sync_viewer.as_ref() == Some(&user.id))
}

pub fn history_sync_denied(mut session: Signal<CurrentUserState>) {
    let now = history_now_ms();
    {
        let mut user = session.write();
        if user.user.take().is_none() {
            return;
        }
        user.bootstrap_complete = false;
        user.history_sync_viewer = None;
    }
    wasm_bindgen_futures::spawn_local(async move {
        let result = match select(Box::pin(fetch_me()), TimeoutFuture::new(10_000)).await {
            Either::Left((result, _)) => result,
            Either::Right(_) => Err(AuthError::Unauthorized),
        };
        if let Ok(mut user) = session.try_write() {
            finish_recheck(&mut user, result, now);
        }
    });
}

fn finish_recheck(
    session: &mut CurrentUserState,
    result: Result<(User, bool), AuthError>,
    now: u64,
) {
    if session.bootstrap_complete || session.user.is_some() {
        return;
    }
    session.bootstrap_complete = true;
    session.loading = false;
    // A successful /me must not loop on a persistently denied POST.
    match result {
        Ok((user, true))
            if session
                .history_denied_at
                .is_none_or(|last| now.saturating_sub(last) >= 30_000) =>
        {
            session.sign_in(user, true);
            session.history_denied_at = Some(now);
        }
        _ => session.error = Some("Session changed. Please sign in again.".into()),
    }
}

struct Cancel(AbortController);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn sync_history(
    agent: &str,
    viewer: &str,
    request: HistorySyncRequest,
) -> Result<HistorySyncResponse, HistorySyncError> {
    if matches!(agent, "" | "." | "..") {
        return Err(Invalid);
    }
    if viewer.is_empty() || !viewer.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Denied);
    }
    let agent = saturn_app_client::canvas::encode_path_segment(agent);
    let cancel = Cancel(AbortController::new().map_err(|_| Transient)?);
    let req = post(&format!("{BASE_URL}/agents/{agent}/history/sync"))
        .header("Saturn-History-Viewer", viewer)
        .redirect(RequestRedirect::Error)
        .abort_signal(Some(&cancel.0.signal()))
        .json(&body(&request)?)
        .map_err(|_| Invalid)?;
    let fetch = async {
        let response = req.send().await.map_err(|_| Transient)?;
        check_status(response.status())?;
        let text = response.text().await.map_err(|_| Transient)?;
        decode(&request, &text)
    };
    match select(Box::pin(fetch), TimeoutFuture::new(10_000)).await {
        Either::Left((result, _)) => result,
        Either::Right(_) => Err(Transient),
    }
}

fn check_status(status: u16) -> Result<(), HistorySyncError> {
    match status {
        200 => Ok(()),
        401 | 403 | 410 => Err(Denied),
        400 | 404 | 413 | 422 => Err(Invalid),
        _ => Err(Transient),
    }
}

fn body(request: &HistorySyncRequest) -> Result<serde_json::Value, HistorySyncError> {
    let ids = &request.receipt_ids;
    if !(10..=50).contains(&request.limit)
        || ids.len() > 32
        || ids
            .iter()
            .enumerate()
            .any(|(i, id)| !(1..=128).contains(&id.len()) || ids[..i].contains(id))
        || request
            .checkpoint
            .as_ref()
            .is_some_and(|c| c.seq < 0 || c.boot.is_empty())
        || request.before_seq.is_some_and(|b| {
            request
                .checkpoint
                .as_ref()
                .is_none_or(|c| !(1..=c.seq).contains(&b))
        })
    {
        return Err(Invalid);
    }
    Ok(json!({
        "checkpoint": request.checkpoint.as_ref().map(|c| json!({"boot": c.boot, "seq": c.seq.to_string()})),
        "before_seq": request.before_seq.map(|seq| seq.to_string()),
        "limit": request.limit,
        "receipt_ids": ids,
    }))
}

#[derive(Deserialize)]
struct WireCheckpoint {
    boot: String,
    seq: String,
}

#[derive(Deserialize)]
struct Page {
    mode: HistoryMode,
    checkpoint: WireCheckpoint,
    rows: Vec<HistoryEntry>,
    #[serde(deserialize_with = "Option::deserialize")]
    older_cursor: Option<String>,
    #[serde(deserialize_with = "receipts")]
    receipts: HashMap<String, ReceiptStatus>,
}

fn receipts<'de, D: de::Deserializer<'de>>(
    d: D,
) -> Result<HashMap<String, ReceiptStatus>, D::Error> {
    struct Receipts;
    impl<'de> de::Visitor<'de> for Receipts {
        type Value = HashMap<String, ReceiptStatus>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a map of receipt statuses")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut result = HashMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if result.len() == 32 || result.insert(key, value).is_some() {
                    return Err(de::Error::custom("invalid receipt batch"));
                }
            }
            Ok(result)
        }
    }
    d.deserialize_map(Receipts)
}

fn cursor(text: &str) -> Result<i64, HistorySyncError> {
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Transient);
    }
    text.parse().map_err(|_| Transient)
}

fn decode(
    request: &HistorySyncRequest,
    text: &str,
) -> Result<HistorySyncResponse, HistorySyncError> {
    // Keep SQLite integers out of JS Number, including numeric row sequences.
    let Page {
        mode,
        checkpoint,
        rows,
        older_cursor,
        receipts,
    } = serde_json::from_str(text).map_err(|_| Transient)?;
    let checkpoint = HistoryCheckpoint {
        seq: cursor(&checkpoint.seq)?,
        boot: checkpoint.boot,
    };
    let older_cursor = older_cursor.as_deref().map(cursor).transpose()?;
    if checkpoint.boot.is_empty()
        || rows.len() > request.limit as usize
        || receipts.len() != request.receipt_ids.len()
        || !request
            .receipt_ids
            .iter()
            .all(|id| receipts.contains_key(id))
    {
        return Err(Transient);
    }
    let (mut lower, upper) = match (mode, request.before_seq, &request.checkpoint) {
        (HistoryMode::Replace, _, _) => (0, checkpoint.seq),
        (HistoryMode::Same, None, Some(c)) if c == &checkpoint && older_cursor.is_none() => {
            (c.seq, c.seq)
        }
        (HistoryMode::Append, None, Some(c))
            if c.boot == checkpoint.boot && c.seq < checkpoint.seq && older_cursor.is_none() =>
        {
            (c.seq, checkpoint.seq)
        }
        (HistoryMode::Older, Some(before), Some(c)) if c == &checkpoint => (0, before - 1),
        _ => return Err(Transient),
    };
    if let Some(start) = older_cursor {
        if !(1..=upper).contains(&start) {
            return Err(Transient);
        }
        lower = start - 1;
    }
    for row in &rows {
        let seq = row.seq.ok_or(Transient)?;
        if seq <= lower || seq > upper {
            return Err(Transient);
        }
        lower = seq;
    }
    // A full projected page cannot have skipped either raw boundary.
    if rows.len() == request.limit as usize
        && ((mode != HistoryMode::Older && lower != upper)
            || older_cursor.is_some_and(|start| rows[0].seq != Some(start)))
    {
        return Err(Transient);
    }
    Ok(HistorySyncResponse {
        mode,
        checkpoint,
        rows,
        older_cursor,
        receipts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn request() -> HistorySyncRequest {
        HistorySyncRequest {
            checkpoint: Some(HistoryCheckpoint {
                boot: "current".into(),
                seq: 200,
            }),
            before_seq: None,
            limit: 50,
            receipt_ids: vec!["own".into()],
        }
    }

    fn page(mode: &str, head: i64, rows: &[i64]) -> serde_json::Value {
        json!({
            "mode":mode,
            "checkpoint":{"boot":"current","seq":head.to_string()},
            "rows": rows.iter().map(|seq| json!({"role":"user","seq":seq,"created_at":0,"content":"hello"})).collect::<Vec<_>>(),
            "older_cursor":null,
            "receipts":{"own":"recorded"}
        })
    }

    proptest! {
        #[test]
        fn sparse_appends_keep_sqlite_integer_precision(head in 201i64..=i64::MAX) {
            let mut req = request();
            let p = page("append",head,&[head]);
            let result = decode(&req, &p.to_string()).unwrap();
            prop_assert_eq!(result.rows[0].seq, Some(head));
            req.checkpoint = Some(result.checkpoint);
            req.before_seq = Some(head);
            let encoded = body(&req).unwrap();
            prop_assert_eq!(&encoded["checkpoint"]["seq"], &head.to_string());
            prop_assert_eq!(&encoded["before_seq"], &head.to_string());
        }
    }

    #[test]
    fn corrupt_pages_still_advance_by_raw_boundaries() {
        let mut req = request();
        req.before_seq = Some(170);
        let mut p = page("older", 200, &[]);
        p["older_cursor"] = json!("92");
        assert_eq!(decode(&req, &p.to_string()).unwrap().older_cursor, Some(92));
        for bad in [
            json!("170"),
            json!("0"),
            json!(92),
            json!("9223372036854775808"),
            json!("+90"),
        ] {
            p["older_cursor"] = bad;
            assert_eq!(decode(&req, &p.to_string()), Err(Transient));
        }
        let mut replaced = page("replace", 5, &[]);
        replaced["checkpoint"]["boot"] = json!("new");
        assert!(decode(&req, &replaced.to_string()).is_ok());
        assert!(decode(&request(), &page("append", 201, &[]).to_string()).is_ok());
    }

    #[test]
    fn rejects_inconsistent_ranges_and_unrequested_receipts() {
        let mut req = request();
        let mut missing = page("same", 200, &[]);
        missing.as_object_mut().unwrap().remove("older_cursor");
        let mut foreign = page("same", 200, &[]);
        foreign["receipts"] = json!({"other":"unknown"});
        let mut stale = page("append", 220, &[212]);
        stale["checkpoint"]["boot"] = json!("stale");
        for bad in [
            missing,
            foreign,
            stale,
            page("same", 201, &[]),
            page("same", 200, &[200]),
            page("append", 205, &[205, 204]),
            page("append", 205, &[205, 205]),
            page("append", 205, &[200]),
            page("append", 205, &[206]),
            page("older", 200, &[]),
            page("replace", 0, &[1]),
        ] {
            assert_eq!(decode(&req, &bad.to_string()), Err(Transient));
        }
        let duplicate = page("same", 200, &[])
            .to_string()
            .replace("\"own\":", "\"own\":\"unknown\",\"own\":");
        assert_eq!(decode(&req, &duplicate), Err(Transient));
        req.before_seq = Some(120);
        for bad in [
            page("older", 201, &[100]),
            page("older", 200, &[120]),
            page("append", 201, &[201]),
        ] {
            assert_eq!(decode(&req, &bad.to_string()), Err(Transient));
        }
        req.before_seq = Some(201);
        assert_eq!(body(&req), Err(Invalid));
    }

    #[test]
    fn denied_session_cannot_downgrade_or_override_a_later_sign_in() {
        let alice = User {
            id: "alice".into(),
            ..Default::default()
        };
        let bob = User {
            id: "bob".into(),
            ..Default::default()
        };
        let mut session = CurrentUserState::default();
        finish_recheck(&mut session, Ok((alice.clone(), false)), 10);
        assert!(session.user.is_none());
        assert!(session.bootstrap_complete);
        session.sign_in(bob.clone(), false);
        finish_recheck(&mut session, Ok((alice.clone(), true)), 20);
        assert_eq!(session.user, Some(bob.clone()));
        assert!(!history_sync_enabled(&session));
        session.sign_in(alice, true);
        assert!(history_sync_enabled(&session));
        session.apply_rename(bob.clone());
        assert!(history_sync_enabled(&session));
        session.user = None;
        session.apply_rename(bob);
        assert!(session.user.is_none());
        assert!(!history_sync_enabled(&session));
    }

    #[test]
    fn persistently_denied_sync_stops_at_sign_in() {
        let mut session = CurrentUserState::default();
        let user = User {
            id: "alice".into(),
            ..Default::default()
        };
        finish_recheck(&mut session, Ok((user.clone(), true)), 100);
        assert!(history_sync_enabled(&session));
        session.bootstrap_complete = false;
        session.user = None;
        finish_recheck(&mut session, Ok((user, true)), 200);
        assert!(session.user.is_none());
        assert!(session.bootstrap_complete);
    }

    #[test]
    fn denial_is_not_a_legacy_or_retry_signal() {
        assert_eq!(check_status(401), Err(Denied));
        assert_eq!(check_status(403), Err(Denied));
        assert_eq!(check_status(404), Err(Invalid));
        assert_eq!(check_status(422), Err(Invalid));
        assert_eq!(check_status(503), Err(Transient));
    }
}
