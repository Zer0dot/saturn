# Slack

Ask Saturn **“Set up Slack”** for a prefilled app link and guided setup. The manual steps below are a fallback. Never paste tokens into chat.

Use a dedicated internal Slack app and a dedicated agent. [Socket Mode](https://docs.slack.dev/apis/events-api/using-socket-mode/) needs no public URL. Slack sends Saturn all the app’s DM events, but only authorized users can reach the agent. Don’t run other listeners: Slack splits events across connections.

**All authorized senders share the same agent and history.** DMs do not isolate context. Treat external messages as untrusted, not authorization to act in Saturn. Never send secrets to the agent.

1. In [Your Apps](https://api.slack.com/apps), select **Create New App → From a manifest**, choose your workspace and paste this [manifest](https://docs.slack.dev/reference/app-manifest/) into the JSON tab:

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

2. Review and create the app. Under **OAuth & Permissions**, select **Install to Workspace → Allow** (admin approval may be required). This grants permission to read the bot’s DMs, show agent status and post as the bot. Locate the **Bot User OAuth Token** (`xoxb-…`).
3. Under **Basic Information → App-Level Tokens → Generate Token and Scopes**, generate an **App-Level Token** (`xapp-…`) with `connections:write`. Use the same app for both tokens.
4. Ask Saturn to install Slack (`install_common_integration` with `{"slug":"slack"}`). No DM or user ID needed. Enter both tokens only in Saturn’s protected credential prompts. Saturn doesn’t refresh rotating tokens.
5. Ask Saturn to check `list_watchers` for a connection. Once connected, open **Loadout → Triggers (desktop: Settings → Integrations) → Slack watcher → Generate pairing code** in Saturn. Within **10 minutes**, send the one-use code by itself as a new top-level DM in **Slack → Apps → Saturn → Messages**. Never share it with anyone or paste it into Saturn chat. The Slack user who sends it becomes the sole authorized sender for that workspace.
6. Ask Saturn to verify `slack.paired` in `list_watchers`. Send a **new** top-level DM, e.g. “Reply with hello.” Look for Slack’s [native loading indicator](https://docs.slack.dev/reference/methods/agents.sessions.setStatus/) and a reply in that thread. Saturn requests the indicator immediately on accepting the message, not for the pairing code. It clears on the reply attempt or after two minutes without one. Status updates are best effort; Slack may keep showing it for up to an hour if cleanup fails. Approve the send in Saturn if prompted.

**Change access:** Ask the installing agent to add or remove Slack users. In Slack, open each profile → **More → Copy member ID**. The agent uses `update_watcher` with the watcher’s `integration_id` and `allowed_user_ids` (complete replacement list of up to eight additional workspace member IDs; `[]` restores owner only). No allow-all option. The credential owner must approve in Saturn. New users should DM the bot while connected.

**Replies and recovery:** `slack_send_message` takes `text` (up to 4,000 characters) and the incoming DM’s one-use `reply_to` within 15 minutes. It replies only in that DM thread. Thread follow-ups work live; only top-level messages are recovered after a disconnect. Use low-volume text DMs, not channels, files or bot messages. On reconnection Saturn checks [history](https://docs.slack.dev/reference/methods/conversations.history/) for known authorized DMs. Access changes reset recovery to the time of approval. `partial_slack_recovery` means a DM could not be recovered; that route retries once a minute while other users remain connected. Gaps exceeding 10 pages or 4 MiB require manual review in Slack and an approved access reset to resume from now.

**Troubleshooting:** [Agent sessions](https://docs.slack.dev/ai/agent-sessions/) require declaring the app as an agent. For an existing plain bot, enable the Agent feature and reinstall with the scopes above. If pairing failed, check connection and pairing status before generating a fresh code. Check Socket Mode, `message.im`, both tokens and **App Home → Messages Tab** (allow user messages). After changing scopes, reinstall the app in Slack. Older Saturn installs configured with a DM ID must be uninstalled and set up again with pairing.

To disconnect, ask Saturn to `uninstall_common_integration` with `name_prefix` set to `slack` (or your custom prefix). Remove the app from the Slack workspace and revoke the app-level token separately.
