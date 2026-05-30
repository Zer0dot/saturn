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

/// What fills the card.
pub enum Body {
    /// Plain copy. `\n` is honored (rendered `white-space: pre-line`).
    Text(&'static str),
    /// Step 2: a prefilled, editable prompt + click-to-fill alternative chips +
    /// a spawn button (the button lives in the body, see `goal_picker.rs`).
    GoalPicker {
        prompt: &'static str,
        chips: &'static [&'static str],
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
    /// Step 2: the goal-picker renders its own spawn button; advancing also
    /// fires `POST /agents` (wired Day 3). No Spotlight action row.
    Spawn,
    /// Auto-advance when `when` fires, or after `fallback_ms` as a backstop so
    /// the step can never stall. `action` is an optional manual button shown
    /// alongside (e.g. step 5's "That's wild →").
    Auto {
        when: AdvanceWhen,
        fallback_ms: u32,
        action: Option<StepAction>,
    },
}

/// Conditions the engine watches to auto-advance. See `advance.rs`.
#[derive(Clone, Copy, PartialEq)]
pub enum AdvanceWhen {
    /// Graph has at least N nodes (orchestrator + sub-agents). Wired now.
    NodesAtLeast(usize),
    /// A message edge exists between two non-orchestrator nodes. TODO(day3).
    SubAgentDebate,
    /// Orchestrator emitted a synthesis after the sub-agents contributed. TODO(day3).
    OrchestratorVerdict,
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
const GOAL_COUNCIL: &str = "Spawn three agents — Marcus Aurelius, Naval Ravikant, and a zen monk — to debate what makes a life well-lived. Have them argue, then return the truth they all agree on.";
const GOAL_FOCUS: &str = "Spawn three agents — a stoic, a strategist, and a meditator — to debate what I should focus on today. Return their verdict.";
const GOAL_STARTUP: &str = "Spawn three agents — a builder, an investor, and a skeptic — to come up with the best AI-era startup idea. Argue it out, return the winning pitch.";

// ── The script ──────────────────────────────────────────────────────────────
// Placeholder copy is wrapped in ⟨…⟩ — drop real lines in directly.
pub const STEPS: &[Step] = &[
    // 1 ── Hook ──────────────────────────────────────────────────────────────
    Step {
        body: Body::Text(
            "⟨HOOK — TBD⟩\n\nSaturn agents work together. They evolve together.\n\nLet's make some. 30 seconds.",
        ),
        placement: Placement::Center,
        backdrop: Backdrop::Dim { intensity: 0.7 },
        dismiss: DismissMode::EscOnly,
        advance: Advance::Manual(&[
            act("Skip", ActionStyle::Ghost, ActionKind::Complete),
            act("Show me \u{2192}", ActionStyle::Primary, ActionKind::Next),
        ]),
    },
    // 2 ── Pick a goal ─────────────────────────────────────────────────────────
    Step {
        body: Body::GoalPicker {
            prompt: GOAL_COUNCIL,
            chips: &[GOAL_COUNCIL, GOAL_FOCUS, GOAL_STARTUP],
        },
        placement: Placement::Center,
        backdrop: Backdrop::Dim { intensity: 0.85 },
        dismiss: DismissMode::Required,
        advance: Advance::Spawn,
    },
    // 3 ── Watch the team assemble ──────────────────────────────────────────────
    Step {
        body: Body::Text("⟨'Your agent is spawning collaborators. Watch the topology.'⟩"),
        placement: Placement::Corner { corner: Corner::BottomRight },
        backdrop: Backdrop::None,
        dismiss: DismissMode::EscOnly,
        advance: Advance::Auto {
            when: AdvanceWhen::NodesAtLeast(3),
            fallback_ms: 15_000,
            action: None,
        },
    },
    // 4 ── They're debating ─────────────────────────────────────────────────────
    Step {
        body: Body::Text("⟨'Each agent is making a case. They'll debate and converge.'⟩"),
        placement: Placement::Corner { corner: Corner::BottomRight },
        backdrop: Backdrop::None,
        dismiss: DismissMode::EscOnly,
        advance: Advance::Auto {
            when: AdvanceWhen::SubAgentDebate,
            fallback_ms: 25_000,
            action: None,
        },
    },
    // 5 ── The verdict ──────────────────────────────────────────────────────────
    // Anchored to the orchestrator's chat panel — auto-opened on spawn; the
    // `tutorial-agent-panel` id lives on the AgentPanel root.
    Step {
        body: Body::Text("⟨'Here's what they agreed on.'⟩"),
        placement: Placement::Anchored {
            target: "tutorial-agent-panel",
            anchor: Anchor::Left,
            pad: 6.0,
        },
        backdrop: Backdrop::Dim { intensity: 0.6 },
        dismiss: DismissMode::EscOnly,
        advance: Advance::Auto {
            when: AdvanceWhen::OrchestratorVerdict,
            fallback_ms: 45_000,
            action: Some(act("That's wild \u{2192}", ActionStyle::Primary, ActionKind::Next)),
        },
    },
    // 6 ── Outro ────────────────────────────────────────────────────────────────
    Step {
        body: Body::Text(
            "⟨OUTRO — TBD⟩\n\nYour council is yours. Ask it for anything else — it can spawn more agents, set up schedules, and connect to Telegram, Slack, or your tools.\n\nShortcuts: D · N · M · F · Esc",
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
