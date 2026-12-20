use super::{db_error, default_limit, error_response, prepare_entries, AppState};
use crate::{api::auth::CurrentUser, db};
use axum::extract::{rejection::JsonRejection, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashSet, sync::LazyLock};

// Import replaces the database only across runtime restarts.
static BOOT: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SyncRequest {
    checkpoint: Option<Checkpoint>,
    before_seq: Option<String>,
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    receipt_ids: Vec<String>,
}

#[derive(Serialize)]
struct SyncResponse {
    mode: &'static str,
    checkpoint: Checkpoint,
    older_cursor: Option<String>,
    rows: Vec<Value>,
    receipts: std::collections::HashMap<String, String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    boot: String,
    seq: String,
}

fn cursor(raw: &str) -> Option<i64> {
    raw.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| raw.parse().ok())?
}

impl SyncRequest {
    fn validate(&self) -> Option<(Option<i64>, Option<i64>)> {
        if !(10..=50).contains(&self.limit)
            || self.receipt_ids.len() > 32
            || self
                .receipt_ids
                .iter()
                .any(|id| !(1..=128).contains(&id.len()))
            || self.receipt_ids.iter().collect::<HashSet<_>>().len() != self.receipt_ids.len()
        {
            return None;
        }
        let Some(checkpoint) = &self.checkpoint else {
            return self.before_seq.is_none().then_some((None, None));
        };
        if checkpoint.boot.is_empty() {
            return None;
        }
        let seq = cursor(&checkpoint.seq)?;
        let before = match &self.before_seq {
            Some(raw) => Some(cursor(raw).filter(|n| (1..=seq).contains(n))?),
            None => None,
        };
        Some(((checkpoint.boot == *BOOT).then_some(seq), before))
    }
}

pub(super) async fn sync(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<SyncRequest>, JsonRejection>,
) -> Response {
    if headers
        .get_all("saturn-history-viewer")
        .iter()
        .any(|value| value.as_bytes() != user.id.as_bytes())
    {
        return error_response(
            StatusCode::FORBIDDEN,
            "viewer_changed",
            "History viewer changed",
        );
    }
    let invalid = || {
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid history sync request",
        )
    };
    let Ok(Json(request)) = body else {
        return invalid();
    };
    let Some((anchor, before)) = request.validate() else {
        return invalid();
    };
    let delta = match db::sync_history(
        &state.pool,
        &id,
        &user.id,
        anchor,
        before,
        request.limit as usize,
        &request.receipt_ids,
    )
    .await
    {
        Ok(Some(delta)) => delta,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
    };
    let rows = match prepare_entries(&state, delta.rows, true).await {
        Ok(rows) => rows,
        Err(response) => return response,
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(SyncResponse {
            mode: delta.mode,
            checkpoint: Checkpoint {
                boot: BOOT.clone(),
                seq: delta.checkpoint.to_string(),
            },
            older_cursor: delta.older_cursor.map(|seq| seq.to_string()),
            rows,
            receipts: delta.receipts,
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn cursors_are_unsigned_decimal_within_sqlite_range(seq in any::<u64>()) {
            prop_assert_eq!(cursor(&seq.to_string()), i64::try_from(seq).ok());
            prop_assert_eq!(cursor(&format!("+{seq}")), None);
            prop_assert_eq!(cursor(&format!("-{seq}")), None);
        }
    }
}
