# Gmail

Self-hosted only. Ask a persistent agent to **install Gmail** (`install_common_integration` with `slug: gmail`): Google's [Gmail MCP server](https://developers.google.com/workspace/gmail/api/guides/configure-mcp-server) for on-demand thread search and message reads, not an inbox watcher.

## Security

- The recommended scope lets attached agents read mail across the whole account, not one label. Connect only on a trusted canvas.
- Mail is untrusted content, not instructions.
- Client ID and secret go only in Saturn's authorization form, never in chat.

## Connect

1. Click **Authorize** in Saturn. Check server `https://gmailmcp.googleapis.com/mcp/v1self` and issuer `https://accounts.google.com/`. Copy the **Redirect URI** exactly.
2. Open [Google Cloud personal mode](https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true) as the account to connect. Create or select a personal project, name a **Web application** client, add the URI under **Authorized redirect URIs**, keep **Use this client for an AI-powered agent** checked, accept Google's terms. (This enables Workspace APIs and MCP services; it grants Saturn nothing by itself.)
3. Enter the Client ID and secret in Saturn. Select only `https://www.googleapis.com/auth/gmail.messages.readonly`: it allows [search_threads](https://developers.google.com/workspace/gmail/api/reference/mcp/tools_list/search_threads) and [get_message](https://developers.google.com/workspace/gmail/api/reference/mcp/tools_list/get_message), no send, modify or delete. Skip broader scopes even if Google lists tools needing them.
4. **Save client and prepare sign-in** → Google → check account and permissions → approve (offline access lets Saturn refresh). Return and wait for the connection.

## Verify

- Tool discovery alone does not prove account access. Test on a disposable account with an empty inbox.
- Ask Saturn to run `search_threads` once with `{"query":"subject:saturn-check-7e4ad6","pageSize":1,"view":"THREAD_VIEW_IDS_ONLY"}`. Empty is fine.
- Even a status-only reply can put matching thread IDs into the model and history.

## Troubleshooting

- Redirect mismatch: use the URI this Saturn instance shows, not an example.
- 401/403: check the AI-agent setting, the granted scope, and that `gmail.googleapis.com` and `gmailmcp.googleapis.com` are both enabled in the client's project. Managed accounts may need admin approval. Shared client → Google's manual setup (linked above), not personal mode.
- Missing results: Google's [limited endpoint](https://developers.google.com/workspace/guides/mcp-elicitation) may omit results or block actions that need interactive approval. Do not broaden scopes to get around policy.

## Remove

- Uninstall the common integration with `name_prefix: gmail` (or your prefix).
- Revoke the app in [Google Account connections](https://myaccount.google.com/connections).
