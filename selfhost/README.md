# saturn-selfhost

Run Saturn locally with one command. `saturn up` runs **natively** by default:
the runtime, `saturn-app-server` and Caddy start as host processes under your
user, like a local dev tool. `saturn --vm up` (or `SATURN_MODE=vm`) instead
boots the **local libkrun microVM** — the same OCI image we deploy to Fly,
booted in a microVM (libkrun standing in for Fly's Firecracker), with
persistent state on the host and the agent-unreadable `/data/state` DB layout.
The implementation lives at `crates/saturn-selfhost`.

## Desktop windows

Run `saturn` or `saturn up` to open the packaged desktop client. Relaunch to
focus an existing window or reopen one after closing the last. The runtime
keeps running until `saturn down`. **Ctrl+T** opens a new window and
**Ctrl+W** closes the current one. On macOS, **⌘T** and **⌘W** work too.
Use **Ctrl +**, **Ctrl −** or **Ctrl 0** (also ⌘ on macOS) to zoom in, out or
reset. Ctrl+scroll zooms the whole app; use Alt+scroll (Option on macOS)
to zoom the Work map. Page zoom persists across windows and launches.
Change keyboard bindings in **Settings → Keyboard Shortcuts**. Changes and resets
apply to all open Saturn windows immediately, not your browser.

- The Linux installer adds a Saturn entry for desktop menus (including drun).
  The AppImage and tarball include WebKitGTK; its sandbox needs unprivileged
  user namespaces. No system WebKit install is required. For graphics issues,
  close the desktop windows and launch with `LIBGL_ALWAYS_SOFTWARE=1 saturn`.
- On macOS, run `open "$(brew --prefix saturn)/libexec/libexec/Saturn.app"`
  and keep Saturn in the Dock. Leave the app inside the Homebrew package.
- `saturn --browser` uses your system browser. The launcher also uses it on
  WSL and when the desktop client cannot start, including unpackaged builds.
  `--no-open` or `SATURN_NO_OPEN=1` suppresses both. Linux without a display
  stays headless except on WSL.

### If the canvas freezes

Choose **Copy diagnostics** in the recovery prompt or Settings (Live updates;
Connection in the legacy UI). The native window can still offer Copy and
Reload when WebKit stops responding. Reload is manual, can lose unsaved
edits and may not take effect until WebKit responds. No report is uploaded.

The clipboard includes the latest incident across this port's windows, then
the current window's live sample history. Only incidents go to disk: up to
five in `health.bin` under `$XDG_DATA_HOME/saturn/<port>` (default
`~/.local/share/saturn/<port>`) or `~/Library/Application Support/com.zer0dot.saturn/<port>`.
If storage fails, the latest incident may only survive until exit.

- Samples cover roughly one foreground minute at five-second intervals.
  Differences in event, history update and pagination totals give rates;
  rows reflect the last history projection. WASM memory is in 64 KiB pages,
  not process RSS. Ping measures WebKit response, probe measures UI scheduling.
- A missing heartbeat and a missed render are different observations, not
  root causes. A recovered delay includes its duration. A recent pagination
  or burst marker indicates activity started, not that it caused the stall.
  Abrupt hangs can lose the last sample; not every trap reaches the error hook.
- `source` is a numeric file key, line and column. In the matching `web`
  revision run `python3 selfhost/package/resolve-ui-panic.py KEY` to locate
  the client source. Key 0 means unknown or external. A source checkout can
  include local edits; the desktop helper revision may be unknown.

## Native mode (default)

Native agents run as your UID with no VM boundary; see `ISOLATION.md`. Use
`--vm` when you need real isolation. Native mode has **no confidentiality
boundary** against those agents: `secrets.env` and the native databases stay
readable through an agent shell.

- **Bundle:** `bin/{saturn,saturn-app-server,caddy}`, the static client in
  `web/` and `saturn.native.toml`. A release launcher runs the bundle of its own
  version, `saturn-native-<version>-<os>-<arch>.tar.gz` (linux-x86_64,
  macos-aarch64), installed at `<data dir>/native/bundle/<version>`:
  the first native `up` downloads it from the matching release and verifies it
  against that release's `SHA256SUMS`, exactly like launcher self-update;
  `saturn update` fetches the new launcher's bundle. The newest other version is
  kept for rollback. Offline with no bundle installed, `up` fails and names the
  previous bundle, if any, to run via `SATURN_NATIVE_BUNDLE`.
- **Local bundle:** `SATURN_NATIVE_BUNDLE=<dir>` overrides the release bundle
  (required for development launchers). `./dev.sh` builds one at
  `target/native-bundle`; `selfhost/package/build-native-bundle.sh` builds the
  release tarball.
- **State:** `<SATURN_HOME or ~/.saturn>/native/` — `state/` (DBs), `uploads/`,
  `skills/`, `workspace/{agents,shared}`, `logs/` (`native.log` plus runtime
  logs), and the generated `saturn.toml` + `Caddyfile`. Separate from the VM's
  data image; nothing migrates between the two.
- **Processes:** a detached supervisor (pid in `<run dir>/native.pid`) runs the
  three binaries for Default. It restarts `saturn` on its canvas-import exit
  (75) and stops the stack on other Default exits. `saturn down` stops the
  whole stack, including each canvas's agent process groups.
- **Other canvases:** each registered canvas runs its own runtime and app
  server on dynamic loopback ports, including after a restart. Switching
  doesn't stop them. DBs live in `state/canvases/<id>/`, uploads and workspaces
  in `canvases/<id>/`. Login and skills are shared. Removing a canvas stops
  its pair and revokes routing; files remain on disk.
- **Ports:** the app on `--port` (default 8080, loopback plus `--bind`); the
  runtime and app server on loopback `SATURN_NATIVE_API_PORT` (3000) and
  `SATURN_NATIVE_VIZ_PORT` (3100).
- **Mode memory:** `up` records a flag-chosen or default backend in
  `<data dir>/launcher-mode` (a `SATURN_MODE` choice is never recorded), so
  `status`, `logs` and `update` act on it; `down` and `nuke` stop whichever
  backend runs. An install with a VM data image stays on the VM: `SATURN_MODE=native`
  is refused there, and only `--native` starts a separate native canvas.
- **Concurrency:** `up` holds `<run dir>/launcher.lock` for both backends, and
  `down` also reaps a native stack whose supervisor died.
- **Mounts:** `--mount` dirs are listed to agents by host path and passed to
  auto-approval as workspace-like dirs; `:ro` is refused (not enforceable).
- Import as a new canvas and `saturn tailnet` are VM-only.


## Packaged release (Linux, x86_64)

End users install the packaged build — no nix, no Docker, no root:

```sh
curl -fsSL https://raw.githubusercontent.com/Zer0dot/saturn-selfhost/main/install.sh | bash
saturn up          # native: fetches the matching native bundle on first run
saturn --vm up     # microVM: pulls the tenant image, needs /dev/kvm
```

The AppImage/tarball bundles `libkrun.so` (BLK=1 NET=1), `libkrunfw.so.5`,
`passt` (the userspace network backend), and `mkfs.ext4`/`e2fsck`/`resize2fs`
for the microVM backend; `saturn --vm up` preflights `/dev/kvm` + user-namespace availability and prints the
exact fix for anything missing. Escape hatches: `SATURN_MKFS_EXT4` /
`SATURN_E2FSCK` / `SATURN_RESIZE2FS` (explicit e2fsprogs binaries), `SATURN_PASST`
(explicit passt binary), `SATURN_FORCE_TARBALL=1` (installer skips the AppImage),
`SATURN_VERSION` / `SATURN_INSTALL_DIR` on the installer.

### Switching UIs

Published tenant images built from the production-UI integration include both
interfaces; no custom build flags are needed for a normal self-hosted release.
Native desktop windows open the new UI by default. For legacy actions, run
`saturn up --browser` (or `./dev.sh --browser` in development). Browsers
keep the legacy default; append `?ui-production=1` to open the new UI or
`&ui-production=1` if the URL already has a query. Remove the parameter and
reload to return to the legacy UI in the browser. Both interfaces use the
same backend and data.

Merging source does not change an already-published or locally cached image.
After a release containing this change is published, existing installations
can fetch it with `saturn down` and `saturn update` (respect any custom image
pin). On Linux, if your installation still uses `data.img`, follow the one-time
migration below before `saturn up`, even if you only use the Default canvas.

### One-time Linux data migration and canvas recovery

Stop the old VM and disable any service that can restart it. Install the updated
launcher and tenant image together, preserving the same data and config paths.
Run `saturn -V` and verify that **both** the launcher and cached image report the
same new release before migrating. `saturn update` can succeed at pulling the
image while warning that the launcher update failed.

```sh
saturn recover-canvas-data
saturn up
```

The recovery command refuses an image open for writing. It copies the stopped
`data.img` to a separate sparse `data-locked.img`; the original is not changed.
Keep `data.img` as an offline backup. Do not boot it with an old launcher after
adoption: the two copies no longer share updates. Keep the new image's xattrs
when making offline backups. Use an ext4, XFS, or Btrfs filesystem on a disk
owned exclusively by one host. Shared storage, remote block devices (such as
an iSCSI LUN), and parallel writable mounts are unsupported.

Subsequent Linux boots reuse the locked image and recover child canvases after a
whole-VM stop or crash, including host power loss with intact storage. Recovery
does not apply to unknown supervisor records, hosted volumes, or macOS.

### Data volume size (`--size`)

Agent state lives on a sparse ext4 image (`~/.saturn/data-locked.img` on Linux,
`data.img` on macOS; 8 GiB by default, apparent size only). Grow it with:

```sh
saturn up --size 32        # GiB; env: SATURN_DATA_SIZE_GIB
```

Growth happens offline before boot (`e2fsck -f -p` + `resize2fs`) and is
**grow-only** — a smaller value than the current image is refused. Sizing far
beyond the host's free space is on you: ext4 will happily promise space the
host can't back.

Self-host imports default to 2 GiB compressed and 25 GiB expanded. These
limits don't grow the 8 GiB image. Large imports need room for the compressed
upload, extracted files and staging work on the guest volume, plus enough free
space on the host to back the sparse image. Native mode uses the host volume
directly. Re-export with an updated Saturn if the original archive used GNU
sparse members.

### Runtime limits (`--cap`, `--tool-rounds`, `--max-concurrent`)

```sh
saturn up --cap 20            # max agents on the canvas; 0 = uncapped (env: SATURN_CAP)
saturn up --tool-rounds 250   # max tool-call rounds per agent turn (env: SATURN_TOOL_ROUNDS)
saturn up --max-concurrent 10 # max agents executing at once (env: SATURN_MAX_CONCURRENT)
```

Unset, all keep the image defaults (50 agents, 100 rounds per turn, 50
concurrent). `--max-concurrent` sets the runtime's config default — a cap saved
in the app's settings takes precedence until cleared there.

### Networking & isolation

See [the enforced core/agent boundary](ISOLATION.md) for mandatory worker
namespaces, immutable guest source, browser authority and constrained app
previews. The host/guest network described below is an additional boundary.

The guest runs on a real virtio-net device backed by host-side **passt**, not
libkrun's default TSI. This matters: under TSI the guest has no TCP stack, so a
guest `connect()` runs as a **host** connect with the address unchanged — guest
`127.0.0.1` becomes the *host* loopback, letting any guest process (an agent's
bash) reach arbitrary host-loopback services. The passt net device disables TSI
and gives the guest its own network namespace, so `127.0.0.1` stays
guest-internal. Egress (LLM/integration hosts) still works via passt's NAT, and
`http://localhost:<port>` still reaches the guest via passt's host->guest forward.
That forward binds `127.0.0.1` only, so the guest is reachable from the host, not
the LAN; passt's default guest->host loopback/global-address mappings are disabled
(`--map-host-loopback none` / `--map-guest-addr none`) so the guest can't reach
host loopback via the gateway address either.

Because that forward binds the host loopback port, `saturn up` **refuses to boot** when a
conflicting host-loopback listener already holds it (e.g. a local `./dev.sh`
Saturn on `:3000`, or a stray `dx serve`) — otherwise the host process would
shadow the guest and serve host data on the Saturn tab. Stop the conflicting
process or pass `--port <free port>`.

App previews (`publish_app`) open on a private per-app origin,
`http://app-<id>.localhost:<port>`, so ES modules, cookies and the allow-listed
CDNs work. Caddy routes `*.localhost` to Saturn, which admits only a browser
holding that app's one-time capability; see
[ISOLATION.md](ISOLATION.md#private-app-origins-native-and-vm). Browsers on
another machine (`--bind`, Tailnet) and non-default canvases get the sandboxed
in-page viewer instead, where modules, cookies and storage do not work.

### Tailnet browsers (no pairing)

- Set `SATURN_API__EXTERNAL_BASE_URL=https://<this-node>.<tailnet>.ts.net` for both
  `saturn up` and `saturn tailnet`.
- Keep `saturn tailnet` running on the host; point Tailscale Serve at the
  `unix:/…/serve.sock` backend it prints. Requires a Serve version supporting
  Unix sockets. The command never changes Serve configuration itself.
- Any remote **human-owned tailnet node** may log in by name. Funnel, tagged
  nodes, this host's own tailnet addresses and missing/offline identity fail
  closed. Local browsers keep using the launcher.
- Keep the socket directory host-only; never mount it or launcher state into
  Saturn. Direct Serve → `localhost:8080` retains browser-capability protection.
- Stop the proxy before removing a stale socket. The guest and local launcher
  remain running independently.

### Remote access (`--bind`)

The forward binds `127.0.0.1` by default, so only this host can reach it. Bind
it to a non-loopback address (e.g. your Tailscale IP, or `0.0.0.0` for every
interface) to reach Saturn from another machine — the loopback forward stays
bound too, so `http://localhost:<port>` keeps working on this host either way:

```sh
saturn up --bind 0.0.0.0        # or your interface IP; env: SATURN_BIND
```

Then open `http://<that address>:<port>` from the other machine and authorize
that exact browser origin using the operator bootstrap capability from the
trusted host. Name login alone does not grant administration. See
[human-browser authorization and the isolation contract](ISOLATION.md).
Use an encrypted/trusted network (e.g. a Tailscale tailnet); plain HTTP by itself
does not protect the capability or session on the wire.

ChatGPT (Codex) sign-in from that other machine: OpenAI redirects the consent
tab to `localhost:1455`, which is the *browser's* machine, so the tab shows a
connection error. Copy that tab's address and paste it into the "Complete" box
under Settings → Providers — it appears there while a sign-in is pending —
and Saturn finishes the sign-in from it.

### Local workspace mounts (`--mount`)

By default the guest sees no host files — agents work inside the isolated `/data`
volume. Opt in to sharing a real host directory over virtio-fs:

```sh
saturn up --mount ~/code                         # → /data/workspace/code (rw)
saturn up --mount ~/code:/data/workspace/proj    # explicit guest path
saturn up --mount ~/notes:ro                      # read-only share
saturn up --mount ~/a --mount ~/b                  # repeatable
```

Env equivalent: `SATURN_MOUNTS` (comma-separated entries of the same syntax); any
`--mount` flag replaces the env list entirely. Forms: `HOST`, `HOST:GUEST`,
`HOST:ro`, `HOST:GUEST:ro`. GUEST defaults to `/data/workspace/<basename-of-HOST>`
and must be absolute; HOST must exist and be a directory. Paths containing `:`
(or `,` via the env var) are unsupported.

> ⚠️ **This drops the microVM's file isolation for the shared directory.** Every
> `--mount` prints a loud warning on boot: agents can read (and, unless `:ro`,
> write) real host files there. The share boundary still holds against symlink
> traversal — a symlink inside the share cannot reach host files outside it. Only
> host files owned by the user running `saturn` round-trip cleanly; files owned by
> another user appear as `nobody` (65534) in the guest and are unwritable.

### Building the artifacts

- `package/build-in-docker.sh` — local clean-room build inside the pinned
  `ubuntu:22.04` (the artifact's glibc floor). Outputs to `dist/`.
- `package/build-appdir.sh` — the underlying builder (CI runs it in a
  `ubuntu:22.04` container). All version pins live in `package/versions.env`.

### Release runbook

1. Prereqs (once): public repo `Zer0dot/saturn-selfhost` exists; monorepo secret
   `SELFHOST_RELEASE_PAT` (fine-grained PAT, Contents rw on that repo only).
2. Per release: dispatch `selfhost-release.yml` with `version=X.Y.Z`
   (`dry_run=true` exercises test→build→smoke without pushing or publishing).
   It builds and smoke-boots image `:selfhost-vX.Y.Z`, creates a DRAFT GitHub
   Release `selfhost-vX.Y.Z` on the public repo (AppImage + tarballs +
   SHA256SUMS + GPL corresponding-source notes) and syncs `install.sh` there.
   Keep the ghcr package public.
3. Review the notes (edit them in the UI, but don't publish there), then run,
   from a checkout of main with `gh` logged in:
   `selfhost/publish-release.py X.Y.Z` (add `--release-id N` to pin the
   draft's release ID). It publishes that draft by ID as Latest (refusing
   anything but the draft step 2 made), dispatches `selfhost-promote.yml`
   with `version=X.Y.Z` to move `:latest` — what `saturn update` pulls —
   waits for the run, and checks that ghcr `:latest` has the digest of
   `:selfhost-vX.Y.Z`. Any failure exits
   non-zero with the state things are in and the command that retries the
   promote; re-running the script is safe and skips an already-published
   release. Caveats:
   - Nothing moves `:latest` on a schedule: a draft published from the
     GitHub UI stays off `:latest` until the script (or that dispatch) runs.
   - The script acts with your `gh` login, which needs rights to publish
     releases on Zer0dot/saturn-selfhost and to dispatch workflows on
     Zer0dot/saturn.
   - The retag runs in the `selfhost-promote.yml` workflow, not locally. If
     Actions can't run, the release is
     published, `:latest` stays put, and the script fails with the exact
     retry command; run it once Actions is available.

   Promotion never moves `:latest` to an older version; to roll back, mark the
   older release Latest and dispatch `selfhost-promote.yml` with
   `allow_downgrade=true`.

## Packaged release (macOS, Apple Silicon)

```sh
brew tap zer0dot/saturn
brew trust zer0dot/saturn   # newer brew gates third-party taps
brew install saturn
saturn up
```

**Requirements:** Apple Silicon (aarch64) + macOS 14 Sonoma or newer (the
`com.apple.security.hypervisor` entitlement path libkrun uses). Intel Macs are
unsupported.

Same isolation contract as Linux: the guest runs on a real virtio-net device —
here **gvproxy** (`krun_add_net_unixgram` + VFKIT) instead of Linux's passt — so
guest `127.0.0.1` stays guest-internal and can't reach host loopback. gvproxy's
host-access conveniences (`host.containers.internal`, gateway forwarding) are not
wired. `http://localhost:<port>` reaches the guest via gvproxy's forwarder;
`saturn up` still refuses to boot on a conflicting host-loopback listener.
`--mount` / `SATURN_MOUNTS` are unsupported on macOS: secondary virtio-fs
shares do not attach on Hypervisor.framework. Omit mounts to boot; the Linux
mount syntax above does not enable macOS workspace shares.

The tap's `Formula/saturn.rb` is CI-synced from
`selfhost/package/homebrew/Formula/saturn.rb` in this repo; it installs the signed
bundle into `libexec` and wraps `bin/saturn` with an exec-script so Homebrew never
re-signs the Mach-O.

## Dev build quick start (Linux, x86_64)

Build and run `crates/saturn-selfhost` directly inside the pinned nix devShell
(`nix develop ./selfhost`) instead of installing the packaged release:

```sh
cargo build -p saturn-selfhost --features libkrun
./target/debug/saturn-selfhost up      # pull image if needed → boot → prints http://localhost:8080
./target/debug/saturn-selfhost status
./target/debug/saturn-selfhost logs
./target/debug/saturn-selfhost down
./target/debug/saturn-selfhost nuke    # delete VM + image + ~/.saturn for a clean slate
```

First run: log in (display-name, loopback — no Google), paste a provider key
(the tiers default to `kimi-k2.6`/`kimi-k3`), type a goal. State persists in `~/.saturn`
across restarts; secrets persist in `~/.config/saturn-selfhost/secrets.env`.

**Requirements:** `nix` + `/dev/kvm` + hardware virtualization (libkrun ≥ 1.17.4
— 1.15.x panics on kernel ≥ 6.18, see `flake.nix`).

## Verify VM clock after sleep or a VPN change

Use a disposable Linux x86_64 KVM or Apple Silicon HVF installation with no real
canvas data or host shares. Record the launcher version, host OS/kernel, backend,
and image digest. On macOS use the candidate bundle, not a launcher linked to
stock libkrun: the bundled PL031 RTC must follow host realtime.

1. Boot in VM mode and check `saturn logs` for `[clock-sync:kvm]` or
   `[clock-sync:hvf]` and `host clock ready`. If KVM has no usable virtual PTP
   clock, the guest still boots but local clock repair is unavailable.
2. Start a guest shell tool in the disposable VM before each event. For example,
   `python3 -u -c 'import time; exec("for i in range(36):\n print(i, time.time(), time.monotonic(), flush=True)\n time.sleep(5)")' > clock-samples.txt`
   records a sequence number, guest Unix time, and guest monotonic time without
   a network dependency. Record host Unix time (`date +%s`) before the event,
   immediately after it, and again alongside a new guest sample.
3. Test **sleep and wake without changing the VPN**, then **VPN off/on without
   sleep**. After execution resumes, the guest should return to within 3 seconds
   of host time in the next two 5-second polls. Record clock corrections or
   source failures from `saturn logs`. Check local `/health` and guest DNS/egress
   separately: an advancing heartbeat with bad time is not a vCPU freeze; a
   failed health probe alone cannot distinguish stalled execution from a broken
   forwarding path.
4. Stop the disposable VM with `saturn down`.

## Architecture

The binary pulls the OCI image directly via `oci-client` (no
buildah/skopeo/containers-storage) and boots it via `krun-sys` FFI against
libkrun (BLK=1 NET=1) — no `krunvm` shell-out. Notable isolation properties:

- Secrets never cross argv/envp: libkrun serializes both onto the
  world-readable guest kernel cmdline (`/proc/cmdline` would leak them to the
  agent user), so env is staged as a `0600` file on a dedicated `bootenv`
  virtio-fs share, sourced then unmounted by init before any Saturn process
  starts. `krun_set_exec` gets one harmless non-secret env var (a NULL envp
  would fall back to the full host env).
- The guest has no `localhost` by default, so the entrypoint seeds
  `/etc/hosts`/`/etc/resolv.conf` and sets up guest netns before exec'ing
  Saturn.
- Networking runs over a real virtio-net device backed by passt (disables
  TSI, isolates guest loopback from the host) rather than libkrun's default
  TSI — see "Networking & isolation" above.
- `saturn up` refuses to boot when a conflicting host-loopback listener
  already holds the forwarded port, since that process would shadow the
  guest and serve host data on the Saturn tab.

## Mac (Apple Silicon) validation — krunvm spike runbook

> **Superseded for end users** by `brew install saturn` above. This remains the
> manual `krunvm` spike runbook — the boots/serves/isolation checks against the
> raw image, without the packaged launcher.

Goal: confirm the same image boots + serves + keeps the DB agent-unreadable on
**Hypervisor.framework** (a different memory path than Linux KVM, so the
kernel-6.18 finding doesn't transfer — it needs its own pass). ~15 min.

> ⚠️ Mac specifics below are best-effort (validated on Linux, not Mac yet) — flag
> anything that diverges so we fix the runbook.

1. **Install krunvm** (pulls libkrun/libkrunfw): `brew install krunvm`.
2. **Build the arm64 image natively** (Apple Silicon builds arm64 with no
   emulation). Needs Docker/Podman + this repo (the Saturn runtime is in-repo
   at `saturn/`). From the repo root:
   ```sh
   docker buildx build --tag localhost/saturn-selfhost:latest \
     --platform linux/arm64 --load .
   ```
   *(One portability fix may be needed first: `Dockerfile:122` hardcodes
   `caddy_…_linux_amd64`. Parameterize via `ARG TARGETARCH` →
   `caddy_2.8.4_linux_${TARGETARCH}` so the arm64 build pulls the arm64 Caddy.)*
3. **Import + create + boot** — mirror the Linux flow (`skopeo copy
   docker-daemon:… containers-storage:…`, then `krunvm create … --port 8080:8080
   -v ~/.saturn:/data`, then `krunvm start … -- /bin/sh -c "echo 127.0.0.1
   localhost >> /etc/hosts; …; exec /usr/local/bin/entrypoint.sh"` with the same
   `--env` set as in `saturn-selfhost`). On macOS krunvm may not need
   `buildah unshare` — try without it first.
4. **Run the checks:**
   - **Boots & serves:** `curl localhost:8080/health` → `ok`; open it, log in.
   - **Agent e2e:** paste a Kimi key, type a goal, confirm `bash` runs (proves
     in-guest toolchain + egress over HVF).
   - **Isolation:** `krunvm start saturn -- /bin/sh -c 'runuser -u agent -- head -c1 /data/state/saturn.db && echo BAD || echo denied-good'`
     → expect `denied-good`.

Report: pass/fail per check + boot time + anything Mac-specific that differed.
