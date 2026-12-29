# Security

## Report a vulnerability

Do not open a public issue.

- **Preferred:** GitHub private vulnerability reporting. On this repository, open
  **Security → Report a vulnerability**.
- **Fallback:** if you don't see that button, or can't use GitHub, email
  z@zer0dot.xyz.

Include the version (`saturn -V`), the mode (native or `--vm`), your OS, steps to
reproduce and the impact you see. Remove real keys and private data first.

One person maintains Saturn. Reports are handled on a best-effort basis, with no
guaranteed response time and no bounty. Please agree on a disclosure date with me
before you publish details.

## Supported versions

Only the latest release gets security fixes. Update with `saturn update`.

## What protects you

Saturn is self-hosted and lets AI agents run code. Read the
[isolation boundaries](selfhost/ISOLATION.md) before choosing a mode.

- **Native mode (the default) is not a sandbox.** Agents run as your user. They can
  read and change what you can, including Saturn's own secrets, database and
  operator token.
- **VM mode (`--vm`)** runs agents in a separate worker inside a virtual machine,
  away from the host and from Saturn's trusted core. Tool approval is off by
  default there.
- Saturn listens on loopback only, unless you use `--bind`.

## In scope

- VM mode: an agent escaping its worker, reaching the host or trusted core state,
  or reaching another canvas's data.
- Another machine, a foreign website or an app preview using the management API
  without operator authority.
- Saturn's HTTP integrations reaching a private address without a grant, or a
  loopback, link-local or metadata address.
- Saturn returning a stored credential through its API, or writing one unencrypted
  to its logs or a canvas export.
- With tool approval on: a command or integration call that runs although one of
  your deny rules matches its text, or although the approval check failed.

## Not vulnerabilities

- Anything a native-mode agent does with your user's own access.
- Agents on one canvas reading or changing each other's work. They are not isolated
  from each other. In native mode this also applies across canvases.
- Logging in under another name. The name cookie is a label, not authentication;
  operator authority is checked separately.
- Access you granted: `--mount`, `--bind`, private hosts, integrations, or a remote
  MCP server you run on loopback.
- The approval model misjudging a call, or a script doing what a rule would block as
  a direct command. Approval reduces accidents; it is not a security boundary.
- An agent following hostile content (prompt injection), unless that crosses a
  boundary listed as in scope.
- An agent using up CPU, memory, disk or your model budget.

## Known limitations

- An agent can read and print any credential you give it to use, and what it prints
  goes to your model provider and into the conversation history.
- Canvas exports keep secrets typed into free-form settings, such as an HTTP header.
  Use saved credentials instead.
- `--bind` serves plain HTTP. Use it only on a trusted or encrypted network.
- Downloads are checked against the release's checksums, but are not signed. The
  macOS build is not notarized.
