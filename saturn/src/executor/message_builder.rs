//! Message construction helpers for the executor.
//!
//! Builds system prompts, user messages (with attachment resolution),
//! assistant messages (with tool calls + reasoning), and tool result messages.

use crate::db::{Agent, Message, MessageSender, MessageType, Skill};
use crate::github_app::GithubAuth;
use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent, ToolCall, ToolResponse};
use tracing::{debug, warn};

/// Build the Level 1 SKILLS disclosure appended to the system prompt: a capped
/// list of skill name + description so the agent knows what's invocable without
/// a `browse_skills` round-trip. Returns `None` when there are no skills (no
/// point showing an empty section). `cap` bounds how many are inlined; the rest
/// are summarized as a count with a pointer to `browse_skills`.
///
/// Owner info is deliberately omitted here to keep the per-turn build to a
/// single `list_skills` query (no N+1 owner lookups every turn) — owners are
/// available on demand via `browse_skills`. The section also carries the
/// authoring nudge (write a skill at the second repetition of a non-trivial
/// task) so agents grow the shared library as they work.
pub(super) fn build_skills_section(skills: &[Skill], cap: usize) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut s = String::from(
        "## SKILLS\n\n\
         This canvas has shared, agent-authored procedural skills. Invoke one with `use_skill` — \
         by default it runs in an ephemeral fork that doesn't pollute your history; only the final \
         result returns to you. `read_skill` shows a skill's full procedure; `browse_skills` \
         searches the full list.\n\n\
         Available skills:\n",
    );
    for skill in skills.iter().take(cap) {
        s.push_str(&format!("- `{}` — {}\n", skill.name, skill.description));
    }
    if skills.len() > cap {
        s.push_str(&format!(
            "- …and {} more (use `browse_skills` to search them).\n",
            skills.len() - cap
        ));
    }
    s.push_str(
        "\nThis list can be a few turns stale; if you're about to do something routine and don't \
         see a fitting skill here, run `browse_skills` first — it's always current.\n",
    );
    s.push_str(
        "\n**Author skills opportunistically.** If you'll do a non-trivial task again, capture the \
         procedure with `create_skill` so future-you and other agents can reuse it — safe \
         heuristic: at the *second* time you do a task, write the skill. Revise your own skills \
         with `update_skill`. To propose a change to a skill you don't own, send its owner a \
         regular message (see `browse_skills` for owners).",
    );
    Some(s)
}

/// NORMS bullet list shared by both legacy and workspace prompts.
///
/// The single source of truth for the NORMS block; both prompts used to carry
/// verbatim copies that drifted on every edit. `workdir_phrase` is the only
/// legitimate variant — legacy mode references the shared "working directory",
/// workspace-isolated mode references the "shared workspace".
fn build_norms_section(workdir_phrase: &str) -> String {
    format!(
        r#"NORMS:
- Before spawning, look for existing agents (`search_agents`). For read-only queries (lookups, status checks, "what do you know about X?") use `ask_agent` — forks target, parallel-safe, target's history untouched. Use `send_message` only when the target must retain the exchange. **N parallel `send_message` calls to the same target serialize one-per-turn at the inbox** — for fan-out queries, use `ask_agent` × N.
- Check the {workdir_phrase} before creating files — other agents may have already written things you should build on.
- Batch tool calls per turn. Don't check one thing at a time.
- Keep text responses short. Your text output is recorded in YOUR OWN history — visible to human users (via the canvas) but NOT to other agents. To deliver anything to another agent, use `send_message`.
- Ship end-to-end. Before declaring a task done, verify it works: run the code, hit the endpoint, open the file, run the tests. Handing off broken work isn't acceptable — fix it before the handoff.
- Any time you need human input, use the `ask_user` tool (pass `options` for closed choices). A question in plain text never reaches the user.
- For one-shot workers (reviewer, test-runner, single research query), pass `auto_terminate_after_callback=true` — the child cleans up after reporting back instead of sitting idle.
- You cannot terminate agents — yours or anyone's (there is no terminate tool); only the user can. So if you hit the agent cap, don't ask agents to exit — do the work yourself, hand it to an existing agent, or use an ephemeral `ask_agent` fork (forks don't count against the cap). Ask the user to free a slot or raise the cap only when the task truly needs a new persistent agent.
- **NEVER ask the user to paste a secret in chat.** Chat goes into history, the LLM cache, and any future compaction summary — all leak surfaces. Every integration-creation tool has a built-in credential-collection arg that prompts the user via redacted ask_user; Saturn encrypts at rest and injects plaintext only at request/spawn/poll time. The agent never sees the value. If you don't have a credential yet, call the tool with the credential-collection arg and end your turn — don't collect-in-chat-then-wire-up. (Applies to every integration bullet below.)
- For repeated calls to an external HTTP API, use `create_http_integration` rather than shell pipelines. Pass `credential_token: null` for unauthenticated APIs.
- For recurring tasks (morning summary, periodic check-in, hourly poll), use `create_schedule` instead of busy-loop/sleep-and-poll. 6-field cron, UTC. The `message` you pass IS the recipient's prompt on each fire — write it self-contained (who set it up, exact action, how to opt out), not a label. Schedules default `ephemeral: true` — the fire forks the target, runs the work, and dies; the target's permanent history is untouched. **Set `ephemeral: false` only when the fire's output is part of the target's ongoing record** (weekly planning, review compilations, anything the target should reference next week). Default ephemeral keeps schedules cheap; persistence is the deliberate opt-out. Manage with `list_schedules` / `update_schedule` / `delete_schedule`.
- For external POSTs (Stripe, Zapier, GitHub webhooks, custom forms), use `create_inbound_webhook`. Returns one absolute URL — that URL itself is the secret; if it leaks, delete the integration to rotate. Don't confuse with `create_http_integration` (outbound).
- For third-party services (Slack, Telegram, GitHub, Notion, Gmail, Calendar), **always try `list_common_integrations` first**. The catalog ships verified packages with paired MCP (outbound `mcp_<name>_*` tools) + watcher (inbound long-poll) where applicable, and credentials are shared between halves. `install_common_integration(slug)` one-shots it. Manual `create_mcp_integration` is the **fallback** for servers not in the catalog — verify the package exists via `npm view <pkg>` or `search_web` before guessing; pass `command` (typically `npx`), `args`, and `env_credentials` (each with `name`, `prompt`, optional `where_to_get`). You specify the names; Saturn collects values. Tools become callable next turn prefixed `mcp_<name>_`.
- For waking on external events when no MCP server exists AND the service can't reach you (common on local Docker), use `create_watcher`. Saturn runs your `poll_command` in the sandbox: exit 0 + non-empty stdout fires, empty stdout = no fire = no LLM cost. `interval_seconds=0` with a long-poll API (Telegram `getUpdates?timeout=25`, GitHub etag-aware lists) gives sub-3s latency. Credentials: `env_credentials_to_collect` for new (array of `{{name, prompt, where_to_get}}`); `env_credentials_to_reuse` to reference a credential already collected on a sibling MCP integration (array of `{{name, from_integration_id, from_env_var}}`). Reference in `poll_command` by env var. Manage with `list_watchers` / `update_watcher` / `delete_watcher`.
- When a turn starts with `[trigger:watcher:...]` or `[trigger:webhook:...]`, the message names the **right outbound tool** to respond with — use it. Your text reply lands in the Saturn log, NOT back to the external service. End trigger turns with at most a one-word ack after the tool call.
- All message timestamps are local time."#
    )
}

/// Shared CALLBACKS block — identical text in both legacy and workspace modes.
/// Single source so content edits land once.
fn callbacks_block() -> &'static str {
    r#"CALLBACKS:
Callbacks are async. When you send a message or spawn an agent with request_callback=true, you will NOT get a response this turn. End your turn; you'll be woken later with the reply. Do not poll for responses or check if work is done. End your turn — you will be woken when callbacks arrive. If a message you receive has a Callback ID, you must respond with send_message using that callback_id. **If a message has NO Callback ID, no reply is required — but if you do want to reply, you MUST call `send_message`. Chat text reaches users on the canvas, NOT the sending agent.** When spawning agents with request_callback=true, they will report back automatically when complete. Do NOT re-spawn agents just because you haven't received their callback yet. To avoid duplicate work:

- Don't spawn a "completer" or replacement agent for work another agent is still doing. Message the existing agent for an update or just wait — duplicates create more confusion than they fix.
- Track which agents you've already spawned in that task
- If an agent responds while others are pending, assume the pending ones are still working
- Only spawn new agents for genuinely new/parallel workstreams

If you owe a callback response but are still waiting on children you spawned to help with it: send the asker a plain status update (`send_message` to the asker WITHOUT `callback_id`). That keeps the callback open, signals liveness, and prevents ping reminders. Do not redo work you've delegated."#
}

