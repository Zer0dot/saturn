//! Curated catalog of common MCP-integration setups, including their
//! paired watcher (where applicable). Solves the failure mode where
//! agents guess npm package names that don't exist (`@modelcontextprotocol/server-telegram`
//! etc.) and burn turns hitting handshake-failure on the wrong package.
//!
//! ## Why entries pair MCP + watcher
//!
//! Most chat-style services (Telegram, Slack-without-MCP, Discord) are
//! genuinely two halves: MCP for outbound (sending messages) and watcher
//! for inbound (long-polling for new messages). Setting up only the MCP
//! leaves a half-feature; setting up only the watcher means the agent
//! can't reply. The catalog ships both as a unit so
//! `install_common_integration("telegram")` produces a working
//! send+receive loop.
//!
//! ## Storage shape (v1)
//!
//! Hardcoded `Vec<CatalogEntry>` returned by [`catalog`]. v2 may extend
//! this with operator-supplied entries via `[mcp_catalog]` in saturn.toml,
//! but v1 keeps it in-process so deployments don't need extra config.
//!
//! ## Maintenance concern
//!
//! npm packages get renamed/abandoned. Each entry's `mcp.npm_package`
//! is the verified-working name as of the entry's `verified_at` date;
//! when an agent reports a handshake-failure on a catalog entry, the
//! response is to bump the package name in the catalog, not to fall
//! back to manual `create_mcp_integration` (which has the same guessing
//! problem).
//!
//! Future hardening idea: a `cargo test` that smoke-tests each entry's
//! `npm view <package>` returns 200, gated behind
//! `MCP_CATALOG_LIVE_TEST=1` so CI default skips network.

use crate::api::integrations::{HttpPollConfig, WatcherRequest};
use serde::{Deserialize, Serialize};

/// A single catalog entry. Either or both of `mcp` and `watcher` may be
/// present; absent fields mean the integration doesn't have that half.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    /// URL-safe identifier the agent passes to `install_common_integration`.
    /// Lowercase, no spaces. Becomes the default integration name(s) when
    /// installed.
    pub slug: String,
    /// Display name for `list_common_integrations` output.
    pub name: String,
    /// Short human-readable description ("Send and receive messages with
    /// a Telegram bot").
    pub description: String,
    /// Filter tags (`chat`, `dev`, `productivity`). Used by the
    /// `list_common_integrations` tool's optional tag filter.
    pub tags: Vec<String>,
    /// Free-form ISO date string ("2026-05-03") naming when the entry's
    /// package was last verified to handshake-OK. Surfaced in
    /// `list_common_integrations` so agents can flag stale entries.
    pub verified_at: String,
    /// Outbound half via MCP: register an MCP server and expose its
    /// tools to the agent. Use when the service has a verified-working
    /// MCP package (added per-service after handshake-OK validation).
    pub mcp: Option<McpCatalogPart>,
    /// Outbound half via plain HTTP integration. Used when the service
    /// authenticates simply enough that an MCP layer adds nothing
    /// (Telegram bot API authenticates via URL path; the auth boundary
    /// doesn't need an MCP intermediary). The HTTP integration's
    /// credentials can `ReuseFromCompanionWatcher` so the inbound and
    /// outbound halves share a single ask_user.
    pub http_integration: Option<HttpCatalogPart>,
    /// Inbound half: a watcher that polls for events and fires the agent
    /// on signal. Absent for services where push-via-MCP-notifications
    /// covers it.
    pub watcher: Option<WatcherCatalogPart>,
    /// Optional instruction appended to the `install_common_integration`
    /// success note, relayed by the agent to the user. Use for a post-setup
    /// step the user must perform that the install can't do automatically —
    /// e.g. Telegram's "message the bot to claim it as the authorized user."
    #[serde(default)]
    pub post_install_note: Option<String>,
}

/// MCP-server portion of a catalog entry. Mirrors the shape
/// `create_mcp_integration` consumes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpCatalogPart {
    /// npm package name (e.g. `@modelcontextprotocol/server-telegram`).
    /// Stored separately from `args` so future verification hooks can
    /// run `npm view <package>` without parsing the args list.
    pub npm_package: String,
    /// Spawn command (typically `npx`).
    pub command: String,
    /// Spawn args (typically `["-y", "<npm_package>"]`).
    pub args: Vec<String>,
    /// Env vars the MCP server requires. The `name` becomes a
    /// credential record at `mcp:<integration_id>:<name>`; the `prompt`
    /// is shown to the user via redacted ask_user.
    pub env_credentials: Vec<EnvCredentialSpec>,
}

