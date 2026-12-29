---
name: review-docs
description: Audit codebase documentation for correctness, staleness, and missing doc comments. Explores in parallel, presents findings as a plan for approval, then executes fixes.
argument-hint: "[focus-area]"
---

# Documentation review

Audit correctness and concision. Focus on `$ARGUMENTS` when given; otherwise the runtime in `saturn/`, which the paths below are relative to. Comments follow the root `AGENTS.md` Code Comments section: default none.

## 1. Explore (up to three parallel agents)

1. **Recent code:** `git log --oneline -20 --name-only`; stale or misleading comments, narration, questionable `#[allow(...)]`.
2. **Runtime core:** executor, dispatcher, tools, context; module `//!` docs, invariants, TODO/FIXME/HACK, system-prompt text in `message_builder`.
3. **External contract:** `docs/api/http.md` vs `src/api/`, `models.md` vs `src/db/models.rs`, `sse.md` vs `src/events.rs` and `src/events/bus.rs`; `AGENTS.md` map, abstractions and invariants vs the tree.

Every finding needs `path:line`, the wrong text and a replacement verified in source.

## 2. Plan

- **HIGH:** external documentation is factually wrong.
- **MEDIUM:** a comment is misleading or stale, or a public item hides a non-obvious invariant.
- **LOW:** narration or restatement to delete.

List every finding by priority with path/line, exact change and verification (`cargo check`, `cargo test`). Wait for approval.

## 3. Execute

After approval fix HIGH → MEDIUM → LOW. Run `cargo check` and `cargo test` (doc-comment placement can break compilation). Report changes and verification.

## Guidelines

- Improve existing docs; create new ones only on request.
- Prefer deleting a stale comment to rewriting it; add one only for a non-obvious invariant, constraint or failure mode.
- Verify every replacement in source.
