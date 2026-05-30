//! The declarative tutorial script. EDIT THIS FILE to change copy, prompts,
//! chips, ordering, anchors, or timings — the engine (`mod.rs`) and advance
//! logic (`advance.rs`) render whatever this array says and never need touching.
//!
//! A step is just a Spotlight config + a body + an advance rule. The Spotlight
//! types (`Anchor`, `Backdrop`, `DismissMode`, `ActionStyle`) are reused
//! directly, so the script speaks the same vocabulary as the primitive.

use crate::components::shell::spotlight::{ActionStyle, Anchor, Backdrop, DismissMode};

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
            prompt: "Spawn three agents — Marcus Aurelius, Naval Ravikant, and a zen monk — to debate what makes a life well-lived. Have them argue, then return the truth they all agree on.",
            chips: &[
                "Spawn three agents — a stoic, a strategist, and a meditator — to debate what I should focus on today. Return their verdict.",
                "Spawn three agents — a builder, an investor, and a skeptic — to come up with the best AI-era startup idea. Argue it out, return the winning pitch.",
                "Spawn three critics — a designer, an engineer, and a marketer — to debate the most beautifully-designed product of the past 5 years. Pick a winner.",
            ],
        },
        placement: Placement::Center,
        backdrop: Backdrop::Dim { intensity: 0.85 },
        dismiss: DismissMode::Required,
        advance: Advance::Spawn,
    },
    // 3 ── Watch the team assemble ──────────────────────────────────────────────
    // TODO(day3): corner-pin (needs a Spotlight Modal `align: Corner`) so the
    // card doesn't sit over the swarm it's asking you to watch. Center + no dim
    // is fine for scaffolding/copy-proofing.
    Step {
        body: Body::Text("⟨'Your agent is spawning collaborators. Watch the topology.'⟩"),
        placement: Placement::Center,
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
        placement: Placement::Center,
        backdrop: Backdrop::None,
        dismiss: DismissMode::EscOnly,
        advance: Advance::Auto {
            when: AdvanceWhen::SubAgentDebate,
            fallback_ms: 25_000,
            action: None,
        },
    },
    // 5 ── The verdict ──────────────────────────────────────────────────────────
    // Day 3: retarget to the orchestrator's chat panel —
    // `Placement::Anchored { target: "tutorial-agent-panel", anchor: Anchor::Left, pad: 6.0 }`
    // once the spawn auto-opens it.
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
