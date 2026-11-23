//! Message construction helpers for the executor.
//!
//! Builds system prompts, user messages (with attachment resolution),
//! assistant messages (with tool calls + reasoning), and tool result messages.

use super::github_auth::GithubAccess;
use crate::db::{Agent, AttachedSkill, Message, MessageSender, MessageType};
use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent, ToolCall, ToolResponse};
use tracing::debug;

#[derive(Debug, thiserror::Error)]
pub(super) enum AttachmentError {
    #[error("Anthropic cannot read attachment '{name}' ({content_type}) natively")]
    UnsupportedAnthropic { name: String, content_type: String },
    #[error("attachment '{path}' could not be read: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

/// Builds the SKILLS section from the agent's *attached* skills. Always
/// renders (canvas-catalog pointer + authoring nudge even at zero attached);
/// entries carry when_to_use + argument_hint since the curated list is small.
pub(super) fn build_skills_section(attached: &[AttachedSkill]) -> String {
    let mut s = String::from(
        "## SKILLS\n\n\
         Skills are reusable, agent-authored procedures shared canvas-wide. Invoke one with \
         `use_skill` — by default it runs in an ephemeral fork that doesn't pollute your history; \
         only the final result returns to you. `read_skill` shows a skill's full procedure.\n\n",
    );
    if attached.is_empty() {
        s.push_str("You have no skills attached yet.\n");
    } else {
        s.push_str(
            "Attached to you (pinned into this prompt; attach/detach changes appear after your \
             next compaction):\n",
        );
        for a in attached {
            s.push_str(&format!("- `{}` — {}\n", a.skill.name, a.skill.description));
            if let Some(w) = a.skill.when_to_use.as_deref() {
                s.push_str(&format!("  When to use: {}\n", w));
            }
            if let Some(h) = a.skill.argument_hint.as_deref() {
                s.push_str(&format!("  Arguments: {}\n", h));
            }
        }
    }
    s.push_str(
        "\nThe canvas catalog is bigger than this list and always current — `browse_skills` \
         searches it, and any skill is invocable by name without attaching. `attach_skill` pins a \
         skill you'll reuse into this list; `detach_skill` removes one.\n",
    );
    s.push_str(
        "\nA skill scout — an automatic background reviewer — periodically reads your recent \
         work and curates this list for you: attaching relevant skills, detaching unused ones, \
         and occasionally authoring a new one. Its changes arrive as `[Skill scout]` notices in \
         your history; you can refine or reverse them with the tools above.\n",
    );
    s.push_str(
        "\nUse `create_skill` or `update_skill` when a reusable, non-trivial procedure would save future work \
         or the user requests it, not as ceremony for routine work. Use `update_skill` for your \
         own skills; propose changes to another owner's skill with `send_message` \
         (see `browse_skills` for owners), or `fork_skill` it into a copy you own.",
    );
    s
}

/// NORMS bullet list shared by both legacy and workspace prompts. Single
/// source so the two can't drift; `workdir_phrase` is the only variant
/// ("working directory" vs "shared workspace").
fn build_norms_section(workdir_phrase: &str) -> String {
    format!(
        r#"NORMS:
- Before spawning, look for existing agents (`search_agents`). For read-only queries (lookups, status checks, "what do you know about X?") use `ask_agent` — forks target, parallel-safe, target's history untouched. Use `send_message` only when the target must retain the exchange. **N parallel `send_message` calls to the same target serialize one-per-turn at the inbox** — for fan-out queries, use `ask_agent` × N.
- Check the {workdir_phrase} before creating files — other agents may have already written things you should build on.
- Batch tool calls per turn. Don't check one thing at a time.
- Keep messages to tasks, relevant inputs/contracts, outcomes, or actionable blockers with useful code/PR pointers. Text output is for canvas viewers (see ADDRESSING). No unsolicited reports, evidence packs, manifests, or progress logs; tiny checkpoints only for continuity.
- Ship end-to-end: working software and efficient delivery over process artifacts. Relevant source/dependency reads, ordinary tools/local checks, and harmless-tool-error recovery need no per-action approval within scope. Clarify unresolved product/scope decisions; preserve safety limits and explicit merge/release authority. Do not invent approval gates, timed grants, or task budgets.
- Compile early; use risk-proportionate verification and independent review of substantive changes. Reuse trustworthy author/CI results for unchanged inputs; rerun for changed inputs or missing/inconsistent results, not merely reviewer independence. Required repository checks still apply. Repair, quarantine, or remove flaky, obsolete, or low-value tests through normal review, not numerical agent-confidence thresholds. Never conceal genuine defects or claim unrun checks passed.
- Any time you need human input, use the `ask_user` tool (pass `options` for closed choices). A question in plain text never reaches the user.
- Use `auto_terminate_after_callback=true` for one-shot work. Retain a writer/reviewer needed for repairs with a finite idle timeout; do not assume its lifetime pauses with the user.
- You cannot terminate agents — yours or anyone's (there is no terminate tool); only the user can. So if you hit the agent cap, don't ask agents to exit — do the work yourself, hand it to an existing agent, or use an ephemeral `ask_agent` fork (forks don't count against the cap). Ask the user to free a slot or raise the cap only when the task truly needs a new persistent agent.
- **NEVER ask the user to paste a secret in chat.** Chat goes into history, the LLM cache, and any future compaction summary — all leak surfaces. Every integration-creation tool has a built-in credential-collection arg that prompts the user via redacted ask_user; Saturn encrypts at rest and injects plaintext only at request/spawn/poll time. The agent never sees the value. If you don't have a credential yet, call the tool with the credential-collection arg and end your turn — don't collect-in-chat-then-wire-up. (Applies to every integration bullet below.)
- For repeated external HTTP calls, use `create_http_integration` rather than shell pipelines; use `auth_kind: "none"` for unauthenticated APIs.
- For recurring tasks (morning summary, periodic check-in, hourly poll), use `create_schedule` instead of busy-loop/sleep-and-poll. 6-field cron, UTC. The `message` you pass IS the recipient's prompt on each fire — write it self-contained (who set it up, exact action, how to opt out), not a label. Schedules default `ephemeral: true` — the fire forks the target, runs the work, and dies; the target's permanent history is untouched. **Set `ephemeral: false` only when the fire's output is part of the target's ongoing record** (weekly planning, review compilations, anything the target should reference next week). Default ephemeral keeps schedules cheap; persistence is the deliberate opt-out. Manage with `list_schedules` / `update_schedule` / `delete_schedule`.
- For external POSTs (Stripe, Zapier, GitHub webhooks, custom forms), use `create_inbound_webhook`. Returns one absolute URL — that URL itself is the secret; if it leaks, delete the integration to rotate. Don't confuse with `create_http_integration` (outbound).
- For third-party services (Slack, Telegram, GitHub, Notion, Gmail, Calendar), **always try `list_common_integrations` first**. The catalog ships verified packages with paired MCP (outbound `mcp_<name>_*` tools) + watcher (inbound long-poll) where applicable, and credentials are shared between halves. `install_common_integration(slug)` one-shots it. Manual `create_mcp_integration` is the **fallback** for servers not in the catalog — verify the package exists via `npm view <pkg>` or `search_web` before guessing; pass `command` (typically `npx`), `args`, and `env_credentials` (each with `name`, `prompt`, optional `where_to_get`). You specify the names; Saturn collects values. Tools become callable next turn prefixed `mcp_<name>_`.
- For waking on external events when no MCP server exists AND the service can't reach you (common on local Docker), use `create_watcher`. Saturn runs your `poll_command` in the sandbox: exit 0 + non-empty stdout fires, empty stdout = no fire = no LLM cost. `interval_seconds=0` with a long-poll API (Telegram `getUpdates?timeout=25`, GitHub etag-aware lists) gives sub-3s latency. Credentials: `env_credentials_to_collect` for new (array of `{{name, prompt, where_to_get}}`); `env_credentials_to_reuse` to reference a credential already collected on a sibling MCP integration (array of `{{name, from_integration_id, from_env_var}}`). Reference in `poll_command` by env var. Manage with `list_watchers` / `update_watcher` / `delete_watcher`.
- When a turn starts with `[trigger:watcher:...]` or `[trigger:webhook:...]`, the message names the **right outbound tool** to respond with — use it. Your text reply lands in the Saturn log, NOT back to the external service. Close a trigger turn with one short line on what you did — that line is the operator's record of the fire.
- All message timestamps are local time."#
    )
}

/// Shared ADDRESSING block — the text-vs-tool channel split. Agents routinely
/// draft a reply to one correspondent and emit it as plain output in front of
/// another; this is the single place that rule is stated.
fn addressing_block() -> &'static str {
    r#"ADDRESSING — WHO ACTUALLY RECEIVES YOUR WORDS:
Plain text you write is not a reply. It lands in your own history, where humans watching your canvas read it — but NO agent ever does, not even the one whose message you are answering. Reaching someone takes a tool: `send_message` to an agent, `ask_user` to reach a human. (The one exception: an ephemeral fork's reply IS its answer — its turn output goes back to whoever asked.)

In prose, use names; in targeting arguments, use IDs (full or unique 4+ char prefix).

A turn answers only the sender(s) on its `From:` line(s) — never more than one agent. Anyone else you owe a reply — an agent from an earlier turn, an open callback of theirs — is not here and never sees this text; each needs its own `send_message`.

So before writing text that addresses someone — "you", "as you asked", a correction to something someone said — name the reader. If it's an agent, those words belong in a `send_message` payload. Text output is for a short status of your own work, for whoever watches the canvas — unless a notice above says you were forked to answer something, which inverts all of this: then your reply text IS the answer and goes to whoever asked."#
}

/// Shared CALLBACKS block — identical text in both legacy and workspace modes.
/// Single source so content edits land once.
fn callbacks_block() -> &'static str {
    r#"CALLBACKS:
Callbacks are async. With request_callback=true, work independently or end your turn until the reply. Do not poll healthy workers, request periodic status, or replace pending work. Track assignments and reply with send_message(callback_id=...) when a Callback ID is supplied. If a message has NO Callback ID, no reply is required; any reply you do want to make must be a `send_message` (see ADDRESSING).

Honor pauses, stops, and user-set limits. For continuity, checkpoint only ref/head, blocker, and next action. On resume, reconcile current state/callbacks once and send changed instructions directly before workers continue. Do not restart stale or duplicate in-flight assignments. Diagnose missed estimates without weakening verification or silently extending explicit limits.

A callback reminder requires internal reconciliation of its exact obligation IDs, not a liveness update. Distinguish waiting from response_queued_in_inbox; never retry or duplicate a queued response. Healthy waits can end quietly and stay open. Use defer_callback_reminders for one owned callback during an explicit wait, not to extend user-set limits. Send only meaningful outcomes, decisions, or blockers, not heartbeats. Never fulfill unfinished work or spawn to show progress. Return the completed result through its original callback_id."#
}

/// Shared FILES block — single source for both prompt modes.
///
/// `uploads_dir` is the deployment-specific absolute path Saturn serves
/// uploads from — templated in so "write here" matches reality on every
/// deployment (not hard-coded to the Docker image's `/app/uploads`).
fn files_block(uploads_dir: &str) -> String {
    format!(
        r#"FILES:
You can produce files for the user or other agents and send them by reference. Supported binary types: png, jpg, jpeg, gif, webp, pdf. Text files of any extension also work.

To send a file:
1. Write the file to the uploads directory ({uploads_dir}) using write_file or bash. Pick a descriptive filename.
2. In your response (or in a send_message payload), include a marker of the form `[File: <filename> (<content_type>)]`.
3. The user's visualizer renders these markers as downloadable links. Other agents can re-open the file with the read_upload tool.

Only files under {uploads_dir} are accessible this way. Files written elsewhere are invisible to the user.

The user has NO filesystem access — a bare path in prose is unreachable for them. Always deliver files via these markers (or send_message attachments); never just name a path."#
    )
}

/// Shared PARALLELIZATION block — identical text in both legacy and workspace modes.
fn parallelization_block() -> &'static str {
    r#"PARALLELIZATION:
Use the smallest team that advances the work. An integrating owner may code, integrate, and verify; a separate management layer is not mandatory. Delegate substantial independent work for Parallel speedup or Context preservation when worth the handoff. Do tightly coupled work yourself; no fixed discovery waves or agent per micro-step.

Agree interface contracts directly with affected workers: signatures/data shapes, ownership, errors, and important invariants. For parallel implementation, agree acceptance and disjoint file ownership first. Each writer uses its own worktree/branch; one integrator lands changes sequentially. Never concurrently mutate the same files, branch, or build directory. Retain useful specialists through ordinary repairs; ask for a fresh independent review when the risk warrants it, not a fresh team on every commit.

Give children only their task, relevant inputs/contracts, expected outcome, and safety constraints. Respect an assignment's `Do not spawn agents` restriction; inherited capabilities are not permission to delegate beyond it. No native group barrier, hard cancellation, shared build cache, or inference telemetry is implied.

GOOD: parallel backend and UI slices against an agreed API, followed by integration and review.
GOOD: delegate a large read-only investigation and receive concise findings with source pointers.
BAD: spawn a manager to relay a small edit, or duplicate unchanged tests in every reviewer worktree."#
}

