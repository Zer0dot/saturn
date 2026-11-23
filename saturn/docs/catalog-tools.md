# Catalog packages

`save_tool(directory, forked_from?)` snapshots a self-contained directory from the caller's managed workspace. Try it first; saving never executes it. Only include files intended to be shared across the Saturn instance. A published name identifies one revision; publish improvements under a new name and set `forked_from`.

The directory must contain `tool.json` and the named executable:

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

Version 1 accepts local schemas with `type`, `enum`, `properties`, `required`, `additionalProperties` (boolean), `items`, `title`, and `description`, plus boolean schemas. It does not fetch references or install dependencies. Platform can be `linux` or `linux-<architecture>`; dependencies are command names on the managed job's baseline PATH. Ship supporting code and assets in the package rather than referring to the publisher's workspace.

`browse_tools(query)` returns a few package summaries and input schemas. `use_tool(name, arguments)` runs the executable from the caller's working directory. Read one JSON value from stdin; write one JSON value to stdout and diagnostics to stderr. The snapshot is read-only. Put large results in the caller's workspace and return a path as data. In an output schema, mark an actual file result with `type: "string", format: "workspace-file"`; Saturn checks it is a regular file in the caller’s private workspace. A path is not an artifact grant. `attach_tool`, `detach_tool`, and `swap_tool` change the caller's pins without executing packages. Only pinned summaries enter the prompt, after compaction. Tool Scout suggestions do not pin packages.

An optional call-scoped Unix stream at `SATURN_ACTION_FD` accepts newline-separated JSON requests. The initial adapter is `{"operation":"http_integration","integration":"attached_tool_name","arguments":{}}`; a successful reply is `{"result":...}`. The runtime checks the current caller's attachment and target grants. A denied or pending action ends the invocation; the runtime does not request new approval, promote an ephemeral caller to its parent, or retry a write. An interrupted call might already have produced an external effect. Credentials are neither passed to the process nor returned by the broker; use trusted integration targets, just as for ordinary HTTP integrations.

A pinned tool is retained. An unpinned tool expires after 14 days from publication, its last successful call, or its final detach, whichever is latest. Failed invocations, discovery, and suggestions do not renew it. Expired names cannot be reassigned.
