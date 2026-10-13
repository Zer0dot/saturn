# Private HTTP artifacts

HTTP integrations default to `inline` (10 KiB preview). For full private responses,
set these fields when creating or updating an integration:

```json
{"response_mode":"private_artifact","max_response_bytes":2097152}
```

- Only the persistent owning agent can execute or update private mode. Attached
  agents, ephemeral forks and REST `/test` previews are denied.
- Responses are capped at 2 MiB and 30 seconds. Oversize, incomplete, encoded or
  timed-out responses fail without publishing partial data.
- Existing credential, SSRF, DNS-pinning, redirect and header restrictions apply.
- Original bytes are stored atomically under `.http-private-artifacts/` in the
  owner's workspace, with directory mode `0700` and file mode `0600`.
- The result contains only a private handle, owner/integration IDs, HTTP status,
  byte count, SHA-256, capture time and completion state—not the response body.

`transport_complete` means the response finished, including HTTP error responses.
It does not validate application data; consumers must check status and contents.
Artifacts inherit configured workspace/sandbox isolation and termination cleanup.
