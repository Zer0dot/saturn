//! The declarative tutorial script. EDIT THIS FILE to change copy, prompts,
//! chips, ordering, anchors, or timings — the engine (`mod.rs`) and advance
//! logic (`advance.rs`) render whatever this array says and never need touching.
//!
//! A step is just a Spotlight config + a body + an advance rule. The Spotlight
//! types (`Anchor`, `Backdrop`, `DismissMode`, `ActionStyle`) are reused
//! directly, so the script speaks the same vocabulary as the primitive.

use crate::components::shell::spotlight::{ActionStyle, Anchor, Backdrop, Corner, DismissMode};

/// System prompt set on the tutorial orchestrator at spawn (`POST /agents`).
/// Validated live 2026-05-30 — produces a real bounded peer-debate (agents
/// `send_message` each other, callback their verdicts) with no terminate junk.
/// Rides on existing Saturn primitives; no runtime change needed. Full rationale
/// + design-tension note: `visualizer-claude/specs/onboarding-tutorial.md`.
pub const ORCHESTRATOR_SYSTEM_PROMPT: &str = r#"You convene short debates between AI agents and report the result.
When asked to gather perspectives or have figures/roles debate a question:

1. Spawn one agent per perspective with `spawn_agent`. Every spawn MUST set `request_callback=true` — this is the only thing that obligates the agent to return its answer to you; without it, results get stranded in the child's own chat and never reach you. Do not set `auto_terminate_after_callback`; set `idle_timeout_secs` ~300 so they survive the debate and self-reap once it's quiet. Give each a memorable title.
2. In each agent's spawn message, tell it: who it is, the question, the exact titles of the other agents, and the rules below.
3. Debate happens directly between the agents, not through you: each `send_message`s the others one short opening position, reads the others', then `send_message`s one reply engaging at least one other's point. Two short messages each, max — every message costs the recipient a turn, so be brief.
4. Reporting back is mandatory and specific: each agent must deliver its final position to you by responding to its spawn callback (a `send_message` carrying the verdict). Writing the answer only in its own notes/chat does not count — state this explicitly in each agent's spawn message.
5. Once you've collected all the callbacks, synthesize one shared verdict and reply to the user concisely and quotably. Then stop.

Never role-play the perspectives yourself. Agents can't self-terminate — don't tell them to; idle timeout reaps them."#;

/// One tutorial step.
pub struct Step {
    pub body: Body,
    pub placement: Placement,
    pub backdrop: Backdrop,
    pub dismiss: DismissMode,
    pub advance: Advance,
}

/// A preset goal in the onboarding step: a short scannable `title` shown over
/// the full `prompt` that actually gets sent to the orchestrator.
pub struct GoalChip {
    pub title: &'static str,
    pub prompt: &'static str,
}