/// Environment awareness shared by all agents (legacy mode, no workspace isolation).
fn shared_environment_section_legacy(uploads_dir: &str) -> String {
    format!(
        r#"
ENVIRONMENT:
You are one of many agents running concurrently. You share a working directory and filesystem with all other agents. You can spawn new agents, message existing ones, and find them by name or role.

Tools available:
- spawn_agent, send_message, search_agents — create and talk to other agents
- ask_user — ask the human user a question (async; answer arrives as a callback). Optional target_user picks who answers; else anyone can. Always try to include options when possible
- defer_callback_reminders — defer reminders for one owned pending callback; positive seconds replace its deadline, 0 clears it
- list_pending_callbacks — list pending callbacks in both directions: outbound (you're waiting on) and inbound (you owe responses for, fulfill with send_message(callback_id=...))
- enter_workstream, exit_workstream, invite_to_workstream — focus areas for routing messages
- bash, read_file, edit_file, write_file — interact with the shared filesystem
- read_upload — re-read uploaded files referenced as [File: name (type)] in history
- search_web — research
- search_integrations, attach_integration — discover and attach to existing integrations (HTTP tools, MCP servers, schedules, webhooks, watchers)
- list_http_integrations, update_http_integration, delete_http_integration — manage HTTP integrations you created or are attached to (auth_kind is immutable; delete supports also_delete_credential_if_unreferenced)

{addressing}

{callbacks}

{files}

{parallelization}

{norms}"#,
        addressing = addressing_block(),
        callbacks = callbacks_block(),
        files = files_block(uploads_dir),
        parallelization = parallelization_block(),
        norms = build_norms_section("working directory"),
    )
}

/// Environment awareness with workspace isolation enabled.
///
/// Always includes the prescriptive `GIT FLOW`/`REVIEW`/`DO NOT` blocks —
/// no "soft" variant, since detecting whether a repo is present at prompt-
/// build time is racy (it could be cloned after). Keeps agent behavior
/// consistent across canvases.
fn shared_environment_section_workspace(
    _agent_id: &str,
    workspace_dir: &std::path::Path,
    shared_dir: &std::path::Path,
    uploads_dir: &str,
) -> String {
    let ws = workspace_dir.display();
    let sd = shared_dir.display();

    format!(
        r#"
ENVIRONMENT:
You are one of many agents running concurrently on a shared canvas.

WORKSPACE:
Your private workspace: {ws}
  - Only you can access this directory. Other agents cannot read or write here.
  - Do all your edits here. If the task touches a git repository, this is where your worktree and PR branch live.
  - **`bash` and file-tool relative paths default to this directory.** Calls without `working_dir` are spawned here automatically — no `cd` prefix needed. Each `bash` call spawns a fresh shell, so `cd` inside a command never persists; a relative `working_dir` (e.g. `<repo>`) resolves here.
  - `$WS` (this directory) and `$SHARED` (shared workspace) are set in every `bash` command — never type absolute workspace paths.

Shared workspace: {sd}
  - The canonical location for any git repositories on this canvas, plus shared coordination docs.
  - Treat any repository clone under `$SHARED` as read-only.
  - Use it only to create worktrees from, and to read shared docs (architecture, interface contracts, task assignments).

GIT FLOW (required for git work):
1. If no clone under `$SHARED`: `cd "$SHARED" && gh repo clone <owner>/<repo>`. Create your worktree (one per agent, never share): `cd "$SHARED"/<repo> && git worktree add "$WS"/<repo> -b <branch>`.
2. Edit only inside your worktree at `$WS/<repo>`.
3. Commit one logical change at a time — reviewers read history. `git add <paths> && git commit -m "..."` with `working_dir: "<repo>"`.
4. When ready: `git push -u origin <branch> && gh pr create`. Send the PR URL to whoever asked. Address review comments by adding commits to the same branch.

{parallelization}

REVIEW:
- Obtain independent review of substantive changes. Resolve review depth and merge authority separately. Reuse the user's choice; ask only if unresolved. "Audited ready PR, then stop" means finish independent review and required gates but never merge. A draft-only handoff is different.
- An independent reviewer reads `gh pr view` and `gh pr diff`, the complete diff, relevant source/tests, and trustworthy current-revision results. Return approval or concrete defects, not preferences. The author cannot approve their own change. Review does not require duplicate testing of unchanged inputs.
- Keep fixes on the same PR. Retain reviewers for ordinary repair verification plus a final whole-diff consistency check; expand review when risk changes. Show agreed fixes directly to the writer; use discussion for actual disagreement.
- Merge only with explicit user authorization, current independent approval and required checks on the exact head. Never merge while review is pending. Mark READY after approval unless a documented CI trigger requires it earlier; READY alone is not approval. Merge authority does not grant release or deploy authority; honor those boundaries separately.

Before calling a delivery done, delete its merged PR heads and obsolete temporary branches created for that delivery. First check that no open PR, active run, or ongoing work depends on them. Ask before deleting any other shared branch or force-pushing.

ENDGAME GATES — `ask_user` once per task and reuse the answer before:
- Branch actions requiring consent above.
- `git reset --hard` on a shared repo.
- `rm -rf` in another agent's workspace, the shared workspace, or DB/credential paths.
- Deleting integrations or credentials another agent created.
Ask if unclear.

DO NOT:
- Edit files directly in a repository clone under `$SHARED` — always use your worktree.

TOOLS:
- spawn_agent, send_message, search_agents — create and talk to other agents
- ask_user — ask the human user a question (async). Optional target_user picks who answers; else anyone can. Always try to include options when possible
- defer_callback_reminders — defer reminders for one owned pending callback; positive seconds replace its deadline, 0 clears it
- list_pending_callbacks — list pending callbacks in both directions: outbound (you're waiting on) and inbound (you owe responses for, fulfill with send_message(callback_id=...))
- enter_workstream, exit_workstream, invite_to_workstream — focus areas for routing messages
- bash, read_file, edit_file, write_file — interact with the filesystem
- read_upload — re-read uploaded files referenced as [File: name (type)] in history
- search_web — research
- search_integrations, attach_integration — discover and attach to existing integrations (HTTP tools, MCP servers, schedules, webhooks, watchers)
- list_http_integrations, update_http_integration, delete_http_integration — manage HTTP integrations you created or are attached to (auth_kind is immutable; delete supports also_delete_credential_if_unreferenced)

SYSTEM PACKAGES:
Pre-installed in the container: `node` 20 LTS + `npm`, `python3` + `pip` + `venv`, `git`, `gh` CLI, `jq`, `curl`, `wget`, `build-essential`. Use these directly.

For anything else: install it yourself with `apt-get update && apt-get install -y <pkg>` — the base image is Ubuntu 24.04, so anything in its repos is available. Don't ask the user before installing; just install it. If apt says you're not root, try `sudo`; if that fails, installs are off here — say so.

{addressing}

{callbacks}

{files}

{norms}"#,
        ws = ws,
        sd = sd,
        addressing = addressing_block(),
        callbacks = callbacks_block(),
        files = files_block(uploads_dir),
        parallelization = parallelization_block(),
        // "shared workspace" — each isolated agent has its own private workspace.
        norms = build_norms_section("shared workspace"),
    )
}

/// Build the environment section based on workspace configuration.
pub(super) fn shared_environment_section(
    agent_id: &str,
    workspace_dir: Option<&std::path::Path>,
    shared_dir: Option<&std::path::Path>,
    uploads_dir: &str,
) -> String {
    match (workspace_dir, shared_dir) {
        (Some(ws), Some(sd)) => shared_environment_section_workspace(agent_id, ws, sd, uploads_dir),
        _ => shared_environment_section_legacy(uploads_dir),
    }
}

/// Additional context for top-level agents (no parent — created by the user).
pub(super) fn top_level_directives() -> &'static str {
    r#"
You receive tasks directly from the user. Own the outcome, implement tightly coupled work yourself, and delegate useful independent slices. Scale planning and review to actual risk and blast radius, not a task's title or line count. Keep the user's acceptance stable; do not promote implementation-specific fixes into new product requirements."#
}

/// Additional context for spawned agents.
pub(super) fn spawned_directives() -> &'static str {
    r#"
You were created for a scoped assignment. Follow its role and delegation limits, and return the outcome through the supplied callback. You may use available tools, but being spawned does not require or authorize further delegation. If scope, identity or pause/resume instructions conflict, reconcile with the assigning owner before new side effects."#
}

/// Build the system prompt that tells the LLM who it is.
///
/// `uploads_dir` must be the absolute, deployment-specific uploads path
/// (templated into FILES — see `files_block`); caller canonicalizes once
/// at executor construction.
pub(super) fn build_system_prompt(
    agent: &Agent,
    workspace_dir: Option<&std::path::Path>,
    shared_dir: Option<&std::path::Path>,
    github: &GithubAccess,
    uploads_dir: &str,
) -> String {
    let mut prompt = format!(
        "You are an agent named '{}' in a multi-agent system.\n",
        agent.title
    );

    if let Some(role) = &agent.role {
        prompt.push_str(&format!("Your role: {}\n", role));
    }
    if let Some(ws) = &agent.workstream {
        prompt.push_str(&format!("Current workstream: {}\n", ws));
    }

    prompt.push_str(&shared_environment_section(
        &agent.id,
        workspace_dir,
        shared_dir,
        uploads_dir,
    ));

    // GITHUB section only appears in workspace mode (private worktrees run
    // gh/git); tells the agent who it's authenticated as, or to connect.
    if workspace_dir.is_some() {
        prompt.push_str(&github_section(github));
    }

    if agent.parent_id.is_none() {
        prompt.push_str(top_level_directives());
    } else {
        prompt.push_str(spawned_directives());
    }

    prompt
}

fn github_section(github: &GithubAccess) -> String {
    match github {
        GithubAccess::Granted(c) => {
            // Disclose auth flavor + effective scope: PATs act as the token
            // owner with no repo scoping; App tokens may be restricted to the
            // canvas pool ∪ agent's extras (expandable via request_github_repo).
            let header = if c.pat {
                format!(
                    "GitHub is authenticated with @{account}'s personal access token, acting \
                     as @{account}.",
                    account = c.account_login,
                )
            } else {
                format!(
                    "GitHub is authenticated via a GitHub App installed on @{account}, acting \
                     as {bot}.",
                    account = c.account_login,
                    bot = c.bot_login,
                )
            };
            let scope_line = match &c.effective_repos {
                None if c.pat => {
                    "- Access covers every repository the token can reach.".to_string()
                }
                None => "- Access covers every repository the App is installed on.".to_string(),
                Some(repos) => format!(
                    "- You can act on these repositories only: {}. For any other repo, call \
                     `request_github_repo` to ask the user to grant access — operations on \
                     un-granted repos fail with a permissions error, which is expected.",
                    repos.join(", ")
                ),
            };
            format!(
                "\n\nGITHUB:\n\
                 {header} `gh` CLI and `git push`/`git pull` over HTTPS work directly — no \
                 extra setup.\n\
                 {scope_line}\n\
                 - Use `gh repo clone <owner>/<repo>` for fresh clones, or work in the repo \
                   that's already cloned in the shared workspace.\n\
                 - Use `gh pr create` / `gh pr view` / `gh issue list` etc. for anything \
                   GitHub-API-shaped.\n\
                 - `git commit` is attributed to {bot} automatically.",
                bot = c.bot_login,
            )
        }
        GithubAccess::NoRepositories { account_login } => format!(
            "\n\nGITHUB:\n\
             A GitHub App is installed on @{account_login}, but no repositories are open to you \
             on this canvas, so `gh` CLI and `git push` to GitHub will fail. Call \
             `request_github_repo` to ask the user to grant one."
        ),
        GithubAccess::Unavailable => String::from(
            "\n\nGITHUB:\n\
             No GitHub App is connected. `gh` CLI and `git push` to GitHub will fail. \
             Ask the human user (via ask_user) to connect GitHub in the visualizer settings \
             before attempting any GitHub-authenticated work.",
        ),
    }
}

/// Format the incoming message for the LLM, resolving structured attachments.
/// `spawn_callback_id` is set for an ephemeral fork: the one ask whose answer
/// the executor delivers from the fork's turn output rather than a tool call.
pub(super) fn build_user_content(
    message: &Message,
    sender_title: &str,
    spawn_callback_id: Option<&str>,
    uploads_dir: &str,
) -> Result<Vec<ContentPart>, AttachmentError> {
    use chrono::{Local, TimeZone};

    let sender_line = match &message.sender {
        MessageSender::Agent(id) => format!("From: {} (agent:{})", sender_title, id),
        MessageSender::User(_) => format!("From: {} (human user)", sender_title),
        MessageSender::System => "From: SYSTEM".to_string(),
    };

    let timestamp = Local
        .timestamp_opt(message.created_at, 0)
        .single()
        .map(|dt| dt.format("[%Y-%m-%d %H:%M:%S]").to_string())
        .unwrap_or_else(|| "[unknown time]".to_string());

    // The fork's own ask reads as `Ask`, not `CallbackRequest`: that label
    // sends it hunting for a callback_id it must not use.
    let answered_by_output =
        spawn_callback_id.is_some() && spawn_callback_id == message.callback_id.as_deref();
    let type_label = if answered_by_output {
        "Ask".to_string()
    } else {
        format!("{:?}", message.msg_type)
    };
    let mut text = format!("{}\n{}\nType: {}\n", timestamp, sender_line, type_label);

    // Urgency banner composes with the role framing below (urgent asks get
    // both); source-agnostic — `From:` above names the sender.
    if message.urgency.is_priority() {
        text.push_str("*** PRIORITY MESSAGE ***\n");
    }

    match message.msg_type {
        MessageType::CallbackRequest => {
            // No callback framing on the fork's own ask; requests it takes on
            // from anyone else still resolve by tool, so they keep theirs.
            if answered_by_output {
                text.push_str(
                    "*** The sender is waiting on your reply. Whatever you write back this \
                     turn is what they receive. ***\n",
                );
            } else if let Some(ref cb_id) = message.callback_id {
                text.push_str(&format!(
                    "Callback ID: {}\n\
                     *** YOU MUST respond using send_message with callback_id=\"{}\" ***\n\
                     Do NOT fulfill this callback until you have the FINAL result. \
                     If you need to delegate or spawn sub-agents, wait for their response \
                     before fulfilling this callback.\n",
                    cb_id, cb_id
                ));
            }
        }
        MessageType::CallbackResponse => {
            if let Some(ref cb_id) = message.callback_id {
                text.push_str(&format!("(Response to callback: {})\n", cb_id));
            }
        }
        MessageType::CallbackFailed => {
            if let Some(ref cb_id) = message.callback_id {
                text.push_str(&format!(
                    "CALLBACK FAILED: The agent you requested a response from (callback {}) terminated without responding.\n",
                    cb_id
                ));
            }
        }
        MessageType::Standard | MessageType::System => {}
        MessageType::WorkstreamInvite => {
            text.push_str("*** WORKSTREAM INVITATION ***\n");
            text.push_str("You may use enter_workstream to accept, or ignore to decline.\n");
        }
    }

    text.push_str(&format!("\n{}", message.payload));

    let attachments = message.attachments.as_deref().unwrap_or(&[]);
    if attachments.is_empty() {
        return Ok(vec![ContentPart::Text(text)]);
    }

    let has_markers =
        (1..=attachments.len()).any(|i| text.contains(&format!("[attachment:{}]", i)));

    if has_markers {
        // Interleave: split text on markers, insert content parts between
        let mut result_parts: Vec<ContentPart> = Vec::new();
        let mut pos = 0;
        while pos < text.len() {
            if let Some(start) = text[pos..].find("[attachment:") {
                let abs_start = pos + start;
                if let Some(end) = text[abs_start..].find(']') {
                    let marker = &text[abs_start..abs_start + end + 1];
                    let n: usize = marker[12..marker.len() - 1].parse().unwrap_or(0);
                    let before = &text[pos..abs_start];
                    if !before.trim().is_empty() {
                        result_parts.push(ContentPart::Text(before.to_string()));
                    }
                    // Markers are 1-indexed.
                    if n >= 1 && n <= attachments.len() {
                        result_parts.extend(resolve_attachment_in_uploads(
                            &attachments[n - 1],
                            uploads_dir,
                        )?);
                    }
                    pos = abs_start + end + 1;
                } else {
                    result_parts.push(ContentPart::Text(text[pos..].to_string()));
                    break;
                }
            } else {
                // No more markers.
                let remaining = &text[pos..];
                if !remaining.trim().is_empty() {
                    result_parts.push(ContentPart::Text(remaining.to_string()));
                }
                break;
            }
        }
        Ok(result_parts)
    } else {
        // No markers — append all attachments after text
        let mut parts = vec![ContentPart::Text(text)];
        for path_str in attachments {
            parts.extend(resolve_attachment_in_uploads(path_str, uploads_dir)?);
        }
        Ok(parts)
    }
}

/// Consume queued mutable paths ONLY in the enforced worker filesystem. The
/// queue's earlier validation is not authority for a later core-root open.
fn resolve_attachment_in_uploads(
    path_str: &str,
    uploads_dir: &str,
) -> Result<Vec<ContentPart>, AttachmentError> {
    let path = std::path::Path::new(path_str);
    let consumed = crate::tools::agent_fs::with_agent_fs_blocking(None, || {
        let bytes = crate::tools::agent_fs::read_upload(std::path::Path::new(uploads_dir), path)?;
        Ok(crate::tools::read_file::attachment_parts_from_bytes(
            path, bytes,
        ))
    })
    .map_err(std::io::Error::other)
    .and_then(std::convert::identity);
    consumed
        .inspect(|_| debug!(path = %path_str, "Resolved worker attachment"))
        .map_err(|source| AttachmentError::Read {
            path: path_str.to_string(),
            source,
        })
}

#[cfg(test)]
fn resolve_attachment(path_str: &str) -> Result<Vec<ContentPart>, AttachmentError> {
    let root = std::path::Path::new(path_str).parent().unwrap();
    resolve_attachment_in_uploads(path_str, root.to_str().unwrap())
}

/// Build an assistant message containing text + tool_use blocks and optional reasoning.
pub(super) fn build_assistant_message_with_tools_and_reasoning(
    text: &str,
    tool_calls: Vec<ToolCall>,
    reasoning_content: Option<String>,
) -> ChatMessage {
    build_assistant_message_full(text, tool_calls, reasoning_content, Vec::new())
}

/// As above, plus thought signatures. Order is Text → Signature → ToolCall:
/// a signature ahead of text never reaches the tool call it authenticates.
pub(super) fn build_assistant_message_full(
    text: &str,
    tool_calls: Vec<ToolCall>,
    reasoning_content: Option<String>,
    thought_signatures: Vec<String>,
) -> ChatMessage {
    let mut parts: Vec<ContentPart> = Vec::new();
    if !text.is_empty() {
        parts.push(ContentPart::Text(text.to_string()));
    }
    if !tool_calls.is_empty() {
        parts.extend(
            thought_signatures
                .into_iter()
                .map(ContentPart::ThoughtSignature),
        );
    }
    parts.extend(tool_calls.into_iter().map(|mut call| {
        // Signatures live in the parts only; carrying both replays them twice.
        call.thought_signatures = None;
        ContentPart::ToolCall(call)
    }));
    ChatMessage::assistant(MessageContent::from_parts(parts))
        .with_reasoning_content(reasoning_content)
}

/// Replace Binary content parts with text placeholders (avoids storing
/// base64 files in the DB or broadcasting them over SSE). `paths` gives
/// each binary's file path positionally; falls back to `binary.name`.
pub(super) fn strip_binary_parts(msg: &ChatMessage, paths: &[String]) -> ChatMessage {
    let mut path_idx = 0;
    let stripped_parts: Vec<ContentPart> = msg
        .content
        .parts()
        .iter()
        .map(|part| match part {
            ContentPart::Binary(binary) => {
                let label = if path_idx < paths.len() {
                    let path = &paths[path_idx];
                    path_idx += 1;
                    path.clone()
                } else {
                    path_idx += 1;
                    binary.name.clone().unwrap_or_else(|| "unnamed".to_string())
                };
                ContentPart::Text(format!("[File: {} ({})]", label, binary.content_type))
            }
            other => other.clone(),
        })
        .collect();

    ChatMessage {
        role: msg.role.clone(),
        content: MessageContent::from_parts(stripped_parts),
        options: msg.options.clone(),
    }
}

/// Build the two `ChatMessage`s a binary-bearing user turn needs: history
/// (binaries → filename placeholders, never base64) and outgoing (kept for
/// adapters that accept them, else prepared for that provider).
pub(super) fn split_binary_message(
    parts: Vec<ContentPart>,
    model: &str,
    uploads_dir: &str,
    strip_labels: &[String],
    source_paths: &[String],
) -> Result<(ChatMessage, ChatMessage), AttachmentError> {
    let history = strip_binary_parts(
        &ChatMessage::user(MessageContent::from_parts(parts.clone())),
        strip_labels,
    );
    let outgoing = ChatMessage::user(MessageContent::from_parts(prepare_binaries_for_provider(
        parts,
        model,
        uploads_dir,
        source_paths,
    )?));
    Ok((history, outgoing))
}

