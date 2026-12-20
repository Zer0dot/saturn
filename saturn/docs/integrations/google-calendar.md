# Google Calendar

Connect one Google account to self-hosted Saturn for on-demand event lookup.
Use a trusted canvas: agents attached to this integration use the same Google
account. Hosted Fly does not support remote MCP OAuth.
The catalog verification covers the public MCP handshake and tool discovery,
not a signed-in Calendar request.

1. Ask a persistent agent to install `google-calendar`
   (`install_common_integration` with `{"slug":"google-calendar"}`).
   As the Saturn operator, click **Authorize** and **Copy redirect URI**.
2. Open [Google personal mode](https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true)
   with the account you'll use for Calendar. Select or create a dedicated
   project, name the **Web application**, keep **Use this client for an AI-powered
   agent** checked, and add the exact copied URI under **Authorized redirect
   URIs**. Review Google's terms and continue. This shortcut enables Workspace
   services; it doesn't grant data access.
3. In Saturn, check the server is `https://calendarmcp.googleapis.com/mcp/v1self`,
   sign-in is at `accounts.google.com`, and the token endpoint is at
   `oauth2.googleapis.com`. Enter the client ID and secret **only in Saturn’s
   setup form**, never in chat. Select only
   `https://www.googleapis.com/auth/calendar.events.readonly`. This grants
   event reads across your accessible calendars, not just your primary calendar.
4. Choose **Save client and prepare sign-in**, follow the sign-in link in the
   same browser, and approve the requested access. Wait for Saturn to connect.
5. Use a disposable account with an empty primary calendar for testing. Ask
   the agent to call `list_events` with `{"pageSize":1}`. An empty result is
   valid. Even with a status-only reply, the model and conversation history
   can receive event details. Tool names alone don't verify access: Google publishes the
   tool list without sign-in, including tools your grant cannot run.

Saturn uses Google's [limited endpoint](https://developers.google.com/workspace/guides/mcp-elicitation)
for clients without interactive Google approval forms. The suggested scope
permits [event listing](https://developers.google.com/workspace/calendar/api/v3/reference/mcp/tools_list/list_events),
not edits or listing calendars. Some requests may still require Google approval;
use Calendar directly for those actions.

For `redirect_uri_mismatch`, compare the URI including scheme, port and path.
For blocked access, check Workspace admin policy. If personal mode isn't
available, follow [Google's manual setup](https://developers.google.com/workspace/calendar/api/guides/configure-mcp-server):
enable `calendar-json.googleapis.com` and `calendarmcp.googleapis.com`, configure
consent and test users as applicable, and register the same AI-enabled web client
and read-only scope. Then resume at step 3.

To disconnect, ask the installing agent to run `uninstall_common_integration`
with `{"name_prefix":"google-calendar"}` (substitute your custom prefix if used).
Also revoke the app in [Google Account connections](https://myaccount.google.com/connections).
Revoking a shared Google project can disconnect its other integrations too.
