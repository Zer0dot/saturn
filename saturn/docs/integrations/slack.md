# Slack

Ask Saturn **“Set up Slack”** for a prefilled app link and guided setup; the steps below are the manual fallback. Never paste tokens into chat.

## Security

- Use a dedicated internal Slack app and a dedicated agent. [Socket Mode](https://docs.slack.dev/apis/events-api/using-socket-mode/) needs no public URL.
- Slack sends Saturn every DM event of the app; only authorized users reach the agent. Run no other listener: Slack splits events across connections.
- All authorized senders share **one agent and history**. External messages are untrusted, never authorization to act in Saturn. Never send secrets to the agent.

## Setup

1. [Your Apps](https://api.slack.com/apps) → **Create New App → From a manifest** → your workspace → JSON tab:

   ```json
   {
     "display_information": {"name": "Saturn"},
     "features": {
       "bot_user": {"display_name": "Saturn", "always_online": false},
       "agent_view": {"agent_description": "Chat with your Saturn agent"},
       "app_home": {"agent_tasks_enabled": false, "messages_tab_enabled": true, "messages_tab_read_only_enabled": false}
     },
     "oauth_config": {"scopes": {"bot": ["im:history", "chat:write", "assistant:write"]}},
     "settings": {
       "socket_mode_enabled": true,
       "event_subscriptions": {"bot_events": ["message.im"]}
     }
   }
   ```

2. Create it. **OAuth & Permissions → Install to Workspace → Allow** (may need admin approval); this grants reading the bot's DMs, showing agent status and posting as the bot. Copy the **Bot User OAuth Token** (`xoxb-…`).
3. **Basic Information → App-Level Tokens → Generate Token and Scopes**: an `xapp-…` token with `connections:write`, from the same app.
4. Ask Saturn to install Slack (`install_common_integration` with `{"slug":"slack"}`); no DM or user ID needed. Enter both tokens only in Saturn's credential prompts. Rotating tokens are not refreshed.
5. Check `list_watchers` for a connection. Then in Saturn: **Loadout → Triggers** (desktop: **Settings → Integrations**) → Slack watcher → **Generate pairing code**.
   - Within **10 minutes**, send the one-use code alone as a new top-level DM in **Slack → Apps → Saturn → Messages**.
   - Never share it or paste it into Saturn chat. Its sender becomes the sole authorized user for that workspace.
6. Verify `slack.paired` in `list_watchers`. Send a **new** top-level DM (“Reply with hello.”) and expect Slack's [loading indicator](https://docs.slack.dev/reference/methods/agents.sessions.setStatus/) and a threaded reply. Approve the send in Saturn if prompted.
   - The indicator starts when a message is accepted (not for the pairing code), clears on the reply attempt or after two minutes. Status updates are best effort: if cleanup fails Slack may show it for up to an hour.

## Change access

- Ask the installing agent to add or remove users. Member IDs: Slack profile → **More → Copy member ID**.
- It calls `update_watcher` with the watcher's `integration_id` and `allowed_user_ids`: the complete list of up to eight extra members; `[]` = owner only. No allow-all.
- The credential owner approves in Saturn. New users DM the bot while connected.

## Replies and recovery

- `slack_send_message`: `text` (≤4,000 chars) + the incoming DM's one-use `reply_to` (valid 15 min); replies only in that DM thread.
- Low-volume text DMs only: no channels, files or bot messages.
- Thread follow-ups work live; only top-level messages are recovered after a disconnect, via [history](https://docs.slack.dev/reference/methods/conversations.history/) of known authorized DMs.
- Access changes reset recovery to the approval time.
- `partial_slack_recovery`: one DM could not be recovered; it retries every minute while others stay connected. Gaps over 10 pages or 4 MiB need manual review in Slack and an approved access reset (resumes from now).

## Troubleshooting

- [Agent sessions](https://docs.slack.dev/ai/agent-sessions/) need the app declared as an agent: on an existing plain bot enable the Agent feature and reinstall with the scopes above.
- Pairing failed → check connection and pairing status, then generate a fresh code.
- Check Socket Mode, `message.im`, both tokens, **App Home → Messages Tab** (allow user messages). Reinstall after scope changes.
- Installs configured with a DM ID must be uninstalled and set up again with pairing.

## Remove

- `uninstall_common_integration` with `name_prefix: slack` (or your prefix).
- Remove the app from the workspace and revoke the app-level token separately.
