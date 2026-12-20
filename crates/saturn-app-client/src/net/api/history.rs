use std::{cell::RefCell, collections::HashMap, rc::Rc};

use futures_util::future::{FutureExt, LocalBoxFuture, Shared};

use crate::models::{HistoryEntry, HistoryEpoch};

use super::{api_call, get, BASE_URL};

type HistoryResponse = Result<Vec<HistoryEntry>, String>;
type HistoryFuture = Shared<LocalBoxFuture<'static, HistoryResponse>>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HistoryRequest {
    pub agent_id: String,
    pub epoch: HistoryEpoch,
    pub limit: u32,
    pub offset: u32,
    pub before_seq: Option<i64>,
}

impl HistoryRequest {
    fn normalized(mut self) -> Self {
        if self.before_seq.is_some() {
            self.offset = 0;
        }
        self
    }
}

#[derive(Default)]
struct Requests {
    next_id: u64,
    in_flight: HashMap<HistoryRequest, (u64, HistoryFuture)>,
}

/// Coalesces identical in-flight ranges within one tab and freshness epoch.
#[derive(Clone, Default)]
pub struct HistoryRequests(Rc<RefCell<Requests>>);

impl HistoryRequests {
    fn begin(
        &self,
        key: &HistoryRequest,
        fetch: impl FnOnce() -> HistoryFuture,
    ) -> (u64, HistoryFuture, bool) {
        let key = key.clone().normalized();
        let mut requests = self.0.borrow_mut();
        if let Some((id, future)) = requests.in_flight.get(&key) {
            return (*id, future.clone(), false);
        }
        requests
            .in_flight
            .retain(|request, _| request.epoch.session == key.epoch.session);
        requests.next_id += 1;
        let id = requests.next_id;
        let future = fetch();
        requests.in_flight.insert(key.clone(), (id, future.clone()));
        (id, future, true)
    }

    fn finish(&self, key: &HistoryRequest, id: u64) {
        let key = key.clone().normalized();
        let mut requests = self.0.borrow_mut();
        if requests
            .in_flight
            .get(&key)
            .is_some_and(|(current, _)| *current == id)
        {
            requests.in_flight.remove(&key);
        }
    }

    pub async fn load(&self, key: HistoryRequest) -> HistoryResponse {
        let (id, future, fresh) =
            self.begin(&key, || fetch_history(key.clone()).boxed_local().shared());
        if fresh {
            let requests = self.clone();
            let key = key.clone();
            let future = future.clone();
            // Navigation may drop the waiter; finish and release the request anyway.
            wasm_bindgen_futures::spawn_local(async move {
                let _ = future.await;
                requests.finish(&key, id);
            });
        }
        let response = future.await;
        self.finish(&key, id);
        response
    }
}

async fn fetch_history(request: HistoryRequest) -> HistoryResponse {
    let HistoryRequest {
        agent_id,
        limit,
        offset,
        before_seq,
        ..
    } = request;
    let agent_id = saturn_app_client::canvas::encode_path_segment(&agent_id);
    let page = before_seq.map_or_else(
        || format!("offset={offset}"),
        |seq| format!("before_seq={seq}"),
    );
    let mut entries: Vec<HistoryEntry> = api_call(
        get(&format!(
            "{BASE_URL}/agents/{agent_id}/history?limit={limit}&{page}&order=desc"
        )),
        None,
        "fetch_history",
        false,
    )
    .await?;
    entries.reverse();
    Ok(entries)
}

/// One raw stored-history page, newest first, for the read-only transcript viewer.
/// Rows are returned exactly as the server stamps them (no `HistoryEntry` projection).
pub async fn fetch_stored_history_page(
    agent_id: &str,
    limit: u32,
    before_seq: Option<i64>,
) -> Result<Vec<serde_json::Value>, String> {
    let agent = String::from(js_sys::encode_uri_component(agent_id));
    let page = before_seq.map_or_else(String::new, |seq| format!("&before_seq={seq}"));
    api_call(
        get(&format!(
            "{BASE_URL}/agents/{agent}/history?limit={limit}&order=desc{page}"
        )),
        None,
        "fetch_stored_history_page",
        true,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> HistoryRequest {
        HistoryRequest {
            agent_id: "a".into(),
            epoch: HistoryEpoch {
                session: 1,
                revision: 0,
            },
            limit: 50,
            offset: 0,
            before_seq: None,
        }
    }

    #[test]
    fn duplicate_waiters_share_fetch_but_epochs_agents_and_ranges_do_not() {
        let requests = HistoryRequests::default();
        let calls = std::cell::Cell::new(0);
        let fetch = || {
            calls.set(calls.get() + 1);
            async { Ok(Vec::new()) }.boxed_local().shared()
        };
        let (id, first, fresh) = requests.begin(&key(), fetch);
        assert!(fresh);
        let (_, second, fresh) = requests.begin(&key(), fetch);
        assert!(!fresh);
        assert_eq!(calls.get(), 1);
        assert!(first.now_or_never().unwrap().unwrap().is_empty());
        assert!(second.now_or_never().unwrap().unwrap().is_empty());
        requests.finish(&key(), id);
        let (next_id, _, _) = requests.begin(&key(), fetch);
        requests.finish(&key(), id);
        assert_eq!(requests.0.borrow().in_flight[&key()].0, next_id);
        for different in [
            HistoryRequest {
                agent_id: "b".into(),
                ..key()
            },
            HistoryRequest {
                before_seq: Some(10),
                ..key()
            },
            HistoryRequest {
                epoch: HistoryEpoch {
                    revision: 1,
                    ..key().epoch
                },
                ..key()
            },
            HistoryRequest {
                epoch: HistoryEpoch {
                    session: 2,
                    ..key().epoch
                },
                ..key()
            },
        ] {
            assert!(requests.begin(&different, fetch).2);
        }
        assert_eq!(calls.get(), 6);
        assert_eq!(requests.0.borrow().in_flight.len(), 1);
    }
    #[test]
    fn cursor_waiters_ignore_offsets_that_do_not_change_the_wire_range() {
        let requests = HistoryRequests::default();
        let calls = std::cell::Cell::new(0);
        let fetch = || {
            calls.set(calls.get() + 1);
            async { Ok(Vec::new()) }.boxed_local().shared()
        };
        let first = HistoryRequest {
            before_seq: Some(123),
            offset: 50,
            ..key()
        };
        let second = HistoryRequest {
            offset: 51,
            ..first.clone()
        };
        let (id, _, _) = requests.begin(&first, fetch);
        assert!(!requests.begin(&second, fetch).2);
        assert_eq!(calls.get(), 1);
        requests.finish(&second, id);
        assert!(requests.0.borrow().in_flight.is_empty());
        let offset_only = HistoryRequest {
            offset: 50,
            ..key()
        };
        let _ = requests.begin(&offset_only, fetch);
        assert!(
            requests
                .begin(
                    &HistoryRequest {
                        offset: 51,
                        ..offset_only
                    },
                    fetch
                )
                .2
        );
        assert_eq!(calls.get(), 3);
    }
}
