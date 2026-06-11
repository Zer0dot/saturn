use super::AppState;
use crate::events::SystemEvent;
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::get;
use futures_core::Stream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/events", get(sse_handler))
}

async fn sse_handler(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>> {
    let rx = state.events.subscribe();
    // On `Lagged(n)`, terminate the SSE stream. The client's reconnect logic
    // (exponential backoff, then bootstrap via `/graph`) reconciles state
    // cleanly. Silently dropping the lagged events would leave the client
    // with stale truth — e.g. a missed `agent.terminated` leaves an
    // ephemeral node forever-rendered as "executing" until the user
    // refreshes. Forcing reconnect is cheap (one HTTP round-trip + one
    // `/graph` fetch) and the alternative is silent state drift.
    let stream = BroadcastStream::new(rx)
        .map_while(|result| match result {
            Ok(event) => Some(event),
            Err(BroadcastStreamRecvError::Lagged(n)) => {
                tracing::warn!(
                    lagged = n,
                    "SSE subscriber lagged, closing stream to force client reconnect+resync"
                );
                None
            }
        })
        .map(|event: SystemEvent| {
            let name = event.event_name().to_string();
            Ok(Event::default()
                .event(name)
                .json_data(&event)
                .unwrap_or_else(|_| Event::default().data("error")))
        });

    Sse::new(stream).keep_alive(KeepAlive::default())
}