/// Watcher portion of a catalog entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherCatalogPart {
    /// `poll_command` template. Reference env vars by name (e.g.
    /// `$BOT_TOKEN`); they're populated at poll time per
    /// `credential_strategy`.
    pub poll_command: String,
    pub interval_seconds: u32,
    pub on_fire_message: String,
    pub timeout_seconds: u32,
    /// Human-readable description for `list_watchers` output.
    pub description: String,
    /// How the watcher's credentials get into the spawn env at poll
    /// time. See enum docs.
    pub credential_strategy: WatcherCredentialStrategy,
    /// When set, the installed watcher runs in http_poll mode: Saturn performs
    /// the credentialed request in-process and the credential never reaches a
    /// subprocess argv/environ. `poll_command` is then ignored. See
    /// [`crate::api::integrations::HttpPollConfig`].
    #[serde(default)]
    pub http_poll: Option<HttpPollConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatcherCredentialStrategy {
    /// Reuse credentials from the catalog entry's *companion* MCP
    /// (must be present in the same `CatalogEntry`). Each pair is
    /// `(watcher_env_var, mcp_env_var)` — the names can differ since
    /// the watcher's `poll_command` may use a shorter env var name
    /// than the MCP's canonical one.
    ReuseFromCompanionMcp { pairs: Vec<(String, String)> },
    /// Watcher independently collects its own credentials via ask_user
    /// at install time.
    Collect { specs: Vec<EnvCredentialSpec> },
}

