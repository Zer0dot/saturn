# Trusted core and agent execution

The runtime runs in one execution domain chosen at startup: the managed Linux guest (selfhost/development), the hosted tenant environment, or explicit opt-in native mode. A managed domain has no native/same-UID fallback: an absent, stale, invalid or unjoinable domain prevents startup, and an executor error never silently substitutes a host shell or host file operation.

## Boundary

Caddy, the runtime, the visualizer and privileged launch helpers are trusted. Agents share one **untrusted execution domain** separate from that core; agents are not isolated from each other.

- Shells, watchers, MCP servers and repository hooks run in the worker's user/mount/PID/network/IPC namespaces. Worker root maps to the outer agent UID, never core root. Package hooks touch only the worker package overlay.
- The worker has a private procfs, minimal devices, its own loopback/listeners and userspace outbound networking. It gets neither core control sockets nor the operator bootstrap secret.
- File tools and prompt/skill includes resolve paths inside the pinned worker view, as the agent filesystem identity with no effective capabilities or supplementary groups. Queued attachments are consumed in that domain at delivery, not reopened as core after an earlier pathname check; upload opens pin regular inodes and use kernel-enforced directory containment.
- The guest source root is backend read-only, including on macOS simplified virtiofs. Trusted writable `/run`, `/tmp`, `/etc` and core state are separate. `saturn up` replaces unverifiable rootfs caches with a fresh verified pull; a failed refresh prevents boot. Valid sealed caches need no network.
- Caddy's admin API is disabled. Runtime import restarts only Saturn; worker failure and import do not stop the proxy or visualizer. Worker listeners cannot claim the core network's reserved ports.
- Open name login is only an identity tag. Management also needs the protected host tailnet ingress or a launcher-issued browser capability. Hosted signed-session/edge-proof authentication is unchanged. Sensitive APIs reject opaque and foreign browser origins independently.

**Not promised:** availability under CPU/memory/PID/storage exhaustion; protection from malicious kernels/hypervisors, compromised trusted code, or an operator deliberately sharing trusted files/secrets with agents.

### Catalog package invocations

- A tool job needs a managed per-agent workspace. It uses the caller's worker network, workspace, shared directory, uploads and authorized host shares, but not the canvas-wide HOME or another agent's directory.
- Read-only grants stay read-only; the job refuses a workspace mount that differs from the worker's. The package and baseline system programs are read-only; a dependency installed only in the writable worker overlay is not a job dependency.
- The job has private PID, user, mount and IPC namespaces. Its mapped UID/GID can write workspace files but has no capabilities. Only stdio and the per-invocation action stream survive exec.
- A job-local relay checks the kernel sender PID on each chunk: holding a transferred socket is no authority to originate an action from outside the job. Closing the host's control stream or exiting the entrypoint destroys the whole PID namespace.
- Writable shared files and deliberately exposed network services stay shared; the boundary neither makes a package's output trusted nor hides data its caller gives it. A managed domain never runs a package natively.

## Private workspace cleanup

- `recursive_remove` takes one literal path below the calling persistent agent's `$WS`. It unlinks symlinks without following them and refuses mount crossings.
- It requires Linux `openat2` and Landlock (no shell or macOS fallback) and rejects workspaces overlapping protected roots. Two Landlock layers require both the pinned `agents/` container and the pinned workspace at unlink.
- Native mode trusts those identities, not immutable names: a same-UID process can rename the hierarchy or change entries during cleanup. Rechecks stop on detected moves but cannot undo an unlink; errors can leave partial trees.

## Native mode

`selfhost.native = true` (with a launcher-issued operator token and no `tools.bash` namespace, user or home keys) runs agents as the host user, the way Claude Code does. It conflicts with `selfhost.managed_vm` and Fly tenants, which stay managed. **Native mode is not a sandbox.**

On Linux a launch check independent of Auto Mode rejects recognized unsafe `Xvfb` and `xvfb-run` commands. Prefer true headless; if necessary use a known `xvfb-run -a` wrapper (default 99, or `-n HIGH -a` for a higher canvas base) with `AUTO_DISPLAY` unset. Require a private, preseeded `-auth` file, TCP off and verified server readiness before running clients; abort if the child exits. Not all wrappers do this: avoid the Nixpkgs `1+g87f6705` wrapper. This is an accident guard, not shell enforcement: scripts, indirect execution and descendants can still affect the desktop. A high display number does not guarantee vacancy.

- Shells, watchers, MCP servers, app previews and catalog jobs are ordinary host processes under the user's UID, each in its own process group killed on timeout or stop. `bash` resolves from `PATH`; the default working directory is the agent's `$WS` under the `[workspace]` root. Children get a scrubbed environment (no `SATURN_*` secrets). With `tools.sandbox` on Linux, all of them share the Landlock write policy.
- File tools use same-UID passthrough plus `ProtectedPaths`. Catalog jobs get the action socket and `$WS`/`$SHARED`, but no job namespace. App previews listen on host loopback behind the same authenticated viewer.
- The mount-syscall filter and namespace join exist only in managed domains.
- A same-UID agent can in principle read or change anything the user can, including launcher state, `secrets.env`, the database and the credential key. Path rules, environment scrubbing and tool approval reduce accidents; approval is a heuristic classifier and rule set, not a security boundary.
- **No confidentiality boundary against same-UID agents.** `secrets.env` (session secret, credential key, operator token), the native databases under `~/.saturn/native/state` and the generated `saturn.toml` stay readable through an agent shell. The launcher only narrows accidental exposure: secrets reach Saturn through a 0600 file it reads and deletes at startup (not its environment), Saturn and the supervisor mark themselves non-dumpable on Linux, the generated config is 0600, and those paths are protected from file tools. A determined agent can still read them.