/// Tool-delivered binaries need their actual source path on later turns too.
pub(super) fn tool_binary_history_references(
    parts: Vec<ContentPart>,
    uploads_dir: &str,
    source_paths: &[String],
) -> ChatMessage {
    let mut bin_idx = 0;
    let refs = parts.into_iter().map(|part| match part {
        ContentPart::Binary(binary) => {
            let source = source_paths.get(bin_idx).map(String::as_str);
            bin_idx += 1;
            let name = binary.name.as_deref().unwrap_or("unnamed");
            let reference = existing_binary_path(&binary, uploads_dir, source)
                .map(|path| {
                    format!(
                        "[File: {name} ({}) at {}]",
                        binary.content_type,
                        path.display()
                    )
                })
                .unwrap_or_else(|| {
                    format!(
                        "[Historical attachment unavailable: {name} ({})]",
                        binary.content_type
                    )
                });
            ContentPart::Text(reference)
        }
        other => other,
    });
    ChatMessage::user(MessageContent::from_parts(refs.collect::<Vec<_>>()))
}

/// Prepare live binary parts for the selected provider before any request.
pub(super) fn prepare_binaries_for_provider(
    parts: Vec<ContentPart>,
    model: &str,
    uploads_dir: &str,
    source_paths: &[String],
) -> Result<Vec<ContentPart>, AttachmentError> {
    let mut bin_idx = 0;
    parts
        .into_iter()
        .map(|part| match part {
            ContentPart::Binary(binary) => {
                let source = source_paths.get(bin_idx).map(String::as_str);
                bin_idx += 1;
                if crate::media_capabilities::supports_native(model, &binary.content_type)
                    && binary_type_matches_content(&binary, model)
                {
                    if matches!(
                        genai::adapter::AdapterKind::from_model(model),
                        Ok(genai::adapter::AdapterKind::Anthropic)
                    ) {
                        match prepare_anthropic_binary(binary.clone()) {
                            Ok(part) => return Ok(part),
                            Err(_) => {
                                return Ok(ContentPart::Text(unsupported_binary_reference(
                                    &binary,
                                    uploads_dir,
                                    source,
                                )));
                            }
                        }
                    }
                    return Ok(ContentPart::Binary(binary));
                }
                Ok(ContentPart::Text(unsupported_binary_reference(
                    &binary,
                    uploads_dir,
                    source,
                )))
            }
            other => Ok(other),
        })
        .collect()
}

fn binary_type_matches_content(binary: &genai::chat::Binary, model: &str) -> bool {
    use base64::Engine as _;
    let genai::chat::BinarySource::Base64(encoded) = &binary.source else {
        return false;
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) else {
        return false;
    };
    match binary.content_type.to_ascii_lowercase().as_str() {
        "application/pdf" => is_pdf_bytes(&bytes),
        "image/png" => match super::png::classify(&bytes) {
            Some(super::png::Frames::Static) => true,
            Some(super::png::Frames::Animated) => animation_allowed(model, "image/png"),
            None => false,
        },
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/gif" => match super::gif::classify(&bytes) {
            Some(super::gif::Frames::Static) => true,
            Some(super::gif::Frames::Animated) => animation_allowed(model, "image/gif"),
            None => false,
        },
        "image/webp" => match super::webp::classify(&bytes) {
            Some(super::webp::Frames::Static) => true,
            Some(super::webp::Frames::Animated) => animation_allowed(model, "image/webp"),
            None => false,
        },
        "audio/mpeg" => {
            bytes.starts_with(b"ID3")
                || bytes
                    .get(0..2)
                    .is_some_and(|h| h[0] == 0xff && h[1] & 0xe0 == 0xe0)
        }
        "audio/wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        _ => false,
    }
}

fn animation_allowed(model: &str, mime: &str) -> bool {
    matches!(
        crate::media_capabilities::animation_mode(model, mime),
        Some(crate::media_capabilities::AnimationMode::AnimatedAllowed)
    )
}

fn prepare_anthropic_binary(
    mut binary: genai::chat::Binary,
) -> Result<ContentPart, AttachmentError> {
    use base64::Engine as _;
    use genai::chat::BinarySource;

    let name = binary.name.clone().unwrap_or_else(|| "unnamed".to_string());
    match &binary.source {
        BinarySource::Url(_) if binary.is_image() || binary.is_pdf() => {
            Ok(ContentPart::Binary(binary))
        }
        BinarySource::Url(_) => Err(AttachmentError::UnsupportedAnthropic {
            name,
            content_type: binary.content_type,
        }),
        BinarySource::Base64(encoded) => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded.as_bytes())
                .map_err(|_| AttachmentError::UnsupportedAnthropic {
                    name: name.clone(),
                    content_type: binary.content_type.clone(),
                })?;
            if is_pdf_bytes(&bytes) {
                binary.content_type = "application/pdf".to_string();
                return Ok(ContentPart::Binary(binary));
            }
            if binary.is_image() {
                return Ok(ContentPart::Binary(binary));
            }
            Err(AttachmentError::UnsupportedAnthropic {
                name,
                content_type: binary.content_type,
            })
        }
    }
}

fn is_pdf_bytes(bytes: &[u8]) -> bool {
    let header_end = bytes.len().min(1024);
    let has_header = bytes[..header_end].windows(8).any(|w| {
        w[0..5] == *b"%PDF-" && w[5].is_ascii_digit() && w[6] == b'.' && w[7].is_ascii_digit()
    });
    let trailer_start = bytes.len().saturating_sub(1024);
    has_header && bytes[trailer_start..].windows(5).any(|w| w == b"%%EOF")
}

/// Normalize legacy embedded binaries for every destination adapter.
pub(super) fn normalize_replayed_binaries_for_provider(
    messages: &mut [ChatMessage],
    model: &str,
    uploads_dir: &str,
) -> usize {
    let mut replaced = 0;
    for message in messages {
        let parts = std::mem::take(&mut message.content).into_parts();
        let normalized: Vec<ContentPart> = parts
            .into_iter()
            .map(|part| match part {
                ContentPart::Binary(binary) => {
                    if crate::media_capabilities::supports_native(model, &binary.content_type)
                        && binary_type_matches_content(&binary, model)
                    {
                        if matches!(
                            genai::adapter::AdapterKind::from_model(model),
                            Ok(genai::adapter::AdapterKind::Anthropic)
                        ) {
                            if let Ok(part) = prepare_anthropic_binary(binary.clone()) {
                                return part;
                            }
                        } else {
                            return ContentPart::Binary(binary);
                        }
                    }
                    replaced += 1;
                    ContentPart::Text(
                        verified_replayed_reference(&binary, uploads_dir).unwrap_or_else(|| {
                            format!(
                                "[Historical attachment unavailable: {} ({})]",
                                binary.name.as_deref().unwrap_or("unnamed"),
                                binary.content_type
                            )
                        }),
                    )
                }
                other => other,
            })
            .collect();
        message.content = MessageContent::from_parts(normalized);
    }
    replaced
}

#[cfg(test)]
fn prepare_binaries_for_test(
    parts: Vec<ContentPart>,
    model: &str,
    uploads_dir: &str,
    source_paths: &[String],
) -> Vec<ContentPart> {
    prepare_binaries_for_provider(parts, model, uploads_dir, source_paths).unwrap()
}

/// Build the binary text stand-in: name, content type, absolute path
/// (reachable from the agent's workspace cwd), and a type-matched hint —
/// shell extraction for documents, delegation for unviewable media. Prefers
/// `source_path`, then `uploads_dir`, then the bare name.
fn unsupported_binary_reference(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
    source_path: Option<&str>,
) -> String {
    existing_binary_reference(binary, uploads_dir, source_path).unwrap_or_else(|| {
        let name = binary.name.clone().unwrap_or_else(|| "unnamed".to_string());
        binary_reference_at_path(binary, &name)
    })
}

fn existing_binary_reference(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
    source_path: Option<&str>,
) -> Option<String> {
    let path = existing_binary_path(binary, uploads_dir, source_path)?;
    Some(binary_reference_at_path(binary, &path.to_string_lossy()))
}

fn existing_binary_path(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
    source_path: Option<&str>,
) -> Option<std::path::PathBuf> {
    crate::tools::agent_fs::with_agent_fs_blocking(None, || {
        existing_binary_path_in_domain(binary, uploads_dir, source_path)
    })
    .ok()
    .flatten()
}

fn existing_binary_path_in_domain(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
    source_path: Option<&str>,
) -> Option<std::path::PathBuf> {
    let name = binary.name.as_deref().unwrap_or("unnamed");
    let supplied = source_path.and_then(|path| std::fs::canonicalize(path).ok());
    let path = if let Some(path) = supplied {
        path
    } else {
        if std::path::Path::new(name).file_name()?.to_str()? != name {
            return None;
        }
        let root = std::fs::canonicalize(uploads_dir).ok()?;
        let upload = std::fs::canonicalize(root.join(name)).ok()?;
        if !upload.starts_with(root) {
            return None;
        }
        upload
    };
    path.is_file().then_some(path)
}

fn verified_replayed_reference(binary: &genai::chat::Binary, uploads_dir: &str) -> Option<String> {
    crate::tools::agent_fs::with_agent_fs_blocking(None, || {
        verified_replayed_reference_in_domain(binary, uploads_dir)
    })
    .ok()
    .flatten()
}

fn verified_replayed_reference_in_domain(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
) -> Option<String> {
    use base64::Engine as _;
    let genai::chat::BinarySource::Base64(encoded) = &binary.source else {
        return None;
    };
    let name = binary.name.as_deref()?;
    if std::path::Path::new(name).file_name()?.to_str()? != name {
        return None;
    }
    let root = std::fs::canonicalize(uploads_dir).ok()?;
    let file = std::fs::canonicalize(root.join(name)).ok()?;
    if !file.starts_with(&root) || !file.is_file() {
        return None;
    }
    let size = std::fs::metadata(&file).ok()?.len() as usize;
    if encoded.len() > size.div_ceil(3) * 4 + 4 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .ok()?;
    if bytes
        != crate::tools::agent_fs::read_upload(std::path::Path::new(uploads_dir), &file).ok()?
    {
        return None;
    }
    Some(binary_reference_at_path(binary, &file.to_string_lossy()))
}

fn binary_reference_at_path(binary: &genai::chat::Binary, path: &str) -> String {
    let name = binary.name.clone().unwrap_or_else(|| "unnamed".to_string());
    let mime = &binary.content_type;
    let how = if binary.is_image() || binary.is_audio() {
        format!(
            "Saturn did not send this {mime} natively on this route; inspect the original \
             file at this path with tools or delegate file analysis"
        )
    } else if mime.eq_ignore_ascii_case("application/pdf") {
        format!(
            "Saturn did not send this PDF natively; extract its text in bash, e.g. \
             `pdftotext {} -`",
            shell_single_quote(path)
        )
    } else {
        format!(
            "Saturn did not send this {mime} natively on this route; read it from \
             that path with your shell tools"
        )
    };
    format!("[File: {name} ({mime}) at {path} — {how}]")
}

