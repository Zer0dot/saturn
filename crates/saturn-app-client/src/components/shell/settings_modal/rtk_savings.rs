use dioxus::prelude::*;

use crate::helpers::hooks::use_mounted;
use crate::models::ConnectionState;
use crate::net::api::{fetch_canvas_rtk_savings, CanvasRtkSavings};

#[derive(Clone, PartialEq)]
enum SavingsView {
    Loading,
    Available(CanvasRtkSavings),
    Unavailable,
}

fn compact_count(value: u64) -> String {
    for (scale, suffix) in [
        (1_000_000_000_000, "T"),
        (1_000_000_000, "B"),
        (1_000_000, "M"),
        (1_000, "k"),
    ] {
        if value >= scale {
            return format!("{:.1}{suffix}", value as f64 / scale as f64);
        }
    }
    value.to_string()
}

#[component]
pub fn RtkSavingsRow() -> Element {
    let connection = use_context::<Signal<ConnectionState>>();
    let connected = use_memo(move || connection.read().sse_connected);
    let mounted = use_mounted();
    let mut view = use_signal(|| SavingsView::Loading);
    let mut refresh = use_signal(|| 0_u64);
    let mut ticket = use_signal(|| 0_u64);

    use_future(move || async move {
        loop {
            gloo_timers::future::TimeoutFuture::new(5_000).await;
            let next = refresh.peek().wrapping_add(1);
            refresh.set(next);
        }
    });
    use_effect(move || {
        let _ = refresh();
        let connected = connected();
        let request = ticket.peek().wrapping_add(1);
        ticket.set(request);
        if !connected {
            view.set(SavingsView::Unavailable);
            return;
        }
        if !matches!(*view.peek(), SavingsView::Available(_)) {
            view.set(SavingsView::Loading);
        }
        let mounted = mounted.clone();
        spawn(async move {
            let result = match futures_util::future::select(
                Box::pin(fetch_canvas_rtk_savings()),
                Box::pin(gloo_timers::future::TimeoutFuture::new(4_000)),
            )
            .await
            {
                futures_util::future::Either::Left((result, _)) => result,
                futures_util::future::Either::Right(_) => Err("Timed out".into()),
            };
            if !mounted.get() || *ticket.peek() != request {
                return;
            }
            view.set(match result {
                Ok(value) => SavingsView::Available(value),
                Err(_) => SavingsView::Unavailable,
            });
        });
    });

    let current = view.read().clone();
    let label = match &current {
        SavingsView::Loading => "Loading…".into(),
        SavingsView::Unavailable => "Unavailable".into(),
        SavingsView::Available(value) => {
            format!("~{} tokens", compact_count(value.estimated_saved_tokens))
        }
    };
    let title = match &current {
        SavingsView::Available(value) => format!(
            "~{} estimated stdout tokens reduced",
            value.estimated_saved_tokens
        ),
        SavingsView::Loading => "Loading the current canvas estimate".into(),
        SavingsView::Unavailable => "Estimates unavailable, not a zero total".into(),
    };
    rsx! {
        div { id: "rtk-savings-row", class: "p-4 whitespace-normal font-mono",
            div { class: "flex flex-wrap items-center justify-between gap-2",
                span { class: "text-cream text-[11px]", "RTK estimated reduction" }
                div { class: "flex items-center gap-2",
                    span { id: "rtk-savings-value", class: "text-gold text-[11px]", title, "{label}" }
                    if matches!(current, SavingsView::Unavailable) {
                        button {
                            id: "rtk-savings-retry", class: "text-gold text-[11px] underline",
                            onclick: move |_| {
                                let next = refresh.peek().wrapping_add(1);
                                refresh.set(next);
                            },
                            "Retry"
                        }
                    }
                }
            }
            p { id: "rtk-savings-qualifier", class: "text-mute text-[10px] mt-1", "Cumulative potential stdout reduction for this canvas; best effort, not model delivery or billing. Unavailable is not zero." }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_estimates_are_compact_but_zero_is_a_real_value() {
        assert_eq!(compact_count(0), "0");
        assert_eq!(compact_count(999), "999");
        assert_eq!(compact_count(2_100), "2.1k");
        assert_eq!(compact_count(4_500_000_001), "4.5B");
        assert_eq!(compact_count(1_200_000_000_000), "1.2T");
    }
}