/// Plain HTTP-integration portion of a catalog entry. Mirrors the
/// shape `create_http_integration` consumes, plus a credential-strategy
/// enum for sibling-credential reuse.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpCatalogPart {
    /// Tool name the agent will see (e.g., `telegram_send_message`).
    pub tool_name: String,
    pub tool_description: String,
    /// Request URL. May contain `{{$credential}}` (substituted with the
    /// resolved credential at request time when auth_kind = url_inline)
    /// and `{{placeholder}}` for tool-arg substitution.
    pub url: String,
    pub method: String,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    pub body_schema: serde_json::Value,
    /// Auth kind — typically `Bearer` or `UrlInline`. Catalog-installed
    /// integrations always have credential_lookup_name resolved at
    /// install time, never the credential_id FK.
    pub auth_kind: crate::api::integrations::HttpAuthKind,
    pub credential_strategy: HttpCredentialStrategy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HttpCredentialStrategy {
    /// Unauthenticated — nothing to substitute.
    None,
    /// Reuse the credential collected by the catalog entry's companion
    /// MCP. Resolved at install time to `mcp:<mcp_id>:<env_var>`.
    ReuseFromCompanionMcp { mcp_env_var: String },
    /// Reuse the credential collected by the catalog entry's companion
    /// watcher. Resolved at install time to `watcher:<watcher_id>:<env_var>`.
    /// Used for services like Telegram where the watcher is the
    /// credential-collecting half.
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

/// The catalog. Hardcoded v1; operator extension via saturn.toml is v2.
///
/// Initial set is deliberately small — Telegram is the verified entry
/// (we tested the loop end-to-end). New entries should be added one at a
/// time with a verified handshake; bulk-adding unverified packages
/// reintroduces the failure mode the catalog exists to prevent.
pub fn catalog() -> Vec<CatalogEntry> {
    vec![telegram_entry()]
}

/// Look up an entry by slug. None if not found.
pub fn find_by_slug(slug: &str) -> Option<CatalogEntry> {
    catalog().into_iter().find(|e| e.slug == slug)
}

fn telegram_entry() -> CatalogEntry {
    // Telegram is implemented as watcher (long-poll inbound) + plain HTTP
    // integration (sendMessage outbound). No MCP layer. Telegram's bot API
    // is direct enough that an MCP server would be gratuitous indirection —
    // same call as Hermes / OpenClaw, who both implement Telegram natively
    // rather than via MCP. Both halves share one TELEGRAM_BOT_TOKEN
    // credential, collected exactly
    // once via the watcher's ask_user; the HTTP integration reuses by
    // name (`watcher:<watcher_id>:TELEGRAM_BOT_TOKEN`) at request time.
    CatalogEntry {
        slug: "telegram".into(),
        name: "Telegram".into(),
        description: "Send and receive messages via a Telegram bot. \
                      Watcher long-polls getUpdates for sub-3-second \
                      inbound latency; HTTP integration sends messages \
                      via the bot API. Bot token is collected once and \
                      reused by both halves. No MCP layer (Telegram's \
                      bot API doesn't need one)."
            .into(),
        tags: vec!["chat".into(), "messaging".into()],
        verified_at: "2026-05-03".into(),
        mcp: None,
        watcher: Some(WatcherCatalogPart {
            // http_poll mode (see the `http_poll` field below): Saturn fetches
            // getUpdates in-process so the bot token never lands in a
            // subprocess argv (`ps`/`/proc/cmdline`) or environ. `poll_command`
            // is unused in this mode. The offset/owner-claim/filter logic lives
            // in `http_poll.post_process` — a non-credentialed shell fed the
            // response on stdin — and Saturn issues the typing-indicator ack itself.
            poll_command: String::new(),
            interval_seconds: 0,
            // The on_fire_message IS the entire prompt the agent sees on
            // each fire — same convention as create_schedule's `message`.
            // Without explicit instructions, the agent's default behavior
            // is to reply via assistant text, which lands in the Saturn log
            // rather than back on Telegram. Be loud about the right path:
            // call `telegram_send_message`, do NOT narrate.
            // The runtime auto-prepends `[trigger:watcher:<id>]\n`
            // — don't double-prefix here. Template substitutions:
            //   {stdout}        → inline-truncated payload (4KB)
            //   {timestamp}     → ISO 8601 UTC of fire
            //   {watcher_name}  → watcher.title
            //   {watcher_id}    → integration.id
            //   {overflow_path} → absolute path to full payload file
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
                // Non-credentialed shell: the getUpdates response arrives on
                // stdin, no token in its env or argv. Advances the offset over
                // the UNFILTERED result (strangers consumed once), trust-on-
                // first-use owner-claim into `.telegram.allowed_chat_id`,
                // filters to the owner chat, and emits `{fire, cursor, ack}` for
                // Saturn. `printf '%s\n'` (not `echo`) everywhere so JSON `\n`
                // escapes in message bodies survive jq; `ok != true` exits
                // non-zero so a revoked token surfaces in last_errors instead of
                // going silently dark. Saturn issues the `sendChatAction(typing)`
                // ack itself (credentialed) from the emitted `ack` chat ids.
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
                // A single `sendChatAction(typing)` ack at poll time: Telegram
                // shows "typing…" for ~5s, so a quiet gap before the agent's
                // reply lands is by design, not a fault — this is one ephemeral
                // ping, not a keepalive loop. Needs only `chat_id` (no message_id).
                ack_request: Some(WatcherRequest {
                    url: "https://api.telegram.org/bot{{$credential}}/sendChatAction".into(),
                    method: "POST".into(),
                    headers: std::collections::HashMap::from([(
                        "Content-Type".to_string(),
                        "application/json".to_string(),
                    )]),
                    body: Some(r#"{"chat_id":{{chat_id}},"action":"typing"}"#.into()),
                }),
                // Seed offset=0 so the first poll drains any pending updates,
                // matching the legacy `.telegram.offset || echo 0` behavior.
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
        // Telegram is implemented as watcher (inbound long-poll) + HTTP
        // integration (outbound sendMessage). MCP would be gratuitous
        // indirection — same architectural call as Hermes / OpenClaw,
        // who both go native rather than via MCP for Telegram.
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
        // Regression guard: the on_fire_message IS the entire prompt the
        // agent sees on each fire (same convention as create_schedule's
        // `message`). Without explicit instructions naming the outbound
        // tool + forbidding in-Saturn narration, the agent's default reply
        // path is assistant text, which lands in Saturn rather than back on
        // Telegram. Observed regression 2026-05-03: first fire's reply
        // landed in Saturn chat instead of Telegram. Lock the corrected
        // template's load-bearing phrases.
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

    /// Defense-in-depth: every catalog watcher shell script must parse as
    /// valid bash. Covers both the legacy `poll_command` (shell mode) and the
    /// `http_poll.post_process` (http_poll mode) — catches a future entry that
    /// ships bash-invalid syntax (stray `${VAR:N:M}` typos, unbalanced quotes
    /// inside `r#"..."#`, missing `fi` / `done`). Behavioral: shells out to
    /// `bash -n` (no-execute syntax check). Requires `bash` on PATH (always
    /// true in CI + Saturn Docker; the runtime needs it after the bash-not-sh
    /// switch). Skips on hosts without bash so it isn't fragile on minimal
    /// containers.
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
        // Regression guard for the silent-stall failure mode observed
        // 2026-05-04: a previously-working telegram watcher stopped
        // firing for hours with `last_poll_outcome="no_fire"` and
        // `consecutive_errors=0`, even though the bot was receiving
        // messages. Root cause: Telegram was returning
        // `{"ok":false,...}` (likely 401/409) and the original poll
        // script's `.result // []` fallback masked it as "no new
        // messages" — exit 0, empty stdout, no fire, no error counter
        // increment, no auto-disable, no signal in `last_poll_output`.
        //
        // Each of the phrases below corresponds to one failure mode the
        // script must surface as exit 1 so the watcher's error path
        // captures the response in `last_errors` / `last_poll_output`:
        //   - `2>&1` after curl: capture curl's connection errors into
        //     RESP instead of dropping them on the no-fire path's
        //     discarded stderr.
        //   - `exit 1` on `||` after curl: surface non-zero curl exit
        //     (network / DNS / TLS failures).
        //   - `.ok // false`: detect Telegram's `ok:false` envelope so
        //     auth (401), conflict (409), and rate-limit (429) responses
        //     stop looking like "no updates."
        //   - `.description // "unknown error"`: include Telegram's
        //     human-readable error in the diag so agents reading
        //     `list_watchers` can self-diagnose without container logs.
        //   - `exit 1` inside the `ok != true` branch: route API errors
        //     into the watcher's error counter and `consecutive_errors`
        //     auto-disable instead of silent no-fire.
        let entry = find_by_slug("telegram").unwrap();
        let cmd = entry.watcher.unwrap().http_poll.unwrap().post_process;
        for phrase in [
            ".ok // false",                      // canary check on Telegram envelope
            ".description // \"unknown error\"", // human-readable failure surface
            "exit 1",                            // route into error path (counter / auto-disable)
        ] {
            assert!(
                cmd.contains(phrase),
                "telegram post_process must contain {:?} so API failures surface \
                 as errors instead of silent no-fire; got:\n{}",
                phrase,
                cmd
            );
        }
        // The credentialed fetch is in-process now; post_process reads the
        // response from stdin (`$(cat)`) and contains no `curl`. Asserting that
        // shape catches a future revert to an in-shell credentialed curl (which
        // is exactly the token-in-argv leak this mode exists to close).
        assert!(
            cmd.contains("RESP=$(cat)") && !cmd.contains("curl"),
            "telegram post_process should read the response from stdin and contain no curl \
             (the credentialed fetch must stay in-process); got:\n{}",
            cmd
        );
    }

    #[test]
    fn telegram_post_process_emits_response_via_printf_not_echo() {
        // Regression guard for the silent-stall bug (2026-05-04): the response
        // body contains `\n` JSON escapes (`"text":"line1\nline2"`); `echo`
        // (bash's, and dash's via `/bin/sh`) re-interprets those into literal
        // newlines, so the bytes stop being valid JSON, jq exits non-zero, and
        // the surrounding `$(...)` swallows it → silent no-fire for any
        // multi-line message. `printf '%s\n'` emits its argument literally.
        // Lock the printf convention so a future refactor can't revert it.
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

        // Negative: no `echo "$RESP"` survives — it would resurrect the
        // multi-line silent-stall bug. (`echo ""` for the ALLOWED fallback is
        // safe: the empty string has no escapes.)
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
        // Locks the leak fix at the catalog level: the bot token reaches only
        // the in-process request (`{{$credential}}` in the request / ack_request
        // URLs), never the post_process shell — so it can't land in a
        // subprocess argv (`ps` / `/proc/cmdline`) or environ. A future edit
        // that moves a credentialed curl back into the shell trips this.
        let watcher = find_by_slug("telegram").unwrap().watcher.unwrap();
        let hp = watcher
            .http_poll
            .expect("telegram watcher must run in http_poll mode");

        // The legacy shell path is unused.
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
        // In http_poll mode the credentialed `sendChatAction(typing)` call is
        // `ack_request` (Saturn issues it in-process, fail-closed in Rust);
        // `post_process` decides WHETHER to ack — owner-only
        // (telegram-owner-pairing): even a chat action reveals the bot exists, so
        // it must never reach an unauthorized chat. Lock both halves: the ack is a
        // typing action (no 👀 reaction, no message_id), and the ack ids are
        // owner-scoped.
        let watcher = find_by_slug("telegram").unwrap().watcher.unwrap();
        let hp = watcher
            .http_poll
            .expect("telegram must run in http_poll mode");

        // The credentialed ack request: sendChatAction with a typing body, keyed
        // by chat_id alone (a chat action is per-chat, not per-message).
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
        // The reaction-era shape must be gone: no 👀/setMessageReaction, and no
        // message_id (a chat action is per-chat, so it isn't needed or sent).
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
        // Regression guard for telegram-owner-pairing: the watcher must relay
        // only the authorized chat, claimed trust-on-first-use. A pre-gate
        // script fired for ANY inbound chat — a stranger who found the bot's
        // @username got relayed to (and replied to by) the agent.
        //
        // Load-bearing phrases (now in post_process):
        //   - `.telegram.allowed_chat_id`: the workspace state file holding the
        //     claimed owner across polls.
        //   - `first(.result[]? | .message.chat.id // empty)`: trust-on-first-
        //     use claim — the earliest inbound *message* chat id wins.
        //   - `select(.message.chat.id == $allowed)`: the fire filter.
        //   - `--argjson allowed`: pass the id as a JSON number so negative
        //     group chat ids compare correctly (a string compare never matches
        //     the numeric `.chat.id`).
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

        // The cursor MUST advance over the unfiltered result, BEFORE the owner
        // filter runs. If the advance were gated behind the owner filter,
        // strangers' updates would never be consumed and would re-poll forever,
        // wedging the getUpdates cursor. Lock the ordering: the cursor
        // computation precedes the owner-filtered fire payload.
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
        // The owner gate is trust-on-first-use, so the user must be told to
        // message the bot promptly to claim it before a stranger can. That
        // instruction rides `post_install_note`, relayed by the agent at
        // install time. Lock its load-bearing intent.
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
        // For ReuseFromCompanionMcp on the watcher half, every mcp_env_var
        // named in pairs must actually be declared by the companion mcp's
        // env_credentials. Otherwise install would fail at runtime
        // referring to a non-existent credential.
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
        // For ReuseFromCompanionWatcher, the named env_var must be
        // declared in the companion watcher's Collect specs (or via
        // ReuseFromCompanionMcp pairs if that watcher itself reuses
        // from MCP). For ReuseFromCompanionMcp, same check as the
        // watcher version. Catches mistyped env var names at the data
        // level.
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
                    // Watcher's Collect strategy declares env_vars; a
                    // ReuseFromCompanionMcp watcher carries them in pairs.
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
        // UrlInline auth_kind requires `{{$credential}}` somewhere in
        // the URL; otherwise http_integration bails at request time. Catch
        // at the data level.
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

    /// Outcome of running the telegram `poll_command` end-to-end in a
    /// throwaway workspace: what it emitted to stdout (the fire payload),
    /// the claimed-owner state file, the advanced offset cursor, and exit.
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

    /// Drive the ACTUAL catalog telegram `post_process` against a fixture
    /// `getUpdates` response fed on stdin — exactly how the http_poll runtime
    /// feeds it — in a throwaway workspace. Returns `None` (skip) if `bash`/`jq`
    /// aren't available, matching the `bash -n` parse test's convention.
    ///
    /// Behavioral coverage of the security gate (claim + owner-filter + offset
    /// advance + ack selection) through the real script — and with NO
    /// credential env and NO network, since the leak fix means the shell does
    /// neither. A refactor that breaks the gate while keeping the asserted
    /// phrases (filtering before advancing the cursor, string-comparing the
    /// chat id) fails here.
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
            // Drop the handle after writing so `$(cat)` sees EOF. The fixture is
            // far smaller than the pipe buffer, so this can't deadlock.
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

    /// Behavioral end-to-end coverage of the owner gate (telegram-owner-pairing)
    /// driven through the real `post_process`. Closes the gap where every gate
    /// assertion was string-presence only: claim, owner-filter, stranger-drop,
    /// negative-id numeric compare, the unpaired no-claim exit, and cursor-
    /// advance-over-the-full-result are all exercised against the real script.
    #[cfg(unix)]
    #[test]
    fn telegram_post_process_owner_gate_behavioral() {
        // Case 1 — unpaired: the first message (owner 12345) claims ownership;
        // a stranger (999) in the SAME batch is dropped from the fire payload,
        // but the cursor still advances past it.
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
        // The typing-indicator ack (Saturn issues it from these ids) is the same
        // gate as the fire: the owner's chat gets a typing… ping, the stranger
        // must NOT — even a chat action confirms the bot exists.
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

        // Case 4 — unpaired, non-message-only batch (channel_post): claims
        // nothing, fires nothing, exits 0 cleanly, yet still advances the
        // cursor. Locks the unpaired no-claim exit path.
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
