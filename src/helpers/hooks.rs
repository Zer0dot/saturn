use dioxus::prelude::*;

/// Returns a counter that increments every `interval_ms` milliseconds,
/// forcing a re-render so time-dependent values (e.g. `relative_time`) recompute.
pub fn use_tick(interval_ms: u32) -> u64 {
    let mut tick = use_signal(|| 0u64);
    use_future(move || async move {
        let mut count = 0u64;
        loop {
            gloo_timers::future::TimeoutFuture::new(interval_ms).await;
            count += 1;
            tick.set(count);
        }
    });
    tick()
}
