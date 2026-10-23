//! Check captured ownership at first poll, BEFORE constructing/polling transport.
//! Admission at event time alone is insufficient when the executor is held.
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
        rc::Rc,
        task::{Context, Poll, Waker},
    };

    #[test]
    fn held_executor_then_invalidated_owner_dispatches_zero_mutations_including_secrets() {
        for operation in [
            "create",
            "send",
            "ordinary-answer",
            "protected-answer",
            "ask",
            "upload",
            "delete",
        ] {
            let current = Rc::new(Cell::new(true));
            let calls = Cell::new(0);
            // This is the same wrapper used by each real mutation boundary.
            let mut held = Box::pin(if_current(
                || current.get(),
                || async {
                    calls.set(calls.get() + 1);
                    "protected payload would only be captured by this transport closure"
                },
            ));
            current.set(false); // auth/unmount/selection/job/capability invalidated before first poll
            let waker = Waker::noop();
            assert!(
                matches!(
                    held.as_mut().poll(&mut Context::from_waker(waker)),
                    Poll::Ready(None)
                ),
                "{operation}"
            );
            assert_eq!(calls.get(), 0, "{operation}");
        }
    }

    #[test]
    fn replaced_upload_serial_is_checked_at_first_poll() {
        let serial = Cell::new(1);
        let calls = Cell::new(0);
        let mut held = Box::pin(if_current(
            || serial.get() == 1,
            || async {
                calls.set(1);
            },
        ));
        serial.set(2);
        let waker = Waker::noop();
        assert!(matches!(
            held.as_mut().poll(&mut Context::from_waker(waker)),
            Poll::Ready(None)
        ));
        assert_eq!(calls.get(), 0);
    }
    #[test]
    fn captured_ticket_rejects_auth_identity_aba_before_transport_factory() {
        use std::cell::RefCell;
        let flow = RefCell::new(super::super::flow::Flow::default());
        flow.borrow_mut().sync_user(Some("alice".into()));
        let key = flow.borrow().new_key.clone();
        let ticket = flow.borrow_mut().begin(&key, true).unwrap();
        let calls = Cell::new(0);
        let mut held = Box::pin(if_current(
            || flow.borrow().current(&ticket),
            || async {
                calls.set(1);
            },
        ));
        flow.borrow_mut().sync_user(None);
        flow.borrow_mut().sync_user(Some("alice".into()));
        let waker = Waker::noop();
        assert!(matches!(
            held.as_mut().poll(&mut Context::from_waker(waker)),
            Poll::Ready(None)
        ));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn removed_upload_job_never_constructs_a_transport_request() {
        use std::{cell::RefCell, collections::HashMap};
        let jobs = RefCell::new(HashMap::from([(1_usize, 7_u64)]));
        let calls = Cell::new(0);
        let mut held = Box::pin(if_current(
            || jobs.borrow().get(&1) == Some(&7),
            || async {
                calls.set(1);
            },
        ));
        jobs.borrow_mut().remove(&1);
        let waker = Waker::noop();
        assert!(matches!(
            held.as_mut().poll(&mut Context::from_waker(waker)),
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