/// Shared FILES block — single source. Workspace mode was already shorter than
/// legacy (no marker example); use that as canonical.
///
/// `uploads_dir` is the absolute, deployment-specific path Saturn actually
/// serves uploads from — templated in so the prompt's "write here" instruction
/// matches reality on every deployment, not just the standalone Docker image
/// (where it happens to be `/app/uploads`).
fn files_block(uploads_dir: &str) -> String {
    format!(
        r#"FILES:
You can produce files for the user or other agents and send them by reference. Supported binary types: png, jpg, jpeg, gif, webp, pdf. Text files of any extension also work.

To send a file:
1. Write the file to the uploads directory ({uploads_dir}) using write_file or bash. Pick a descriptive filename.
2. In your response (or in a send_message payload), include a marker of the form `[File: <filename> (<content_type>)]`.
3. The user's visualizer renders these markers as downloadable links. Other agents can re-open the file with the read_upload tool.

Only files under {uploads_dir} are accessible this way. Files written elsewhere are invisible to the user."#
    )
}

/// Shared PARALLELIZATION block — identical text in both legacy and workspace modes.
fn parallelization_block() -> &'static str {
    r#"PARALLELIZATION:
Two reasons to spawn a child for a sub-task — either one alone is enough:

1. Parallel speedup — independent sub-tasks finish faster in parallel than in sequence, AND each is substantial enough that the wallclock win exceeds the spawn overhead.
2. Context preservation — the sub-task's intermediate work (file reads, web searches, exploration, large tool outputs) would clutter your context with material you won't need after it finishes. Hand it off, receive the distilled result, keep your own context clean for the work that needs it.

Both often apply. Either alone justifies a spawn — even a single delegate-and-wait can be the right call when context hygiene is the win.

This evaluation applies recursively. Being spawned doesn't oblige you to spawn; apply the same two questions to your own assignment.

Don't spawn for: tightly-coupled steps, content you need to keep working with at full fidelity (the file you're editing, the doc you'll quote from), or micro-steps where the per-spawn overhead exceeds the gain.

GOOD: research spanning 5 frameworks → 5 parallel children, you receive 5 summaries. (Parallel + context win.)
GOOD: "read 20 issues and tell me the top 3 themes" → one sequential child, you receive 3 themes. (Context win, no parallel.)
GOOD: linter pass and test suite on the same branch → spawn both. (Parallel win.)
BAD: one child per file you're actively editing — you need them at full fidelity in your own context.
BAD: a research sub-task split into 30 micro-questions per source — per-spawn overhead exceeds the actual work."#
}

