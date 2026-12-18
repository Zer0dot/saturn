# Trusted core and agent execution

The runtime runs in one execution domain chosen at startup: the managed Linux
guest (selfhost/development), the hosted tenant environment, or the explicit
opt-in native mode below. A managed domain has no native/same-UID fallback: an
absent, stale, invalid or unjoinable domain prevents startup, and an executor
error never silently substitutes a host shell or host file operation.

## Boundary

Caddy, the runtime, the visualizer and privileged launch helpers are trusted.
Agents share an **untrusted execution domain** separate from that core. This is
not isolation between individual agents.

- Shells, watchers, MCP servers and repository hooks execute in the worker's
  user/mount/PID/network/IPC namespaces. Worker root maps to the outer agent UID,
  never core root. Package hooks operate only on the worker package overlay.
- The worker has a private procfs, minimal devices, its own loopback/listeners,
  and userspace outbound networking. It receives neither core control sockets
  nor the operator bootstrap secret. File tools and prompt/skill includes
  resolve paths inside the pinned worker view, under the agent filesystem
  identity with no effective capabilities or supplementary groups. Queued file
  attachments are consumed in that domain at delivery, not reopened as core
  based on an earlier pathname check; upload opens pin regular inodes and use
  kernel-enforced directory containment.
- The guest source root is backend read-only, including on macOS simplified
  virtiofs. Trusted writable `/run`, `/tmp`, `/etc` and core state are separate.
  `saturn up` replaces unverifiable rootfs caches with a fresh verified pull;
  a failed refresh prevents boot. Valid sealed caches need no network access.
- Caddy's effective configuration disables its admin API. Runtime import
  restarts only Saturn; worker failure and import do not stop the proxy or
  visualizer. Worker listeners cannot claim the core network's reserved ports.
- Open name login is only an identity tag. Management also requires the
  protected host tailnet ingress or a launcher-issued browser capability.
  Hosted signed-session/edge-proof authentication is unchanged. Sensitive
  APIs reject opaque and foreign browser origins independently.

These controls do **not** promise availability under CPU/memory/PID/storage
exhaustion, malicious kernels/hypervisors, compromised trusted code, or an
operator deliberately sharing trusted files/secrets with agents.

### Catalog package invocations

A tool job requires a managed per-agent workspace. It uses the caller's worker
network, workspace, shared directory, uploads and authorized host shares, but
not the canvas-wide HOME or another agent's directory. Read-only grants remain
read-only; the job refuses a workspace mount that differs from the worker's. The package and baseline system programs are
read-only; a dependency installed only in the writable worker overlay is not
a job dependency. The job has private PID, user, mount and IPC namespaces.
Its mapped UID/GID can write workspace files but has no capabilities. Only
stdio and the per-invocation action stream survive exec. A job-local relay
checks the kernel sender PID on each chunk: possession of a transferred socket
is not authority to originate an action from outside the job. Closing the host's
control stream or exiting the entrypoint destroys the whole PID namespace.

Writable shared files and deliberately exposed network services remain shared;
the boundary does not make a package's output trusted or hide data its caller
explicitly gives it. A managed domain never runs a package natively.

## Private workspace cleanup

`recursive_remove` takes one literal path below the calling persistent agent’s
`$WS`. It unlinks symlinks without following them and refuses mount crossings.
It requires Linux `openat2` and Landlock; no shell or macOS fallback. The
tool rejects workspaces overlapping protected roots. Two Landlock layers
require both the pinned `agents/` container and the pinned workspace at unlink.
Native mode trusts those identities, not immutable names: a same-UID process
can rename the entire hierarchy or change entries during cleanup. Rechecks
stop on detected moves but cannot undo an unlink. Errors can leave partial trees.

## Native mode

`selfhost.native = true` (with a launcher-issued operator token, and with no
`tools.bash` namespace, user or home keys) runs agents as the host user, the
way Claude Code does. It conflicts with `selfhost.managed_vm` and Fly tenants,
which stay managed. **Native mode is not a sandbox.**

