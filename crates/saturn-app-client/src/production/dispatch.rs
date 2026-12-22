//! Checks ownership at first poll, before the transport future is built.
//! No await is allowed between this check and creating the mutation.
use std::future::Future;

pub(super) async fn if_current<T, F: Future<Output = T>>(
    current: impl FnOnce() -> bool,
    request: impl FnOnce() -> F,
) -> Option<T> {
    if !current() {
        return None;
    }
    Some(request().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        task::{Context, Poll, Waker},
    };

    #[test]
    fn held_executor_then_invalidated_owner_dispatches_zero_mutations() {
        let current = Cell::new(true);
        let calls = Cell::new(0);
        let mut held = Box::pin(if_current(
            || current.get(),
            || async {
                calls.set(calls.get() + 1);
            },
        ));
        current.set(false);
        assert!(matches!(
            held.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(None)
        ));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn invalidation_during_create_await_blocks_the_later_send_boundary() {
        let current = Cell::new(true);
        let created = Cell::new(0);
        let sent = Cell::new(0);
        let first = Cell::new(true);
        let mut pipeline = Box::pin(async {
            let response = if_current(
                || current.get(),
                || async {
                    created.set(created.get() + 1);
                    std::future::poll_fn(|_| {
                        if first.replace(false) {
                            Poll::Pending
                        } else {
                            Poll::Ready("server-id")
                        }
                    })
                    .await
                },
            )
            .await;
            assert_eq!(response, Some("server-id"));
            if_current(
                || current.get(),
                || async {
                    sent.set(sent.get() + 1);
                },
            )
            .await
        });
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(pipeline.as_mut().poll(&mut cx).is_pending());
        assert_eq!(created.get(), 1);
        current.set(false);
        assert!(matches!(pipeline.as_mut().poll(&mut cx), Poll::Ready(None)));
        assert_eq!(sent.get(), 0);
    }
}
