//! Curated catalog of integration setups (MCP + paired watcher) so agents
//! don't guess npm package names and burn turns on handshake failures.
//! Entries ship outbound + inbound as a unit for a working send+receive loop.
//! `npm_package` is verified as of `verified_at`; on failure, fix the entry —
//! don't fall back to manual `create_mcp_integration` (same guessing problem).

use crate::api::integrations::{HttpPollConfig, WatcherRequest};
use serde::{Deserialize, Serialize};

/// A catalog entry; each half (`mcp`/`http_integration`/`watcher`) is optional.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    /// URL-safe id for `install_common_integration`; default integration name.
    pub slug: String,
    /// Display name for `list_common_integrations` output.
    pub name: String,
    /// Short human-readable description.
    pub description: String,
    /// Filter tags for `list_common_integrations` (e.g. `chat`, `dev`).
    pub tags: Vec<String>,
    /// ISO date the entry was last verified to handshake-OK.
    pub verified_at: String,
    /// Outbound half via a verified-working MCP server package.
    pub mcp: Option<McpCatalogPart>,
    /// Outbound half via plain HTTP when an MCP layer adds nothing;
    /// credentials may reuse the companion watcher's (one ask_user total).
    pub http_integration: Option<HttpCatalogPart>,
    /// Inbound half: watcher that polls for events and fires the agent.
    pub watcher: Option<WatcherCatalogPart>,
    /// Instruction appended to the install success note for a post-setup
    /// step the user must perform (e.g. Telegram's owner-claim message).
    #[serde(default)]
    pub post_install_note: Option<String>,
}

/// MCP-server portion; mirrors the shape `create_mcp_integration` consumes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpCatalogPart {
    /// npm package name; kept separate from `args` for verification hooks.
    pub npm_package: String,
    /// Spawn command (typically `npx`).
    pub command: String,
    /// Spawn args (typically `["-y", "<npm_package>"]`).
    pub args: Vec<String>,
    /// Required env vars; `name` becomes a credential at
    /// `mcp:<integration_id>:<name>`, `prompt` shown via redacted ask_user.
    pub env_credentials: Vec<EnvCredentialSpec>,
}

/// Watcher portion of a catalog entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherCatalogPart {
    #[serde(default)]
    pub persistent: bool,
    #[serde(default)]
    pub priority: bool,
    /// Poll command template; env vars populated per `credential_strategy`.
    pub poll_command: String,
    pub interval_seconds: u32,
    pub on_fire_message: String,
    pub timeout_seconds: u32,
    /// Human-readable description for `list_watchers` output.
    pub description: String,
    /// How credentials get into the spawn env at poll time.
    pub credential_strategy: WatcherCredentialStrategy,
    /// http_poll mode: Saturn makes the credentialed request in-process so
    /// the credential never reaches subprocess argv/environ; `poll_command`
    /// is ignored.
    #[serde(default)]
    pub http_poll: Option<HttpPollConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatcherCredentialStrategy {
    /// Reuse the companion MCP's credentials; pairs are
    /// `(watcher_env_var, mcp_env_var)` (names may differ).
    ReuseFromCompanionMcp { pairs: Vec<(String, String)> },
    /// Watcher collects its own credentials via ask_user at install time.
    Collect { specs: Vec<EnvCredentialSpec> },
}

