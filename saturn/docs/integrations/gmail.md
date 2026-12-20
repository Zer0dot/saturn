# Gmail

On self-hosted Saturn, ask a persistent agent to **install Gmail** (`install_common_integration` with `slug: gmail`).
This connects Google's [Gmail MCP server](https://developers.google.com/workspace/gmail/api/guides/configure-mcp-server)
for on-demand thread search and message retrieval, not an inbox watcher. The
recommended permission lets attached agents read mail across the account, not
just a label. Connect only on a trusted canvas. Treat mail as untrusted content,
not instructions.

## Connect your account

1. Click **Authorize** in Saturn. Check the server is
   `https://gmailmcp.googleapis.com/mcp/v1self` and the issuer is
   `https://accounts.google.com/`. Copy the **Redirect URI** exactly.
2. Open [Google Cloud personal mode](https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true)
   as the account you want to connect. Create or select a personal project,
   name a **Web application** client and add the copied URI under **Authorized
   redirect URIs**. Keep **Use this client for an AI-powered agent** checked.
   Review Google's terms and continue. This enables Workspace APIs and MCP
   services; it doesn't give Saturn access to all of them.
3. Enter the Client ID and Client secret only in Saturn's authorization form,
   never in chat. Select only `https://www.googleapis.com/auth/gmail.messages.readonly`.
   This permits [search_threads](https://developers.google.com/workspace/gmail/api/reference/mcp/tools_list/search_threads)
   and [get_message](https://developers.google.com/workspace/gmail/api/reference/mcp/tools_list/get_message)
   without sending, modifying or deleting mail. Skip broader permissions even if
   Google lists tools that require them.
4. Click **Save client and prepare sign-in**, continue to Google, check the account
   and permissions, and approve. Saturn requests offline access to refresh the
   grant. Return to Saturn and wait for the connection.

## Verify and disconnect

Tool discovery alone doesn't verify account access. Use a disposable
account with an empty inbox for testing. Ask Saturn to run `search_threads` once with
`{"query":"subject:saturn-check-7e4ad6","pageSize":1,"view":"THREAD_VIEW_IDS_ONLY"}`
on that account. An empty result is fine. Even with a status-only reply,
the model and conversation history can receive matching thread IDs.

- **Redirect mismatch:** use the URI shown by this Saturn instance, not an example callback.
- **401/403:** check the AI-agent setting, granted scope, and that both Gmail API
  (`gmail.googleapis.com`) and Gmail MCP API (`gmailmcp.googleapis.com`) are enabled
  in the client's project. Managed accounts may require admin approval. For a
  shared client, follow Google's manual setup linked above instead of personal mode.
- **Missing results:** [Google's limited endpoint](https://developers.google.com/workspace/guides/mcp-elicitation)
  can omit results or block actions requiring interactive approval. Don't broaden
  permissions to bypass policy.
- **Remove:** ask Saturn to uninstall the common integration with `name_prefix: gmail`
  (or the custom prefix used at install). Revoke the app separately under
  [Google Account connections](https://myaccount.google.com/connections).