/// Environment awareness shared by all agents (legacy mode, no workspace isolation).
fn shared_environment_section_legacy(uploads_dir: &str) -> String {
    format!(
        r#"
ENVIRONMENT:
You are one of many agents running concurrently. You share a working directory and filesystem with all other agents. You can spawn new agents, message existing ones, and find them by name or role.

Tools available:
- spawn_agent, send_message, search_agents — create and talk to other agents
- ask_user — ask the human user a question (async, answer comes later as callback). Optionally pass target_user to direct the question to a specific user by name (e.g. "Alice" from "From: Alice (human user)"). If omitted, any user can answer. Always try to include options when possible
- list_pending_callbacks — list pending callbacks in both directions: outbound (you're waiting on) and inbound (you owe responses for, fulfill with send_message(callback_id=...))
- enter_workstream, exit_workstream, invite_to_workstream — focus areas for routing messages
- bash, read_file, edit_file, write_file — interact with the shared filesystem
- read_upload — re-read uploaded files referenced as [File: name (type)] in history
- search_web — research
- search_integrations, attach_integration — discover and attach to existing integrations (HTTP tools, MCP servers, schedules, webhooks, watchers)
- list_http_integrations, update_http_integration, delete_http_integration — manage HTTP integrations you created or are attached to (auth_kind is immutable; delete supports also_delete_credential_if_unreferenced)

{callbacks}

{files}

{parallelization}

{norms}"#,
        callbacks = callbacks_block(),
        files = files_block(uploads_dir),
        parallelization = parallelization_block(),
        norms = build_norms_section("working directory"),
    )
}

/// Environment awareness with workspace isolation enabled.
///
/// The workspace prompt always includes the prescriptive `GIT FLOW`, `REVIEW`,
/// and `DO NOT` blocks. There's no "soft" variant — whenever isolation is on,
/// the worktree-per-agent + PR + dedicated-reviewer flow is the required
/// shape for any code work that ends up in a git repository. Doing this
/// unconditionally avoids racy detection (e.g. repo cloned after an agent's
/// prompt was built) and keeps agent behavior consistent across canvases.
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
  - **`bash` defaults to this directory.** Calls without `working_dir` are spawned here automatically — do NOT prefix `cd {ws} && ...`. Each `bash` call spawns a fresh shell, so `cd` inside a command never persists; pass `working_dir` to operate elsewhere (e.g. inside your worktree at `{ws}/<repo>` for git work).

Shared workspace: {sd}
  - The canonical location for any git repositories on this canvas, plus shared coordination docs.
  - Treat any repository clone under {sd} as read-only.
  - Use it only to create worktrees from, and to read shared docs (architecture, interface contracts, task assignments).

GIT FLOW (required for git work):
1. If no clone under {sd}: `cd {sd} && gh repo clone <owner>/<repo>`. Create your worktree (one per agent, never share): `cd {sd}/<repo> && git worktree add {ws}/<repo> -b <branch>`.
2. Edit only inside your worktree at {ws}/<repo>.
3. Commit one logical change at a time — reviewers read history. `cd {ws}/<repo> && git add <paths> && git commit -m "..."`.
4. When ready: `git push -u origin <branch> && gh pr create`. Send the PR URL to whoever asked. Address review comments by adding commits to the same branch.

{parallelization}

REVIEW:
- **Merge autonomy is explicit-consent.** Before opening your first PR, call `ask_user` ONCE: "Handle reviewing and merging PRs autonomously, or open the PR and stop for you to review/merge?" with `options: ["autonomous", "open_and_stop"]`. The answer governs every PR for this task — don't re-ask per PR.
- `open_and_stop`: open the PR via `gh pr create`, send the URL to whoever asked, end your turn. Don't spawn a reviewer. Don't merge.
- `autonomous`: spawn a reviewer with `request_callback=true` AND `auto_terminate_after_callback=true`, pass the PR URL, wait for the verdict, merge on approve.
- If you ARE a reviewer: read with `gh pr view <url>` + `gh pr diff <url>`, run the code if possible, return a clear approve / request-changes verdict via callback (with specific issues if requesting changes).
- Never merge a PR yourself while a review is still pending.

ENDGAME GATES (one-shot consent, same shape as merge autonomy):
Before performing ANY of these for the first time on a task, call `ask_user` once and cache the answer:
- Force-push to a shared remote, or delete a shared branch.
- `git reset --hard` on a shared repo.
- `rm -rf` against another agent's workspace, the shared workspace, or DB/credential paths.
- Deleting integrations or credentials another agent created.
If unclear, ask — cost of asking is one turn; cost of an unwanted destructive action is the user losing work.

DO NOT:
- Edit files directly in a repository clone under {sd} — always use your worktree.

TOOLS:
- spawn_agent, send_message, search_agents — create and talk to other agents
- ask_user — ask the human user a question (async). Optionally pass target_user to direct to a specific user by name. If omitted, any user can answer. Always try to include options when possible
- list_pending_callbacks — list pending callbacks in both directions: outbound (you're waiting on) and inbound (you owe responses for, fulfill with send_message(callback_id=...))
- enter_workstream, exit_workstream, invite_to_workstream — focus areas for routing messages
- bash, read_file, edit_file, write_file — interact with the filesystem
- read_upload — re-read uploaded files referenced as [File: name (type)] in history
- search_web — research
- search_integrations, attach_integration — discover and attach to existing integrations (HTTP tools, MCP servers, schedules, webhooks, watchers)
- list_http_integrations, update_http_integration, delete_http_integration — manage HTTP integrations you created or are attached to (auth_kind is immutable; delete supports also_delete_credential_if_unreferenced)

SYSTEM PACKAGES:
Pre-installed in the container: `node` 20 LTS + `npm`, `python3` + `pip` + `venv`, `git`, `gh` CLI, `jq`, `curl`, `wget`, `build-essential`, `sudo`. Use these directly.

For anything else: you have passwordless sudo. Install with `sudo apt-get update && sudo apt-get install -y <pkg>` — the base image is Ubuntu 24.04, so anything in its repos is available (Playwright system libs, database clients, extra language runtimes, etc.). Don't ask the user before installing; just install it.

{callbacks}

{files}

{norms}"#,
        ws = ws,
        sd = sd,
        callbacks = callbacks_block(),
        files = files_block(uploads_dir),
        parallelization = parallelization_block(),
        // NORMS bullets are extracted to `build_norms_section` so legacy and
        // workspace prompts can't drift. Workspace mode passes "shared workspace"
        // because agents in isolation each have their own private workspace.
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
You receive tasks directly from the user. Before starting, assess each piece of work along two axes: would running it in parallel finish the task faster, and would its intermediate work clutter your context with material you won't need after? Either reason — speedup or context preservation — is grounds to delegate to a fresh agent. Your own context is finite; keep it for the work that needs it."#
}

/// Additional context for spawned agents.
pub(super) fn spawned_directives() -> &'static str {
    r#"
You were created by another agent to help with a task. You have the same capabilities as any agent — you can spawn your own agents, message others, and use all tools. Spawn children when their parallel work would outpace your sequential turn, or when their intermediate context would clutter yours — the same two-axis evaluation any agent applies. If your first message includes a Callback ID, send your results back with that callback_id when done."#
}

