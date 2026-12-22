//! Curated remote MCP servers and paired chat watchers / send tools.
//! `verified_at` records public handshake verification, not an authenticated call.

use crate::api::integrations::{HttpPollConfig, WatcherRequest};
use std::sync::LazyLock;
pub(crate) mod bubbles;
mod chat;
#[cfg(test)]
pub(crate) use chat::tests::with_local_http;
pub(crate) mod communication;
pub(crate) use chat::Chat;
pub(crate) mod discord;
pub(crate) mod discord_destination;
pub(crate) mod discord_policy;
mod google;
pub(crate) mod setup;
pub(crate) mod slack;
pub(crate) mod slack_status;

#[derive(Debug, Clone)]
pub struct RemoteCatalogPart {
    pub url: String,
    pub oauth_guide: serde_json::Value,
}

/// Remote MCP or a watcher / HTTP tool pair.
#[derive(Debug, Clone)]
pub struct CatalogEntry {
    /// URL-safe id for `install_common_integration`; default integration name.
    pub slug: String,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub verified_at: String,
    pub remote_mcp: Option<RemoteCatalogPart>,
    /// Outbound half; may reuse the companion watcher's credential.
    pub http_integration: Option<HttpCatalogPart>,
    /// Inbound half: watcher that receives events and fires the agent.
    pub watcher: Option<WatcherCatalogPart>,
    /// Post-setup step appended to the install note.
    pub post_install_note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WatcherCatalogPart {
    pub persistent: bool,
    pub priority: bool,
    pub poll_command: String,
    pub interval_seconds: u32,
    pub on_fire_message: String,
    pub timeout_seconds: u32,
    pub description: String,
    pub credential_strategy: WatcherCredentialStrategy,
    /// Saturn makes the credentialed request in-process so the credential
    /// never reaches subprocess argv/environ; `poll_command` is then ignored.
    pub http_poll: Option<HttpPollConfig>,
}

#[derive(Debug, Clone)]
pub enum WatcherCredentialStrategy {
    /// Watcher collects its own credentials via ask_user at install time.
    Collect { specs: Vec<EnvCredentialSpec> },
}

/// Plain HTTP-integration portion; mirrors `create_http_integration`.
#[derive(Debug, Clone)]
pub struct HttpCatalogPart {
    pub tool_name: String,
    pub tool_description: String,
    /// May contain `{{$credential}}` (url_inline) and `{{placeholder}}` args.
    pub url: String,
    pub method: String,
    pub headers: std::collections::HashMap<String, String>,
    pub body_schema: serde_json::Value,
    /// Catalog installs resolve `credential_lookup_name`, never the FK.
    pub auth_kind: crate::api::integrations::HttpAuthKind,
    pub credential_strategy: HttpCredentialStrategy,
}

#[derive(Debug, Clone)]
pub enum HttpCredentialStrategy {
    /// Reuse the companion watcher's credential: `watcher:<watcher_id>:<env_var>`.
    ReuseFromCompanionWatcher { watcher_env_var: String },
}

#[derive(Debug, Clone)]
pub struct EnvCredentialSpec {
    pub name: String,
    pub prompt: String,
    pub where_to_get: Option<String>,
}

/// Only compiled provider adapters and fixed vendor endpoints belong here.
pub(super) static CATALOG: LazyLock<Vec<CatalogEntry>> = LazyLock::new(|| {
    vec![
        telegram_entry(),
        discord::entry(),
        slack::entry(),
        google::gmail(),
        google::calendar(),
        bubbles::entry(),
    ]
});

pub fn catalog() -> Vec<CatalogEntry> {
    CATALOG.clone()
}

pub fn find_by_slug(slug: &str) -> Option<CatalogEntry> {
    CATALOG.iter().find(|e| e.slug == slug).cloned()
}

pub(crate) const TELEGRAM_GET_UPDATES: &str =
    "https://api.telegram.org/bot{{$credential}}/getUpdates?offset={{cursor}}&timeout=25";

fn telegram_entry() -> CatalogEntry {
    CatalogEntry {
        remote_mcp: None,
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
        watcher: Some(WatcherCatalogPart {
            persistent: true,
            priority: true,
            poll_command: String::new(),
            interval_seconds: 0,
            // The runtime prepends `[trigger:watcher:<id>]\n`; don't double-prefix.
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
                    url: TELEGRAM_GET_UPDATES.into(),
                    method: "GET".into(),
                    headers: std::collections::HashMap::new(),
                    body: None,
                },
                // Token-free shell fed the response on stdin. The cursor advances
                // over the unfiltered batch before the trust-on-first-use owner
                // filter; printf, not echo, keeps `\n` escapes literal.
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
                ack_request: Some(WatcherRequest {
                    url: "https://api.telegram.org/bot{{$credential}}/sendChatAction".into(),
                    method: "POST".into(),
                    headers: std::collections::HashMap::from([(
                        "Content-Type".to_string(),
                        "application/json".to_string(),
                    )]),
                    body: Some(r#"{"chat_id":{{chat_id}},"action":"typing"}"#.into()),
                }),
                // offset=0 drains any pending updates on the first poll.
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
            url: communication::SEND_URL.into(),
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
    use crate::api::integrations::HttpAuthKind;
    use serde_json::{json, Value};

    #[test]
    fn catalog_slugs_are_unique_and_credential_reuse_is_declared() {
        let slugs: std::collections::HashSet<_> = CATALOG.iter().map(|e| &e.slug).collect();
        assert_eq!(slugs.len(), CATALOG.len(), "slugs must be unique");
        assert!(find_by_slug("telegram").is_some());
        assert!(find_by_slug("nope").is_none());
        for entry in CATALOG.iter() {
            let Some(http) = &entry.http_integration else {
                continue;
            };
            // UrlInline needs a URL placeholder or http_integration bails at request time.
            if matches!(http.auth_kind, HttpAuthKind::UrlInline) {
                assert!(http.url.contains("{{$credential}}"), "{}", entry.slug);
            }
            let HttpCredentialStrategy::ReuseFromCompanionWatcher { watcher_env_var } =
                &http.credential_strategy;
            let watcher = entry.watcher.as_ref().expect("reuse needs a watcher");
            let WatcherCredentialStrategy::Collect { specs } = &watcher.credential_strategy;
            assert!(
                specs.iter().any(|s| &s.name == watcher_env_var),
                "{}: watcher does not declare {watcher_env_var}",
                entry.slug
            );
        }
    }

    #[test]
    fn telegram_entry_keeps_the_token_out_of_the_shell_and_replies_by_tool() {
        let entry = find_by_slug("telegram").unwrap();
        let note = entry.post_install_note.unwrap().to_lowercase();
        assert!(note.contains("claim") && note.contains("first"), "{note}");
        let http = entry.http_integration.unwrap();
        assert_eq!(http.tool_name, "telegram_send_message");
        assert!(http.url.contains("{{$credential}}"));
        assert!(matches!(http.auth_kind, HttpAuthKind::UrlInline));
        let HttpCredentialStrategy::ReuseFromCompanionWatcher { watcher_env_var } =
            http.credential_strategy;
        assert_eq!(watcher_env_var, "TELEGRAM_BOT_TOKEN");

        let watcher = entry.watcher.unwrap();
        let WatcherCredentialStrategy::Collect { specs } = &watcher.credential_strategy;
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "TELEGRAM_BOT_TOKEN");
        assert!(specs[0].prompt.to_lowercase().contains("bot token"));
        // Continuous mode for chat latency; the timeout outlasts the long poll.
        assert_eq!(watcher.interval_seconds, 0);
        assert!(watcher.timeout_seconds >= 30);
        assert!(watcher.poll_command.is_empty());
        // Assistant text lands in the Saturn log, not Telegram.
        for phrase in [
            "telegram_send_message",
            "Do NOT",
            "Saturn log",
            "End your turn",
            "{stdout}",
        ] {
            assert!(watcher.on_fire_message.contains(phrase), "{phrase}");
        }

        let hp = watcher.http_poll.unwrap();
        for needle in ["{{$credential}}", "{{cursor}}", "getUpdates"] {
            assert!(hp.request.url.contains(needle), "{needle}");
        }
        // The typing ack is per chat: no reaction or message id.
        let ack = hp.ack_request.unwrap();
        let body = ack.body.unwrap();
        assert!(ack.url.contains("{{$credential}}") && ack.url.contains("sendChatAction"));
        assert!(body.contains(r#""action":"typing""#) && body.contains("{{chat_id}}"));
        for stale in [
            r#""type":"emoji""#,
            "👀",
            "setMessageReaction",
            "{{message_id}}",
        ] {
            assert!(!body.contains(stale) && !ack.url.contains(stale), "{stale}");
        }

        let script = hp.post_process;
        for (needle, why) in [
            ("curl", "the credentialed fetch stays in-process"),
            ("{{$credential}}", "no token in the shell"),
            ("TELEGRAM_BOT_TOKEN", "no token in the shell"),
            ("api.telegram.org", "the shell makes no API calls"),
            (r#"echo "$RESP""#, "echo may mangle \\n escapes"),
        ] {
            assert!(!script.contains(needle), "{needle}: {why}");
        }
    }

    #[test]
    fn all_catalog_watcher_scripts_parse_as_valid_bash() {
        use std::process::Command;
        if Command::new("bash").arg("--version").output().is_err() {
            eprintln!("skipping: bash not available on PATH");
            return;
        }
        for entry in CATALOG.iter() {
            let Some(watcher) = &entry.watcher else {
                continue;
            };
            let post_process = watcher.http_poll.as_ref().map(|hp| &hp.post_process);
            for script in std::iter::once(&watcher.poll_command).chain(post_process) {
                if script.is_empty() {
                    continue;
                }
                let out = Command::new("bash")
                    .args(["-n", "-c", script])
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "'{}' failed bash -n: {}",
                    entry.slug,
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }

    /// Runs the real telegram `post_process` on a `getUpdates` body in a
    /// throwaway workspace. `None` when `bash`/`jq` are unavailable.
    #[cfg(unix)]
    fn run_post_process(input: &str, owner: Option<&str>) -> Option<PostProcessRun> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        for bin in ["bash", "jq"] {
            if Command::new(bin).arg("--version").output().is_err() {
                eprintln!("skipping: {bin} not available on PATH");
                return None;
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let claim = dir.path().join(".telegram.allowed_chat_id");
        if let Some(owner) = owner {
            std::fs::write(&claim, format!("{owner}\n")).unwrap();
        }
        let watcher = find_by_slug("telegram").unwrap().watcher.unwrap();
        let mut child = Command::new("bash")
            .arg("-c")
            .arg(watcher.http_poll.unwrap().post_process)
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Dropping stdin gives `$(cat)` its EOF; the input fits the pipe buffer.
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        Some(PostProcessRun {
            emitted: serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
            owner: std::fs::read_to_string(claim)
                .ok()
                .map(|s| s.trim().to_string()),
            success: out.status.success(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    #[cfg(unix)]
    struct PostProcessRun {
        emitted: Value,
        owner: Option<String>,
        success: bool,
        stderr: String,
    }

    #[cfg(unix)]
    struct Case {
        input: String,
        prior: Option<&'static str>,
        owner: Option<&'static str>,
        fires: &'static [i64],
        cursor: Value,
        ack: Value,
        failure: Option<&'static str>,
        why: &'static str,
    }

    #[cfg(unix)]
    #[test]
    fn telegram_post_process_owner_gate_behavioral() {
        let update = |id: i64, chat: i64| {
            json!({
                "update_id": id,
                "message": {"message_id": 1, "chat": {"id": chat}, "text": "a\nb"}
            })
        };
        let ok = |updates: Vec<Value>| json!({"ok": true, "result": updates}).to_string();
        let channel_post =
            json!({"update_id": 400, "channel_post": {"message_id": 5, "chat": {"id": 42}}});
        let cases = [
            Case {
                input: ok(vec![update(100, 12345), update(101, 999)]),
                prior: None,
                owner: Some("12345"),
                fires: &[12345],
                cursor: Value::from("102"),
                ack: json!([{"chat_id": 12345}]),
                failure: None,
                why: "first sender claims; the stranger in the batch is dropped",
            },
            Case {
                input: ok(vec![update(200, 999)]),
                prior: Some("12345"),
                owner: Some("12345"),
                fires: &[],
                cursor: Value::from("201"),
                ack: json!([]),
                failure: None,
                why: "a stranger-only batch fires and acks nothing but is consumed",
            },
            Case {
                input: ok(vec![update(300, -100200300)]),
                prior: Some("-100200300"),
                owner: Some("-100200300"),
                fires: &[-100200300],
                cursor: Value::from("301"),
                ack: json!([{"chat_id": -100200300}]),
                failure: None,
                why: "negative group ids compare numerically",
            },
            Case {
                input: ok(vec![channel_post]),
                prior: None,
                owner: None,
                fires: &[],
                cursor: Value::from("401"),
                ack: json!([]),
                failure: None,
                why: "a non-message update claims nothing",
            },
            Case {
                input: json!({"ok": false, "description": "Unauthorized"}).to_string(),
                prior: None,
                owner: None,
                fires: &[],
                cursor: Value::Null,
                ack: Value::Null,
                failure: Some("Unauthorized"),
                why: "an ok:false envelope exits 1 instead of a silent no-fire",
            },
            Case {
                input: json!({"ok": false}).to_string(),
                prior: None,
                owner: None,
                fires: &[],
                cursor: Value::Null,
                ack: Value::Null,
                failure: Some("unknown error"),
                why: "a failure without a description still reports one",
            },
        ];
        for case in cases {
            let why = case.why;
            let Some(run) = run_post_process(&case.input, case.prior) else {
                return;
            };
            assert_eq!(run.owner.as_deref(), case.owner, "{why}");
            let fire = run.emitted["fire"].as_str().unwrap_or_default();
            assert_eq!(fire.is_empty(), case.fires.is_empty(), "{why}: {fire}");
            if !fire.is_empty() {
                let fired: Value = serde_json::from_str(fire).unwrap();
                let fired = fired["result"].as_array().unwrap();
                let chats: Vec<i64> = fired
                    .iter()
                    .map(|u| u["message"]["chat"]["id"].as_i64().unwrap())
                    .collect();
                assert_eq!(chats, case.fires, "{why}");
                for u in fired {
                    assert_eq!(u["message"]["text"], "a\nb", "{why}");
                }
            }
            assert_eq!(run.emitted["cursor"], case.cursor, "{why}");
            assert_eq!(run.emitted["ack"], case.ack, "{why}");
            assert_eq!(run.success, case.failure.is_none(), "{why}");
            if let Some(text) = case.failure {
                assert!(run.stderr.contains(text), "{why}: {}", run.stderr);
            }
        }
    }
}