Use the VM for real isolation from the host.

## Mount policy

- Managed agent subprocesses (including package hooks and catalog jobs) inherit an irreversible mount-syscall filter from trusted launch code, installed after trusted filesystem setup. There is no in-agent override.
- Ordinary package installs work; a hook or build that needs mounts must run outside agent tools. The filter does not make existing writable workspace or package-overlay grants read-only.
- Privileged regression fixtures run only in a fresh disposable VM with copied synthetic inputs and no live filesystems, state volumes, runtime sockets or credentials attached. On a failed detach, discard the VM from outside; never recursively remove a possibly mounted fixture tree from the caller.

## Running development and sharing files

- `./dev.sh` runs native by default, `./dev.sh --vm` the packaged guest ([local setup](../README.md#run-locally)); neither publishes an image.
- Compile/lint commands work anywhere, but starting the runtime outside the managed VM or the launcher's native opt-in fails closed.
- Use narrow `--mount` directories for project access. Never share host HOME/root, launcher state, core files or daemon sockets; shares exposing trusted source/state, hard-link aliases or sockets are rejected. macOS extra workspace shares are unsupported and produce an explicit error.

## Human browsers and remote access

- Open Saturn from the trusted launcher to authorize the local browser. Browser sessions are signed and bound to their exact app origin (scheme, hostname, port); another hostname does not inherit authority.
- For HTTPS termination (including Tailscale Serve), set the trusted public URL before boot, e.g. `SATURN_API__EXTERNAL_BASE_URL=https://saturn.example.com saturn-selfhost up`. The launcher carries this policy into the core VM; local launcher HTTP stays available. Client forwarding headers cannot choose the management origin.
- Pairing-free tailnet access: run `saturn tailnet` on the host and point Serve at its owner-only Unix socket. It accepts Serve's overwritten source and human identity only on that channel, rejects Funnel and the host's own tailnet addresses (including agent NAT hairpins), then injects a separate server proof. Missing/unavailable node identity fails closed. Direct guest requests and copied forwarding headers cannot mint the proof.
- Other remote ingress keeps the browser-capability fallback. Transfer the capability only out-of-band from the trusted host, in the exact remote origin's URL fragment; never send it to agents or chat/logs. Name login/recovery is unchanged. Rotating the persistent operator secret invalidates both the ingress proof and old browser capabilities.

## Constrained app previews

- An agent may publish a **new supervised command**, not an arbitrary address, existing listener, core port or proxy configuration. The broker assigns a worker port and tracks the child and worker generation. The Open demo viewer runs at the existing reachable Saturn address, including hosted tenants.
- Agent HTML runs in a sandboxed opaque-origin frame. A fixed trusted viewer mediates app-scoped HTTP, SSE and WebSocket traffic; the frame gets neither management cookies nor an authorization bearer token. Normal cookies/storage, service workers and ordinary same-origin behavior are unavailable; apps may need a base-path setting. It is not a transparent arbitrary web host.
- Previews require authenticated human access. There is no public-sharing route or toggle; any public exposure must remain a separate human-only decision.
- A shared worker does not isolate demos from other agents in that worker.

### Private app origins (native and VM)

On a loopback browser, self-host previews of the default canvas open on their own origin, `http://app-<id>.localhost:<port>`; browsers resolve `*.localhost` to loopback (no DNS or TLS). Caddy sends every `*.localhost` request to Saturn, which proxies only to the registered app and refuses its own API, webhook and health routes on those hosts.

- **Capability.** Only the authenticated, same-origin `/demos/<id>/view` route mints a ticket. The app host trades it for a cookie that admits only that app, signed with a key derived only for grants and stripped before proxying, so the app never sees it.
- **Saturn credentials stay home.** Saturn cookies carry no `Domain`, so browsers never send them to an app host. App hosts and `localhost` are different sites, and API origin checks reject app-origin requests.
- **Cookie planting.** App `Set-Cookie` headers with a `Domain` are dropped. Chromium was verified to refuse `Domain=localhost` cookies set from app script; other browsers should by public-suffix handling but are untested. In open auth, a request carrying two `saturn_user` cookies is unauthenticated.
- **Containment.** Saturn replaces the app's CSP and refuses service-worker scripts, so no worker can serve pages without Saturn's headers. Each app's cookies stay on its own host, so one app cannot act on another with credentials.
- **Not an exfiltration boundary.** Images may load from any HTTPS host, so an app can send data out in an image URL.
- **Exact values** (ticket, cookie, CSP): [app previews](../saturn/docs/api/http.md#app-previews).
- **Limits.** The tab is top-level: a `SameSite=Strict` cookie is not sent inside a cross-site frame. Remote browsers, non-default canvases and hosted tenants keep the opaque viewer, where modules, cookies and storage do not work.

## Required verification

- `docker/tests/packaging-smoke.py` must run on a disposable namespace-capable Docker runner; it does not substitute for a real libkrun boot.
- `selfhost/package/verify-isolation.sh` boots a packaged launcher and an immutable candidate image on real Linux KVM or Apple Silicon HVF with isolated temporary state; missing support fails instead of skipping.

## External browser origin through the trusted proxy

- Caddy overwrites `X-Saturn-External-Proto` from server-controlled `SATURN_EXTERNAL_PROTO` (default `http` for selfhost/local HTTP). Hosted Fly tenants set it to `https` in the provisioning environment because the edge enforces HTTPS.
- The API uses that value only after validating the configured edge proof, never a client `Forwarded` or `X-Forwarded-Proto`. This keeps same-origin mutation checks working across the TLS-to-HTTP internal hop; opaque and foreign origins still fail, and client headers cannot select a different scheme.
- Provisioning source changes do not update live stacks.