/// Plain HTTP-integration portion; mirrors `create_http_integration` plus a
/// credential-reuse strategy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpCatalogPart {
    /// Tool name the agent will see (e.g., `telegram_send_message`).
    pub tool_name: String,
    pub tool_description: String,
    /// Request URL; may contain `{{$credential}}` (url_inline auth) and
    /// `{{placeholder}}` tool-arg substitutions.
    pub url: String,
    pub method: String,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    pub body_schema: serde_json::Value,
    /// Auth kind; catalog installs resolve `credential_lookup_name` at
    /// install time, never the credential_id FK.
    pub auth_kind: crate::api::integrations::HttpAuthKind,
    pub credential_strategy: HttpCredentialStrategy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HttpCredentialStrategy {
    /// Unauthenticated — nothing to substitute.
    None,
    /// Reuse the companion MCP's credential: `mcp:<mcp_id>:<env_var>`.
    ReuseFromCompanionMcp { mcp_env_var: String },
    /// Reuse the companion watcher's credential: `watcher:<watcher_id>:<env_var>`.
    ReuseFromCompanionWatcher { watcher_env_var: String },
    /// Independently collect via ask_user at install time.
    Collect { spec: EnvCredentialSpec },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvCredentialSpec {
    /// Env var name (e.g. `TELEGRAM_BOT_TOKEN`).
    pub name: String,
    /// Question shown to the user via ask_user.
    pub prompt: String,
    /// Optional hint surfaced in the prompt ("Find this at @BotFather").
    #[serde(default)]
    pub where_to_get: Option<String>,
}

/// The catalog. Add entries one at a time with a verified handshake —
/// bulk-adding unverified packages defeats the catalog's purpose.
pub fn catalog() -> Vec<CatalogEntry> {
    vec![telegram_entry()]
}

/// Look up an entry by slug.
pub fn find_by_slug(slug: &str) -> Option<CatalogEntry> {
    catalog().into_iter().find(|e| e.slug == slug)
}

fn telegram_entry() -> CatalogEntry {
    // Watcher (long-poll inbound) + HTTP integration (sendMessage outbound);
    // no MCP layer needed. Both halves share one TELEGRAM_BOT_TOKEN,
    // collected once via the watcher's ask_user and reused by name.
    CatalogEntry {
        slug: "telegram".into(),
        name: "Telegram".into(),
        description: "Send and receive messages via a Telegram bot. \
                      Watcher long-polls getUpdates for sub-3-second \
                      inbound latency and interrupts the receiver with persistent priority messages; \
                      HTTP integration sends messages \
                      via the bot API. Bot token is collected once and \
                      reused by both halves. No MCP layer (Telegram's \
                      bot API doesn't need one)."
            .into(),
        tags: vec!["chat".into(), "messaging".into()],
        verified_at: "2026-05-03".into(),
        mcp: None,
        watcher: Some(WatcherCatalogPart {
            persistent: true,
            priority: true,
            // http_poll mode: Saturn fetches getUpdates in-process so the bot
            // token never reaches subprocess argv/environ; poll_command is
            // unused. post_process (non-credentialed, fed via stdin) handles
            // offset/owner-claim/filtering; Saturn sends the typing ack itself.
            poll_command: String::new(),
            interval_seconds: 0,
            // on_fire_message is the whole prompt per fire; must direct it to
            // telegram_send_message, not assistant text (lands in the Saturn
            // log, not Telegram). Runtime auto-prepends
            // `[trigger:watcher:<id>]\n` — don't double-prefix. Substitutions:
            // {stdout} {timestamp} {watcher_name} {watcher_id} {overflow_path}.
            on_fire_message: concat!(
                "You received a new Telegram message (or a batch) at {timestamp}. ",
                "**Respond by calling `telegram_send_message(chat_id, text)`** — the chat_id ",
                "is in `.result[0].message.chat.id` of the JSON below (or `.message.chat.id` ",
                "for the simpler `update.message` shape). ",
                "**Do NOT reply with assistant text** — text replies land in the Saturn log, NOT ",
                "on Telegram. End your turn after the tool call with at most a one-word ack ",
                "like 'OK'; the user reads your reply on Telegram, not in Saturn. ",
                "\n\nInline payload (4KB head): {stdout} ",
                "\n\nFull payload (call `read_file` if you need it): {overflow_path}"
            )
            .into(),
            timeout_seconds: 35,
            description: "Long-polls Telegram getUpdates for inbound messages.".into(),
            credential_strategy: WatcherCredentialStrategy::Collect {
                specs: vec![EnvCredentialSpec {
                    name: "TELEGRAM_BOT_TOKEN".into(),
                    prompt: "Telegram bot token from @BotFather".into(),
                    where_to_get: Some(
                        "Open Telegram → search @BotFather → /newbot → copy the token"
                            .into(),
                    ),
                }],
            },
            http_poll: Some(HttpPollConfig {
                request: WatcherRequest {
                    url:
                        "https://api.telegram.org/bot{{$credential}}/getUpdates?offset={{cursor}}&timeout=25"
                            .into(),
                    method: "GET".into(),
                    headers: std::collections::HashMap::new(),
                    body: None,
                },
                // Non-credentialed shell (stdin-fed, no token in env/argv):
                // advances cursor over the unfiltered result, trust-on-first-use
                // claims `.telegram.allowed_chat_id`, filters to owner, emits
                // `{fire, cursor, ack}`. printf not echo (echo mangles `\n`
                // escapes); non-true `ok` exits 1 so API failures surface.
                post_process: r#"RESP=$(cat); \
ALLOWED=$(cat .telegram.allowed_chat_id 2>/dev/null || echo ""); \
OK=$(printf '%s\n' "$RESP" | jq -r '.ok // false' 2>/dev/null); \
if [ "$OK" != "true" ]; then \
  DESC=$(printf '%s\n' "$RESP" | jq -r '.description // "unknown error"' 2>/dev/null); \
  printf 'telegram api: %s (raw: %s)\n' "$DESC" "${RESP:0:300}" >&2; \
  exit 1; \
fi; \
CURSOR=""; \
COUNT=$(printf '%s\n' "$RESP" | jq '.result // [] | length'); \
if [ "$COUNT" -gt 0 ]; then \
  LAST=$(printf '%s\n' "$RESP" | jq '.result[-1].update_id'); \
  CURSOR="$((LAST + 1))"; \
fi; \
if [ -z "$ALLOWED" ]; then \
  CLAIM=$(printf '%s\n' "$RESP" | jq -r 'first(.result[]? | .message.chat.id // empty)'); \
  if [ -n "$CLAIM" ] && [ "$CLAIM" != "null" ]; then \
    printf '%s\n' "$CLAIM" > .telegram.allowed_chat_id; \
    ALLOWED="$CLAIM"; \
  fi; \
fi; \
FIRE=""; ACK="[]"; \
if [ -n "$ALLOWED" ]; then \
  MATCH=$(printf '%s\n' "$RESP" | jq -c --argjson allowed "$ALLOWED" '{result: [.result // [] | .[] | select(.message.chat.id == $allowed)]}'); \
  N=$(printf '%s\n' "$MATCH" | jq '.result | length'); \
  if [ "$N" -gt 0 ]; then \
    FIRE="$MATCH"; \
    ACK=$(jq -cn --argjson allowed "$ALLOWED" '[{chat_id: $allowed}]'); \
  fi; \
fi; \
jq -cn --arg fire "$FIRE" --arg cursor "$CURSOR" --argjson ack "$ACK" '{fire: $fire, cursor: (if $cursor == "" then null else $cursor end), ack: $ack}'"#
                    .into(),
                // One ephemeral `sendChatAction(typing)` ack per poll (not a
                // keepalive loop); needs only `chat_id`, no `message_id`.
                ack_request: Some(WatcherRequest {
                    url: "https://api.telegram.org/bot{{$credential}}/sendChatAction".into(),
                    method: "POST".into(),
                    headers: std::collections::HashMap::from([(
                        "Content-Type".to_string(),
                        "application/json".to_string(),
                    )]),
                    body: Some(r#"{"chat_id":{{chat_id}},"action":"typing"}"#.into()),
                }),
                // Seed offset=0 so the first poll drains any pending updates.
                cursor: Some("0".into()),
            }),
        }),
        http_integration: Some(HttpCatalogPart {
            tool_name: "telegram_send_message".into(),
            tool_description:
                "Send a Telegram message via the bot API. Pass `chat_id` (the **numeric** \
                 chat id from `.message.chat.id` of an inbound watcher fire — NOT the \
                 user's @username, which the API rejects for bot-initiated sends) and \
                 `text` (message body, supports Markdown). Returns the sent message envelope."
                    .into(),
            url: "https://api.telegram.org/bot{{$credential}}/sendMessage".into(),
            method: "POST".into(),
            headers: std::collections::HashMap::new(),
            body_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "chat_id": {
                        "type": ["string", "integer"],
                        "description": "Numeric chat id (e.g. 123456789 or -100123456789 for group chats), from `.message.chat.id` of an inbound watcher fire. Do NOT pass a `@username` — the Bot API rejects usernames for bot-initiated sendMessage calls; the bot must have a prior incoming message from the target to know the numeric id."
                    },
                    "text": {
                        "type": "string",
                        "description": "Message text. Supports Markdown if `parse_mode: \"MarkdownV2\"` is set."
                    },
                    "parse_mode": {
                        "type": "string",
                        "enum": ["MarkdownV2", "HTML"],
                        "description": "Optional formatting mode."
                    }
                },
                "required": ["chat_id", "text"],
                "additionalProperties": false
            }),
            auth_kind: crate::api::integrations::HttpAuthKind::UrlInline,
            credential_strategy: HttpCredentialStrategy::ReuseFromCompanionWatcher {
                watcher_env_var: "TELEGRAM_BOT_TOKEN".into(),
            },
        }),
        post_install_note: Some(
            "Once the bot token is set, tell the user to open Telegram and send any \
             message to the bot **from their own account** to claim it. The first chat \
             to message the bot becomes its sole authorized user — so they should do \
             this promptly, before anyone else messages it. Every other chat is silently \
             ignored (no reply, no read receipt)."
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_non_empty() {
        let cat = catalog();
        assert!(
            !cat.is_empty(),
            "catalog must ship at least one verified entry"
        );
    }

    #[test]
    fn slugs_are_unique() {
        let cat = catalog();
        let mut slugs: Vec<&str> = cat.iter().map(|e| e.slug.as_str()).collect();
        slugs.sort();
        let original_len = slugs.len();
        slugs.dedup();
        assert_eq!(
            slugs.len(),
            original_len,
            "slugs must be unique across the catalog"
        );
    }

    #[test]
    fn find_by_slug_works() {
        assert!(find_by_slug("telegram").is_some());
        assert!(find_by_slug("nope").is_none());
    }

    #[test]
    fn telegram_entry_uses_watcher_plus_http_no_mcp() {
        let entry = find_by_slug("telegram").unwrap();
        assert!(entry.mcp.is_none(), "telegram must NOT include an MCP half");
        assert!(
            entry.watcher.is_some(),
            "telegram must include watcher half"
        );
        assert!(
            entry.http_integration.is_some(),
            "telegram must include http_integration half for outbound sendMessage"
        );
    }

    #[test]
    fn telegram_watcher_collects_bot_token_directly() {
        let entry = find_by_slug("telegram").unwrap();
        let watcher = entry.watcher.unwrap();
        match watcher.credential_strategy {
            WatcherCredentialStrategy::Collect { specs } => {
                assert_eq!(specs.len(), 1);
                assert_eq!(specs[0].name, "TELEGRAM_BOT_TOKEN");
                assert!(specs[0].prompt.to_lowercase().contains("bot token"));
            }
            _ => panic!("telegram watcher should Collect (it owns credential collection)"),
        }
    }

    #[test]
    fn telegram_on_fire_message_directs_agent_to_outbound_tool() {
        // Regression guard: on_fire_message must name the outbound tool and
        // forbid assistant-text replies (which land in Saturn, not
        // Telegram) — the default reply path without these instructions.
        let entry = find_by_slug("telegram").unwrap();
        let template = entry.watcher.unwrap().on_fire_message;
        for phrase in [
            "telegram_send_message", // names the right outbound tool
            "Do NOT",                // forbids Saturn-text reply path
            "Saturn log",            // explains the leak surface
            "End your turn",         // bounds post-tool narration
            "{stdout}",              // payload still surfaced
        ] {
            assert!(
                template.contains(phrase),
                "telegram on_fire_message must contain {:?}; got: {}",
                phrase,
                template
            );
        }
    }

    #[test]
    fn telegram_http_integration_reuses_watcher_credential_via_url_inline() {
        let entry = find_by_slug("telegram").unwrap();
        let http = entry.http_integration.unwrap();
        assert_eq!(http.tool_name, "telegram_send_message");
        assert!(
            http.url.contains("{{$credential}}"),
            "telegram URL must contain the credential placeholder; got {}",
            http.url
        );
        assert!(matches!(
            http.auth_kind,
            crate::api::integrations::HttpAuthKind::UrlInline
        ));
        match http.credential_strategy {
            HttpCredentialStrategy::ReuseFromCompanionWatcher { watcher_env_var } => {
                assert_eq!(watcher_env_var, "TELEGRAM_BOT_TOKEN");
            }
            _ => panic!("telegram http_integration should reuse from companion watcher"),
        }
    }

    #[test]
    fn telegram_watcher_uses_continuous_mode_for_chat_latency() {
        let entry = find_by_slug("telegram").unwrap();
        let watcher = entry.watcher.unwrap();
        assert_eq!(
            watcher.interval_seconds, 0,
            "chat-style watchers must be continuous mode for sub-3s latency"
        );
        assert!(
            watcher.timeout_seconds >= 30,
            "long-poll watchers must allow timeout > the API's poll window"
        );
    }

    /// Every catalog watcher script (legacy `poll_command` or
    /// `http_poll.post_process`) must parse as valid bash (`bash -n`).
    /// Skips if `bash` isn't on PATH.
    #[test]
    fn all_catalog_watcher_scripts_parse_as_valid_bash() {
        use std::process::Command;
        if Command::new("bash").arg("--version").output().is_err() {
            eprintln!("skipping: bash not available on PATH");
            return;
        }
        for entry in catalog() {
            let Some(watcher) = entry.watcher else {
                continue;
            };
            let mut scripts: Vec<(&str, &str)> = Vec::new();
            if !watcher.poll_command.is_empty() {
                scripts.push(("poll_command", &watcher.poll_command));
            }
            if let Some(hp) = &watcher.http_poll {
                scripts.push(("http_poll.post_process", &hp.post_process));
            }
            for (label, script) in scripts {
                let out = Command::new("bash")
                    .arg("-n")
                    .arg("-c")
                    .arg(script)
                    .output()
                    .expect("bash -n must spawn");
                assert!(
                    out.status.success(),
                    "catalog {} for '{}' failed bash -n syntax check:\nstderr: {}\nscript:\n{}",
                    label,
                    entry.slug,
                    String::from_utf8_lossy(&out.stderr),
                    script,
                );
            }
        }
    }

    #[test]
    fn telegram_post_process_surfaces_api_failures_as_errors() {
        // Regression guard: Telegram `{"ok":false,...}` responses (401/409/
        // etc.) must surface as exit 1 with the error captured, not get
        // masked as "no new messages" (a silent-stall bug where errors went
        // undetected for hours).
        let entry = find_by_slug("telegram").unwrap();
        let cmd = entry.watcher.unwrap().http_poll.unwrap().post_process;
        for phrase in [
            ".ok // false",                      // canary check on Telegram envelope
            ".description // \"unknown error\"", // human-readable failure surface
            "exit 1",                            // routes to error path
        ] {
            assert!(
                cmd.contains(phrase),
                "telegram post_process must contain {:?} so API failures surface \
                 as errors instead of silent no-fire; got:\n{}",
                phrase,
                cmd
            );
        }
        // post_process reads stdin only, no curl — a revert to in-shell curl
        // would reopen the token-in-argv leak this mode closes.
        assert!(
            cmd.contains("RESP=$(cat)") && !cmd.contains("curl"),
            "telegram post_process should read the response from stdin and contain no curl \
             (the credentialed fetch must stay in-process); got:\n{}",
            cmd
        );
    }

    #[test]
    fn telegram_post_process_emits_response_via_printf_not_echo() {
        // Regression guard: `echo` re-interprets `\n` JSON escapes in
        // multi-line message bodies into literal newlines, breaking jq and
        // silently swallowing the fire. `printf '%s\n'` emits literally.
        let entry = find_by_slug("telegram").unwrap();
        let cmd = entry.watcher.unwrap().http_poll.unwrap().post_process;

        // Affirmative: the response is piped into jq via `printf '%s\n'`.
        assert!(
            cmd.contains("printf '%s\\n' \"$RESP\""),
            "telegram post_process must pipe $RESP into jq via `printf '%%s\\n'` \
             (not `echo`) — `echo` re-interprets `\\n` JSON escapes inside Telegram \
             message bodies and breaks jq parsing; got:\n{}",
            cmd
        );

        // Negative: no `echo "$RESP"` (would resurrect the bug); `echo ""`
        // for the ALLOWED fallback is safe (no escapes in an empty string).
        assert!(
            !cmd.contains(r#"echo "$RESP""#),
            "telegram post_process must not contain `echo \"$RESP\"` — `echo` of \
             user-controlled JSON re-interprets `\\n` escapes and breaks jq parsing \
             for multi-line messages; use `printf '%%s\\n' \"$VAR\"`. got:\n{}",
            cmd
        );
    }

    #[test]
    fn telegram_uses_http_poll_with_token_out_of_shell() {
        // Locks the leak fix: the token reaches only in-process requests
        // (request/ack_request URLs), never the post_process shell — so it
        // can't land in subprocess argv/environ.
        let watcher = find_by_slug("telegram").unwrap().watcher.unwrap();
        let hp = watcher
            .http_poll
            .expect("telegram watcher must run in http_poll mode");

        assert!(
            watcher.poll_command.is_empty(),
            "http_poll watcher must not carry a legacy poll_command; got:\n{}",
            watcher.poll_command
        );

        // The credentialed request is in-process and carries the token url-inline.
        assert!(
            hp.request.url.contains("{{$credential}}")
                && hp.request.url.contains("{{cursor}}")
                && hp.request.url.contains("getUpdates"),
            "telegram http_poll request must template the credential + cursor into a \
             getUpdates URL; got: {}",
            hp.request.url
        );
        let ack = hp
            .ack_request
            .expect("telegram must ack via sendChatAction");
        assert!(
            ack.url.contains("{{$credential}}") && ack.url.contains("sendChatAction"),
            "telegram ack_request must template the credential into a sendChatAction \
             URL; got: {}",
            ack.url
        );

        // The shell must reference neither the credential nor the Telegram API
        // — it only shapes the response Saturn already fetched.
        for needle in ["{{$credential}}", "TELEGRAM_BOT_TOKEN", "api.telegram.org"] {
            assert!(
                !hp.post_process.contains(needle),
                "telegram post_process must not reference {:?} — it runs with no token \
                 and makes no API calls (the leak fix); got:\n{}",
                needle,
                hp.post_process
            );
        }
    }

    #[test]
    fn telegram_acks_owner_messages_with_typing_indicator() {
        // `ack_request` (Saturn issues it in-process) is the credentialed
        // typing call; `post_process` decides WHETHER to ack — owner-only,
        // since even a chat action reveals the bot exists.
        let watcher = find_by_slug("telegram").unwrap().watcher.unwrap();
        let hp = watcher
            .http_poll
            .expect("telegram must run in http_poll mode");

        // sendChatAction ack is keyed by chat_id alone (per-chat, not per-message).
        let ack = hp.ack_request.expect("telegram must define an ack_request");
        assert!(
            ack.url.contains("sendChatAction"),
            "ack_request must target sendChatAction; got: {}",
            ack.url
        );
        let body = ack.body.expect("ack_request must carry a typing body");
        for phrase in [r#""action":"typing""#, "{{chat_id}}"] {
            assert!(
                body.contains(phrase),
                "ack_request body must contain {:?} for the typing indicator; got: {}",
                phrase,
                body
            );
        }
        // No 👀/setMessageReaction or message_id — a chat action is per-chat only.
        for stale in [
            r#""type":"emoji""#,
            "👀",
            "setMessageReaction",
            "{{message_id}}",
        ] {
            assert!(
                !body.contains(stale) && !ack.url.contains(stale),
                "ack must not carry the old reaction shape {:?}; got url {} body {}",
                stale,
                ack.url,
                body
            );
        }

        // post_process selects ack ids owner-only — never an unscoped match.
        assert!(
            hp.post_process
                .contains("select(.message.chat.id == $allowed)"),
            "post_process must select ids for the owner only; got:\n{}",
            hp.post_process
        );
        assert!(
            !hp.post_process.contains("select(.message.chat.id != null)"),
            "post_process must not match all chats (`!= null`) — that acks unauthorized \
             senders; got:\n{}",
            hp.post_process
        );
    }

    #[test]
    fn telegram_post_process_gates_inbound_to_single_owner() {
        // Regression guard: the watcher must relay only the trust-on-first-use
        // claimed owner chat, not any inbound sender. `--argjson allowed`
        // passes the id as a JSON number so negative group chat ids compare
        // correctly (a string compare never matches the numeric `.chat.id`).
        let hp = find_by_slug("telegram")
            .unwrap()
            .watcher
            .unwrap()
            .http_poll
            .expect("telegram must run in http_poll mode");
        let cmd = hp.post_process;
        for phrase in [
            ".telegram.allowed_chat_id",
            "first(.result[]? | .message.chat.id // empty)",
            "select(.message.chat.id == $allowed)",
            "--argjson allowed",
        ] {
            assert!(
                cmd.contains(phrase),
                "telegram post_process must contain {:?} so inbound is gated to the \
                 single authorized chat; got:\n{}",
                phrase,
                cmd
            );
        }

        // Cursor MUST advance over the unfiltered result BEFORE the owner
        // filter runs, or strangers' updates never get consumed and re-poll
        // forever, wedging the cursor.
        let cursor_advance = cmd
            .find("CURSOR=\"$((LAST + 1))\"")
            .expect("post_process must advance the cursor");
        let fire_filter = cmd
            .find("MATCH=$(printf")
            .expect("post_process must build the owner-filtered fire payload");
        assert!(
            cursor_advance < fire_filter,
            "cursor advance must run before (and independent of) the owner filter so \
             dropped strangers are consumed exactly once; got:\n{}",
            cmd
        );
    }

    #[test]
    fn telegram_entry_carries_post_install_claim_note() {
        // Trust-on-first-use gate: post_install_note must tell the user to
        // claim the bot promptly before a stranger can.
        let entry = find_by_slug("telegram").unwrap();
        let note = entry
            .post_install_note
            .expect("telegram entry must carry a post-install claim instruction");
        let lower = note.to_lowercase();
        assert!(
            lower.contains("claim") && lower.contains("first"),
            "post_install_note must tell the user the first chat to message the bot \
             claims it; got: {}",
            note
        );
    }

    #[test]
    fn watcher_reuse_strategy_validates_against_companion_mcp() {
        // ReuseFromCompanionMcp pairs must name only env vars the companion
        // MCP actually declares, or install fails referencing a nonexistent credential.
        for entry in catalog() {
            let Some(watcher) = entry.watcher.as_ref() else {
                continue;
            };
            let WatcherCredentialStrategy::ReuseFromCompanionMcp { pairs } =
                &watcher.credential_strategy
            else {
                continue;
            };
            let mcp = entry
                .mcp
                .as_ref()
                .expect("ReuseFromCompanionMcp requires the entry to also have an MCP half");
            let declared: Vec<&str> = mcp
                .env_credentials
                .iter()
                .map(|c| c.name.as_str())
                .collect();
            for (_watcher_var, mcp_var) in pairs {
                assert!(
                    declared.contains(&mcp_var.as_str()),
                    "catalog entry '{}': watcher reuses '{}' but companion MCP doesn't \
                     declare it (declares: {:?})",
                    entry.slug,
                    mcp_var,
                    declared
                );
            }
        }
    }

    #[test]
    fn http_reuse_strategy_validates_against_companion_halves() {
        // ReuseFromCompanionWatcher/Mcp env vars must be declared by the
        // companion's Collect specs (or its own reuse pairs) — catches
        // mistyped env var names at the data level.
        for entry in catalog() {
            let Some(http) = entry.http_integration.as_ref() else {
                continue;
            };
            match &http.credential_strategy {
                HttpCredentialStrategy::ReuseFromCompanionMcp { mcp_env_var } => {
                    let mcp = entry
                        .mcp
                        .as_ref()
                        .expect("ReuseFromCompanionMcp on http requires entry.mcp to be Some");
                    let declared: Vec<&str> = mcp
                        .env_credentials
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect();
                    assert!(
                        declared.contains(&mcp_env_var.as_str()),
                        "catalog entry '{}': http reuses '{}' from MCP but MCP doesn't \
                         declare it (declares: {:?})",
                        entry.slug,
                        mcp_env_var,
                        declared
                    );
                }
                HttpCredentialStrategy::ReuseFromCompanionWatcher { watcher_env_var } => {
                    let watcher = entry.watcher.as_ref().expect(
                        "ReuseFromCompanionWatcher on http requires entry.watcher to be Some",
                    );
                    // Collect declares env vars directly; ReuseFromCompanionMcp via pairs.
                    let declared: Vec<&str> = match &watcher.credential_strategy {
                        WatcherCredentialStrategy::Collect { specs } => {
                            specs.iter().map(|s| s.name.as_str()).collect()
                        }
                        WatcherCredentialStrategy::ReuseFromCompanionMcp { pairs } => {
                            pairs.iter().map(|(w, _)| w.as_str()).collect()
                        }
                    };
                    assert!(
                        declared.contains(&watcher_env_var.as_str()),
                        "catalog entry '{}': http reuses '{}' from watcher but watcher \
                         doesn't declare it (declares: {:?})",
                        entry.slug,
                        watcher_env_var,
                        declared
                    );
                }
                HttpCredentialStrategy::None | HttpCredentialStrategy::Collect { .. } => {}
            }
        }
    }

    #[test]
    fn http_url_inline_entries_have_credential_placeholder() {
        // UrlInline auth_kind requires {{$credential}} in the URL, or
        // http_integration bails at request time.
        for entry in catalog() {
            let Some(http) = entry.http_integration.as_ref() else {
                continue;
            };
            if matches!(
                http.auth_kind,
                crate::api::integrations::HttpAuthKind::UrlInline
            ) {
                assert!(
                    http.url.contains("{{$credential}}"),
                    "catalog entry '{}': http auth_kind=UrlInline but URL has no placeholder \
                     (url={})",
                    entry.slug,
                    http.url
                );
            }
        }
    }

    /// Outcome of running telegram `post_process` end-to-end in a throwaway
    /// workspace: stdout (fire payload), claimed-owner file, cursor, exit.
    #[cfg(unix)]
    struct TelegramPollOutcome {
        /// The `fire` field post_process emitted (owner-filtered payload, or
        /// empty when nothing fires).
        fire: String,
        /// The `cursor` field — the advanced offset, or None when unchanged.
        cursor: Option<String>,
        /// The `ack` array — chat ids Saturn would send a typing… indicator to
        /// (owner-only; empty when nothing to ack).
        ack: serde_json::Value,
        /// Trust-on-first-use owner claim, read back from the workspace file.
        allowed: Option<String>,
        exit_ok: bool,
    }

    /// Drives the real catalog telegram `post_process` against a fixture
    /// `getUpdates` response fed on stdin (as http_poll does), in a
    /// throwaway workspace. Returns `None` if `bash`/`jq` are unavailable.
    /// Covers the security gate (claim + owner-filter + cursor advance + ack
    /// selection) with no credential env and no network.
    #[cfg(unix)]
    fn run_telegram_post_process(
        getupdates_json: &str,
        preexisting_allowed: Option<&str>,
    ) -> Option<TelegramPollOutcome> {
        for bin in ["bash", "jq"] {
            if std::process::Command::new(bin)
                .arg("--version")
                .output()
                .is_err()
            {
                eprintln!("skipping: {} not available on PATH", bin);
                return None;
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        if let Some(a) = preexisting_allowed {
            std::fs::write(ws.join(".telegram.allowed_chat_id"), format!("{}\n", a)).unwrap();
        }
        let pp = find_by_slug("telegram")
            .unwrap()
            .watcher
            .unwrap()
            .http_poll
            .unwrap()
            .post_process;
        let mut child = std::process::Command::new("bash")
            .arg("-c")
            .arg(&pp)
            .current_dir(ws)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn post_process");
        {
            use std::io::Write;
            // Drop stdin after writing so `$(cat)` sees EOF; fixture is much
            // smaller than the pipe buffer, so this can't deadlock.
            child
                .stdin
                .take()
                .unwrap()
                .write_all(getupdates_json.as_bytes())
                .unwrap();
        }
        let out = child.wait_with_output().expect("wait post_process");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed: serde_json::Value =
            serde_json::from_str(stdout.trim()).unwrap_or(serde_json::Value::Null);
        Some(TelegramPollOutcome {
            fire: parsed
                .get("fire")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            cursor: parsed
                .get("cursor")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            ack: parsed.get("ack").cloned().unwrap_or(serde_json::json!([])),
            allowed: std::fs::read_to_string(ws.join(".telegram.allowed_chat_id"))
                .ok()
                .map(|s| s.trim().to_string()),
            exit_ok: out.status.success(),
        })
    }

    /// End-to-end coverage of the owner gate through the real
    /// `post_process`: claim, owner-filter, stranger-drop, negative-id
    /// compare, unpaired no-claim exit, and cursor-advance, all exercised
    /// behaviorally (not just string-presence assertions).
    #[cfg(unix)]
    #[test]
    fn telegram_post_process_owner_gate_behavioral() {
        // Case 1 — unpaired: first message (owner 12345) claims ownership; a
        // stranger (999) in the same batch is dropped from fire, but cursor advances.
        let Some(o) = run_telegram_post_process(
            r#"{"ok":true,"result":[{"update_id":100,"message":{"message_id":1,"chat":{"id":12345},"text":"hi owner"}},{"update_id":101,"message":{"message_id":2,"chat":{"id":999},"text":"hi stranger"}}]}"#,
            None,
        ) else {
            return; // bash/jq unavailable — skip
        };
        assert_eq!(
            o.allowed.as_deref(),
            Some("12345"),
            "first message must claim ownership"
        );
        assert!(
            o.fire.contains("12345"),
            "owner message must fire; fire: {}",
            o.fire
        );
        assert!(
            !o.fire.contains("999"),
            "stranger in the claiming batch must NOT be relayed; fire: {}",
            o.fire
        );
        assert_eq!(
            o.cursor.as_deref(),
            Some("102"),
            "cursor must advance past ALL updates"
        );
        // Ack uses the same gate as fire: owner gets the typing ping, stranger
        // must not — even a chat action confirms the bot exists.
        let ack = o.ack.to_string();
        assert!(
            ack.contains(r#""chat_id":12345"#),
            "owner chat must be in the ack list; ack: {}",
            ack
        );
        assert!(
            !ack.contains(r#""chat_id":999"#),
            "stranger must NOT be in the ack list; ack: {}",
            ack
        );
        assert!(
            !ack.contains("message_id"),
            "ack must be a per-chat typing action, not a per-message reaction; ack: {}",
            ack
        );

        // Case 2 — already paired to 12345; a stranger-only batch fires nothing
        // and acks nothing, but the cursor still advances (consumed once).
        let o2 = run_telegram_post_process(
            r#"{"ok":true,"result":[{"update_id":200,"message":{"message_id":3,"chat":{"id":999},"text":"intruder"}}]}"#,
            Some("12345"),
        )
        .unwrap();
        assert!(
            o2.fire.is_empty(),
            "stranger must be silently dropped; fire: {:?}",
            o2.fire
        );
        assert_eq!(
            o2.allowed.as_deref(),
            Some("12345"),
            "owner must be unchanged"
        );
        assert_eq!(
            o2.cursor.as_deref(),
            Some("201"),
            "cursor must advance past the dropped stranger"
        );
        assert_eq!(
            o2.ack.as_array().map(|a| a.len()),
            Some(0),
            "a stranger-only batch must produce NO ack; ack: {}",
            o2.ack
        );

        // Case 3 — negative group chat id: numeric compare via --argjson must
        // match (a string compare would never equal the JSON number).
        let o3 = run_telegram_post_process(
            r#"{"ok":true,"result":[{"update_id":300,"message":{"message_id":4,"chat":{"id":-100200300},"text":"group msg"}}]}"#,
            Some("-100200300"),
        )
        .unwrap();
        assert!(
            o3.fire.contains("-100200300"),
            "negative group-id owner must fire (numeric compare); fire: {}",
            o3.fire
        );

        // Case 4 — unpaired, non-message batch (channel_post): claims/fires
        // nothing, exits 0, but cursor still advances.
        let o4 = run_telegram_post_process(
            r#"{"ok":true,"result":[{"update_id":400,"channel_post":{"message_id":5,"chat":{"id":42}}}]}"#,
            None,
        )
        .unwrap();
        assert!(
            o4.allowed.is_none(),
            "non-message update must NOT claim ownership"
        );
        assert!(
            o4.fire.is_empty(),
            "nothing to relay while unpaired; fire: {:?}",
            o4.fire
        );
        assert_eq!(
            o4.cursor.as_deref(),
            Some("401"),
            "cursor must advance even with no claim"
        );
        assert!(o4.exit_ok, "unpaired no-claim path must exit 0");
    }
}