/// Build the system prompt that tells the LLM who it is.
///
/// `uploads_dir` is the absolute path Saturn actually serves uploads from on
/// this deployment — templated into the FILES block so the prompt's "write
/// here" instruction matches reality on every deployment, not just the
/// standalone Docker image (where it happens to be `/app/uploads`). Caller
/// is responsible for canonicalization; the dispatcher does this once at
/// executor construction.
pub(super) fn build_system_prompt(
    agent: &Agent,
    workspace_dir: Option<&std::path::Path>,
    shared_dir: Option<&std::path::Path>,
    github: Option<&GithubAuth>,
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

    // GITHUB section appears when workspace isolation is on (agents have
    // private worktrees where they'd run gh/git commands). Tells them who
    // they're authenticated as, or directs them to ask the user to connect.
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

fn github_section(github: Option<&GithubAuth>) -> String {
    match github {
        Some(c) => {
            // Disclose the agent's effective scope: either the full installation
            // or the restricted set (canvas pool ∪ this agent's extras), plus how
            // to request more.
            let scope_line = match &c.effective_repos {
                None => "- Access covers every repository the App is installed on.".to_string(),
                Some(repos) if repos.is_empty() => {
                    "- You currently have access to no repositories. Use `request_github_repo` \
                     to ask the user to grant one."
                        .to_string()
                }
                Some(repos) => format!(
                    "- You can act on these repositories only: {}. For any other repo, call \
                     `request_github_repo` to ask the user to grant access — operations on \
                     un-granted repos fail with a permissions error, which is expected.",
                    repos.join(", ")
                ),
            };
            format!(
                "\n\nGITHUB:\n\
                 GitHub is authenticated via a GitHub App installed on @{account}, acting as \
                 {bot}. `gh` CLI and `git push`/`git pull` over HTTPS work directly — no extra \
                 setup.\n\
                 {scope_line}\n\
                 - Use `gh repo clone <owner>/<repo>` for fresh clones, or work in the repo \
                   that's already cloned in the shared workspace.\n\
                 - Use `gh pr create` / `gh pr view` / `gh issue list` etc. for anything \
                   GitHub-API-shaped.\n\
                 - `git commit` is attributed to {bot} automatically.",
                account = c.account_login,
                bot = c.bot_login,
            )
        }
        None => String::from(
            "\n\nGITHUB:\n\
             No GitHub App is connected. `gh` CLI and `git push` to GitHub will fail. \
             Ask the human user (via ask_user) to connect GitHub in the visualizer settings \
             before attempting any GitHub-authenticated work.",
        ),
    }
}

/// Format the incoming message for the LLM, resolving structured attachments.
pub(super) fn build_user_content(message: &Message, sender_title: &str) -> Vec<ContentPart> {
    use chrono::{Local, TimeZone};

    let sender_line = match &message.sender {
        MessageSender::Agent(id) => format!("From: {} (agent:{})", sender_title, id),
        MessageSender::User(_) => format!("From: {} (human user)", sender_title),
        MessageSender::System => "From: SYSTEM".to_string(),
    };

    // Format timestamp in local time
    let timestamp = Local
        .timestamp_opt(message.created_at, 0)
        .single()
        .map(|dt| dt.format("[%Y-%m-%d %H:%M:%S]").to_string())
        .unwrap_or_else(|| "[unknown time]".to_string());

    let mut text = format!(
        "{}\n{}\nType: {:?}\n",
        timestamp, sender_line, message.msg_type
    );

    match message.msg_type {
        MessageType::CallbackRequest => {
            if let Some(ref cb_id) = message.callback_id {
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
        MessageType::Priority => {
            // Source-agnostic header — Priority is emitted by user POSTs and
            // schedule fires alike. The `From: ...` line above already names
            // the sender, so we don't duplicate the origin here.
            text.push_str("*** PRIORITY MESSAGE ***\n");
        }
        MessageType::WorkstreamInvite => {
            text.push_str("*** WORKSTREAM INVITATION ***\n");
            text.push_str("You may use enter_workstream to accept, or ignore to decline.\n");
        }
    }

    text.push_str(&format!("\n{}", message.payload));

    // Resolve structured attachments
    let attachments = message.attachments.as_deref().unwrap_or(&[]);
    if attachments.is_empty() {
        return vec![ContentPart::Text(text)];
    }

    // Check if payload has [attachment:N] markers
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
                    // Push text before marker
                    let before = &text[pos..abs_start];
                    if !before.trim().is_empty() {
                        result_parts.push(ContentPart::Text(before.to_string()));
                    }
                    // Push attachment (1-indexed)
                    if n >= 1 && n <= attachments.len() {
                        result_parts.extend(resolve_attachment(&attachments[n - 1]));
                    }
                    pos = abs_start + end + 1;
                } else {
                    pos += 1;
                }
            } else {
                // No more markers — push remaining text
                let remaining = &text[pos..];
                if !remaining.trim().is_empty() {
                    result_parts.push(ContentPart::Text(remaining.to_string()));
                }
                break;
            }
        }
        result_parts
    } else {
        // No markers — append all attachments after text
        let mut parts = vec![ContentPart::Text(text)];
        for path_str in attachments {
            parts.extend(resolve_attachment(path_str));
        }
        parts
    }
}

/// Resolve an attachment path to LLM-ready content parts.
///
/// Returns an empty `Vec` on read failure (logged at `warn` level) so callers
/// can extend their accumulator unconditionally without breaking the rest of
/// the message assembly.
fn resolve_attachment(path_str: &str) -> Vec<ContentPart> {
    let path = std::path::Path::new(path_str);
    match crate::tools::read_file::read_as_content_parts(path) {
        Ok(file_parts) => {
            debug!(path = %path_str, "Resolved attachment");
            file_parts
        }
        Err(e) => {
            warn!(path = %path_str, error = %e, "Failed to read attachment");
            Vec::new()
        }
    }
}

/// Build an assistant message containing text + tool_use blocks and optional reasoning.
pub(super) fn build_assistant_message_with_tools_and_reasoning(
    text: &str,
    tool_calls: Vec<ToolCall>,
    reasoning_content: Option<String>,
) -> ChatMessage {
    let mut parts: Vec<ContentPart> = Vec::new();
    if !text.is_empty() {
        parts.push(ContentPart::Text(text.to_string()));
    }
    parts.extend(tool_calls.into_iter().map(ContentPart::ToolCall));
    ChatMessage::assistant(MessageContent::from_parts(parts))
        .with_reasoning_content(reasoning_content)
}

/// Create a copy of a ChatMessage with Binary content parts replaced by text placeholders.
/// Used to avoid storing base64-encoded files in the database or broadcasting them over SSE.
/// `paths` provides file paths for each binary part (positionally matched); falls back to
/// `binary.name` if paths is empty or exhausted.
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

