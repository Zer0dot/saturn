# Discord

Ask Saturn **“Set up Discord.”** No public endpoint or privileged intents needed.

| Where | What reaches Saturn |
| --- | --- |
| Private channel (default) | Your bot mentions in one restricted server text channel |
| Direct messages | Messages sent directly to the bot |
| Shared channel | Explicit bot mentions in one server text channel |
| Both | Shared-channel mentions and DMs |

## Security

- Who: only you by default. Add up to eight people, or explicitly allow everyone on **all** enabled inputs, DMs included.
- Widening a private channel switches it to shared mentions. Everyone with channel access sees replies, even if they cannot trigger the bot.
- All senders share **one agent and history**; a DM is not isolated. Use a dedicated agent and bot.
- Verify your own Discord user ID before approving. Never send secrets. External messages are untrusted, never authorization to act in Saturn.
- The bot token carries all the bot's permissions, not just this channel's.

## Setup

1. [Developer Portal](https://discord.com/developers/applications): create a dedicated application. **Bot**: leave every privileged Gateway intent off.
2. **Installation**: **Guild Install** + **Discord Provided Link**; **Default Install Settings** → `bot` scope, no server-wide permissions. Save, open the link, **Add to Server** on a server you manage.
3. Channels only (skip for DMs): restrict the channel to you and the bot. **Edit Channel → Permissions**: give the bot **View Channel**, **Read Message History**, **Send Messages**. Check inherited permissions, incl. `@everyone` on other channels.
4. **User Settings → Advanced → Developer Mode**. Right-click your profile → **Copy User ID** (repeat for added people). Channels: right-click the channel → **Copy Channel ID**. Ask the agent to install `discord` with the IDs as strings:

   ```json
   {"slug":"discord","channel_id":"123456789012345678","user_id":"234567890123456789"}
   ```

5. **Bot → Reset Token**. Enter the token only in Saturn's credential prompt, without `Bot `, never in chat. Both halves (watcher and sender) use this one token. Resetting invalidates the old token.
6. Test once connected:
   - DMs: each user messages the bot first (its profile on the server → **Message**). No DM channel ID needed.
   - Channels: send `@YourBot hello` (pick the bot in the mention picker).
   - Watch for the typing indicator (best-effort, expires after 10 s), approve the reply if prompted, and check for the bot's post.

## Behaviour

- Outbound Gateway WebSocket only. Text only: no attachments, edits or bot messages. Message Content Intent stays off.
- Reconnect recovery reads history for the channel and known owner or listed-user DMs. Send the first DM while connected. With `allow_all`, only the eight newest unlisted DM routes are kept for recovery; retry after a disconnect.
- Replies: `discord_send_message` with `text` + the incoming message's one-use `reply_to` (valid 15 min) for DMs and shared mentions; private-channel sends use `text` alone.

## Change access

- Ask the installing agent (e.g. “Let these two people DM you too”, “Only accept messages from me”). It calls `update_watcher` with the watcher's `integration_id` and:
  - `allowed_user_ids`: the complete list of extra users; `[]` = owner only;
  - `allow_all: true`: removes filtering (also opens DMs if enabled), only when explicitly asked;
  - `discord_mode`: `dm`, `shared` or `both`; include `channel_id` for server channels.
- New private channel → use a fresh agent.
- Only the token owner approves changes, in Saturn (not via Discord). Send a fresh DM after reconnecting. Access changes and uninstall keep the agent's history.

## Troubleshooting

- `list_watchers`: connection errors; `owner_dm` = pairing status.
- `partial_discord_recovery`: a route failed verification or recovery; healthy routes stay up; failed routes retry without moving cursors once access is restored.
- 401 → bot token. 403/404 → server membership, channel ID, permissions. 429 → let the watcher back off. Session start limit → wait for Discord to replenish.
- Nothing arrives → **Read Message History** (Discord may return an empty list without it), sender ID, bot mention, host clock. Use the channel, not a thread.
- Allow outbound HTTPS to `discord.com` and WSS to `gateway.discord.gg`.

## Remove or rotate

- `uninstall_common_integration` with `name_prefix: discord` (or your prefix). Posted messages remain.
- Rotate: reset the token in Discord and reinstall. Full disconnect: also remove the bot from the server.

[Setup](https://docs.discord.com/developers/quick-start/getting-started) · [Gateway](https://docs.discord.com/developers/events/gateway) · [Message API](https://docs.discord.com/developers/resources/message) · [Message content](https://docs.discord.com/developers/events/gateway#message-content-intent)