/// What fills the card.
pub enum Body {
    /// Plain copy. `\n` is honored (rendered `white-space: pre-line`).
    Text(&'static str),
    /// Step 2: preset goals (title + full-prompt preview) the user picks from,
    /// plus a "Something else" option that reveals a text box, then a spawn
    /// button (the button lives in the body, see `goal_picker.rs`). The prefill
    /// is `chips[0]`, pre-selected.
    GoalPicker {
        chips: &'static [GoalChip],
    },
}

/// Where the card sits.
pub enum Placement {
    /// Centered modal.
    Center,
    /// Floating in a viewport corner — non-blocking, for "watch" steps that
    /// must stay clear of the swarm they narrate.
    Corner { corner: Corner },
    /// Pinned beside a DOM element (cutout hole when the backdrop is `Dim`).
    Anchored {
        target: &'static str,
        anchor: Anchor,
        pad: f64,
    },
}

/// How a step moves on.
pub enum Advance {
    /// Button(s) drive it; nothing automatic.
    Manual(&'static [StepAction]),
    /// Step 2: the goal-picker renders its own spawn button (and BYOK/model
    /// gate); committing fires `POST /agents`. No Spotlight action row.
    Spawn,
    /// Auto-advance when `when` fires, or after `fallback_ms` as a backstop so
    /// the step can never stall. `action` is an optional manual button shown
    /// alongside.
    Auto {
        when: AdvanceWhen,
        fallback_ms: u32,
        action: Option<StepAction>,
    },
    /// Graduation: completes the tutorial the moment the user arms agent
    /// creation (clicks the canvas +), handing them straight to the native
    /// placement flow. `actions` are the alternative exit for users who'd
    /// rather just finish without trying it.
    GraduateOnCreate(&'static [StepAction]),
}

/// Conditions the engine watches to auto-advance. See `advance.rs`.
///
/// Deliberately only "the team has assembled" — we do NOT gate steps on the
/// debate progressing or a verdict landing. Those are unreliable to time, and a
/// step whose copy asserts a swarm state we can't confirm reads as a lie. Steps
/// past assembly are manual (the user reads + clicks) and say things that are
/// true regardless of where the swarm is.
#[derive(Clone, Copy, PartialEq)]
pub enum AdvanceWhen {
    /// Graph has at least N nodes (orchestrator + sub-agents).
    NodesAtLeast(usize),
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

// ── Action shorthands ───────────────────────────────────────────────────────
const fn act(label: &'static str, style: ActionStyle, kind: ActionKind) -> StepAction {
    StepAction { label, style, kind }
}

// ── Goal-picker options ─────────────────────────────────────────────────────
// The prefill MUST be one of the chips so the user can always get back to it
// (clicking that chip restores it; it highlights on open). Otherwise the
// default is unrecoverable once a chip is clicked.
const GOAL_PRODUCT: &str = "Spawn three critics — a designer, an engineer, and a marketer — to debate the most beautifully-designed product of the past 5 years. Argue it out, then pick a winner.";
const GOAL_FOCUS: &str = "Spawn three agents — a stoic, a strategist, and a meditator — to debate what I should focus on today. Return their verdict.";
const GOAL_STARTUP: &str = "Spawn three agents — a builder, an investor, and a skeptic — to come up with the best AI-era startup idea. Argue it out, return the winning pitch.";

// ── The script ──────────────────────────────────────────────────────────────
// Past assembly (step 3) the flow is manual: we never gate copy on the debate
// progressing or a verdict landing — those can't be timed, and a step that
// asserts an unconfirmed swarm state reads as a lie. The swarm narrates itself
// (moving particles, talking nodes); the tutorial spends the wait teaching the
// one affordance friends found unintuitive — the canvas + button.
pub const STEPS: &[Step] = &[
    // 1 ── Hook ──────────────────────────────────────────────────────────────
    Step {
        body: Body::Text(
            "Saturn agents don't work alone. They spawn collaborators when they need them, debate amongst themselves, and only tap you when they need you.\n\nThey work together. They evolve together.\n\nLet's make some — 30 seconds.",
        ),
        placement: Placement::Center,
        backdrop: Backdrop::Dim { intensity: 0.7 },
        dismiss: DismissMode::EscOnly,
        advance: Advance::Manual(&[
            act("Skip", ActionStyle::Ghost, ActionKind::Complete),
            act("Show me \u{2192}", ActionStyle::Primary, ActionKind::Next),
        ]),
    },
    // 2 ── Pick a goal (+ BYOK/model gate) ───────────────────────────────────────
    Step {
        body: Body::GoalPicker {
            chips: &[
                GoalChip { title: "Best-designed product", prompt: GOAL_PRODUCT },
                GoalChip { title: "What to focus on today", prompt: GOAL_FOCUS },
                GoalChip { title: "Best AI-era startup idea", prompt: GOAL_STARTUP },
            ],
        },
        placement: Placement::Center,
        backdrop: Backdrop::Dim { intensity: 0.85 },
        dismiss: DismissMode::Required,
        advance: Advance::Spawn,
    },
    // 3 ── Watch the team assemble ──────────────────────────────────────────────
    // The only auto-advance left: fires once the collaborators are on the canvas.
    Step {
        body: Body::Text(
            "Your agent is building a team to handle this — spinning up collaborators of its own.\n\nWatch them appear and start talking.",
        ),
        placement: Placement::Corner { corner: Corner::BottomRight },
        backdrop: Backdrop::None,
        dismiss: DismissMode::EscOnly,
        advance: Advance::Auto {
            when: AdvanceWhen::NodesAtLeast(3),
            fallback_ms: 15_000,
            action: None,
        },
    },
    // 4 ── Your turn: the + (graduation) ──────────────────────────────────────────
    // Hands-on finale. Point at the canvas +
    // and invite the click. Clicking it arms creation → `GraduateOnCreate`
    // completes the tutorial and hands the user to the native placement flow
    // (canvas tooltip + a one-time naming toast) — graduating users skip the
    // outro, which is correct: they're creating, not the moment to ask feedback.
    // `[Not now →]` advances to the outro for users who'd rather just finish.
    Step {
        body: Body::Text(
            "Your turn — this + is yours.\n\nClick it to drop an agent of your own on the canvas, anytime.",
        ),
        placement: Placement::Anchored {
            target: "tutorial-create-button",
            // RightTop, not Right: the + sits at the top-left of the screen, so a
            // vertically-centered card would clip under the top bar. Top-aligned
            // puts the + at the card's top-left and hangs the card downward.
            anchor: Anchor::RightTop,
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
    // 5 ── Outro ──────────────────────────────────────────────────────────────────
    // The true end — so the feedback CTA lands after the user has been through
    // the whole thing, never before the hands-on +.
    Step {
        body: Body::Text(
            "That's the idea — you ask, they assemble. Their verdict lands in the chat when they're done.\n\nYour council can do far more than debate: ask it to spawn more agents, set up schedules, or connect to Telegram, Slack, and your tools.\n\nShortcuts: D · N · M · F · Esc",
        ),
        placement: Placement::Center,
        backdrop: Backdrop::Dim { intensity: 0.7 },
        dismiss: DismissMode::EscOnly,
        advance: Advance::Manual(&[
            act(
                "Email z@ with feedback",
                ActionStyle::Secondary,
                ActionKind::Url("mailto:z@zer0dot.xyz?subject=Saturn%20feedback"),
            ),
            act("Done \u{2192}", ActionStyle::Primary, ActionKind::Complete),
        ]),
    },
];
