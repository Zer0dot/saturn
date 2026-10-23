use super::{StartOperation, StartPhase};
use dioxus::prelude::*;

// Exact approved v39 line breaks and per-glyph timeline, from new-goal-controller.
const LINES: [&str; 3] = [
    "Living is worthwhile if one can",
    "contribute in some small way to this",
    "endless chain of progress.",
];
const AUTHOR: &str = "Paul Dirac";
const NOISE: &[u8] = b"+/:*[]{}01<>=";
fn quote_start(line: usize, index: usize) -> f64 {
    if line == 0 {
        400. + index as f64 * 13.
    } else {
        750. + (line - 1) as f64 * 350. + index as f64 * 12.
    }
}
fn quote_end() -> f64 {
    LINES
        .iter()
        .enumerate()
        .map(|(line, text)| quote_start(line, text.chars().count() - 1) + 680.)
        .fold(0., f64::max)
}
fn formed(elapsed: f64, start: f64) -> (f64, f64) {
    let progress = ((elapsed - start) / 680.).clamp(0., 1.);
    let ease_input = ((progress - 0.38) / 0.62).clamp(0., 1.);
    (progress, 1. - (1. - ease_input).powi(3))
}

#[component]
fn QuoteGlyph(char: char, start: f64, index: usize, elapsed: f64) -> Element {
    let (progress, resolved) = formed(elapsed, start);
    let noise = if char == ' ' || progress <= 0. || progress >= 1. {
        String::new()
    } else {
        (NOISE[(index * 7 + (elapsed / 110.).floor() as usize * 11) % NOISE.len()] as char)
            .to_string()
    };
    let noise_alpha = if progress > 0. && progress < 1. {
        (progress * 5.).min(1.) * (1. - resolved) * 0.7
    } else {
        0.
    };
    rsx! {
        span { class: "ui-shell-quote-glyph",
            span { class: "ui-shell-quote-resolved", style: "opacity:{resolved};filter:blur({(1. - resolved) * 2.5}px);transform:translateY({(1. - resolved) * 3.}px)", "{char}" }
            span { class: "ui-shell-quote-noise", aria_hidden: "true", style: "opacity:{noise_alpha}", "{noise}" }
        }
    }
}

#[component]
pub fn StartScene(
    planet_src: String,
    planet_still_src: String,
    phase: StartPhase,
    operation: StartOperation,
) -> Element {
    rsx! {
        div { class: "ui-shell-start-scene", aria_hidden: (phase != StartPhase::Start).to_string(),
            if !planet_src.is_empty() {
                img { class: "ui-shell-planet ui-shell-planet-motion", src: planet_src, alt: "" }
            }
            if !planet_still_src.is_empty() {
                img { class: "ui-shell-planet ui-shell-planet-still", src: planet_still_src, alt: "" }
            }

        }
        div { class: "ui-shell-start-operation", role: "status", aria_live: "polite", "{operation.message()}" }
    }
}

/// Anchored to the one actual composer slot, so attachment growth cannot collide.
#[component]
pub fn StartQuote(
    id: String,
    phase: StartPhase,
    #[props(default)] reduced_motion: bool,
) -> Element {
    let mut elapsed = use_signal(|| 0_f64);
    let mut previous = use_signal(|| None::<StartPhase>);
    let mut generation = use_signal(|| 0_u64);
    // Canonical enter({opening:true}) replays on each Start entry, never on
    // sidebar/draft renders. An exit or reduced toggle invalidates the old task.
    use_effect(use_reactive!(|phase, reduced_motion, id| {
        let entering = phase == StartPhase::Start && *previous.peek() != Some(StartPhase::Start);
        previous.set(Some(phase));
        if phase != StartPhase::Start || reduced_motion || super::platform::motion_reduced(&id) {
            let next = *generation.peek() + 1;
            generation.set(next);
            elapsed.set(4000.);
        } else if entering {
            let next = *generation.peek() + 1;
            generation.set(next);
            elapsed.set(0.);
            #[cfg(target_arch = "wasm32")]
            spawn(async move {
                let started_at = js_sys::Date::now();
                while *generation.peek() == next && *elapsed.peek() < 4000. {
                    gloo_timers::future::TimeoutFuture::new(16).await;
                    if *generation.peek() != next {
                        break;
                    }
                    if super::platform::motion_reduced(&id) {
                        elapsed.set(4000.);
                        break;
                    }
                    elapsed.set(js_sys::Date::now() - started_at);
                }
            });
        }
    }));
    let time = elapsed();
    rsx! {
            div { id, class: "ui-shell-intro",
                blockquote { aria_label: LINES.join(" "),
                    for (line, text) in LINES.iter().enumerate() {
                        span { class: "ui-shell-quote-line", aria_hidden: "true",
                            for (index, char) in text.chars().enumerate() {
                                QuoteGlyph { key: "{index}", char, start: quote_start(line, index), index: LINES.iter().take(line).map(|s| s.chars().count()).sum::<usize>() + index, elapsed: time }
                            }
                        }
                    }
                }
                cite { aria_label: AUTHOR,
                    span { aria_hidden: "true",
                        for (index, char) in AUTHOR.chars().enumerate() {
                            QuoteGlyph { key: "{index}", char, start: quote_end() + 240. + index as f64 * 17., index: LINES.iter().map(|s| s.chars().count()).sum::<usize>() + index, elapsed: time }
                        }
                    }
                }
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_quote_timing_resolves_quote_before_author() {
        assert_eq!(quote_start(0, 0), 400.);
        assert_eq!(quote_start(1, 0), 750.);
        assert_eq!(quote_start(2, 0), 1100.);
        let author_start = quote_end() + 240.;
        assert_eq!(formed(quote_end(), author_start), (0., 0.));
        assert_eq!(formed(4000., author_start + 9. * 17.), (1., 1.));
    }
}