- Shells, watchers, MCP servers, app previews and catalog jobs are ordinary
  host processes under the user's UID. Each runs in its own process group that
  is killed on timeout or stop. `bash` resolves from `PATH`; the default
  working directory is the agent's `$WS` under the configured `[workspace]`
  root. Children receive a scrubbed environment (no `SATURN_*` secrets).
  With `tools.sandbox` enabled on Linux, all of them get the same Landlock
  write policy.
- File tools use the same-UID passthrough plus `ProtectedPaths`. Catalog jobs
  get the action socket and `$WS`/`$SHARED`, but no job namespace. App
  previews listen on host loopback behind the same authenticated viewer.
- The mount-syscall filter and namespace join exist only in managed domains.
- A same-UID agent can, in principle, read or change anything the user can,
  including launcher state, `secrets.env`, the database and the credential
  key. Path rules, environment scrubbing and tool approval reduce accidents;
  approval is a heuristic classifier and rule set, not a security boundary.
- **No confidentiality boundary against same-UID agents.** `secrets.env`
  (session secret, credential key, operator token), the native databases
  under `~/.saturn/native/state` and the generated `saturn.toml` stay
  readable through an agent shell. The launcher only narrows accidental
  exposure: secrets reach Saturn through a 0600 file it reads and deletes at
  startup (not its environment), Saturn and the supervisor mark themselves
  non-dumpable on Linux, the generated config is 0600, and those paths are in
  the file tools' protected paths. A determined agent can still read them.

Use the VM for real isolation from the host.

## Mount policy and privileged regression tests

Managed agent subprocesses (including package hooks and catalog jobs) inherit
an irreversible mount-syscall filter from trusted launch code. Ordinary
package installs remain supported; a hook or build that needs mounts must
run outside agent tools. There is no in-agent override. Trusted filesystem
setup finishes before installing the filter. This does not make existing
writable workspace or package-overlay grants read-only.

Privileged regression fixtures must run in a fresh disposable VM with copied
synthetic inputs and no live filesystems, state volumes, runtime sockets or
credentials attached. On a failed detach, discard the VM from the outside;
never recursively remove a possibly mounted fixture tree from the caller.
The label-gated hosted witness uses an isolated RAM-only guest with no
shared directories, disks or network. A normal PR update does not run it.

## Running development and sharing files

`./dev.sh` and `./run.sh` launch the whole stack using the packaged VM launcher.
Set `SATURN_VM_LAUNCHER` when that binary is not named `saturn-selfhost`.
`--rebuild` requires a separately published `SATURN_IMAGE`, then performs
`down`, `update`, and `up`; these scripts never publish an image. Compile/lint
commands remain available, but invoking the runtime directly without the
managed isolation manifest fails closed.

Use narrow `--mount` directories for local project access. Do not share host
HOME/root, launcher state, core files, or daemon sockets. Shares exposing
trusted source/state, hard-link aliases or sockets are rejected. macOS extra
workspace shares remain unsupported and produce an explicit error.

## Human browsers and remote access

Open Saturn from the trusted launcher to authorize the local browser. Browser
sessions are signed and bound to their exact app origin (scheme, hostname and
port); opening another hostname does not silently transfer authority.
For HTTPS termination (including Tailscale Serve), set the existing trusted
public URL before boot, for example:
`SATURN_API__EXTERNAL_BASE_URL=https://saturn.example.com saturn-selfhost up`.
The launcher carries this policy into the core VM; local launcher HTTP remains
available. Client forwarding headers cannot choose the management origin.
For pairing-free tailnet access, run `saturn tailnet` on the host and configure
Serve to use its owner-only Unix socket. It accepts Serve's overwritten source
and human identity only on that protected channel, rejects Funnel and the host's
own tailnet addresses (including agent NAT hairpins), then injects a separate
server proof. Missing/currently unavailable node identity fails closed. Direct
guest requests and copied forwarding headers cannot mint the proof.

Other remote ingress retains the browser-capability fallback. Transfer the
capability only out-of-band from the trusted host, in the exact remote origin's
URL fragment; never send it to agents or chat/logs. Name login/recovery remains
unchanged. Rotating the persistent operator secret invalidates both ingress
proof and old browser capabilities.

## Constrained app previews

