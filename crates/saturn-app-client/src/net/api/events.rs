use serde::Deserialize;

use super::{put, with_timeout, ApiError};
use crate::models::SubscriptionRequest;

/// Replaces a connection's detail subscriptions and returns the accepted ids.
/// `Err` holds the refusal status, or `None` when nothing usable came back.
pub async fn put_subscriptions(request: &SubscriptionRequest) -> Result<Vec<String>, Option<u16>> {
    #[derive(Deserialize)]
    struct Accepted {
        agent_ids: Vec<String>,
    }
    let reply = put("events/subscriptions")
        .body(serde_json::json!(request))
        .json::<Accepted, ApiError>("put_subscriptions");
    match with_timeout(reply).await {
        Some(Ok(reply)) => Ok(reply.agent_ids),
        Some(Err(error)) => Err(error.status()),
        None => Err(None),
    }
}
