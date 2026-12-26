//! Declarative tutorial script — edit this file to change copy, prompts,
//! chips, ordering, anchors, or timings. The engine (`mod.rs`) renders
//! whatever this array says; never touch it for content changes.
//!
//! A step = a Spotlight config + body + advance rule, in Spotlight's own types.

use crate::components::shell::spotlight::{ActionStyle, Backdrop, DismissMode, SpotlightKind};

/// Orchestrator's spawn-time system prompt: drives a bounded peer-debate
/// via `send_message` + callbacks, using existing primitives only.
pub const ORCHESTRATOR_SYSTEM_PROMPT: &str = r#"You convene short debates between AI agents and report the result.
When asked to gather perspectives or have figures/roles debate a question:

1. Spawn one agent per perspective with `spawn_agent`. Every spawn MUST set `request_callback=true` — this is the only thing that obligates the agent to return its answer to you; without it, results get stranded in the child's own chat and never reach you. Do not set `auto_terminate_after_callback`; set `idle_timeout_secs=0` so the agents persist after the debate for the user to keep working with. Give each a memorable title.
2. In each agent's spawn message, tell it: who it is, the question, the exact titles of the other agents, and the rules below.
3. Debate happens directly between the agents, not through you: each `send_message`s the others one short opening position, reads the others', then `send_message`s one reply engaging at least one other's point. Two short messages each, max — every message costs the recipient a turn, so be brief.
4. Reporting back is mandatory and specific: each agent must deliver its final position to you by responding to its spawn callback (a `send_message` carrying the verdict). Writing the answer only in its own notes/chat does not count — state this explicitly in each agent's spawn message.
5. Once you've collected all the callbacks, synthesize one shared verdict and reply to the user concisely and quotably. Then stop.

Never role-play the perspectives yourself. Agents can't self-terminate — don't tell them to; they persist for the user after the debate."#;

/// One tutorial step.
pub struct Step {
    pub body: Body,
    pub placement: SpotlightKind,
    pub backdrop: Backdrop,
    pub dismiss: DismissMode,
    pub advance: Advance,
}

/// A preset goal in the onboarding step: a short scannable `title` shown over
/// the full `prompt` that actually gets sent to the orchestrator.
#[derive(PartialEq)]
pub struct GoalChip {
    pub title: &'static str,
    pub prompt: &'static str,
}