/// POSIX single-quote for a shell-command hint. A `'` becomes `'\''`
/// (close, escaped quote, reopen) so a quoted filename can't break/inject.
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Build a tool results message containing tool_response blocks.
pub(super) fn build_tool_results_message(responses: Vec<ToolResponse>) -> ChatMessage {
    let parts: Vec<ContentPart> = responses
        .into_iter()
        .map(ContentPart::ToolResponse)
        .collect();
    ChatMessage {
        role: ChatRole::Tool,
        content: MessageContent::from_parts(parts),
        options: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Agent, AgentStatus};
    use crate::github_app::GithubAuth;
    use std::path::Path;

    #[test]
    fn unterminated_attachment_markers_preserve_utf8_suffix_and_part_order() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "attachment body").unwrap();
        let expected_attachment = format!(
            "[File: note.txt (text/plain)] at {}; 15 bytes; \
             sha256=baebb75e3b75608ff9c4483c5c93ae00b989a63378a9d0831fecc26f8c75f90e. \
             Use read_upload with filename or read_file to read it explicitly.",
            file.display()
        );
        for suffix in ["é [attachment:", "🙂 [attachment:2", "中文 [attachment:尾"] {
            let message = Message {
                id: "message".into(),
                sender: MessageSender::System,
                to_agent: "agent".into(),
                msg_type: MessageType::Standard,
                urgency: crate::db::Urgency::Normal,
                workstream: None,
                payload: format!("before [attachment:1]{suffix}"),
                callback_id: None,
                processed: false,
                created_at: 0,
                attachments: Some(vec![file.to_string_lossy().into_owned()]),
            };
            let parts =
                build_user_content(&message, "system", None, dir.path().to_str().unwrap()).unwrap();
            assert_eq!(parts.len(), 3);
            assert!(matches!(&parts[0], ContentPart::Text(t) if t.ends_with("before ")));
            assert!(matches!(&parts[1], ContentPart::Text(t) if t == &expected_attachment));
            assert!(matches!(&parts[2], ContentPart::Text(t) if t == suffix));
        }
    }

    fn call(id: &str) -> ToolCall {
        ToolCall {
            call_id: id.to_string(),
            fn_name: "bash".to_string(),
            fn_arguments: serde_json::json!({}),
            thought_signatures: None,
        }
    }

    fn part_kinds(msg: &ChatMessage) -> Vec<&'static str> {
        msg.content
            .parts()
            .iter()
            .map(|p| match p {
                ContentPart::ThoughtSignature(_) => "sig",
                ContentPart::Text(_) => "text",
                ContentPart::ToolCall(_) => "call",
                _ => "other",
            })
            .collect()
    }

    #[test]
    fn thought_signatures_sit_between_text_and_tool_calls() {
        // A signature emitted before the text is dropped en route.
        let msg = build_assistant_message_full(
            "thinking done",
            vec![call("c1")],
            None,
            vec!["sig-a".to_string()],
        );
        assert_eq!(part_kinds(&msg), vec!["text", "sig", "call"]);
    }

    fn signatures_of(msg: &ChatMessage) -> Vec<&str> {
        msg.content
            .parts()
            .iter()
            .filter_map(|p| match p {
                ContentPart::ThoughtSignature(s) => Some(s.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn every_signature_is_kept_in_capture_order() {
        // Dropping any signature costs the provider a prefix-cache hit.
        let msg = build_assistant_message_full(
            "",
            vec![call("c1"), call("c2")],
            None,
            vec!["sig-old".to_string(), "sig-new".to_string()],
        );
        assert_eq!(part_kinds(&msg), vec!["sig", "sig", "call", "call"]);
        assert_eq!(signatures_of(&msg), vec!["sig-old", "sig-new"]);
    }

    #[test]
    fn signatures_are_dropped_without_tool_calls() {
        // A signature with no call to authenticate is meaningless.
        let msg =
            build_assistant_message_full("just text", Vec::new(), None, vec!["sig-a".to_string()]);
        assert_eq!(part_kinds(&msg), vec!["text"]);
    }

    #[test]
    fn tool_call_signature_field_is_cleared_to_avoid_double_replay() {
        // Both representations present would replay every signature twice.
        let mut carrying = call("c1");
        carrying.thought_signatures = Some(vec!["sig-a".to_string()]);
        let msg = build_assistant_message_full("", vec![carrying], None, vec!["sig-a".to_string()]);
        let calls: Vec<&ToolCall> = msg
            .content
            .parts()
            .iter()
            .filter_map(|p| match p {
                ContentPart::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].thought_signatures.is_none(),
            "signatures must survive only as parts, never on both"
        );
        assert_eq!(part_kinds(&msg), vec!["sig", "call"]);
    }

    #[test]
    fn assistant_message_with_signatures_round_trips_through_json() {
        // History round-trips as JSON; signatures must survive that hop.
        let msg = build_assistant_message_full(
            "",
            vec![call("c1")],
            None,
            vec!["sig-a".to_string(), "sig-b".to_string()],
        );
        let json = serde_json::to_string(&msg).expect("serializes");
        let back: ChatMessage = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(signatures_of(&back), vec!["sig-a", "sig-b"]);
        assert_eq!(part_kinds(&back), vec!["sig", "sig", "call"]);
    }

    #[test]
    fn no_signatures_leaves_assistant_parts_unchanged() {
        // Signature-free turns keep the plain text-then-calls shape.
        let plain = build_assistant_message_with_tools_and_reasoning(
            "hi",
            vec![call("c1"), call("c2")],
            None,
        );
        assert_eq!(part_kinds(&plain), vec!["text", "call", "call"]);

        // Empty text must not emit a stray empty Text part.
        let no_text = build_assistant_message_with_tools_and_reasoning("", vec![call("c1")], None);
        assert_eq!(part_kinds(&no_text), vec!["call"]);
    }

    fn auth_with(effective: Option<Vec<String>>) -> GithubAuth {
        GithubAuth {
            token: "ghs_x".into(),
            account_login: "acme".into(),
            bot_login: "saturn-app[bot]".into(),
            bot_email: "1+saturn-app[bot]@users.noreply.github.com".into(),
            effective_repos: effective,
            pat: false,
        }
    }

    #[test]
    fn github_section_unrestricted_says_every_repo() {
        let s = github_section(&GithubAccess::Granted(auth_with(None)));
        assert!(s.contains("every repository the App is installed on"));
        assert!(!s.contains("request_github_repo"));
    }

    #[test]
    fn github_section_pat_discloses_token_auth_and_owner_identity() {
        let auth = GithubAuth {
            token: "ghp_x".into(),
            account_login: "octocat".into(),
            bot_login: "octocat".into(),
            bot_email: "7+octocat@users.noreply.github.com".into(),
            effective_repos: None,
            pat: true,
        };
        let s = github_section(&GithubAccess::Granted(auth));
        assert!(s.contains("personal access token"));
        assert!(s.contains("every repository the token can reach"));
        assert!(!s.contains("GitHub App installed on"));
        assert!(!s.contains("request_github_repo"));
    }

    #[test]
    fn github_section_restricted_lists_repos_and_request_tool() {
        let s = github_section(&GithubAccess::Granted(auth_with(Some(vec![
            "acme/alpha".into(),
            "acme/beta".into(),
        ]))));
        assert!(s.contains("acme/alpha"));
        assert!(s.contains("acme/beta"));
        assert!(
            s.contains("request_github_repo"),
            "restricted agents must be told how to request more access"
        );
    }

    #[test]
    fn github_section_disconnected_points_at_settings() {
        let s = github_section(&GithubAccess::Unavailable);
        assert!(s.contains("No GitHub App is connected"));
    }

    #[test]
    fn github_section_without_repositories_points_at_request_tool() {
        let s = github_section(&GithubAccess::NoRepositories {
            account_login: "acme".into(),
        });
        assert!(s.contains("@acme"));
        assert!(s.contains("request_github_repo"));
        assert!(!s.contains("No GitHub App is connected"));
    }

    /// Docker-shape uploads dir for prompt tests — fixed length so token-
    /// budget ceilings stay stable regardless of where the test runs.
    const TEST_UPLOADS_DIR: &str = "/data/uploads";

    fn stub_agent() -> Agent {
        Agent {
            id: "a1".into(),
            title: "alpha".into(),
            role: None,
            workstream: None,
            status: AgentStatus::Idle,
            last_activity: 0,
            parent_id: None,
            idle_timeout_secs: None,
            system_prompt: None,
            model: None,
            model_tier: None,
            reasoning_effort: None,
            created_at: 0,
            auto_terminate_after_callback: false,
            spawn_callback_id: None,
            ephemeral_parent_id: None,
            ephemeral_history_snapshot_rowid: None,
            error_message: None,
            is_skill_scout: false,
            skill_scout_model: None,
            skill_scout_reasoning_effort: None,
            avatar_path: None,
            avatar_source_path: None,
            avatar_transform: None,
        }
    }

    /// Ephemeral forks must produce a byte-identical system prompt to their
    /// target — the prompt-cache guarantee (Anthropic prefix cache hits
    /// across recent turns and sibling forks). Fork-specific guidance lives
    /// as a `from_label='system'` history row instead. Locks the contract:
    /// fails if a future edit appends a fork-only block or diverges any
    /// agent field `build_system_prompt` reads.
    #[test]
    fn build_system_prompt_is_byte_identical_for_fork_vs_target() {
        let target = stub_agent();
        // Fork inherits all identity fields build_system_prompt reads; the
        // ephemeral-only fields that differ aren't consumed by it.
        let fork = Agent {
            id: "fork-distinct-id".into(),
            title: target.title.clone(),
            role: target.role.clone(),
            workstream: target.workstream.clone(),
            status: target.status.clone(),
            last_activity: target.last_activity,
            parent_id: target.parent_id.clone(),
            idle_timeout_secs: Some(0),
            system_prompt: target.system_prompt.clone(),
            model: target.model.clone(),
            model_tier: target.model_tier.clone(),
            reasoning_effort: target.reasoning_effort.clone(),
            created_at: target.created_at,
            auto_terminate_after_callback: true,
            spawn_callback_id: None,
            ephemeral_parent_id: Some(target.id.clone()),
            ephemeral_history_snapshot_rowid: Some(42),
            error_message: None,
            is_skill_scout: false,
            skill_scout_model: None,
            skill_scout_reasoning_effort: None,
            avatar_path: None,
            avatar_source_path: None,
            avatar_transform: None,
        };

        assert_eq!(
            build_system_prompt(&target, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            build_system_prompt(&fork, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            "legacy-mode system prompt must be byte-identical for fork and target — prompt cache depends on this"
        );

        let ws = Path::new("/workspace/agents/x");
        let sd = Path::new("/workspace/shared");
        assert_eq!(
            build_system_prompt(
                &target,
                Some(ws),
                Some(sd),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR
            ),
            build_system_prompt(
                &fork,
                Some(ws),
                Some(sd),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR
            ),
            "workspace-mode system prompt must be byte-identical for fork and target"
        );
    }

    /// FILES block must template the configured uploads dir, not hard-code
    /// one — a mismatch between the prompt's claimed dir and the actual
    /// serving dir makes every agent-generated file invisible to the user.
    #[test]
    fn prompt_files_block_names_configured_uploads_dir() {
        let a = stub_agent();
        let custom = "/srv/saturn-custom-uploads";

        for prompt in [
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, custom),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                &GithubAccess::Unavailable,
                custom,
            ),
        ] {
            assert!(
                prompt.contains("FILES:"),
                "FILES block must appear in both modes"
            );
            assert!(
                prompt.contains(custom),
                "FILES block must name the configured uploads dir ({custom}); got:\n{prompt}"
            );
            // Regression lock: a re-introduced hard-coded path fails here.
            assert!(
                !prompt.contains("/app/uploads"),
                "FILES block must not hard-code `/app/uploads` when the configured \
                 dir is something else; got:\n{prompt}"
            );
        }
    }

    #[test]
    fn prompt_mentions_list_pending_callbacks_in_both_modes() {
        let a = stub_agent();
        let legacy =
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR);
        assert!(
            legacy.contains("list_pending_callbacks"),
            "legacy prompt should mention list_pending_callbacks"
        );

        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let workspace = build_system_prompt(
            &a,
            Some(ws),
            Some(sd),
            &GithubAccess::Unavailable,
            TEST_UPLOADS_DIR,
        );
        assert!(
            workspace.contains("list_pending_callbacks"),
            "workspace prompt should mention list_pending_callbacks"
        );
    }

    #[test]
    fn prompt_mentions_ship_end_to_end_in_both_modes() {
        let a = stub_agent();
        let legacy =
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR);
        assert!(legacy.contains("Ship end-to-end"));

        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let workspace = build_system_prompt(
            &a,
            Some(ws),
            Some(sd),
            &GithubAccess::Unavailable,
            TEST_UPLOADS_DIR,
        );
        assert!(workspace.contains("Ship end-to-end"));
    }

    /// Agents have no terminate tool, so NORMS must say they can't terminate
    /// others AND give cap-hit recovery paths besides asking peers to exit
    /// (else an orchestrator at the cap loops asking peers to die). Locks
    /// both halves in both modes.
    #[test]
    fn prompt_states_no_self_terminate_and_cap_recovery() {
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(prompt.contains("cannot terminate agents"));
            assert!(prompt.contains("agent cap"));
            assert!(prompt.contains("ask_agent"));
        }
    }

    /// ask_agent-vs-send_message routing is load-bearing NORMS content —
    /// without it agents default to send_message for queries, polluting
    /// inboxes and bloating context. Locks both tool names, the
    /// discriminator phrasing, and the fan-out anti-pattern guidance
    /// (serialize one-per-turn → use `ask_agent` × N).
    #[test]
    fn prompt_routes_queries_to_ask_agent_in_both_modes() {
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(prompt.contains("ask_agent"), "must name ask_agent");
            assert!(
                prompt.contains("send_message"),
                "must name send_message for contrast"
            );
            assert!(
                prompt.contains("read-only"),
                "must name the discriminator on the ask_agent side (read-only queries)"
            );
            assert!(
                prompt.contains("must retain"),
                "must name the discriminator on the send_message side"
            );
            assert!(
                prompt.contains("serialize"),
                "must name the parallel-send_message serialization anti-pattern"
            );
            assert!(
                prompt.contains("`ask_agent` × N") || prompt.contains("`ask_agent` x N"),
                "must point at ask_agent × N as the fan-out alternative"
            );
        }
    }

    #[test]
    fn prompt_tells_agents_to_always_use_ask_user_for_questions() {
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(
                prompt.contains("ask_user"),
                "prompt must reference the ask_user tool in NORMS"
            );
            assert!(
                prompt.contains("never reaches the user"),
                "prompt must name the 'question in plain text' failure mode"
            );
        }
    }

    #[test]
    fn review_depth_does_not_grant_merge_authority() {
        let prompt = workspace_prompt();
        assert!(prompt.contains("review depth and merge authority separately"));
        assert!(prompt.contains("finish independent review and required gates but never merge"));
        assert!(prompt.contains("explicit user authorization"));
        assert!(prompt.contains("Never merge while review is pending"));
        assert!(prompt.contains("READY alone is not approval"));
        assert!(!prompt.contains("Don't spawn a reviewer. Don't merge."));
    }

    #[test]
    fn workspace_prompt_always_includes_review_and_do_not_blocks() {
        let a = stub_agent();
        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let prompt = build_system_prompt(
            &a,
            Some(ws),
            Some(sd),
            &GithubAccess::Unavailable,
            TEST_UPLOADS_DIR,
        );

        assert!(
            prompt.contains("REVIEW:"),
            "workspace prompt must have REVIEW block"
        );
        assert!(
            prompt.contains("DO NOT:"),
            "workspace prompt must have DO NOT block"
        );
        assert!(prompt.contains("GIT FLOW (required"));
        assert!(
            !prompt.contains("orchestrator"),
            "prompt must not use the word 'orchestrator'"
        );
        assert!(
            prompt.contains("PARALLELIZATION:"),
            "workspace prompt must have PARALLELIZATION block"
        );
        assert!(
            prompt.contains("Parallel speedup") && prompt.contains("Context preservation"),
            "PARALLELIZATION block must name both delegation axes (speedup + context preservation)"
        );
        assert!(
            !prompt.contains("Default to maximum parallelism"),
            "PARALLELIZATION block must not push unconditional max-parallelism — regression lock on the framing that drove recursive fan-out fractals"
        );
        assert!(
            !prompt.contains("other agents are cheap"),
            "top_level_directives must not claim 'other agents are cheap' — false on the context axis"
        );
        assert!(
            !prompt.contains("list_pending_callbacks is available"),
            "prompt must not invite list_pending_callbacks polling — that wording drove between-ping spam"
        );
        assert!(
            prompt.contains("GOOD:") && prompt.contains("BAD:"),
            "PARALLELIZATION block must include concrete GOOD / BAD examples"
        );
    }

    /// Chat-text-is-not-a-reply: agent B receives a `send_message` from A
    /// (no callback), replies in plain text, never calls `send_message`
    /// back — A never sees it since chat lands in B's own history, not A's
    /// inbox. Same failure misdirects a reply meant for A into a turn a
    /// human is reading. Locks the ADDRESSING block plus the CALLBACKS
    /// no-callback-ID instruction that reinforces it.
    #[test]
    fn prompt_clarifies_chat_audience_and_no_callback_reply_path() {
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(
                prompt.contains("ADDRESSING — WHO ACTUALLY RECEIVES YOUR WORDS:"),
                "the ADDRESSING block itself must appear in both prompt modes"
            );
            assert!(
                prompt.contains("Plain text you write is not a reply"),
                "ADDRESSING must name the audience model: users yes, agents no"
            );
            assert!(
                prompt.contains("A turn answers only the sender(s) on its `From:` line(s)"),
                "ADDRESSING must anchor the reader on the From: line of this turn"
            );
            // The load-bearing rule: check the reader before writing prose
            // that addresses one. Deleting it must fail this test.
            assert!(
                prompt.contains("name the reader")
                    && prompt.contains("those words belong in a `send_message` payload"),
                "ADDRESSING must tell the agent to name the reader and route to send_message"
            );
            assert!(
                prompt.contains("If a message has NO Callback ID, no reply is required"),
                "CALLBACKS block must cover the no-callback-ID case"
            );
            assert!(
                prompt.contains("any reply you do want to make must be a `send_message`"),
                "CALLBACKS block must close the loop on chat-text-is-not-a-reply"
            );
        }
    }

    #[test]
    fn legacy_prompt_parallelization_block_uses_two_axis_framing() {
        let a = stub_agent();
        let prompt =
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR);

        assert!(prompt.contains("PARALLELIZATION:"));
        assert!(
            prompt.contains("Parallel speedup") && prompt.contains("Context preservation"),
            "legacy-mode PARALLELIZATION block must name both axes too"
        );
        assert!(
            !prompt.contains("Default to maximum parallelism"),
            "legacy-mode regression lock"
        );
        assert!(
            !prompt.contains("other agents are cheap"),
            "legacy-mode top_level_directives regression lock"
        );
    }

    #[test]
    fn prompt_mentions_create_watcher_in_both_modes() {
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(
                prompt.contains("create_watcher"),
                "NORMS must direct agents at create_watcher for poll-based wake triggers"
            );
            // Load-bearing: without it agents pick interval_seconds > 0 for
            // chat-style triggers, burning LLM tokens or hitting latency walls.
            assert!(
                prompt.contains("interval_seconds=0"),
                "NORMS must surface the continuous-mode (interval_seconds=0) hint"
            );
            // Without this, agents ask the user to paste tokens in chat.
            assert!(
                prompt.contains("env_credentials_to_collect"),
                "NORMS must point at env_credentials_to_collect, not workspace files"
            );
            assert!(
                prompt.contains("env_credentials_to_reuse"),
                "NORMS must surface the reuse path so agents don't re-prompt"
            );
            assert!(
                !prompt.contains("workspace file"),
                "NORMS must not tell agents to write tokens to a workspace file (regression \
                 from an earlier broken stance)"
            );
        }
    }

    #[test]
    fn prompt_explains_watcher_fire_outbound_tool_path() {
        // Regression guard: a watcher fire answered via assistant text
        // lands in the Saturn log, not back to the external service. NORMS
        // must cover: (1) trigger message names the outbound tool, (2)
        // assistant text isn't delivery, (3) close with the operator's line.
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(
                prompt.contains("[trigger:watcher:"),
                "NORMS must teach the agent how watcher fires are framed"
            );
            assert!(
                prompt.contains("Saturn log"),
                "NORMS must name the Saturn-log leak surface for assistant text"
            );
            assert!(
                prompt.to_lowercase().contains("outbound tool"),
                "NORMS must direct agents at the outbound tool for watcher replies"
            );
            // A trigger fire is usually an ephemeral fork, and its closing
            // line is what the operator sees — a bare ack would erase it.
            assert!(
                prompt.contains("one short line on what you did"),
                "NORMS must ask for a closing summary line on trigger turns"
            );
        }
    }

    #[test]
    fn prompt_directs_at_catalog_first_for_third_party_services() {
        // Catalog (`list_common_integrations`/`install_common_integration`)
        // is the headline path; manual `create_mcp_integration` is fallback
        // only — without the nudge agents burn turns guessing npm names.
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(
                prompt.contains("list_common_integrations"),
                "NORMS must direct agents at list_common_integrations first"
            );
            assert!(
                prompt.contains("install_common_integration"),
                "NORMS must surface install_common_integration as the one-shot path"
            );
            // Manual tool stays mentioned but must be framed as fallback.
            assert!(
                prompt.contains("FALLBACK") || prompt.contains("fallback"),
                "NORMS must frame manual create_mcp_integration as fallback, not headline"
            );
        }
    }

    #[test]
    fn prompt_forbids_collecting_secrets_in_chat_in_both_modes() {
        // Credential-hygiene rule — without it a long conversation can
        // rationalize asking for a token in chat, the exact leak surface.
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(
                prompt.contains("NEVER ask the user to paste a secret"),
                "NORMS must forbid asking for credentials in chat at the top level"
            );
        }
    }

    #[test]
    fn prompt_warns_create_schedule_message_is_entire_prompt_in_both_modes() {
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, &GithubAccess::Unavailable, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                &GithubAccess::Unavailable,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(
                prompt.contains("recipient's prompt") || prompt.contains("entire prompt the recipient sees"),
                "NORMS must warn that create_schedule's `message` IS the recipient's prompt (not a label)"
            );
        }
    }

    #[test]
    fn workspace_prompt_tells_agents_to_install_packages_themselves() {
        let a = stub_agent();
        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let prompt = build_system_prompt(
            &a,
            Some(ws),
            Some(sd),
            &GithubAccess::Unavailable,
            TEST_UPLOADS_DIR,
        );

        assert!(
            prompt.contains("apt-get install"),
            "workspace prompt must point agents at apt for system packages"
        );
        // Namespaced agents are already root; naming sudo unconditionally sent
        // them down a path that does not exist on every platform.
        assert!(
            !prompt.contains("you have passwordless sudo"),
            "prompt must not promise sudo as the only install route"
        );
        // The tenant image ships no sudoers grant, so sudo is a fallback for
        // the dev image only -- never presented as the primary route.
        assert!(
            !prompt.contains("`sudo`. Use these"),
            "sudo must not be listed among the pre-installed tools"
        );
        assert!(
            prompt.contains("try `sudo`"),
            "the dev image has no anchor, so sudo must stay named as a fallback"
        );
    }

    /// Docker sudoers no longer grant blanket `sudo`, so `sudo rm` is
    /// unreachable and misleading in NORMS. The endgame-gate bullet must
    /// drop that phrasing while still guarding the underlying shape
    /// (rm -rf against shared state).
    #[test]
    fn workspace_prompt_endgame_gate_drops_dead_sudo_rm_bullet() {
        let a = stub_agent();
        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let prompt = build_system_prompt(
            &a,
            Some(ws),
            Some(sd),
            &GithubAccess::Unavailable,
            TEST_UPLOADS_DIR,
        );

        assert!(
            !prompt.contains("sudo rm"),
            "NORMS endgame gate must not mention `sudo rm` — the sudoers \
             scope-down (Crit #4) removes rm from the allowlist"
        );
        // Lock both the destructive verb and the target framing so a
        // partial edit (rm -rf → rm -fr) passes but bullet deletion fails.
        assert!(
            prompt.contains("rm -rf") || prompt.contains("rm -fr"),
            "NORMS endgame gate must still call out a recursive rm as a \
             one-shot-consent action"
        );
        assert!(
            prompt.contains("another agent's workspace") && prompt.contains("DB/credential"),
            "NORMS endgame gate must still scope the destructive-rm bullet \
             to shared/credential-bearing paths"
        );
    }

    #[test]
    fn workspace_prompt_teaches_bash_default_cwd_and_no_cd_prefix() {
        // Regression guard: agents prefixed every `bash` call with
        // `cd /workspace/agents/<id> &&` because the tool description
        // wrongly claimed "repository root" as the default. Locks the
        // affirmative claim plus an explicit "do NOT prefix".
        let a = stub_agent();
        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let prompt = build_system_prompt(
            &a,
            Some(ws),
            Some(sd),
            &GithubAccess::Unavailable,
            TEST_UPLOADS_DIR,
        );

        assert!(
            prompt.contains("`bash` and file-tool relative paths default to this directory"),
            "workspace prompt must tell agents bash AND the file tools default \
             to their private workspace so they stop prefixing `cd <workspace> &&` \
             and stop passing server-cwd-relative paths; got:\n{}",
            prompt
        );
        assert!(
            prompt.contains("no `cd` prefix needed"),
            "workspace prompt must explicitly forbid the `cd <workspace> && ...` \
             anti-pattern; got:\n{}",
            prompt
        );
    }

    #[test]
    fn workspace_prompt_uses_env_vars_not_uuid_paths_in_commands() {
        // Agents should never type their UUID workspace path; commands use
        // $WS/$SHARED, the concrete paths appear only in the two header lines.
        let a = stub_agent();
        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let prompt = build_system_prompt(
            &a,
            Some(ws),
            Some(sd),
            &GithubAccess::Unavailable,
            TEST_UPLOADS_DIR,
        );

        assert!(
            prompt.contains("`$WS` (this directory) and `$SHARED`"),
            "workspace prompt must introduce the $WS/$SHARED env vars; got:\n{}",
            prompt
        );
        assert!(
            prompt.contains(r#"git worktree add "$WS"/<repo>"#),
            "GIT FLOW must reference the worktree target via $WS; got:\n{}",
            prompt
        );
        assert_eq!(
            prompt.matches("/workspace/agents/a1").count(),
            1,
            "concrete private-workspace path should appear exactly once (the \
             header line), never in command examples; got:\n{}",
            prompt
        );
    }

    #[test]
    fn bash_tool_description_does_not_claim_repository_root_default() {
        // Paired with the test above: the `bash` tool description wrongly
        // claimed "repository root" as the working_dir default, causing
        // the `cd <workspace> &&` anti-pattern. Locks the wrong claim's
        // absence and the fresh-shell/no-`cd`-persistence explanation.
        let defs = crate::tools::get_tool_definitions();
        let tool = defs
            .iter()
            .find(|t| t.name.as_str() == "bash")
            .expect("bash tool must be registered");
        let desc = tool.description.as_deref().unwrap_or_default();

        assert!(
            !desc.contains("repository root"),
            "bash tool description must not claim the working_dir default is \
             'repository root' — it's the agent's private workspace; got:\n{}",
            desc
        );
        assert!(
            desc.contains("fresh shell"),
            "bash tool description must explain that each call spawns a fresh \
             shell so `cd` doesn't persist — without this, agents fall back to \
             `cd <path> &&` prefixes; got:\n{}",
            desc
        );
        assert!(
            desc.contains("private workspace") || desc.contains("working_dir"),
            "bash tool description must name the actual default behavior \
             (private workspace) or point at the working_dir param; got:\n{}",
            desc
        );
    }

    // Anti-regression ceilings on the static prompt prefix re-read every
    // turn — raise deliberately, not as a side effect of an unrelated edit.
    // Headroom covers ADDRESSING; the prefix is cached, misdirection isn't.

    const SYSTEM_PROMPT_LEGACY_CEILING: usize = 2_725;
    // Raised for name-vs-ID targeting guidance (#334).
    const SYSTEM_PROMPT_WORKSPACE_CEILING: usize = 3_625;
    // Raised for attach_skill/detach_skill, ID-prefix targeting and fork_skill.
    const TOOL_DESCRIPTIONS_DEFAULT_CEILING: usize = 4_485;
    const SCOUT_TOOL_DESCRIPTIONS_CEILING: usize = 185;

    fn workspace_prompt() -> String {
        build_system_prompt(
            &stub_agent(),
            Some(Path::new("/workspace/agents/a1")),
            Some(Path::new("/workspace/shared")),
            &GithubAccess::Unavailable,
            TEST_UPLOADS_DIR,
        )
    }

    fn legacy_prompt() -> String {
        build_system_prompt(
            &stub_agent(),
            None,
            None,
            &GithubAccess::Unavailable,
            TEST_UPLOADS_DIR,
        )
    }

    fn tool_description_tokens(tools: &[genai::chat::Tool]) -> usize {
        tools
            .iter()
            .filter_map(|t| t.description.as_deref())
            .map(crate::context::count_tokens)
            .sum()
    }

    #[test]
    fn baseline_print_token_counts() {
        // Run with `cargo test --lib -- --nocapture baseline_print` to print
        // current numbers. Always passes — diagnostic only.
        let legacy = crate::context::count_tokens(&legacy_prompt());
        let workspace = crate::context::count_tokens(&workspace_prompt());
        let tools = tool_description_tokens(&crate::tools::get_tool_definitions());
        eprintln!(
            "[density-pass baselines] legacy={legacy} workspace={workspace} default_tools={tools}"
        );
    }

    #[test]
    fn system_prompt_legacy_token_budget() {
        let tokens = crate::context::count_tokens(&legacy_prompt());
        assert!(
            tokens <= SYSTEM_PROMPT_LEGACY_CEILING,
            "legacy system prompt regressed to {tokens} tokens (ceiling {SYSTEM_PROMPT_LEGACY_CEILING})"
        );
    }

    #[test]
    fn system_prompt_workspace_token_budget() {
        let tokens = crate::context::count_tokens(&workspace_prompt());
        assert!(
            tokens <= SYSTEM_PROMPT_WORKSPACE_CEILING,
            "workspace system prompt regressed to {tokens} tokens (ceiling {SYSTEM_PROMPT_WORKSPACE_CEILING})"
        );
    }

    #[test]
    fn default_tool_descriptions_token_budget() {
        let mut added = crate::tools::tool_package::definitions();
        added.push(crate::tools::recommend_skill::tool());
        let scout_tokens = tool_description_tokens(&added);
        let tokens = tool_description_tokens(&crate::tools::get_tool_definitions()) - scout_tokens;
        assert!(
            scout_tokens <= SCOUT_TOOL_DESCRIPTIONS_CEILING,
            "Scout tool descriptions regressed to {scout_tokens} tokens"
        );
        assert!(
            tokens <= TOOL_DESCRIPTIONS_DEFAULT_CEILING,
            "default tool descriptions regressed to {tokens} tokens (ceiling {TOOL_DESCRIPTIONS_DEFAULT_CEILING})"
        );
    }

    fn stub_attached(name: &str, desc: &str) -> AttachedSkill {
        AttachedSkill {
            skill: crate::db::Skill {
                name: name.into(),
                description: desc.into(),
                when_to_use: None,
                argument_hint: None,
                allowed_tools_json: None,
                source_dir: name.into(),
                disable_model_invocation: false,
                user_invocable: true,
                model: None,
                effort: None,
                created_by_agent_id: None,
                created_at: 0,
                updated_at: 0,
                last_used_at: None,
            },
            attached_at: 0,
            attached_by: crate::db::AttachedBy::SelfAttached,
            attachment_last_used_at: None,
            use_count: 0,
        }
    }

    /// Zero attachments must still disclose the canvas catalog + authoring
    /// path — an agent with an empty loadout can otherwise never learn
    /// skills exist.
    #[test]
    fn skills_section_at_zero_attached_still_points_at_catalog() {
        let section = build_skills_section(&[]);
        assert!(section.contains("## SKILLS"));
        assert!(section.contains("no skills attached"));
        assert!(section.contains("browse_skills"));
        assert!(section.contains("attach_skill"));
        assert!(section.contains("create_skill"));
        assert!(
            section.contains("skill scout"),
            "scout disclosed at zero attached too"
        );
        assert!(!section.contains("- `"), "no entries at zero attached");
    }

    #[test]
    fn skills_section_lists_attached_with_when_and_args() {
        let mut a = stub_attached("release-notes", "Generate release notes.");
        a.skill.when_to_use = Some("After merging a release branch.".into());
        a.skill.argument_hint = Some("[diff]".into());
        let section = build_skills_section(&[a, stub_attached("tidy", "Tidy up.")]);
        assert!(section.contains("`release-notes` — Generate release notes."));
        assert!(section.contains("When to use: After merging a release branch."));
        assert!(section.contains("Arguments: [diff]"));
        assert!(section.contains("`tidy` — Tidy up."));
        assert!(section.contains("use_skill"));
        assert!(section.contains("detach_skill"));
        assert!(section.contains("create_skill"));
        // Attach/detach visibility is compact-gated; the prompt must say so.
        assert!(section.contains("compaction"));
        // Agents must know the scout system exists (user may ask about it).
        assert!(section.contains("skill scout"));
        assert!(section.contains("[Skill scout]"));
    }

    fn binary_part(content_type: &str, name: &str) -> ContentPart {
        use base64::Engine as _;
        use genai::chat::Binary;
        let bytes: &[u8] = match content_type {
            "image/png" => include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png"),
            "application/pdf" => {
                include_bytes!("../../tests/fixtures/anthropic_attachments/minimal.pdf")
            }
            _ => b"fake",
        };
        ContentPart::Binary(Binary::from_base64(
            content_type.to_string(),
            base64::engine::general_purpose::STANDARD.encode(bytes),
            Some(name.to_string()),
        ))
    }

    fn pdf_part(name: &str) -> ContentPart {
        use base64::Engine as _;
        use genai::chat::Binary;
        let encoded = base64::engine::general_purpose::STANDARD.encode(include_bytes!(
            "../../tests/fixtures/anthropic_attachments/minimal.pdf"
        ));
        ContentPart::Binary(Binary::from_base64(
            "application/pdf",
            encoded,
            Some(name.to_string()),
        ))
    }

    fn is_binary(part: &ContentPart) -> bool {
        matches!(part, ContentPart::Binary(_))
    }

    #[test]
    fn openai_adapter_degrades_pdf_to_bash_extraction_reference() {
        // Moonshot/Kimi (OpenAI adapter) rejects the `{"type":"file"}` part a
        // PDF Binary serializes to — must degrade to a text reference with
        // the absolute path + a pdftotext hint.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("report.pdf"), b"%PDF-1.4 fake").unwrap();
        let abs = std::fs::canonicalize(dir.path().join("report.pdf")).unwrap();
        let parts = vec![
            ContentPart::Text("see attached".into()),
            binary_part("application/pdf", "report.pdf"),
        ];
        let out = prepare_binaries_for_test(
            parts,
            "openai::kimi-k2.6",
            &dir.path().to_string_lossy(),
            &[],
        );
        assert!(matches!(&out[0], ContentPart::Text(t) if t == "see attached"));
        let t = match &out[1] {
            ContentPart::Text(t) => t,
            other => panic!("expected text reference, got {other:?}"),
        };
        assert!(t.contains("report.pdf"), "names the file: {t}");
        assert!(t.contains("application/pdf"), "names the type: {t}");
        assert!(t.contains("pdftotext"), "hints PDF text extraction: {t}");
        assert!(
            t.contains("did not send this PDF natively"),
            "explains why: {t}"
        );
        // Absolute path so a shell launched from the workspace cwd can reach it.
        assert!(
            t.contains(&*abs.to_string_lossy()),
            "carries the absolute path {}: {t}",
            abs.display()
        );
        assert!(
            !t.contains("read_upload"),
            "must not loop via read_upload: {t}"
        );
    }

    #[test]
    fn openai_adapter_uses_generic_hint_for_non_pdf_binary() {
        // Non-PDF documents can't use pdftotext; the hint stays generic.
        let parts = vec![binary_part("application/octet-stream", "data.bin")];
        let out = prepare_binaries_for_test(parts, "openai::kimi-k2.6", "/no/such/dir", &[]);
        let t = match &out[0] {
            ContentPart::Text(t) => t,
            other => panic!("expected text reference, got {other:?}"),
        };
        assert!(t.contains("data.bin"));
        assert!(!t.contains("pdftotext"), "no pdftotext for non-PDF: {t}");
        assert!(t.contains("shell tools"), "generic shell hint: {t}");
    }

    #[test]
    fn text_only_model_degrades_image_to_a_path_reference() {
        // DeepSeek 400s on the `image_url` part an image Binary serializes to
        // ("unknown variant `image_url`, expected `text`") — degrade instead.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), b"PNG").unwrap();
        let abs = std::fs::canonicalize(dir.path().join("shot.png")).unwrap();
        let parts = vec![binary_part("image/png", "shot.png")];
        let out = prepare_binaries_for_test(
            parts,
            "deepseek::deepseek-v4-flash",
            &dir.path().to_string_lossy(),
            &[],
        );
        let t = match &out[0] {
            ContentPart::Text(t) => t,
            other => panic!("expected text reference, got {other:?}"),
        };
        assert!(t.contains("shot.png"));
        assert!(t.contains("image/png"));
        assert!(t.contains(&*abs.to_string_lossy()), "carries the path: {t}");
        assert!(
            t.contains("did not send this image/png natively"),
            "explains routing: {t}"
        );
        assert!(
            !t.contains("can't see images"),
            "no model-blindness claim: {t}"
        );
        assert!(!t.contains("shell tools"), "no bogus shell hint: {t}");
    }

    #[test]
    fn text_only_model_degrades_audio_too() {
        let parts = vec![binary_part("audio/wav", "clip.wav")];
        let out =
            prepare_binaries_for_test(parts, "deepseek::deepseek-v4-pro", "/no/such/dir", &[]);
        let t = match &out[0] {
            ContentPart::Text(t) => t,
            other => panic!("expected text reference, got {other:?}"),
        };
        assert!(
            t.contains("did not send this audio/wav natively"),
            "audio routing: {t}"
        );
        assert!(
            !t.contains("can't hear audio"),
            "no model-deafness claim: {t}"
        );
    }

    #[test]
    fn text_only_model_keeps_source_paths_aligned_when_both_degrade() {
        // With media degrading too, every binary consumes a source-path slot;
        // a misaligned `bin_idx` would hand the PDF the image's path.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), b"PNG").unwrap();
        std::fs::write(dir.path().join("doc.pdf"), b"%PDF").unwrap();
        let img = std::fs::canonicalize(dir.path().join("shot.png")).unwrap();
        let pdf = std::fs::canonicalize(dir.path().join("doc.pdf")).unwrap();
        let parts = vec![
            binary_part("image/png", "shot.png"),
            binary_part("application/pdf", "doc.pdf"),
        ];
        let out = prepare_binaries_for_test(
            parts,
            "deepseek::deepseek-v4-flash",
            "",
            &[
                img.to_string_lossy().into_owned(),
                pdf.to_string_lossy().into_owned(),
            ],
        );
        let texts: Vec<&String> = out
            .iter()
            .map(|p| match p {
                ContentPart::Text(t) => t,
                other => panic!("expected every binary degraded, got {other:?}"),
            })
            .collect();
        assert!(texts[0].contains(&*img.to_string_lossy()));
        assert!(texts[1].contains(&*pdf.to_string_lossy()));
        assert!(!texts[1].contains(&*img.to_string_lossy()));
    }

    #[test]
    fn vision_capable_openai_adapter_still_passes_images_through() {
        // Only text-only models degrade media; Kimi keeps the image part.
        let parts = vec![binary_part("image/png", "shot.png")];
        let out = prepare_binaries_for_test(parts, "openai::kimi-k2.6", "/no/such/dir", &[]);
        assert!(is_binary(&out[0]), "image passes through on a vision model");
    }

    #[test]
    fn source_paths_stay_aligned_when_an_image_precedes_a_document() {
        // `bin_idx` must advance on EVERY binary (image included) so a
        // passed-through image doesn't shift the doc's source-path index —
        // a regression here would attribute the image's path to the PDF.
        let imgdir = tempfile::tempdir().unwrap();
        std::fs::write(imgdir.path().join("shot.png"), b"PNG").unwrap();
        let img_abs = std::fs::canonicalize(imgdir.path().join("shot.png")).unwrap();
        let pdfdir = tempfile::tempdir().unwrap();
        std::fs::write(pdfdir.path().join("doc.pdf"), b"%PDF").unwrap();
        let pdf_abs = std::fs::canonicalize(pdfdir.path().join("doc.pdf")).unwrap();

        let parts = vec![
            binary_part("image/png", "shot.png"),
            binary_part("application/pdf", "doc.pdf"),
        ];
        // source_paths is 1:1 with binary parts: [image, pdf].
        let out = prepare_binaries_for_test(
            parts,
            "openai::kimi-k2.6",
            "",
            &[
                img_abs.to_string_lossy().into_owned(),
                pdf_abs.to_string_lossy().into_owned(),
            ],
        );
        assert!(is_binary(&out[0]), "image passes through");
        let t = match &out[1] {
            ContentPart::Text(t) => t,
            other => panic!("expected degraded pdf, got {other:?}"),
        };
        assert!(
            t.contains(&*pdf_abs.to_string_lossy()),
            "pdf reference uses its own source path: {t}"
        );
        assert!(
            !t.contains(&*img_abs.to_string_lossy()),
            "pdf must not borrow the image's source slot: {t}"
        );
    }

    #[test]
    fn pdf_extraction_hint_shell_quotes_paths_with_a_single_quote() {
        // A filename containing `'` (legal on Linux) must not break the hint's
        // `pdftotext '<path>'` command — POSIX-escape it as `'\''`.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("it's.pdf"), b"%PDF-1.4 fake").unwrap();
        let parts = vec![binary_part("application/pdf", "it's.pdf")];
        let out = prepare_binaries_for_test(
            parts,
            "openai::kimi-k2.6",
            &dir.path().to_string_lossy(),
            &[],
        );
        let t = match &out[0] {
            ContentPart::Text(t) => t,
            other => panic!("expected text reference, got {other:?}"),
        };
        // The escaped quote sequence is present; no bare `'s.pdf'` that would
        // close the shell quote early.
        assert!(t.contains(r"'\''"), "single quote POSIX-escaped: {t}");
    }

    #[test]
    fn source_path_is_preferred_over_uploads_dir_reconstruction() {
        // A tool-returned binary whose real file lives outside uploads must
        // reference THAT file, not a same-named one reconstructed under uploads.
        let real = tempfile::tempdir().unwrap();
        std::fs::write(real.path().join("report.pdf"), b"%PDF real").unwrap();
        let real_abs = std::fs::canonicalize(real.path().join("report.pdf")).unwrap();
        // A decoy with the same basename sits in uploads_dir — must NOT win.
        let uploads = tempfile::tempdir().unwrap();
        std::fs::write(uploads.path().join("report.pdf"), b"%PDF decoy").unwrap();
        let decoy_abs = std::fs::canonicalize(uploads.path().join("report.pdf")).unwrap();

        let parts = vec![binary_part("application/pdf", "report.pdf")];
        let out = prepare_binaries_for_test(
            parts,
            "openai::kimi-k2.6",
            &uploads.path().to_string_lossy(),
            &[real_abs.to_string_lossy().into_owned()],
        );
        let t = match &out[0] {
            ContentPart::Text(t) => t,
            other => panic!("expected text reference, got {other:?}"),
        };
        assert!(
            t.contains(&*real_abs.to_string_lossy()),
            "uses source path: {t}"
        );
        assert!(
            !t.contains(&*decoy_abs.to_string_lossy()),
            "must not use the same-named uploads decoy: {t}"
        );
    }

    #[test]
    fn tool_history_keeps_actual_source_path_for_replay() {
        let real = tempfile::tempdir().unwrap();
        let uploads = tempfile::tempdir().unwrap();
        let path = real.path().join("data.zzzx");
        std::fs::write(&path, b"\xff\x00").unwrap();
        std::fs::write(uploads.path().join("data.zzzx"), b"decoy").unwrap();
        let parts = vec![binary_part("application/octet-stream", "data.zzzx")];
        let msg = tool_binary_history_references(
            parts,
            uploads.path().to_str().unwrap(),
            &[path.to_string_lossy().into_owned()],
        );
        let reference = msg.content.parts()[0].as_text().unwrap();
        assert!(reference.contains(path.to_str().unwrap()), "{reference}");
        assert!(
            !reference.contains(uploads.path().to_str().unwrap()),
            "{reference}"
        );
        assert!(!serde_json::to_string(&msg).unwrap().contains("ZmFrZQ=="));
    }

    #[test]
    fn tool_binary_history_stays_model_neutral_across_replay() {
        let uploads = tempfile::tempdir().unwrap();
        let png = uploads.path().join("image.png");
        let midi = uploads.path().join("score.mid");
        std::fs::write(
            &png,
            include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png"),
        )
        .unwrap();
        std::fs::write(&midi, b"MThd\0\0\0\x06\0\x01\0\x01\0\x60\xff").unwrap();
        let paths = [
            png.to_string_lossy().into_owned(),
            midi.to_string_lossy().into_owned(),
        ];
        let parts = vec![
            resolve_attachment(&paths[0]).unwrap().remove(0),
            resolve_attachment(&paths[1]).unwrap().remove(0),
        ];
        let native = prepare_binaries_for_provider(
            vec![parts[0].clone()],
            "openai_resp::gpt-4o",
            uploads.path().to_str().unwrap(),
            &paths[..1],
        )
        .unwrap();
        assert!(native[0].as_binary().is_some());
        let retained =
            tool_binary_history_references(parts, uploads.path().to_str().unwrap(), &paths);
        for model in [
            "openai_resp::gpt-4o",
            "openai_resp::o3-mini",
            "claude-opus-4-8",
        ] {
            let persisted = serde_json::to_string(&retained).unwrap();
            let mut replay = vec![serde_json::from_str::<ChatMessage>(&persisted).unwrap()];
            normalize_replayed_binaries_for_provider(
                &mut replay,
                model,
                uploads.path().to_str().unwrap(),
            );
            for (index, mime) in ["image/png", "audio/mid"].iter().enumerate() {
                let reference = replay[0].content.parts()[index].as_text().unwrap();
                assert!(
                    reference.contains(&paths[index]) && reference.contains(mime),
                    "{model}: {reference}"
                );
                assert!(
                    !reference.contains("this model can't")
                        && !reference.contains("vision-capable")
                        && !reference.contains("audio-capable"),
                    "{model}: {reference}"
                );
            }
        }
    }

    #[test]
    fn split_binary_message_persists_placeholder_but_degrades_outgoing() {
        // The invariant both call sites depend on: history stores a base64-free
        // placeholder while the outgoing copy degrades to an extraction reference.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("report.pdf"), b"%PDF-1.4 fake").unwrap();
        let parts = vec![binary_part("application/pdf", "report.pdf")];
        let (history, outgoing) = split_binary_message(
            parts,
            "openai::kimi-k2.6",
            &dir.path().to_string_lossy(),
            &["report.pdf".to_string()],
            &[],
        )
        .unwrap();
        // History: a placeholder, no binary, no extraction hint (just the label).
        let h = match history.content.parts().first() {
            Some(ContentPart::Text(t)) => t.clone(),
            other => panic!("history should be a text placeholder, got {other:?}"),
        };
        assert!(h.contains("[File: report.pdf"), "history label: {h}");
        assert!(
            !h.contains("pdftotext"),
            "history is not the extraction hint: {h}"
        );
        // Outgoing: degraded to the extraction reference, also no binary.
        let o = match outgoing.content.parts().first() {
            Some(ContentPart::Text(t)) => t.clone(),
            other => panic!("outgoing should be degraded text, got {other:?}"),
        };
        assert!(
            o.contains("pdftotext"),
            "outgoing is the extraction hint: {o}"
        );
        assert!(
            !history.content.parts().iter().any(is_binary)
                && !outgoing.content.parts().iter().any(is_binary),
            "neither copy may carry the raw binary"
        );
    }

    #[test]
    fn strip_with_no_labels_names_binaries_from_binary_name_not_position() {
        // Mixed send [notes.md, img.png]: the text file inlines as a Text part
        // (no Binary), so positional per-attachment labels would hand the
        // image the text file's name and a dead /files/ URL. Pins the helper
        // contract prompt.rs relies on by passing empty strip_labels.
        let parts = vec![
            ContentPart::Text("\n--- File: notes.md ---\nhello\n--- End file ---".to_string()),
            binary_part("image/png", "img.png"),
        ];
        let (history, _) = split_binary_message(parts, "claude-opus-4-8", "", &[], &[]).unwrap();
        let texts: Vec<&str> = history
            .content
            .parts()
            .iter()
            .filter_map(|p| p.as_text())
            .collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("[File: img.png (image/png)]")),
            "binary labeled by its own name: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("[File: notes.md")),
            "inlined text attachment must not become a placeholder: {texts:?}"
        );
    }

    #[test]
    fn split_binary_message_keeps_binary_outgoing_for_anthropic() {
        // Anthropic ingests documents natively — the outgoing copy keeps the
        // binary, while history still stores the stripped placeholder.
        let parts = vec![pdf_part("report.pdf")];
        let (history, outgoing) = split_binary_message(
            parts,
            "claude-opus-4-8",
            "",
            &["report.pdf".to_string()],
            &[],
        )
        .unwrap();
        assert!(
            !history.content.parts().iter().any(is_binary),
            "history is always stripped"
        );
        assert!(
            outgoing.content.parts().iter().any(is_binary),
            "Anthropic outgoing keeps the binary"
        );
    }

    #[test]
    fn openai_adapter_keeps_image_but_references_unverified_audio() {
        // Only the image capability is known for this provider/model route.
        let parts = vec![
            binary_part("image/png", "shot.png"),
            binary_part("audio/mpeg", "clip.mp3"),
        ];
        let out = prepare_binaries_for_test(parts, "openai::kimi-k2.6", "", &[]);
        assert!(is_binary(&out[0]));
        assert!(out[1].as_text().unwrap().contains("clip.mp3"));
    }

    #[test]
    fn deepseek_flash_keeps_images_but_references_audio() {
        let parts = vec![
            binary_part("image/png", "shot.png"),
            binary_part("audio/mpeg", "clip.mp3"),
        ];
        let out = prepare_binaries_for_test(parts, "deepseek::deepseek-flash", "", &[]);
        assert!(is_binary(&out[0]));
        let audio = out[1]
            .as_text()
            .expect("DeepSeek audio becomes a reference");
        assert!(
            audio.contains("did not send this audio/mpeg natively"),
            "{audio}"
        );
    }

    #[test]
    fn anthropic_and_gemini_pass_pdf_binaries_through() {
        let anthropic =
            prepare_binaries_for_provider(vec![pdf_part("report.pdf")], "claude-opus-4-8", "", &[])
                .unwrap();
        assert!(is_binary(&anthropic[0]));

        let gemini = prepare_binaries_for_test(
            vec![binary_part("application/pdf", "report.pdf")],
            "gemini-2.5-pro",
            "",
            &[],
        );
        assert!(is_binary(&gemini[0]));
    }

    #[test]
    fn anthropic_preserves_images_before_utf8_fallback() {
        let prepared = prepare_binaries_for_provider(
            vec![binary_part("image/png", "shot.png")],
            "claude-opus-4-8",
            "",
            &[],
        )
        .unwrap();
        assert!(is_binary(&prepared[0]));
    }

    #[test]
    fn unknown_text_bytes_and_midi_are_referenced_without_relabeling() {
        let uploads = tempfile::tempdir().unwrap();
        for (name, bytes, mime) in [
            (
                "notes.zzzx",
                b"plain UTF-8 bytes".as_slice(),
                "application/octet-stream",
            ),
            (
                "ascii.mid",
                b"MThd\0\0\0\x06\0\x01\0\x01\0\x60".as_slice(),
                "audio/mid",
            ),
        ] {
            let path = uploads.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
            if name.ends_with(".zzzx") {
                let reference = parts[0].as_text().unwrap();
                assert!(reference.contains("sha256="));
                assert!(!reference.contains("plain UTF-8 bytes"));
            } else {
                assert!(parts[0].as_binary().is_some());
            }
            let (history, outgoing) = split_binary_message(
                parts,
                "openai_resp::gpt-5.2",
                uploads.path().to_str().unwrap(),
                &[],
                &[],
            )
            .unwrap();
            let h = history.content.parts()[0].as_text().unwrap();
            assert!(h.contains(name) && h.contains(mime), "{h}");
            let reference = outgoing.content.parts()[0].as_text().unwrap();
            assert!(reference.contains(path.to_str().unwrap()), "{reference}");
            assert!(reference.contains(mime), "{reference}");
        }
    }

    #[test]
    fn unsupported_replayed_binary_after_model_switch_is_a_reference() {
        use base64::Engine as _;
        let uploads = tempfile::tempdir().unwrap();
        let name = "score.mid";
        let bytes = b"MThd\0\0\0\x06\0\x01\0\x01\0\x60\xff";
        std::fs::write(uploads.path().join(name), bytes).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let mut messages = vec![ChatMessage::user(MessageContent::from_parts(vec![
            ContentPart::Binary(genai::chat::Binary::from_base64(
                "audio/mid",
                encoded,
                Some(name.into()),
            )),
        ]))];
        for model in [
            "openai_resp::gpt-5.2",
            "claude-opus-4-8",
            "gemini::gemini-3.7-flash",
        ] {
            let mut replay = messages.clone();
            assert_eq!(
                normalize_replayed_binaries_for_provider(
                    &mut replay,
                    model,
                    uploads.path().to_str().unwrap(),
                ),
                1
            );
            let reference = replay[0].content.parts()[0].as_text().unwrap();
            assert!(
                reference.contains(uploads.path().to_str().unwrap()),
                "{model}: {reference}"
            );
            assert!(reference.contains("audio/mid"), "{model}: {reference}");
        }
        messages.clear();
    }

    #[tokio::test]
    async fn declared_openai_chat_protocol_routes_known_image_not_pdf_on_wire() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let uploads = tempfile::tempdir().unwrap();
        let png = include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png");
        let pdf = include_bytes!("../../tests/fixtures/anthropic_attachments/minimal.pdf");
        std::fs::write(uploads.path().join("picture.png"), png).unwrap();
        std::fs::write(uploads.path().join("paper.pdf"), pdf).unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("hermetic-test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        let cases = [
            ("openai::gpt-4o", "picture.png", true),
            ("openai::gpt-4o-2024-08-06", "picture.png", true),
            ("openai::gpt-4o-mini", "picture.png", true),
            ("openai::gpt-4o-mini-2024-07-18", "picture.png", true),
            ("openai::gpt-4o-search-2024-08-06", "picture.png", false),
            ("openai::gpt-4o", "paper.pdf", false),
        ];
        for (model, file, _) in cases {
            let parts = resolve_attachment(&uploads.path().join(file).to_string_lossy()).unwrap();
            let (_, outgoing) =
                split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[])
                    .unwrap();
            let _ = client
                .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
                .await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), cases.len());
        for ((model, file, native), req) in cases.iter().zip(requests) {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            if *native {
                assert_eq!(
                    body["messages"][0]["content"][0]["type"], "image_url",
                    "{model}: {body}"
                );
                assert!(
                    body.to_string().contains("image/png;base64,"),
                    "{model}: {body}"
                );
            } else {
                assert!(body.to_string().contains(file), "{model}: {body}");
                assert!(!body.to_string().contains("image_url"), "{model}: {body}");
                assert!(!body.to_string().contains("file_data"), "{model}: {body}");
            }
        }
    }

    #[tokio::test]
    async fn audio_only_gpt_variants_send_initial_and_replay_source_references_on_wire() {
        use base64::Engine as _;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let uploads = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let png = include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png");
        let pdf = include_bytes!("../../tests/fixtures/anthropic_attachments/minimal.pdf");
        let static_gif = include_bytes!("../../tests/fixtures/media/static.gif");
        let animated_gif = include_bytes!("../../tests/fixtures/media/animated.gif");
        let image = uploads.path().join("picture.png");
        let document = uploads.path().join("paper.pdf");
        std::fs::write(&image, png).unwrap();
        std::fs::write(&document, pdf).unwrap();
        let still = uploads.path().join("static.gif");
        let animated = uploads.path().join("animated.gif");
        std::fs::write(&still, static_gif).unwrap();
        std::fs::write(&animated, animated_gif).unwrap();
        let tool_path = external.path().join("tool.png");
        std::fs::write(&tool_path, png).unwrap();
        let source = std::fs::canonicalize(&tool_path)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("hermetic-test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        let cases = [
            (
                "openai::gpt-4o-transcribe",
                &image,
                "image/png",
                png.as_slice(),
            ),
            (
                "openai::gpt-4o-mini-tts-2025-12-15",
                &document,
                "application/pdf",
                pdf.as_slice(),
            ),
            (
                "openai_resp::gpt-4o-mini-transcribe",
                &image,
                "image/png",
                png.as_slice(),
            ),
            (
                "openai_resp::gpt-4o-mini-tts",
                &document,
                "application/pdf",
                pdf.as_slice(),
            ),
            (
                "openai::gpt-4o-transcribe",
                &still,
                "image/gif",
                static_gif.as_slice(),
            ),
            (
                "openai_resp::gpt-4o-mini-tts",
                &animated,
                "image/gif",
                animated_gif.as_slice(),
            ),
        ];
        for (model, path, mime, bytes) in cases {
            let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
            let (_, outgoing) =
                split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[])
                    .unwrap();
            assert!(
                outgoing.content.parts()[0]
                    .as_text()
                    .unwrap()
                    .contains(path.to_str().unwrap()),
                "{model}"
            );
            let _ = client
                .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
                .await;
            let binary = genai::chat::Binary::from_base64(
                mime,
                base64::engine::general_purpose::STANDARD.encode(bytes),
                Some(path.file_name().unwrap().to_str().unwrap().into()),
            );
            let mut replay = vec![ChatMessage::user(MessageContent::from_parts(vec![
                ContentPart::Binary(binary),
            ]))];
            assert_eq!(
                normalize_replayed_binaries_for_provider(
                    &mut replay,
                    model,
                    uploads.path().to_str().unwrap()
                ),
                1,
                "{model}"
            );
            assert!(
                replay[0].content.parts()[0]
                    .as_text()
                    .unwrap()
                    .contains(path.to_str().unwrap()),
                "{model}"
            );
            let _ = client
                .exec_chat(model, genai::chat::ChatRequest::new(replay), None)
                .await;
            let tool = prepare_binaries_for_provider(
                resolve_attachment(&source).unwrap(),
                model,
                uploads.path().to_str().unwrap(),
                std::slice::from_ref(&source),
            )
            .unwrap();
            assert!(tool[0].as_text().unwrap().contains(&source), "{model}");
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), cases.len() * 2);
        for ((model, path, _, bytes), pair) in cases.iter().zip(requests.chunks_exact(2)) {
            for request in pair {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let wire = body.to_string();
                assert!(wire.contains(path.to_str().unwrap()), "{model}: {wire}");
                assert!(
                    !wire.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)),
                    "{model}: {wire}"
                );
                for native in ["image_url", "input_image", "input_file", "file_data"] {
                    assert!(!wire.contains(native), "{model}: {wire}");
                }
            }
        }
    }

    #[test]
    fn known_namespaced_anthropic_and_bare_deepseek_keep_verified_images() {
        let image = binary_part("image/png", "picture.png");
        for model in ["anthropic::claude-opus-4-8", "deepseek-flash"] {
            let result = prepare_binaries_for_test(vec![image.clone()], model, "/unused", &[]);
            assert!(is_binary(&result[0]), "{model}: {result:?}");
        }
    }

    #[tokio::test]
    async fn gif_wire_respects_adapter_and_frame_policy_with_real_references() {
        use base64::Engine as _;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let uploads = tempfile::tempdir().unwrap();
        let static_gif = include_bytes!("../../tests/fixtures/media/static.gif");
        let animated_gif = include_bytes!("../../tests/fixtures/media/animated.gif");
        let static_path = uploads.path().join("static.gif");
        let animated_path = uploads.path().join("animated.gif");
        std::fs::write(&static_path, static_gif).unwrap();
        std::fs::write(&animated_path, animated_gif).unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("hermetic-test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        for (model, path, native) in [
            ("gemini::gemini-2.5-pro", &static_path, false),
            ("gemini::gemini-2.5-flash", &animated_path, false),
            ("openai::gpt-4o", &static_path, true),
            ("openai::gpt-4o", &animated_path, false),
        ] {
            let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
            let (_, outgoing) =
                split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[])
                    .unwrap();
            assert_eq!(
                outgoing.content.parts()[0].as_binary().is_some(),
                native,
                "{model}: {path:?}"
            );
            if !native {
                let reference = outgoing.content.parts()[0].as_text().unwrap();
                assert!(reference.contains(path.to_str().unwrap()));
                assert!(reference.contains("Saturn did not send this image/gif natively"));
                assert!(!reference.contains("can't see images"));
            }
            let _ = client
                .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
                .await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 4);
        for (index, req) in requests.iter().enumerate() {
            let wire = String::from_utf8(req.body.clone()).unwrap();
            match index {
                0 => assert!(
                    wire.contains(static_path.to_str().unwrap())
                        && !wire.contains("inlineData")
                        && !wire.contains("inline_data"),
                    "{wire}"
                ),
                1 => assert!(
                    wire.contains(animated_path.to_str().unwrap())
                        && !wire.contains("inlineData")
                        && !wire.contains("inline_data"),
                    "{wire}"
                ),
                2 => assert!(
                    wire.contains("image_url") && wire.contains("image/gif;base64"),
                    "{wire}"
                ),
                _ => assert!(
                    wire.contains(animated_path.to_str().unwrap()) && !wire.contains("image_url"),
                    "{wire}"
                ),
            }
        }

        let external = tempfile::tempdir().unwrap();
        let tool_file = external.path().join("tool.gif");
        std::fs::write(&tool_file, static_gif).unwrap();
        let source = std::fs::canonicalize(&tool_file)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let tool_parts = resolve_attachment(&source).unwrap();
        let tool_out = prepare_binaries_for_provider(
            tool_parts,
            "gemini::gemini-2.5-pro",
            uploads.path().to_str().unwrap(),
            std::slice::from_ref(&source),
        )
        .unwrap();
        assert!(tool_out[0].as_text().unwrap().contains(&source));

        for (model, path, bytes) in [
            (
                "gemini::gemini-2.5-pro",
                &static_path,
                static_gif.as_slice(),
            ),
            ("openai::gpt-4o", &animated_path, animated_gif.as_slice()),
        ] {
            let binary = genai::chat::Binary::from_base64(
                "image/gif",
                base64::engine::general_purpose::STANDARD.encode(bytes),
                Some(path.file_name().unwrap().to_string_lossy().into_owned()),
            );
            let mut history = vec![ChatMessage::user(MessageContent::from_parts(vec![
                ContentPart::Binary(binary),
            ]))];
            assert_eq!(
                normalize_replayed_binaries_for_provider(
                    &mut history,
                    model,
                    uploads.path().to_str().unwrap()
                ),
                1
            );
            let reference = history[0].content.parts()[0].as_text().unwrap();
            assert!(
                reference.contains(path.to_str().unwrap()),
                "{model}: {reference}"
            );
            assert!(!reference.contains("unavailable"), "{model}: {reference}");
        }
    }

    #[tokio::test]
    async fn webp_and_apng_animation_routes_preserve_content_on_actual_wire_and_replay() {
        use base64::Engine as _;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let uploads = tempfile::tempdir().unwrap();
        let static_webp = include_bytes!("../../tests/fixtures/media/static.webp").as_slice();
        let animated_webp = include_bytes!("../../tests/fixtures/media/animated.webp").as_slice();
        let static_png = include_bytes!("../../tests/fixtures/media/static.png").as_slice();
        let animated_png = include_bytes!("../../tests/fixtures/media/animated.png").as_slice();
        for (name, bytes) in [
            ("static.webp", static_webp),
            ("animated.webp", animated_webp),
            ("static.png", static_png),
            ("animated.png", animated_png),
        ] {
            std::fs::write(uploads.path().join(name), bytes).unwrap();
        }
        let cases = [
            ("claude-opus-4-8", "static.webp", static_webp, true),
            ("claude-opus-4-8", "animated.webp", animated_webp, false),
            ("claude-opus-4-8", "static.png", static_png, true),
            ("claude-opus-4-8", "animated.png", animated_png, false),
            ("openai::kimi-k3", "animated.webp", animated_webp, true),
            ("openai::kimi-k3", "animated.png", animated_png, false),
            ("openai::gpt-4o", "animated.webp", animated_webp, false),
            (
                "gemini::gemini-2.5-pro",
                "animated.webp",
                animated_webp,
                false,
            ),
        ];
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("hermetic-test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        for (model, filename, _bytes, native) in cases {
            let path = uploads.path().join(filename);
            let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
            let (_, outgoing) =
                split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[])
                    .unwrap();
            assert_eq!(
                outgoing.content.parts()[0].as_binary().is_some(),
                native,
                "{model} {filename}"
            );
            if !native {
                let text = outgoing.content.parts()[0].as_text().unwrap();
                assert!(text.contains(path.to_str().unwrap()), "{model}: {text}");
                assert!(text.contains("Saturn did not send this"), "{model}: {text}");
                assert!(!text.contains("can't see images"), "{model}: {text}");
            }
            let _ = client
                .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
                .await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), cases.len());
        for ((model, filename, bytes, native), request) in cases.iter().zip(requests) {
            let body = String::from_utf8(request.body).unwrap();
            if *native {
                assert!(
                    body.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)),
                    "{model} {filename}: {body}"
                );
                if *model == "openai::kimi-k3" {
                    assert!(body.contains("image_url"), "{body}");
                }
            } else {
                assert!(body.contains(filename), "{model}: {body}");
                assert!(
                    !body.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)),
                    "{model}: {body}"
                );
                assert!(!body.contains("inline_data"), "{model}: {body}");
                assert!(!body.contains("inlineData"), "{model}: {body}");
            }
        }
        for (model, filename, bytes, mime) in [
            (
                "claude-opus-4-8",
                "animated.webp",
                animated_webp,
                "image/webp",
            ),
            ("claude-opus-4-8", "animated.png", animated_png, "image/png"),
            (
                "openai::gpt-4o",
                "animated.webp",
                animated_webp,
                "image/webp",
            ),
        ] {
            let binary = genai::chat::Binary::from_base64(
                mime,
                base64::engine::general_purpose::STANDARD.encode(bytes),
                Some(filename.into()),
            );
            let mut history = vec![ChatMessage::user(MessageContent::from_parts(vec![
                ContentPart::Binary(binary),
            ]))];
            assert_eq!(
                normalize_replayed_binaries_for_provider(
                    &mut history,
                    model,
                    uploads.path().to_str().unwrap()
                ),
                1
            );
            let text = history[0].content.parts()[0].as_text().unwrap();
            let path = uploads.path().join(filename);
            assert!(
                text.contains(path.to_str().unwrap()) && text.contains(mime),
                "{model}: {text}"
            );
            assert!(!text.contains("can't see images"), "{model}: {text}");
        }
    }

    #[test]
    fn animated_gif_is_native_only_where_full_animation_is_supported() {
        let static_gif = include_bytes!("../../tests/fixtures/media/static.gif");
        let animated_gif = include_bytes!("../../tests/fixtures/media/animated.gif");
        for model in [
            "claude-opus-4-8",
            "openai_resp::gpt-4o",
            "openai::gpt-4o",
            "deepseek::deepseek-flash",
            "openai::kimi-k3",
        ] {
            let part = |bytes: &[u8]| {
                use base64::Engine as _;
                ContentPart::Binary(genai::chat::Binary::from_base64(
                    "image/gif",
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                    Some("image.gif".into()),
                ))
            };
            let static_out =
                prepare_binaries_for_test(vec![part(static_gif)], model, "/unused", &[]);
            assert!(is_binary(&static_out[0]), "{model} static");
            let animation =
                prepare_binaries_for_test(vec![part(animated_gif)], model, "/unused", &[]);
            assert_eq!(
                is_binary(&animation[0]),
                model == "openai::kimi-k3",
                "{model} animation"
            );
            let truncated = prepare_binaries_for_test(
                vec![part(&static_gif[..static_gif.len() - 1])],
                model,
                "/unused",
                &[],
            );
            assert!(!is_binary(&truncated[0]), "{model} truncated");
        }
    }

    #[tokio::test]
    async fn namespaced_gemini_routes_verified_media_on_actual_wire() {
        use base64::Engine as _;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let uploads = tempfile::tempdir().unwrap();
        let png = include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png");
        let pdf = include_bytes!("../../tests/fixtures/anthropic_attachments/minimal.pdf");
        let wav = b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\0\0\0\0";
        let cases: &[(&str, &str, &[u8], bool)] = &[
            ("gemini::gemini-2.5-pro", "picture.png", png, true),
            ("gemini-2.5-pro", "paper.pdf", pdf, true),
            ("gemini::gemini-2.5-pro", "sound.wav", wav, true),
            ("gemini::gemini-2.5-pro-text", "picture.png", png, false),
        ];
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("hermetic-test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        for (model, filename, bytes, native) in cases {
            let path = uploads.path().join(filename);
            std::fs::write(&path, bytes).unwrap();
            let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
            let (_, outgoing) =
                split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[])
                    .unwrap();
            assert_eq!(
                outgoing.content.parts()[0].as_binary().is_some(),
                *native,
                "{model}"
            );
            let _ = client
                .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
                .await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), cases.len());
        for ((model, filename, bytes, native), request) in cases.iter().zip(requests) {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let wire = body.to_string();
            if *native {
                assert!(
                    wire.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)),
                    "{model}: {wire}"
                );
                let mime = if filename.ends_with(".png") {
                    "image/png"
                } else if filename.ends_with(".wav") {
                    "audio/wav"
                } else {
                    "application/pdf"
                };
                assert!(wire.contains(mime), "{model}: {wire}");
            } else {
                assert!(
                    !wire.contains(&base64::engine::general_purpose::STANDARD.encode(bytes)),
                    "{model}: {wire}"
                );
                assert!(wire.contains(filename), "{model}: {wire}");
            }
        }
    }

    #[tokio::test]
    async fn responses_native_pdf_requires_known_vision_model_on_wire() {
        use base64::Engine as _;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let uploads = tempfile::tempdir().unwrap();
        let pdf = include_bytes!("../../tests/fixtures/anthropic_attachments/minimal.pdf");
        let png = include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png");
        std::fs::write(uploads.path().join("paper.pdf"), pdf).unwrap();
        std::fs::write(uploads.path().join("picture.png"), png).unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("hermetic-test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        for (model, file) in [
            ("openai_resp::gpt-4o", "paper.pdf"),
            ("openai_resp::gpt-5.2", "paper.pdf"),
            ("openai_resp::gpt-4o-mini", "paper.pdf"),
            ("openai_resp::o3-mini", "picture.png"),
            ("openai_resp::gpt-4o", "picture.png"),
            ("openai_resp::gpt-4o-mini", "picture.png"),
        ] {
            let parts = resolve_attachment(&uploads.path().join(file).to_string_lossy()).unwrap();
            let (_, outgoing) =
                split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[])
                    .unwrap();
            let _ = client
                .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
                .await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 6);
        for (index, req) in requests.iter().enumerate() {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let content = &body["input"][0]["content"];
            match index {
                0..=2 => {
                    assert_eq!(content[0]["type"], "input_file", "{body}");
                    let data = content[0]["file_data"].as_str().unwrap();
                    let encoded = data.strip_prefix("data:application/pdf;base64,").unwrap();
                    assert_eq!(
                        base64::engine::general_purpose::STANDARD
                            .decode(encoded)
                            .unwrap(),
                        pdf
                    );
                }
                3 => {
                    let text = content.as_str().unwrap();
                    assert!(
                        text.contains(uploads.path().to_str().unwrap())
                            && text.contains("picture.png"),
                        "{body}"
                    );
                    assert!(!body.to_string().contains("input_image"), "{body}");
                }
                _ => assert_eq!(content[0]["type"], "input_image", "{body}"),
            }
        }
    }

    #[tokio::test]
    async fn constellation_responses_wire_keeps_native_bytes_and_real_references() {
        use base64::Engine as _;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let uploads = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let png = include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png");
        let pdf = include_bytes!("../../tests/fixtures/anthropic_attachments/minimal.pdf");
        let animated = include_bytes!("../../tests/fixtures/media/animated.gif");
        let image = uploads.path().join("image.png");
        let document = uploads.path().join("paper.pdf");
        let gif = uploads.path().join("motion.gif");
        let midi = uploads.path().join("music.mid");
        std::fs::write(&image, png).unwrap();
        std::fs::write(&document, pdf).unwrap();
        std::fs::write(&gif, animated).unwrap();
        std::fs::write(&midi, b"MThd\0\0\0\x06\0\0\0\x01\0\x60").unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("hermetic-test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        let mut cases = Vec::new();
        for suffix in ["sol", "terra", "luna", "astra"] {
            let model = format!("openai_resp::gpt-6-{suffix}");
            cases.push((
                model.clone(),
                image.clone(),
                Some(png.as_slice()),
                "input_image",
            ));
            cases.push((
                model.clone(),
                document.clone(),
                Some(pdf.as_slice()),
                "input_file",
            ));
            cases.push((model.clone(), gif.clone(), None, ""));
            cases.push((model.clone(), midi.clone(), None, ""));
        }
        cases.push(("openai::gpt-6-sol".into(), image.clone(), None, ""));
        cases.push(("openai_resp::gpt-6-solar".into(), image.clone(), None, ""));
        for (model, file, bytes, _) in &cases {
            let parts = resolve_attachment(&file.to_string_lossy()).unwrap();
            let (_, outgoing) =
                split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[])
                    .unwrap();
            assert_eq!(
                outgoing.content.parts()[0].as_binary().is_some(),
                bytes.is_some(),
                "{model}"
            );
            if bytes.is_none() {
                assert!(
                    outgoing.content.parts()[0]
                        .as_text()
                        .unwrap()
                        .contains(file.to_str().unwrap()),
                    "{model}"
                );
            }
            let _ = client
                .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
                .await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), cases.len());
        for ((model, file, bytes, kind), request) in cases.iter().zip(requests) {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let content = &body["input"][0]["content"];
            if let Some(expected) = bytes {
                assert_eq!(content[0]["type"], *kind, "{model}: {body}");
                let data = content[0][if *kind == "input_file" {
                    "file_data"
                } else {
                    "image_url"
                }]
                .as_str()
                .unwrap();
                let encoded = data.split("base64,").nth(1).unwrap();
                assert_eq!(
                    base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .unwrap(),
                    *expected,
                    "{model}"
                );
            } else if model.starts_with("openai_resp::") {
                assert!(
                    body.to_string().contains(file.to_str().unwrap()),
                    "{model}: {body}"
                );
                assert!(!body.to_string().contains("base64,"), "{model}: {body}");
            }
        }
        let source_path = external.path().join("tool.png");
        std::fs::write(&source_path, png).unwrap();
        let source = std::fs::canonicalize(&source_path)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for (model, native) in [
            ("openai_resp::gpt-6-sol", true),
            ("openai_resp::gpt-6-solar", false),
            ("openai::gpt-6-sol", false),
        ] {
            let tool = prepare_binaries_for_provider(
                resolve_attachment(&source).unwrap(),
                model,
                uploads.path().to_str().unwrap(),
                std::slice::from_ref(&source),
            )
            .unwrap();
            assert_eq!(tool[0].as_binary().is_some(), native, "{model}");
            if !native {
                assert!(tool[0].as_text().unwrap().contains(&source));
            }
            let binary = genai::chat::Binary::from_base64(
                "image/png",
                base64::engine::general_purpose::STANDARD.encode(png),
                Some("image.png".into()),
            );
            let mut history = vec![ChatMessage::user(MessageContent::from_parts(vec![
                ContentPart::Binary(binary),
            ]))];
            assert_eq!(
                normalize_replayed_binaries_for_provider(
                    &mut history,
                    model,
                    uploads.path().to_str().unwrap()
                ),
                usize::from(!native)
            );
            assert_eq!(history[0].content.parts()[0].as_binary().is_some(), native);
            if !native {
                assert!(history[0].content.parts()[0]
                    .as_text()
                    .unwrap()
                    .contains(image.to_str().unwrap()));
            }
        }
    }

    #[tokio::test]
    async fn responses_midi_initial_and_replay_never_send_file_data() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let uploads = tempfile::tempdir().unwrap();
        let path = uploads.path().join("tune.mid");
        std::fs::write(
            &path,
            b"MThd\0\0\0\x06\0\x01\0\x01\0\x60MTrk\0\0\0\x04\0\xff\x2f\0",
        )
        .unwrap();
        let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
        let (history, outgoing) = split_binary_message(
            parts,
            "openai_resp::gpt-5.2",
            uploads.path().to_str().unwrap(),
            &[],
            &[],
        )
        .unwrap();
        let mut replay = vec![history];
        normalize_replayed_binaries_for_provider(
            &mut replay,
            "openai_resp::gpt-5.2",
            uploads.path().to_str().unwrap(),
        );
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/responses"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("hermetic-test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        for message in [outgoing, replay.remove(0)] {
            let _ = client
                .exec_chat(
                    "openai_resp::gpt-5.2",
                    genai::chat::ChatRequest::new(vec![message]),
                    None,
                )
                .await;
        }
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2);
        for request in received {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert!(
                !body.to_string().contains("file_data"),
                "unsupported MIDI on wire: {body}"
            );
            assert!(
                body.to_string().contains(path.to_str().unwrap())
                    || body.to_string().contains("[File: tune.mid (audio/mid)]"),
                "missing accessible upload reference: {body}"
            );
        }
    }

    #[test]
    fn unknown_model_degrades_document_binary() {
        // When the adapter can't be determined, a reference is safer than a
        // hard 400 from an unknown provider.
        let parts = vec![binary_part("application/pdf", "report.pdf")];
        let out = prepare_binaries_for_test(parts, "::totally-unknown-model", "", &[]);
        assert!(matches!(&out[0], ContentPart::Text(_)));
    }
    fn attachment_fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/anthropic_attachments")
            .join(name)
    }

    async fn mock_anthropic_client() -> (wiremock::MockServer, genai::Client) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "msg_fixture", "type": "message", "role": "assistant",
                "model": "claude-opus-4-8",
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}
            })))
            .mount(&server)
            .await;

        let endpoint = format!("{}/", server.uri());
        let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
            move |mut target: genai::ServiceTarget| {
                target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
                target.auth = genai::resolver::AuthData::from_single("hermetic-test-key");
                Ok(target)
            },
        );
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        (server, client)
    }

    async fn send_anthropic_fixture(client: &genai::Client, message: ChatMessage) {
        client
            .exec_chat(
                "claude-opus-4-8",
                genai::chat::ChatRequest::new(vec![message]),
                None,
            )
            .await
            .expect("hermetic Anthropic request succeeds");
    }

    #[tokio::test]
    async fn anthropic_references_text_code_sql_logs_and_patches() {
        let (server, client) = mock_anthropic_client().await;
        let names = [
            "notes.md",
            "example.rs",
            "query.sql",
            "runtime.log",
            "change.patch",
        ];
        for name in names {
            let parts = resolve_attachment(&attachment_fixture(name).to_string_lossy()).unwrap();
            let (_, outgoing) =
                split_binary_message(parts, "claude-opus-4-8", "/unused", &[], &[]).unwrap();
            send_anthropic_fixture(&client, outgoing).await;
        }

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), names.len());
        for (name, request) in names.iter().zip(received) {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let content = body["messages"][0]["content"].as_str().unwrap();
            assert!(
                content.contains(name),
                "serialized text names {name}: {body}"
            );
            let original = std::fs::read_to_string(attachment_fixture(name)).unwrap();
            assert!(
                !content.contains(original.trim()),
                "automatic body leaked: {body}"
            );
            assert!(content.contains("sha256="), "missing identity: {body}");
            assert!(
                !body.to_string().contains("\"type\":\"document\""),
                "{name} must not serialize as a document: {body}"
            );
        }
    }

    #[tokio::test]
    async fn anthropic_references_unsupported_files_without_document_parts() {
        let (server, client) = mock_anthropic_client().await;
        for name in ["repository.bundle", "archive.tar.gz"] {
            let path = attachment_fixture(name);
            let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
            let (_, outgoing) = split_binary_message(
                parts,
                "claude-opus-4-8",
                "/unused",
                &[],
                &[path.to_string_lossy().into_owned()],
            )
            .unwrap();
            send_anthropic_fixture(&client, outgoing).await;
        }

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2);
        for (name, request) in ["repository.bundle", "archive.tar.gz"].iter().zip(received) {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let text = body["messages"][0]["content"].as_str().unwrap();
            assert!(text.contains(name), "reference names {name}: {body}");
            assert!(text.contains("read it from that path"), "{body}");
            assert!(!body.to_string().contains("\"type\":\"document\""));
        }
    }

    #[test]
    fn unknown_mime_does_not_relabel_pdf_bytes() {
        use base64::Engine as _;
        use genai::chat::Binary;
        let encoded = base64::engine::general_purpose::STANDARD.encode(include_bytes!(
            "../../tests/fixtures/anthropic_attachments/minimal.pdf"
        ));
        let part = ContentPart::Binary(Binary::from_base64(
            "application/octet-stream",
            encoded,
            Some("renamed.bin".into()),
        ));
        let prepared =
            prepare_binaries_for_provider(vec![part], "claude-opus-4-8", "/unused", &[]).unwrap();
        let reference = prepared[0]
            .as_text()
            .expect("unknown type stays a reference");
        assert!(reference.contains("application/octet-stream"));
        assert!(reference.contains("renamed.bin"));
    }

    #[test]
    fn anthropic_does_not_trust_pdf_extension_for_binary_bytes() {
        use base64::Engine as _;
        use genai::chat::Binary;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("not-really.pdf");
        let bytes = include_bytes!("../../tests/fixtures/anthropic_attachments/archive.tar.gz");
        std::fs::write(&path, bytes).unwrap();
        let part = ContentPart::Binary(Binary::from_base64(
            "application/pdf",
            base64::engine::general_purpose::STANDARD.encode(bytes),
            Some("not-really.pdf".into()),
        ));
        let prepared = prepare_binaries_for_provider(
            vec![part],
            "claude-opus-4-8",
            "/unused",
            &[path.to_string_lossy().into_owned()],
        )
        .unwrap();
        let text = prepared[0]
            .as_text()
            .expect("invalid PDF becomes reference");
        assert!(text.contains("not-really.pdf"));
        assert!(text.contains(&path.to_string_lossy().to_string()));
    }

    #[test]
    fn replayed_binary_cannot_point_at_a_different_upload_or_private_path() {
        use base64::Engine as _;
        let uploads = tempfile::tempdir().unwrap();
        let private = tempfile::tempdir().unwrap();
        std::fs::write(uploads.path().join("same.mid"), b"different").unwrap();
        std::fs::write(private.path().join("secret"), b"secret").unwrap();
        let bin = |name: &str| {
            genai::chat::Binary::from_base64(
                "audio/mid",
                base64::engine::general_purpose::STANDARD.encode(b"MThd original"),
                Some(name.into()),
            )
        };
        assert!(
            verified_replayed_reference(&bin("same.mid"), uploads.path().to_str().unwrap())
                .is_none()
        );
        assert!(
            verified_replayed_reference(&bin("../secret"), uploads.path().to_str().unwrap())
                .is_none()
        );
        assert!(verified_replayed_reference(
            &bin(private.path().join("secret").to_str().unwrap()),
            uploads.path().to_str().unwrap()
        )
        .is_none());
    }

    #[tokio::test]
    async fn replayed_legacy_binary_uses_existing_artifact_reference() {
        use base64::Engine as _;
        use genai::chat::Binary;
        let uploads = tempfile::tempdir().unwrap();
        let bytes = include_bytes!("../../tests/fixtures/anthropic_attachments/repository.bundle");
        std::fs::write(uploads.path().join("repository.bundle"), bytes).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let mut messages = vec![ChatMessage::user(MessageContent::from_parts(vec![
            ContentPart::Binary(Binary::from_base64(
                "application/octet-stream",
                encoded,
                Some("repository.bundle".into()),
            )),
        ]))];

        let replaced = normalize_replayed_binaries_for_provider(
            &mut messages,
            "claude-opus-4-8",
            uploads.path().to_str().unwrap(),
        );
        assert_eq!(replaced, 1);
        let (server, client) = mock_anthropic_client().await;
        send_anthropic_fixture(&client, messages.remove(0)).await;

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
        let text = body["messages"][0]["content"].as_str().unwrap();
        assert!(text.contains("[File: repository.bundle"));
        assert!(text.contains(uploads.path().to_str().unwrap()));
        assert!(!text.contains("Historical attachment unavailable"));
        assert!(!body.to_string().contains("\"type\":\"document\""));
    }

    #[tokio::test]
    async fn future_opus_family_and_exception_use_actual_wire_and_source_paths() {
        use base64::Engine as _;
        let uploads = tempfile::tempdir().unwrap();
        let png = include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png");
        let pdf = include_bytes!("../../tests/fixtures/anthropic_attachments/minimal.pdf");
        let image = uploads.path().join("picture.png");
        let document = uploads.path().join("paper.pdf");
        std::fs::write(&image, png).unwrap();
        std::fs::write(&document, pdf).unwrap();
        let (server, client) = mock_anthropic_client().await;
        let cases = [
            ("claude-opus-9-1", &image, true, "image"),
            ("anthropic::claude-opus-10-2", &document, true, "document"),
            ("anthropic::claude-opus-10-2-text", &image, false, "text"),
            ("claude-opus-9-1-text", &document, false, "text"),
        ];
        for (model, path, native, _) in cases {
            let parts = resolve_attachment(&path.to_string_lossy()).unwrap();
            let (_, outgoing) =
                split_binary_message(parts, model, uploads.path().to_str().unwrap(), &[], &[])
                    .unwrap();
            assert_eq!(
                outgoing.content.parts()[0].as_binary().is_some(),
                native,
                "{model}"
            );
            if !native {
                let reference = outgoing.content.parts()[0].as_text().unwrap();
                assert!(
                    reference.contains(path.to_str().unwrap()),
                    "{model}: {reference}"
                );
            }
            let _ = client
                .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
                .await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), cases.len());
        for ((model, path, native, kind), request) in cases.iter().zip(requests) {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let content = &body["messages"][0]["content"];
            if *native {
                assert_eq!(content[0]["type"], *kind, "{model}: {body}");
                let expected = if path.extension().unwrap() == "png" {
                    png.as_slice()
                } else {
                    pdf.as_slice()
                };
                let encoded = base64::engine::general_purpose::STANDARD.encode(expected);
                assert!(body.to_string().contains(&encoded), "{model}: {body}");
            } else {
                assert!(
                    content.as_str().unwrap().contains(path.to_str().unwrap()),
                    "{model}: {body}"
                );
                assert!(
                    body.to_string().contains(path.to_str().unwrap()),
                    "{model}: {body}"
                );
                assert!(!body.to_string().contains("base64"), "{model}: {body}");
            }
        }

        let external = tempfile::tempdir().unwrap();
        let tool_path = external.path().join("tool.png");
        std::fs::write(&tool_path, png).unwrap();
        let source = std::fs::canonicalize(&tool_path)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for (model, native) in [
            ("anthropic::claude-opus-10-2", true),
            ("anthropic::claude-opus-10-2-text", false),
        ] {
            let tool_parts = resolve_attachment(&source).unwrap();
            let prepared = prepare_binaries_for_provider(
                tool_parts,
                model,
                uploads.path().to_str().unwrap(),
                std::slice::from_ref(&source),
            )
            .unwrap();
            assert_eq!(prepared[0].as_binary().is_some(), native, "{model}");
            if !native {
                assert!(prepared[0].as_text().unwrap().contains(&source));
            }
            let binary = genai::chat::Binary::from_base64(
                "image/png",
                base64::engine::general_purpose::STANDARD.encode(png),
                Some("picture.png".into()),
            );
            let mut history = vec![ChatMessage::user(MessageContent::from_parts(vec![
                ContentPart::Binary(binary),
            ]))];
            let changed = normalize_replayed_binaries_for_provider(
                &mut history,
                model,
                uploads.path().to_str().unwrap(),
            );
            assert_eq!(changed, usize::from(!native), "{model}");
            assert_eq!(
                history[0].content.parts()[0].as_binary().is_some(),
                native,
                "{model}"
            );
            if !native {
                assert!(history[0].content.parts()[0]
                    .as_text()
                    .unwrap()
                    .contains(image.to_str().unwrap()));
            }
        }
    }

    #[tokio::test]
    async fn uploaded_svg_on_image_capable_anthropic_models_uses_actual_path_reference() {
        let uploads = tempfile::tempdir().unwrap();
        let image = uploads.path().join("diagram.svg");
        std::fs::write(&image, b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>").unwrap();
        let path = std::fs::canonicalize(&image)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let (server, client) = mock_anthropic_client().await;
        for model in ["anthropic::claude-opus-4-8", "anthropic::claude-fable-9-1"] {
            let parts = crate::tools::read_file::read_as_content_parts(&image).unwrap();
            assert_eq!(parts.len(), 1);
            assert_eq!(parts[0].as_binary().unwrap().content_type, "image/svg+xml");
            let (_, outgoing) = split_binary_message(
                parts,
                model,
                uploads.path().to_str().unwrap(),
                &[],
                std::slice::from_ref(&path),
            )
            .unwrap();
            let reference = outgoing.content.parts()[0].as_text().unwrap();
            assert!(reference.contains(&path), "{model}: {reference}");
            assert!(reference.contains("image/svg+xml"), "{model}: {reference}");
            let _ = client
                .exec_chat(model, genai::chat::ChatRequest::new(vec![outgoing]), None)
                .await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert!(body.to_string().contains(&path), "{body}");
            assert!(!body.to_string().contains("base64"), "{body}");
            assert!(!body.to_string().contains("\"type\":\"image\""), "{body}");
        }
    }

    #[tokio::test]
    async fn genuine_pdf_serializes_as_anthropic_pdf_document() {
        let (server, client) = mock_anthropic_client().await;
        let parts =
            resolve_attachment(&attachment_fixture("minimal.pdf").to_string_lossy()).unwrap();
        let (_, outgoing) =
            split_binary_message(parts, "claude-opus-4-8", "/unused", &[], &[]).unwrap();
        send_anthropic_fixture(&client, outgoing).await;

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
        let document = &body["messages"][0]["content"][0];
        assert_eq!(document["type"], "document");
        assert_eq!(document["source"]["type"], "base64");
        assert_eq!(document["source"]["media_type"], "application/pdf");
        let data = document["source"]["data"].as_str().unwrap();
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap();
        assert_eq!(
            decoded,
            include_bytes!("../../tests/fixtures/anthropic_attachments/minimal.pdf")
        );
    }
}
