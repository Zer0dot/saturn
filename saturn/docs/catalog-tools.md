# Catalog packages

## Publish

- `save_tool(directory, forked_from?)` snapshots a self-contained directory from the caller's workspace. Saving never executes it; test first.
- Include only files meant for every agent on the instance; ship code and assets inside the package.
- A name is one revision: publish changes under a new name with `forked_from`.
- The directory holds `tool.json` and the named executable:

```json
{
  "version": 1,
  "name": "contact_sheet",
  "description": "Create a contact sheet from workspace images",
  "entrypoint": "run",
  "input_schema": {"type": "object", "properties": {"images": {"type": "array", "items": {"type": "string"}}}, "required": ["images"]},
  "output_schema": {"type": "object", "properties": {"file": {"type": "string", "format": "workspace-file"}}, "required": ["file"]},
  "requirements": {"platform": "linux", "dependencies": ["python3"]}
}
```

- Schemas: local only; `type`, `enum`, `properties`, `required`, `additionalProperties` (boolean), `items`, `title`, `description`, boolean schemas. References are not fetched.
- `platform`: `linux` or `linux-<arch>`. `dependencies`: command names on the managed job's baseline `PATH`; nothing is installed.

## Run

- `browse_tools(query)`: a few summaries with input schemas.
- `use_tool(name, arguments)`: runs from the caller's working directory; one JSON value on stdin, one on stdout, diagnostics on stderr; the snapshot is read-only.
- Large results go to the caller's workspace as a returned path. `format: "workspace-file"` on a string output → Saturn checks it is a regular file in the caller's private workspace. A path is not an artifact grant.
- `attach_tool`, `detach_tool`, `swap_tool` change the caller's pins without executing. Only pinned summaries enter the prompt (after compaction). Tool Scout suggestions do not pin.

## Action broker

- Optional call-scoped Unix stream at `SATURN_ACTION_FD`; newline-separated JSON requests.
- Request `{"operation":"http_integration","integration":"<attached tool_name>","arguments":{}}` → `{"result":…}`.
- The runtime checks the caller's attachment and target grants. A denied or pending action ends the call: no new approval, no promotion of a fork to its parent, no write retry.
- Credentials never reach the process or the reply. An interrupted call may already have had an external effect.

## Retention

- Pinned tools are kept.
- Unpinned tools expire 14 days after the latest of: publication, last successful call, final detach. Failures, discovery and suggestions do not renew.
- Expired names are never reassigned.
