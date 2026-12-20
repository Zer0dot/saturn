# Discord

Ask Saturn **“Set up Discord.”** First choose where and who. No public endpoint or privileged intents are needed.

| Where | What reaches Saturn |
| --- | --- |
| Private channel (default) | Your messages mentioning the bot in one restricted server text channel. |
| Direct messages | Messages sent directly to the bot. |
| Shared channel | Explicit bot mentions in one server text channel. |
| Both | Shared channel mentions and direct messages. |

**Who:** Only you by default. You can add up to eight people or explicitly
allow everyone on **all** enabled inputs, including DMs. Widening a private
channel switches it to shared mentions. Everyone with channel access can see
replies, even if they cannot trigger the bot.

All senders reach **the same agent and history**. A DM isn't an isolated
conversation. Use a dedicated agent and bot, verify your own Discord user ID
before approving and never send secrets. Treat external messages as untrusted,
not authorization to act in Saturn.

1. In the [Discord Developer Portal](https://discord.com/developers/applications),
   create a dedicated application. On **Bot**, leave all privileged Gateway
   intents off.
2. On **Installation**, use **Guild Install** and **Discord Provided Link**.
   Under **Default Install Settings**, add the `bot` scope. Grant no server-wide
   permissions. Save, open the install link, choose **Add to Server** and authorize
   on a server you manage. No public endpoint or running bot process is needed.
3. For DMs only skip this step. For private channels restrict access to you and the bot. Under **Edit Channel →
   Permissions**, give the bot **View Channel**, **Read Message History** and
   **Send Messages**. Check inherited permissions, including `@everyone` on other
   channels; the token has all the bot's permissions, not just this channel's.
4. In Discord **User Settings → Advanced**, enable **Developer Mode**. Right-click
   your profile → **Copy User ID**. Repeat for selected people. For server channels only, right-click the channel → **Copy Channel ID**.
   Ask the receiving Saturn agent to install `discord` with the required nonsecret
   IDs as strings, for example:

   ```json
   {"slug":"discord","channel_id":"123456789012345678","user_id":"234567890123456789"}
   ```

5. In the Developer Portal, open **Bot → Reset Token**. Enter the new bot token
   only in Saturn's credential prompt, without `Bot `, not in chat. Both halves
   use it. Resetting a token invalidates its previous value.
6. For DMs wait until connected, then each user must message the bot first (open its profile on the server and choose **Message**). No DM channel ID needed. For channels send `@YourBot hello` in that channel (select the
   bot in the mention picker). Look for the bot's typing indicator and
   approve the reply if prompted. Check for a post from the bot. Typing is a
   best-effort receipt that expires after 10 seconds, not a reply guarantee.

Saturn connects to Discord’s Gateway over outbound WebSocket. Use text, not
attachments, edits or bot messages. Leave Message Content Intent off. On
reconnection Saturn checks history for the configured channel and known
owner or listed-user DMs. Send the first DM while connected. With `allow_all`,
only the eight most recent unlisted DM routes are retained for recovery; retry after a disconnect.

For DMs and shared mentions the agent uses `discord_send_message` with `text`
and the incoming message’s **one-use `reply_to` within 15 minutes**. This
keeps replies at their source. Private channel sends use `text` alone.

**Change access:** Ask the installing agent “Let these two people DM you too”
or “Only accept messages from me.” It uses `update_watcher` with the watcher’s
`integration_id` and `allowed_user_ids` (the complete list of additional user
IDs; `[]` restores owner only). To remove filtering explicitly request
`allow_all:true`. This also opens DMs if enabled. To change sources use
`discord_mode` (`dm`, `shared` or `both`); include `channel_id` for server
channels. Use a fresh agent for a new private channel.

Only the token owner can approve the change in Saturn, not via Discord.
Send a fresh DM once reconnected. Changing access or uninstalling does not
erase the agent’s history.

**Troubleshooting:** Check `list_watchers` for connection errors and `owner_dm`
for pairing status. `partial_discord_recovery` means a route failed verification
or history recovery. Healthy routes stay active. Restore access; failed routes retry automatically
without moving their cursors. For 401 check the
bot token; for 403/404 check server membership, channel ID and permissions. If
nothing arrives, verify **Read Message History** (Discord can
return an empty list without it), sender ID, bot mention and Saturn host clock.
Use the channel itself, not a thread. Allow outbound HTTPS to `discord.com`
and WSS to `gateway.discord.gg`. For 429 allow the watcher to back off. If the
session start limit is reached, wait for Discord to replenish it before retrying.

**Remove or rotate:** Ask Saturn to run `uninstall_common_integration` with
`name_prefix` set to `discord` (or your custom prefix). Reset the bot token in
Discord and reinstall for rotation. To disconnect completely, also remove the
bot from the server. Uninstalling does not delete posted messages.

[Discord setup](https://docs.discord.com/developers/quick-start/getting-started) ·
[Gateway](https://docs.discord.com/developers/events/gateway) ·
[Message API](https://docs.discord.com/developers/resources/message) ·
[Message content exceptions](https://docs.discord.com/developers/events/gateway#message-content-intent)
