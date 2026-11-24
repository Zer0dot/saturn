use super::super::{db_error, error_response, AppState};
use crate::db::{self, ReservedMessageError};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{hash_map::Entry, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(30);
const MAX_PER_USER: usize = 16;
const MAX_PER_CANVAS: usize = 256;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Serialize))]
#[serde(deny_unknown_fields)]
pub(super) struct ReservationRequest {
    #[serde(
        default,
        deserialize_with = "deserialize_present_string",
        skip_serializing_if = "Option::is_none"
    )]
    callback_id: Option<String>,
}

#[derive(Serialize)]
struct ReservationResponse {
    message_id: String,
}

pub(super) fn deserialize_present_string<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

pub(super) fn invalid() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "reservation_invalid",
        "Reservation is missing, expired, used, or ineligible for this send",
    )
}

fn collision() -> Response {
    error_response(
        StatusCode::CONFLICT,
        "reservation_collision",
        "Reserved message ID already exists",
    )
}

pub(super) fn delivery_error(error: ReservedMessageError) -> Response {
    match error {
        ReservedMessageError::Invalid => invalid(),
        ReservedMessageError::Collision => collision(),
        ReservedMessageError::Database(error) => db_error(error),
    }
}

#[derive(Clone, Default)]
pub(super) struct Reservations(Arc<Mutex<ReservationTable>>);

#[derive(Default)]
struct ReservationTable(HashMap<String, Reservation>);

struct Reservation {
    user: String,
    agent: String,
    callback: Option<String>,
    expires_at: Instant,
}

#[derive(Debug, PartialEq, Eq)]
enum IssueError {
    Capacity,
    Collision,
}

impl Reservations {
    pub(super) async fn issue(
        &self,
        state: &AppState,
        user: String,
        agent: String,
        body: ReservationRequest,
    ) -> Response {
        match db::is_active_message_recipient(&state.pool, &agent).await {
            Ok(true) => {}
            Ok(false) => return invalid(),
            Err(error) => return db_error(error),
        }
        if let Some(callback) = &body.callback_id {
            match db::get_reservable_callback(&state.pool, callback, &agent, &user).await {
                Ok(Some(_)) => {}
                Ok(None) => return invalid(),
                Err(error) => return db_error(error),
            }
        }
        let issued = self
            .0
            .lock()
            .unwrap()
            .insert(user, agent, body.callback_id, Instant::now());
        match issued {
            Ok(message_id) => (
                StatusCode::CREATED,
                Json(ReservationResponse { message_id }),
            )
                .into_response(),
            Err(IssueError::Capacity) => error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "reservation_capacity",
                "Too many pending message reservations",
            ),
            Err(IssueError::Collision) => collision(),
        }
    }

    pub(super) fn claim(
        &self,
        message_id: &str,
        user: &str,
        agent: &str,
        callback: Option<&str>,
    ) -> bool {
        self.0
            .lock()
            .unwrap()
            .claim(message_id, user, agent, callback, Instant::now())
    }
}

impl ReservationTable {
    fn insert(
        &mut self,
        user: String,
        agent: String,
        callback: Option<String>,
        now: Instant,
    ) -> Result<String, IssueError> {
        let entries = &mut self.0;
        entries.retain(|_, entry| now < entry.expires_at);
        if entries.len() >= MAX_PER_CANVAS
            || entries.values().filter(|entry| entry.user == user).count() >= MAX_PER_USER
        {
            return Err(IssueError::Capacity);
        }
        let message_id = Uuid::new_v4().to_string();
        let Entry::Vacant(entry) = entries.entry(message_id.clone()) else {
            return Err(IssueError::Collision);
        };
        entry.insert(Reservation {
            user,
            agent,
            callback,
            expires_at: now + TTL,
        });
        Ok(message_id)
    }

    fn claim(
        &mut self,
        message_id: &str,
        user: &str,
        agent: &str,
        callback: Option<&str>,
        now: Instant,
    ) -> bool {
        let entries = &mut self.0;
        if entries.get(message_id).is_some_and(|entry| {
            now < entry.expires_at
                && entry.user == user
                && entry.agent == agent
                && entry.callback.as_deref() == callback
        }) {
            entries.remove(message_id);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn issue(table: &mut ReservationTable, user: &str, now: Instant) -> Result<String, IssueError> {
        table.insert(user.into(), "agent".into(), None, now)
    }

    #[test]
    fn reservation_expires_at_deadline_and_frees_capacity() {
        let mut table = ReservationTable::default();
        let now = Instant::now();
        let id = issue(&mut table, "user", now).unwrap();
        for _ in 1..MAX_PER_USER {
            issue(&mut table, "user", now).unwrap();
        }
        assert_eq!(issue(&mut table, "user", now), Err(IssueError::Capacity));
        assert!(!table.claim(&id, "user", "agent", None, now + TTL));
        assert!(issue(&mut table, "user", now + TTL).is_ok());
    }

    #[test]
    fn reservations_share_canvas_capacity_and_release_it_on_claim() {
        let mut table = ReservationTable::default();
        let now = Instant::now();
        let id = issue(&mut table, "user", now).unwrap();
        for n in 1..MAX_PER_CANVAS {
            issue(&mut table, &n.to_string(), now).unwrap();
        }
        assert_eq!(issue(&mut table, "new", now), Err(IssueError::Capacity));
        assert!(table.claim(&id, "user", "agent", None, now));
        assert!(issue(&mut table, "new", now).is_ok());
        assert!(!table.claim(&id, "user", "agent", None, now));
    }

    proptest! {
        #[test]
        fn reservation_wire_round_trips(callback_id in prop::option::of(any::<String>())) {
            let request = ReservationRequest { callback_id: callback_id.clone() };
            let encoded = serde_json::to_value(request).unwrap();
            let decoded: ReservationRequest = serde_json::from_value(encoded).unwrap();
            prop_assert_eq!(decoded.callback_id, callback_id);
        }

        #[test]
        fn reservation_allows_one_exact_binding(
            attempts in prop::collection::vec((any::<bool>(), any::<bool>(), any::<bool>()), 0..32),
        ) {
            let now = Instant::now();
            let mut table = ReservationTable::default();
            let id = table.insert("user".into(), "agent".into(), Some("callback".into()), now).unwrap();
            let mut used = false;
            for (user, agent, callback) in attempts {
                let exact = user && agent && callback;
                let claimed = table.claim(
                    &id,
                    if user { "user" } else { "other" },
                    if agent { "agent" } else { "other" },
                    callback.then_some("callback"),
                    now,
                );
                prop_assert_eq!(claimed, exact && !used);
                used |= exact;
            }
            prop_assert_eq!(table.claim(&id, "user", "agent", Some("callback"), now), !used);
        }
    }
}
