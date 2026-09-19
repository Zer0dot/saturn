---
name: review-docs
description: Audit codebase documentation for correctness, staleness, and missing doc comments. Launches parallel explore agents, presents findings as a plan for approval, then executes fixes.
argument-hint: "[focus-area]"
---

# Documentation review

Audit correctness, concision, and completeness. Focus on `$ARGUMENTS` when
provided; otherwise review the codebase.

## Phase 1: Explore (parallel agents)

Use up to three parallel Explore agents, scaled to scope:

1. **Recent code:** inspect `git log --oneline -20 --name-only`; check changed
   public items for missing docs, stale patterns, undocumented inputs/outputs,
   and questionable `#[allow(...)]` suppressions.
2. **Runtime core:** executor, dispatcher, tools, context, module docs, complex
   invariants, TODO/FIXME/HACK, and system-prompt text in `message_builder.rs`.
3. **External contract:** verify `docs/api/http.md` against `src/api/`,
   `models.md` against `src/db/models.rs`, `sse.md` against `src/events.rs`, and
   `CLAUDE.md` structure, abstractions, counts, and dependencies.

Every finding needs a path/line, stale or missing text, and a specific verified
replacement. Cover missing public-item docs, misleading comments, unexplained
complex logic, and external factual errors.

## Phase 2: Plan

Prioritize findings:

- **HIGH:** external documentation is factually wrong.
- **MEDIUM:** critical public types/functions lack useful docs.
- **LOW:** minor comment or cosmetic improvements.

Enter plan mode and write a plan listing every finding by priority with
path/line and exact change, verification (`cargo check`, `cargo test`, manual
review), and file count. Present it through ExitPlanMode for approval.

## Phase 3: Execute

After approval, fix HIGH, then MEDIUM, then LOW. Run `cargo check` and
`cargo test`; doc-comment placement can break compilation. Report changes and
verification.

## Guidelines

- Do not create docs unless explicitly requested; improve existing files.
- Skip docstrings on self-explanatory private helpers.
- Keep simple docs to one sentence; use short paragraphs only for complexity.
- Comments explain *why*, not code already visible.
- Verify replacements in source before changing stale references.
- Optimize for what a new contributor must know or commonly trips over.