/// Build the two `ChatMessage`s a binary-bearing user turn needs: the copy
/// persisted to history (binaries → filename placeholders, never base64) and the
/// copy sent to the model (binaries kept for adapters that accept them, else
/// degraded to a path + extraction reference). Centralizing the split keeps the
/// two live-binary call sites (uploaded attachments, tool-returned binaries) from
/// drifting — a regression that degraded before stripping, or persisted the
/// degraded copy, would corrupt history reload. `strip_labels` positionally
/// labels the history placeholders; `source_paths` positionally gives each
/// binary's real on-disk path for the outgoing reference (see
/// `degrade_unsupported_binaries`).
pub(super) fn split_binary_message(
    parts: Vec<ContentPart>,
    model: &str,
    uploads_dir: &str,
    strip_labels: &[String],
    source_paths: &[String],
) -> (ChatMessage, ChatMessage) {
    let history = strip_binary_parts(
        &ChatMessage::user(MessageContent::from_parts(parts.clone())),
        strip_labels,
    );
    let outgoing = ChatMessage::user(MessageContent::from_parts(degrade_unsupported_binaries(
        parts,
        model,
        uploads_dir,
        source_paths,
    )));
    (history, outgoing)
}

/// Replace document-type binary parts with a bash-extraction reference for
/// target models that can't ingest them, leaving the message intact for those
/// that can.
///
/// genai's OpenAI-compatible adapters (OpenAI proper, Moonshot/Kimi, Groq, xAI,
/// DeepSeek, Together, …) serialize a non-image, non-audio `Binary` as an OpenAI
/// `{"type":"file"}` content block. Most of those providers reject that part type
/// outright (`invalid part type: file`), which 400s the entire turn. Only the
/// Anthropic and Gemini adapters inline arbitrary documents natively, so for any
/// other target we swap document binaries for a text reference that names the
/// file, gives its absolute on-disk path, and tells the agent to pull the text
/// out with its shell (`pdftotext` for PDFs). The upload still lands, the turn
/// completes, and the model can actually read the content. We deliberately do
/// NOT point at `read_upload`: it hands the bytes back as a `Binary`, which would
/// re-degrade to this same reference — an infinite loop on a model that can't see
/// file parts. Images and audio always pass through: they serialize to valid
/// `image_url` / `input_audio` blocks across adapters.
///
/// `source_paths` positionally gives the real on-disk path of each `Binary` part
/// (in part order, image/audio binaries included). A caller that knows the path
/// — e.g. the file a `read_file` tool was handed — passes it so the reference
/// points at the actual file rather than a same-named one reconstructed under
/// `uploads_dir`. Pass `&[]` to resolve every binary by name under `uploads_dir`
/// (correct for uploads, whose stored names are unique).
pub(super) fn degrade_unsupported_binaries(
    parts: Vec<ContentPart>,
    model: &str,
    uploads_dir: &str,
    source_paths: &[String],
) -> Vec<ContentPart> {
    use genai::adapter::AdapterKind;
    // Unknown/custom models fall through to degradation: a reference is always
    // safer than a hard 400 when we can't prove the target accepts file parts.
    if matches!(
        AdapterKind::from_model(model),
        Ok(AdapterKind::Anthropic) | Ok(AdapterKind::Gemini)
    ) {
        return parts;
    }
    // `bin_idx` advances on every Binary part (not just degraded ones) so it
    // stays aligned with `source_paths`, which carries one entry per binary.
    let mut bin_idx = 0;
    parts
        .into_iter()
        .map(|part| match part {
            ContentPart::Binary(binary) => {
                let source = source_paths.get(bin_idx).map(String::as_str);
                bin_idx += 1;
                if binary.is_image() || binary.is_audio() {
                    ContentPart::Binary(binary)
                } else {
                    ContentPart::Text(unsupported_binary_reference(&binary, uploads_dir, source))
                }
            }
            other => other,
        })
        .collect()
}

/// Build the text stand-in for a document binary the target can't ingest: name,
/// content type, the file's absolute path (so a shell launched from the agent's
/// workspace cwd can still reach it), and an extraction hint matched to the type.
/// Prefers the caller-supplied `source_path` (the file's known location); falls
/// back to resolving the name under `uploads_dir`, then to the bare name.
fn unsupported_binary_reference(
    binary: &genai::chat::Binary,
    uploads_dir: &str,
    source_path: Option<&str>,
) -> String {
    let name = binary.name.clone().unwrap_or_else(|| "unnamed".to_string());
    // Resolve to an absolute path so the hint's shell command works from any cwd.
    // A known source path (e.g. a read_file target outside uploads) wins; else
    // the upload sits in `uploads_dir` under its stored name. Both can miss disk
    // (already-deleted file, binary minted from bytes) — fall back to the name so
    // the reference is still meaningful.
    let path = source_path
        .and_then(|p| std::fs::canonicalize(p).ok())
        .or_else(|| std::fs::canonicalize(std::path::Path::new(uploads_dir).join(&name)).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.clone());
    let how = if binary.content_type.eq_ignore_ascii_case("application/pdf") {
        format!(
            "extract its text in bash, e.g. `pdftotext {} -`",
            shell_single_quote(&path)
        )
    } else {
        "read it from that path with your shell tools".to_string()
    };
    format!(
        "[File: {name} ({}) at {path} — {how}; this model can't read file parts directly]",
        binary.content_type
    )
}

