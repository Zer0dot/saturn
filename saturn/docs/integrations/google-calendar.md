# Google Calendar

One Google account for on-demand event lookup. Self-hosted only (hosted Fly has no remote MCP OAuth).

## Security

- Every agent attached to the integration uses the same Google account: use a trusted canvas.
- The suggested scope reads events across all your accessible calendars, not only the primary one.
- Client ID and secret go only in Saturn's setup form, never in chat.
- Catalog verification covers the public MCP handshake and tool discovery, not a signed-in Calendar request.

## Connect

1. Ask a persistent agent to install `google-calendar` (`install_common_integration` with `{"slug":"google-calendar"}`). As operator, click **Authorize** → **Copy redirect URI**.
2. Open [Google personal mode](https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true) as the Calendar account. Select or create a dedicated project, name the **Web application**, keep **Use this client for an AI-powered agent** checked, add the exact URI under **Authorized redirect URIs**, accept Google's terms. (Enables Workspace services; grants no data access.)
3. In Saturn check: server `https://calendarmcp.googleapis.com/mcp/v1self`, sign-in at `accounts.google.com`, token endpoint at `oauth2.googleapis.com`. Enter client ID and secret. Select only `https://www.googleapis.com/auth/calendar.events.readonly`.
4. **Save client and prepare sign-in**, follow the link in the same browser, approve. Wait for Saturn to connect.
5. Test on a disposable account with an empty primary calendar: ask the agent to call `list_events` with `{"pageSize":1}`. Empty is valid.
   - Even a status-only reply can put event details into the model and history.
   - Tool names prove nothing: Google lists tools without sign-in, including ones your grant cannot run.

## Limits

- Saturn uses Google's [limited endpoint](https://developers.google.com/workspace/guides/mcp-elicitation) (no interactive approval forms).
- The scope permits [listing events](https://developers.google.com/workspace/calendar/api/v3/reference/mcp/tools_list/list_events), not edits or listing calendars. Requests needing Google approval: use Calendar directly.

## Troubleshooting

- `redirect_uri_mismatch`: compare scheme, port and path.
- Blocked access: check Workspace admin policy.
- No personal mode: follow [Google's manual setup](https://developers.google.com/workspace/calendar/api/guides/configure-mcp-server): enable `calendar-json.googleapis.com` and `calendarmcp.googleapis.com`, configure consent and test users as needed, register the same AI-enabled web client and read-only scope, then resume at step 3.

## Remove

- Ask the installing agent to run `uninstall_common_integration` with `{"name_prefix":"google-calendar"}` (or your prefix).
- Revoke the app in [Google Account connections](https://myaccount.google.com/connections). Revoking a shared Google project can disconnect its other integrations.