An agent may publish a **new supervised command**, not an arbitrary address,
existing listener, core port or proxy configuration. The broker assigns a
worker port and tracks the child and worker generation. The Open demo viewer
runs at the existing reachable Saturn address, including hosted tenants.

Agent HTML runs in a sandboxed opaque-origin frame. A fixed trusted viewer
mediates app-scoped HTTP, SSE and WebSocket traffic; the frame receives neither
management cookies nor an authorization bearer token. Normal cookies/storage,
service workers and ordinary same-origin behavior are unavailable. Apps may
need a base-path configuration. Do not use this mode as a transparent arbitrary
web host. Previews require authenticated human access; this change introduces
no public-sharing route or toggle. Any future public exposure must remain a
separate human-only decision. A shared worker does not isolate demos from
other agents inside that worker.

### Private app origins (native and VM)

On a loopback browser, self-host previews of the default canvas instead open on
their own origin, `http://app-<id>.localhost:<port>`; browsers resolve
`*.localhost` to loopback, so no DNS or TLS is involved. Caddy sends every
`*.localhost` request to Saturn, which proxies only to the registered app and
refuses its own API, webhook and health routes on those hosts.

- **Capability.** Only the authenticated, same-origin `/demos/<id>/view` route
  mints a random one-time ticket (60 s, bound to that app). The app host trades
  it for a signed, host-only, `HttpOnly`, `SameSite=Strict` cookie that admits
  only that app. It is signed with a key derived only for grants, and Saturn
  removes it before proxying, so the app never sees it.
- **Saturn credentials stay home.** `saturn_user`, `__Host-saturn_session` and
  `saturn_operator` carry no `Domain`, so browsers never send them to an app
  host. `localhost` and `app-<id>.localhost` are different sites, and the
  API's `Origin`/`Sec-Fetch-Site` checks reject app-origin requests. App
  `Set-Cookie` headers with a `Domain` attribute are dropped. Chromium was
  verified to refuse `Domain=localhost` cookies set from app script; other
  browsers are expected to by public-suffix handling but are untested. In
  open auth, a request carrying two `saturn_user` cookies is unauthenticated.
- **Containment.** Saturn replaces the app's CSP: same-origin content, scripts
  and styles from five public CDNs only (cdnjs, jsDelivr `/npm/`, unpkg,
  Tailwind CDN, jQuery CDN), connections only to the app's own origin, and
  framing only by the loopback Saturn origin. Each app's cookies stay on its
  own host, so one app cannot act on another with credentials. Service-worker
  script requests are refused, so no worker can serve pages without Saturn's
  headers.
- **Limits.** The tab is top-level: a `SameSite=Strict` cookie is not sent
  inside a cross-site frame. Remote browsers, non-default canvases and hosted
  tenants keep the opaque viewer, where modules, cookies and storage do not
  work.

## Required verification

`docker/tests/packaging-smoke.py` must run on a disposable namespace-capable
Docker runner. It is not a substitute for a real libkrun boot.
`selfhost/package/verify-isolation.sh` boots a packaged launcher and an immutable
candidate image on real Linux KVM or Apple Silicon HVF, with isolated temporary
state; missing support fails instead of skipping.

The candidate workflow publishes only `pr329-<full-source-SHA>-<architecture>`
images and matching launcher artifacts. Use its source-SHA/digest mapping, not
`main`, `latest`, a release tag, or an earlier candidate. macOS behavioral proof
must be returned for that exact mapping before this change is marked READY.
No merge or deployment is implied by producing verification artifacts.

## External browser origin through the trusted proxy

Caddy overwrites `X-Saturn-External-Proto` from server-controlled
`SATURN_EXTERNAL_PROTO` (default `http`, for selfhost/local HTTP). Hosted Fly
tenants set it to `https` in the actual provisioning environment because the edge
enforces HTTPS. The API uses that canonical value only after validating the
configured edge proof, never a client `Forwarded` or `X-Forwarded-Proto` value.
This preserves same-origin mutation checks across the TLS-to-HTTP internal hop;
opaque and foreign browser origins still fail, and client headers cannot select a
different external scheme. Provisioning source changes do not update live stacks.
