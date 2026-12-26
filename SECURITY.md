# Security

## Report a vulnerability

Do not open a public issue. Use **Security → Report a vulnerability** on this
GitHub repository, or email z@zer0dot.xyz. Include the version (`saturn -V`),
the mode (native or `--vm`), steps to reproduce and the impact you see.

## Supported versions

Only the latest release gets security fixes. Update with `saturn update`.

## Scope

Saturn is self-hosted and lets AI agents run code. Read the
[isolation boundaries](selfhost/ISOLATION.md) before reporting.

In scope, for example:

- An agent escaping the VM's worker domain, or reaching trusted core state in VM
  mode.
- Getting past an operator, canvas membership or origin check.
- Reaching a private network host without a grant, or a loopback or metadata
  address at all, through Saturn's own HTTP tools.
- Saturn exposing stored credentials through its API, logs or backups.

Expected behaviour, not vulnerabilities:

- **Native mode is not a sandbox.** Agents run as your user and can read what
  you can read, including Saturn's own secrets file.
- Agents on one canvas are not isolated from each other.
- Logging in by name is an identity label, not authentication.
- Host directories you share with `--mount`, and addresses you open with
  `--bind`, are reachable as documented.
- A model making a bad decision within the permissions you gave it. A bypass of
  a documented approval rule is in scope.