/// What fills the card.
pub enum Body {
    /// Plain copy. `\n` is honored (rendered `white-space: pre-line`).
    Text(&'static str),
    /// Step 2: preset goals (title + prompt preview) plus "Something else" free
    /// text and a spawn button (`goal_picker.rs`); `chips[0]` is prefilled.
    GoalPicker { chips: &'static [GoalChip] },
}

/// How a step moves on.
pub enum Advance {
    /// Button(s) drive it; nothing automatic.
    Manual(&'static [StepAction]),
    /// Step 2: the goal-picker renders its own spawn button (and BYOK/model
    /// gate); committing fires `POST /agents`. No Spotlight action row.
    Spawn,
    /// Auto-advance once the graph holds `min_nodes` (orchestrator plus
    /// sub-agents), or after `fallback_ms` so the step never stalls. Only
    /// "team assembled": debate progress can't be timed or asserted honestly.
    Auto { min_nodes: usize, fallback_ms: u32 },
    /// Graduation: completes the tutorial when the user arms agent creation
    /// (clicks canvas +); `actions` are the alternative exit without trying it.
    GraduateOnCreate(&'static [StepAction]),
}

impl Advance {
    /// Whether an `Auto` step's team has assembled on a graph of `nodes`.
    pub fn auto_due(&self, nodes: usize) -> bool {
        matches!(self, Advance::Auto { min_nodes, .. } if nodes >= *min_nodes)
    }
}

pub struct StepAction {
    pub label: &'static str,
    pub style: ActionStyle,
    pub kind: ActionKind,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ActionKind {
    /// Advance to the next step.
    Next,
    /// Finish the tutorial (Skip / Done).
    Complete,
    /// Open an external URL (e.g. mailto feedback). Does not advance.
    Url(&'static str),
}

const fn act(label: &'static str, style: ActionStyle, kind: ActionKind) -> StepAction {
    StepAction { label, style, kind }
}

// The prefill MUST be one of the chips (clicking it restores/highlights it);
// otherwise the default becomes unrecoverable once a chip is clicked.
const GOAL_PRODUCT: &str = "Spawn three critics — a designer, an engineer, and a marketer — to debate the most beautifully-designed product of the past 5 years. Argue it out, then pick a winner.";
const GOAL_FOCUS: &str = "Spawn three agents — a stoic, a strategist, and a meditator — to debate what I should focus on today. Return their verdict.";
const GOAL_STARTUP: &str = "Spawn three agents — a builder, an investor, and a skeptic — to come up with the best AI-era startup idea. Argue it out, return the winning pitch.";

// Past assembly the flow is manual — never gated on debate/verdict progress.
// The wait is spent teaching the canvas + button (the one non-obvious affordance).
pub const STEPS: &[Step] = &[
    Step {
        body: Body::Text(
            "Saturn agents don't work alone. They spawn collaborators when they need them, debate amongst themselves, and only tap you when they need you.\n\nThey work together. They evolve together.\n\nLet's make some — 30 seconds.",
        ),
        placement: SpotlightKind::Modal,
        backdrop: Backdrop::Dim { intensity: 0.7 },
        dismiss: DismissMode::EscOnly,
        advance: Advance::Manual(&[
            act("Skip", ActionStyle::Ghost, ActionKind::Complete),
            act("Show me \u{2192}", ActionStyle::Primary, ActionKind::Next),
        ]),
    },
    Step {
        body: Body::GoalPicker {
            chips: &[
                GoalChip { title: "Best-designed product", prompt: GOAL_PRODUCT },
                GoalChip { title: "What to focus on today", prompt: GOAL_FOCUS },
                GoalChip { title: "Best AI-era startup idea", prompt: GOAL_STARTUP },
            ],
        },
        placement: SpotlightKind::Modal,
        backdrop: Backdrop::Dim { intensity: 0.85 },
        dismiss: DismissMode::Required,
        advance: Advance::Spawn,
    },
    // The only auto-advance left: fires once the collaborators are on the canvas.
    Step {
        body: Body::Text(
            "Your agent is building a team to handle this — spinning up collaborators of its own.\n\nWatch them appear and start talking.",
        ),
        placement: SpotlightKind::Corner,
        backdrop: Backdrop::None,
        dismiss: DismissMode::EscOnly,
        advance: Advance::Auto {
            min_nodes: 3,
            fallback_ms: 15_000,
        },
    },
    // Hands-on finale: invites a click on the canvas +. Clicking arms creation →
    // `GraduateOnCreate`, skipping the outro (not the moment to ask for feedback).
    Step {
        body: Body::Text(
            "Your turn — this + is yours.\n\nClick it to drop an agent of your own on the canvas, anytime.",
        ),
        placement: SpotlightKind::Anchored {
            target_dom_id: "tutorial-create-button",
            pad: 12.0,
        },
        backdrop: Backdrop::Dim { intensity: 0.45 },
        dismiss: DismissMode::EscOnly,
        advance: Advance::GraduateOnCreate(&[act(
            "Not now \u{2192}",
            ActionStyle::Primary,
            ActionKind::Next,
        )]),
    },
    // Feedback CTA lands last, after the hands-on + — never before it.
    Step {
        body: Body::Text(
            "That's the idea — you ask, they assemble. Their verdict lands in the chat when they're done.\n\nYour council can do far more than debate: ask it to spawn more agents, set up schedules, or connect to Telegram, Slack, and your tools.\n\nShortcuts: D · N · M · F · Esc",
        ),
        placement: SpotlightKind::Modal,
        backdrop: Backdrop::Dim { intensity: 0.7 },
        dismiss: DismissMode::EscOnly,
        advance: Advance::Manual(&[
            act(
                "Email feedback",
                ActionStyle::Secondary,
                ActionKind::Url("mailto:z@zer0dot.xyz?subject=Saturn%20feedback"),
            ),
            act(
                "Twitter @zer0dots",
                ActionStyle::Secondary,
                ActionKind::Url("https://x.com/zer0dots"),
            ),
            act("Done \u{2192}", ActionStyle::Primary, ActionKind::Complete),
        ]),
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_auto_step_waits_for_its_team_and_has_a_fallback() {
        let autos: Vec<&Advance> = STEPS
            .iter()
            .map(|s| &s.advance)
            .filter(|a| matches!(a, Advance::Auto { .. }))
            .collect();
        let [auto @ Advance::Auto {
            min_nodes,
            fallback_ms,
        }] = autos[..]
        else {
            panic!("exactly one Auto step");
        };
        assert!(*fallback_ms > 0);
        assert!(!auto.auto_due(min_nodes - 1));
        assert!(auto.auto_due(*min_nodes));
        assert!(auto.auto_due(min_nodes + 1));
        assert!(!Advance::Spawn.auto_due(usize::MAX));
    }

    #[test]
    fn the_last_step_offers_both_feedback_contacts_and_an_exit() {
        let Some(Advance::Manual(actions)) = STEPS.last().map(|s| &s.advance) else {
            panic!("the last step is manual");
        };
        let offers = |kind: ActionKind| actions.iter().any(|a| a.kind == kind);
        assert!(offers(ActionKind::Url(
            "mailto:z@zer0dot.xyz?subject=Saturn%20feedback"
        )));
        assert!(offers(ActionKind::Url("https://x.com/zer0dots")));
        assert!(offers(ActionKind::Complete));
    }
}
