---
name: review-docs
description: Audit codebase documentation for correctness, staleness, and missing doc comments. Launches parallel explore agents, presents findings as a plan for approval, then executes fixes.
argument-hint: "[focus-area]"
---

# Documentation Review

Review the codebase documentation for correctness, conciseness, and completeness. If a focus area is provided (`$ARGUMENTS`), concentrate there; otherwise review everything.

## Phase 1: Explore (parallel agents)

Launch up to 3 Explore agents in parallel. Each agent should audit a different area. Adjust agent count and focus based on the scope:

**Agent 1 — New/recently changed code:**
- Find files changed in recent commits (`git log --oneline -20 --name-only`)
- For each changed file: check for missing doc comments on public items, stale inline comments referencing old patterns, undocumented parameters or return values
- Flag any `#[allow(...)]` suppressions that should be reviewed

**Agent 2 — Core runtime code:**
- Executor, dispatcher, tools, context modules
- Check module-level docs, phase method docs, complex logic without inline comments
- Look for TODO/FIXME/HACK comments
- Verify system prompt text in `message_builder.rs` is accurate and up-to-date

**Agent 3 — External-facing docs vs code:**
- `docs/api/http.md` — verify every endpoint against `src/api/` route modules
- `docs/api/models.md` — verify every model struct against `src/db/models.rs`
- `docs/api/sse.md` — verify every event against `src/events.rs`
- `CLAUDE.md` — verify directory structure, key abstractions, notable conventions, counts, dependency info
- Report specific line numbers and quote stale text alongside what it should say

For each file reviewed, agents should report:
- Missing doc comments on public items (types, functions, constants)
- Stale or misleading comments
- Complex logic lacking inline comments
- Factual inaccuracies in external docs (wrong field names, outdated counts, stale examples)

## Phase 2: Plan

After all agents return, synthesize findings into a prioritized plan:

**HIGH** — Factual inaccuracies in external-facing docs (CLAUDE.md, docs/api/*.md). These mislead users and contributors.

**MEDIUM** — Missing doc comments on critical public functions/types. These slow down contributors.

**LOW** — Minor inline comment opportunities, cosmetic improvements.

Enter plan mode and write the plan to the plan file. The plan should:
- List every finding with file path and line number
- Group by priority (HIGH/MEDIUM/LOW)
- Describe the specific change for each item (not just "fix it" — say what it should say)
- Include a verification section (cargo check, cargo test, manual review)
- Estimate scope (number of files touched)

Present the plan for user approval via ExitPlanMode.

## Phase 3: Execute

After plan approval, execute all changes:

1. **HIGH items first** — fix factual inaccuracies in external docs
2. **MEDIUM items** — add doc comments to critical functions
3. **LOW items** — minor inline comments
4. Run `cargo check` to verify no breakage (doc comments can occasionally cause compile issues with `///` on the wrong line)
5. Run `cargo test` to verify the test suite is unaffected
6. Report a summary of all changes made

## Guidelines

- Do NOT create new documentation files unless explicitly requested. Prefer improving existing docs.
- Do NOT add docstrings to private helper functions that are self-explanatory.
- Keep doc comments concise — one sentence for simple items, a short paragraph for complex ones.
- For inline comments, prefer explaining *why* over *what* (the code already says what).
- When fixing stale references, verify the replacement is correct by reading the actual code.
- Focus on things a new contributor would need to understand or would stumble on.
