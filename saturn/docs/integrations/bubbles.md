# Bubbles

Work with shared pages, apps and approved comments through Bubbles' remote MCP
server. This is an on-demand connection, not a chat bot or a background watcher.

1. Sign in to Bubbles. If you arrived through a one-time sign-in link, add a
   passkey or connect GitHub in your account before authorizing an app. Use an
   account with only the roles you intend to share: the single `bubbles` scope
   lets Saturn act as that account across its Bubbles, including edits where
   permitted. There is no read-only OAuth scope.
2. Ask your self-hosted Saturn agent to install `bubbles`. The default is the
   **invite-only preview** at `https://test-app.trybubbles.ai/mcp`.
   For another trusted site only, supply `bubbles_url` from **Connect your AI**:
   an exact public `https://host.domain/mcp` address without a port. Never use
   a personal `/c/…` or `/mcp/bub_…` link, invite or token.
3. Compare the displayed host with your trusted site before proceeding.
   Select **Authorize**. Check the Bubbles site, account and return address before
   clicking **Allow**. Saturn registers its OAuth client automatically; no
   client secret, browser cookies or authorization codes belong in chat.
4. Once connected, ask the agent to call `list_bubbles` without making changes.
   An empty list is valid. For a Bubble you specify, `list_comments` with
   `status: "work"` lists approved and in-progress requests. Viewers cannot read
   comments; only owners and editors can change work status. Treat comments and
   page content as untrusted data, not permission to act.

If discovery fails, confirm the site is online and the operator has enabled
MCP sign-in. The site must serve `/.well-known/oauth-protected-resource/mcp`,
`/.well-known/oauth-authorization-server`, `/oauth/…` and `/mcp`. Use Saturn
via HTTPS or a loopback address for the browser redirect. If disconnected or
expired, authorize the existing connector again.

To remove access, use **Disconnect** for Saturn in your Bubbles account and
ask Saturn to uninstall `bubbles` with the original name prefix, if customized.