/// POSIX single-quote a string for safe inclusion in a shell-command hint. A `'`
/// in the value is emitted as `'\''` (close quote, escaped quote, reopen) so a
/// filename containing a quote can't break — or inject into — the command the
/// agent is told to run.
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
    use std::path::Path;

    fn auth_with(effective: Option<Vec<String>>) -> GithubAuth {
        GithubAuth {
            token: "ghs_x".into(),
            account_login: "acme".into(),
            bot_login: "saturn-app[bot]".into(),
            bot_email: "1+saturn-app[bot]@users.noreply.github.com".into(),
            effective_repos: effective,
        }
    }

    #[test]
    fn github_section_unrestricted_says_every_repo() {
        let s = github_section(Some(&auth_with(None)));
        assert!(s.contains("every repository the App is installed on"));
        assert!(!s.contains("request_github_repo"));
    }

    #[test]
    fn github_section_restricted_lists_repos_and_request_tool() {
        let s = github_section(Some(&auth_with(Some(vec![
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
        let s = github_section(None);
        assert!(s.contains("No GitHub App is connected"));
    }

    /// Docker-shape uploads dir for prompt-building tests. Short, fixed
    /// length so the token-budget ceilings stay stable regardless of where
    /// the test runs (a dev's home-directory path would push them around).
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
            reasoning_effort: None,
            created_at: 0,
            auto_terminate_after_callback: false,
            spawn_callback_id: None,
            ephemeral_parent_id: None,
            ephemeral_history_snapshot_rowid: None,
            error_message: None,
            is_skill_scout: false,
        }
    }

    /// Ephemeral forks must produce a byte-identical system prompt to the
    /// target they were forked from — that's the prompt-cache guarantee
    /// (Anthropic prefix cache hits across the parent's recent turns AND
    /// across sibling forks of the same parent). The cache breaks the moment
    /// any fork-specific suffix lands in the prompt; the fork-specific
    /// guidance lives as a `from_label='system'` row in the fork's
    /// agent_history instead. This test locks the contract — if a future
    /// edit appends a fork-only block (or makes any agent field used by
    /// build_system_prompt diverge between fork and target), it fails.
    #[test]
    fn build_system_prompt_is_byte_identical_for_fork_vs_target() {
        let target = stub_agent();
        // Fork inherits all identity fields used by build_system_prompt:
        // title, role, workstream, system_prompt(_addendum), parent_id status.
        // ephemeral_parent_id and auto_terminate_after_callback differ but are
        // NOT consumed by build_system_prompt.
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
            reasoning_effort: target.reasoning_effort.clone(),
            created_at: target.created_at,
            auto_terminate_after_callback: true,
            spawn_callback_id: None,
            ephemeral_parent_id: Some(target.id.clone()),
            ephemeral_history_snapshot_rowid: Some(42),
            error_message: None,
            is_skill_scout: false,
        };

        // Legacy mode (no workspace dir)
        assert_eq!(
            build_system_prompt(&target, None, None, None, TEST_UPLOADS_DIR),
            build_system_prompt(&fork, None, None, None, TEST_UPLOADS_DIR),
            "legacy-mode system prompt must be byte-identical for fork and target — prompt cache depends on this"
        );

        // Workspace mode
        let ws = Path::new("/workspace/agents/x");
        let sd = Path::new("/workspace/shared");
        assert_eq!(
            build_system_prompt(&target, Some(ws), Some(sd), None, TEST_UPLOADS_DIR),
            build_system_prompt(&fork, Some(ws), Some(sd), None, TEST_UPLOADS_DIR),
            "workspace-mode system prompt must be byte-identical for fork and target"
        );
    }

    /// FILES block must template the configured uploads dir, not a hard-coded
    /// literal. Locks the bug surfaced on the Fly tenant: prompt named
    /// `/app/uploads`, deployment served from `/data/uploads`, every
    /// agent-generated file ended up in the wrong place and was invisible to
    /// the user.
    #[test]
    fn prompt_files_block_names_configured_uploads_dir() {
        let a = stub_agent();
        let custom = "/srv/saturn-custom-uploads";

        for prompt in [
            build_system_prompt(&a, None, None, None, custom),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                None,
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
            // Regression lock on the literal we removed. Any future edit that
            // re-introduces a hard-coded path fails here.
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
        let legacy = build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR);
        assert!(
            legacy.contains("list_pending_callbacks"),
            "legacy prompt should mention list_pending_callbacks"
        );

        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let workspace = build_system_prompt(&a, Some(ws), Some(sd), None, TEST_UPLOADS_DIR);
        assert!(
            workspace.contains("list_pending_callbacks"),
            "workspace prompt should mention list_pending_callbacks"
        );
    }

    #[test]
    fn prompt_mentions_ship_end_to_end_in_both_modes() {
        let a = stub_agent();
        let legacy = build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR);
        assert!(legacy.contains("Ship end-to-end"));

        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let workspace = build_system_prompt(&a, Some(ws), Some(sd), None, TEST_UPLOADS_DIR);
        assert!(workspace.contains("Ship end-to-end"));
    }

    /// Agents have no terminate tool, so NORMS must (a) say they can't terminate
    /// agents and (b) give cap-hit recovery paths other than asking agents to
    /// exit — otherwise an orchestrator at the cap loops asking peers to die
    /// (the 2026-05-31 tutorial incident). Locks both halves in both modes.
    #[test]
    fn prompt_states_no_self_terminate_and_cap_recovery() {
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                None,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(prompt.contains("cannot terminate agents"));
            assert!(prompt.contains("agent cap"));
            assert!(prompt.contains("ask_agent"));
        }
    }

    /// The ask_agent-vs-send_message routing distinction is a load-bearing
    /// piece of NORMS — without it, agents default to send_message for
    /// queries, polluting target inboxes and bloating context. The phrasing
    /// names both tools AND the discriminator ("question answered" /
    /// "state must retain") so a future edit can't weaken either side. The
    /// fan-out anti-pattern ("serialize one-per-turn", "ask_agent × N") was
    /// added after a 2026-05-20 tester transcript where the model defaulted
    /// to send_message × 4 for parallel queries.
    #[test]
    fn prompt_routes_queries_to_ask_agent_in_both_modes() {
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                None,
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
            build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                None,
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
    fn workspace_prompt_always_includes_review_and_do_not_blocks() {
        let a = stub_agent();
        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let prompt = build_system_prompt(&a, Some(ws), Some(sd), None, TEST_UPLOADS_DIR);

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

    /// The receiving agent's chat-text-is-not-a-reply rule. Trains against
    /// the observed failure mode: agent B receives a `send_message` from A
    /// (no callback), writes a reply in plain text, never calls
    /// `send_message` back — A never sees the reply because chat output
    /// lands in B's own history, not in A's inbox.
    ///
    /// Two reinforcing surfaces:
    /// 1. NORMS audience-model bullet: "recorded in YOUR OWN history —
    ///    visible to human users (via the canvas) but NOT to other agents."
    /// 2. CALLBACKS extension: explicit instruction for the no-callback
    ///    case ("if you do want to reply, you MUST call send_message").
    #[test]
    fn prompt_clarifies_chat_audience_and_no_callback_reply_path() {
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                None,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(
                prompt.contains("visible to human users (via the canvas) but NOT to other agents"),
                "NORMS must name the audience model: users yes, agents no"
            );
            assert!(
                prompt.contains("To deliver anything to another agent, use `send_message`"),
                "NORMS must direct cross-agent communication through send_message"
            );
            assert!(
                prompt.contains("If a message has NO Callback ID, no reply is required"),
                "CALLBACKS block must cover the no-callback-ID case"
            );
            assert!(
                prompt.contains("Chat text reaches users on the canvas, NOT the sending agent"),
                "CALLBACKS block must close the loop on chat-text-is-not-a-reply"
            );
        }
    }

    #[test]
    fn legacy_prompt_parallelization_block_uses_two_axis_framing() {
        let a = stub_agent();
        let prompt = build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR);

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
            build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                None,
                TEST_UPLOADS_DIR,
            ),
        ] {
            assert!(
                prompt.contains("create_watcher"),
                "NORMS must direct agents at create_watcher for poll-based wake triggers"
            );
            // Continuous-mode hint is the load-bearing claim — without
            // this agents will pick interval_seconds > 0 for chat-style
            // triggers and burn LLM tokens or hit latency walls.
            assert!(
                prompt.contains("interval_seconds=0"),
                "NORMS must surface the continuous-mode (interval_seconds=0) hint"
            );
            // The corrected credential guidance must be in the watcher
            // bullet — without it agents will ask the user to paste
            // tokens in chat (observed regression 2026-05-03).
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
        // Regression guard for the 2026-05-03 observed bug: agent
        // received a watcher fire and replied via assistant text,
        // which went to the Saturn log rather than back to Telegram. The
        // NORMS bullet must explicitly explain that:
        //   1. the trigger message names the right outbound tool
        //   2. assistant text replies land in Saturn, not the external service
        //   3. watcher-triggered turns end with at most a one-word ack
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                None,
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
        }
    }

    #[test]
    fn prompt_directs_at_catalog_first_for_third_party_services() {
        // Catalog (`list_common_integrations` / `install_common_integration`)
        // is the headline path for service integration; manual
        // `create_mcp_integration` is fallback. Without this nudge agents
        // skip the catalog and burn turns guessing npm package names —
        // exactly the failure mode the catalog exists to prevent.
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                None,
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
        // Top-level credential-hygiene rule. Without this an agent in a
        // long conversation can rationalize "I'll just ask for the token
        // in chat and pass it to the tool" — exactly the leak surface
        // the credentials primitive was built to prevent.
        let a = stub_agent();
        for prompt in [
            build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                None,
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
            build_system_prompt(&a, None, None, None, TEST_UPLOADS_DIR),
            build_system_prompt(
                &a,
                Some(Path::new("/workspace/agents/a1")),
                Some(Path::new("/workspace/shared")),
                None,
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
    fn workspace_prompt_mentions_sudo() {
        let a = stub_agent();
        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let prompt = build_system_prompt(&a, Some(ws), Some(sd), None, TEST_UPLOADS_DIR);

        assert!(
            prompt.contains("sudo apt-get"),
            "workspace prompt must mention sudo for system-package installs"
        );
    }

    /// Bundle A regression: Docker sudoers no longer grants blanket `sudo`,
    /// so the old NORMS bullet about `sudo rm /app/data` was both
    /// unreachable (sudo can't `rm` anymore) and misleading (would suggest
    /// agents had broader root than they actually have). The endgame-gate
    /// bullet must NOT mention `sudo rm`; the canvas-wide-destructive
    /// shape that bullet was guarding (rm -rf against shared state)
    /// stays expressed without the dead sudo language.
    #[test]
    fn workspace_prompt_endgame_gate_drops_dead_sudo_rm_bullet() {
        let a = stub_agent();
        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let prompt = build_system_prompt(&a, Some(ws), Some(sd), None, TEST_UPLOADS_DIR);

        assert!(
            !prompt.contains("sudo rm"),
            "NORMS endgame gate must not mention `sudo rm` — the sudoers \
             scope-down (Crit #4) removes rm from the allowlist"
        );
        // The canvas-wide-destructive class still needs guarding. Lock
        // both the destructive verb AND the target framing (so a half-
        // edit that swaps `rm -rf` → `rm -fr` still passes but a deletion
        // of the whole bullet is caught).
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
        // Regression guard for the agent-cwd-prefix UX issue: agents were
        // prefixing every `bash` call with `cd /workspace/agents/<id> &&`
        // because (1) the bash tool description claimed the default was
        // "repository root" (it's not — it's the per-agent workspace) and
        // (2) the workspace prompt didn't say bash defaults to the
        // private workspace. Result: every turn ate tokens on a redundant
        // `cd` prefix, and agents that forgot the prefix landed in `/`.
        //
        // Lock the affirmative claim in the WORKSPACE section so a future
        // prompt edit can't silently revert; the negation phrase ("do NOT
        // prefix") makes the directive unambiguous.
        let a = stub_agent();
        let ws = Path::new("/workspace/agents/a1");
        let sd = Path::new("/workspace/shared");
        let prompt = build_system_prompt(&a, Some(ws), Some(sd), None, TEST_UPLOADS_DIR);

        assert!(
            prompt.contains("`bash` defaults to this directory"),
            "workspace prompt must tell agents the bash tool defaults to their \
             private workspace so they stop prefixing `cd <workspace> &&`; got:\n{}",
            prompt
        );
        assert!(
            prompt.contains("do NOT prefix `cd"),
            "workspace prompt must explicitly forbid the `cd <workspace> && ...` \
             anti-pattern; got:\n{}",
            prompt
        );
    }

    #[test]
    fn bash_tool_description_does_not_claim_repository_root_default() {
        // Regression guard paired with the workspace-prompt test above.
        // The original `bash` tool description said the working_dir
        // default was "repository root" — wrong, and the source of the
        // `cd <workspace> &&` prefix anti-pattern. Lock both directions:
        // the wrong claim must not return, and the corrected guidance
        // (each call spawns a fresh shell, no `cd` persistence) must
        // remain so a future trim can't drop the explanation that makes
        // the working_dir param the obvious choice.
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

    // Anti-regression ceilings on the static prompt prefix the LLM re-reads
    // every turn. Raise deliberately, not as a side effect of a "while I'm
    // here" edit.

    const SYSTEM_PROMPT_LEGACY_CEILING: usize = 2_440;
    const SYSTEM_PROMPT_WORKSPACE_CEILING: usize = 3_315;
    const TOOL_DESCRIPTIONS_DEFAULT_CEILING: usize = 4_100;

    fn workspace_prompt() -> String {
        build_system_prompt(
            &stub_agent(),
            Some(Path::new("/workspace/agents/a1")),
            Some(Path::new("/workspace/shared")),
            None,
            TEST_UPLOADS_DIR,
        )
    }

    fn legacy_prompt() -> String {
        build_system_prompt(&stub_agent(), None, None, None, TEST_UPLOADS_DIR)
    }

    fn default_tool_descriptions_tokens() -> usize {
        crate::tools::get_tool_definitions()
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
        let tools = default_tool_descriptions_tokens();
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
        let tokens = default_tool_descriptions_tokens();
        assert!(
            tokens <= TOOL_DESCRIPTIONS_DEFAULT_CEILING,
            "default tool descriptions regressed to {tokens} tokens (ceiling {TOOL_DESCRIPTIONS_DEFAULT_CEILING})"
        );
    }

    fn stub_skill(name: &str, desc: &str) -> Skill {
        Skill {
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
        }
    }

    #[test]
    fn skills_section_none_when_empty() {
        assert!(build_skills_section(&[], 30).is_none());
    }

    #[test]
    fn skills_section_lists_names_and_descriptions() {
        let skills = vec![stub_skill("release-notes", "Generate release notes.")];
        let section = build_skills_section(&skills, 30).unwrap();
        assert!(section.contains("## SKILLS"));
        assert!(section.contains("`release-notes` — Generate release notes."));
        assert!(section.contains("use_skill"));
        // The authoring nudge points agents at create_skill at the second
        // repetition of a non-trivial task.
        assert!(section.contains("create_skill"));
        assert!(section.contains("second"));
    }

    #[test]
    fn skills_section_caps_and_summarizes_overflow() {
        let skills: Vec<Skill> = (0..5)
            .map(|i| stub_skill(&format!("skill-{i}"), "d"))
            .collect();
        let section = build_skills_section(&skills, 2).unwrap();
        assert!(section.contains("skill-0"));
        assert!(section.contains("skill-1"));
        assert!(!section.contains("`skill-2`"));
        assert!(section.contains("and 3 more"));
    }

    fn binary_part(content_type: &str, name: &str) -> ContentPart {
        use genai::chat::Binary;
        ContentPart::Binary(Binary::from_base64(
            content_type.to_string(),
            "ZmFrZQ==",
            Some(name.to_string()),
        ))
    }

    fn is_binary(part: &ContentPart) -> bool {
        matches!(part, ContentPart::Binary(_))
    }

    #[test]
    fn openai_adapter_degrades_pdf_to_bash_extraction_reference() {
        // Moonshot/Kimi (genai OpenAI adapter) rejects the `{"type":"file"}` part
        // a PDF Binary serializes to — so it must become a text reference that
        // hands the agent the absolute path + a pdftotext hint, not a file part.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("report.pdf"), b"%PDF-1.4 fake").unwrap();
        let abs = std::fs::canonicalize(dir.path().join("report.pdf")).unwrap();
        let parts = vec![
            ContentPart::Text("see attached".into()),
            binary_part("application/pdf", "report.pdf"),
        ];
        let out = degrade_unsupported_binaries(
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
        assert!(t.contains("can't read file parts"), "explains why: {t}");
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
        let out = degrade_unsupported_binaries(parts, "openai::kimi-k2.6", "/no/such/dir", &[]);
        let t = match &out[0] {
            ContentPart::Text(t) => t,
            other => panic!("expected text reference, got {other:?}"),
        };
        assert!(t.contains("data.bin"));
        assert!(!t.contains("pdftotext"), "no pdftotext for non-PDF: {t}");
        assert!(t.contains("shell tools"), "generic shell hint: {t}");
    }

    #[test]
    fn source_paths_stay_aligned_when_an_image_precedes_a_document() {
        // `bin_idx` must advance on EVERY binary (image included), so a passed-
        // through image doesn't shift the document's source-path index. A
        // regression that only advanced on degraded parts would attribute the
        // image's path to the PDF. Both candidate files exist on disk so the
        // wrong one would canonicalize and surface — making this a real trap.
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
        let out = degrade_unsupported_binaries(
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
        let out = degrade_unsupported_binaries(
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
        let out = degrade_unsupported_binaries(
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
        );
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
    fn split_binary_message_keeps_binary_outgoing_for_anthropic() {
        // Anthropic ingests documents natively — the outgoing copy keeps the
        // binary, while history still stores the stripped placeholder.
        let parts = vec![binary_part("application/pdf", "report.pdf")];
        let (history, outgoing) = split_binary_message(
            parts,
            "claude-opus-4-8",
            "",
            &["report.pdf".to_string()],
            &[],
        );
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
    fn openai_adapter_keeps_image_and_audio_binaries() {
        // Images/audio serialize to valid image_url / input_audio blocks even
        // on the OpenAI-compatible family, so they must pass through untouched.
        let parts = vec![
            binary_part("image/png", "shot.png"),
            binary_part("audio/mpeg", "clip.mp3"),
        ];
        let out = degrade_unsupported_binaries(parts, "openai::kimi-k2.6", "", &[]);
        assert!(is_binary(&out[0]));
        assert!(is_binary(&out[1]));
    }

    #[test]
    fn anthropic_and_gemini_pass_document_binaries_through() {
        // Both inline arbitrary documents natively — a PDF must survive.
        for model in ["claude-opus-4-8", "gemini-2.5-pro"] {
            let parts = vec![binary_part("application/pdf", "report.pdf")];
            let out = degrade_unsupported_binaries(parts, model, "", &[]);
            assert!(is_binary(&out[0]), "expected binary preserved for {model}");
        }
    }

    #[test]
    fn unknown_model_degrades_document_binary() {
        // When the adapter can't be determined, a reference is safer than a
        // hard 400 from an unknown provider.
        let parts = vec![binary_part("application/pdf", "report.pdf")];
        let out = degrade_unsupported_binaries(parts, "::totally-unknown-model", "", &[]);
        assert!(matches!(&out[0], ContentPart::Text(_)));
    }
}
