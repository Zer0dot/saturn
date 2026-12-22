use crate::net::api;
use dioxus::prelude::*;
use saturn_app_client::dom::copy_text;

enum Pairing {
    Ready,
    Pending,
    Issued(String),
    Failed(&'static str),
}

fn remaining_ms(expires: i64, now_ms: i64) -> u32 {
    expires
        .saturating_mul(1000)
        .saturating_sub(now_ms)
        .clamp(0, 600_000) as u32
}

#[component]
pub(crate) fn SlackPairing(agent_id: String, integration_id: String) -> Element {
    let mut pairing = use_signal(|| Pairing::Ready);
    let mut feedback = use_signal(|| "Copy code");
    let generate = move |_| {
        if !matches!(*pairing.peek(), Pairing::Ready | Pairing::Failed(_)) {
            return;
        }
        pairing.set(Pairing::Pending);
        let agent = agent_id.clone();
        let id = integration_id.clone();
        spawn(async move {
            match api::generate_slack_code(&agent, &id).await {
                Err(error) => pairing.set(Pairing::Failed(error)),
                Ok(response) => {
                    let ttl = remaining_ms(response.expires, js_sys::Date::now() as i64);
                    if ttl > 0 {
                        feedback.set("Copy code");
                        pairing.set(Pairing::Issued(response.code));
                        gloo_timers::future::TimeoutFuture::new(ttl).await;
                    }
                    pairing.set(Pairing::Failed("Code expired."));
                }
            }
        });
    };
    let pending = matches!(*pairing.read(), Pairing::Pending);
    rsx! {
        div { class: "space-y-1 text-xs",
            p { "DM the code only to your Slack bot. The first sender gets access to this agent’s shared history. One use, expires in 10 minutes." }
            if let Pairing::Issued(code) = &*pairing.read() {
                code { class: "block break-all select-all font-mono text-gray-100", "{code}" }
                button { r#type: "button", class: "text-blue-300 underline",
                    onclick: move |_| {
                        let Pairing::Issued(code) = &*pairing.peek() else { return };
                        let text = code.clone();
                        spawn(async move {
                            feedback.set(if copy_text(&text).await { "Copied" } else { "Copy failed — select the code above" });
                        });
                    }, "{feedback}"
                }
            } else {
                if let Pairing::Failed(message) = &*pairing.read() {
                    p { role: "alert", class: "text-amber-300", "{message}" }
                }
                button { r#type: "button", class: "text-blue-300 underline", disabled: pending,
                    onclick: generate,
                    if pending { "Generating…" } else { "Generate pairing code" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_code_lifetime_is_bounded_by_expiry_and_ten_minutes() {
        assert_eq!(remaining_ms(1000, 1_000_000), 0);
        assert_eq!(remaining_ms(1000, 1_000_001), 0);
        assert_eq!(remaining_ms(1000, 999_999), 1);
        assert_eq!(remaining_ms(1000, 0), 600_000);
    }
}
