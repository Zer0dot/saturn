//! What the runtime itself logs about a changed prefix.

use std::collections::HashMap;
use std::sync::{Mutex, Once};
use tracing::field::{Field, Visit};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

/// Alarms raised in this process, by agent.
static RAISED: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

struct Listener;

impl<S: tracing::Subscriber> Layer<S> for Listener {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        if fields.message == "A turn changed what the last one sent" {
            let mut raised = RAISED.lock().unwrap();
            *raised
                .get_or_insert_default()
                .entry(fields.agent)
                .or_default() += 1;
        }
    }
}

#[derive(Default)]
struct Fields {
    agent: String,
    message: String,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "agent_id" {
            self.agent = value.into();
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
    }
}

pub(super) fn listen() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let listener = Listener.with_filter(LevelFilter::ERROR);
        let subscriber = tracing_subscriber::registry().with(listener);
        tracing::subscriber::set_global_default(subscriber).unwrap();
    });
}

/// Takes the alarms raised for `agent`.
pub(super) fn take(agent: &str) -> usize {
    let mut raised = RAISED.lock().unwrap();
    raised.as_mut().and_then(|it| it.remove(agent)).unwrap_or(0)
}
