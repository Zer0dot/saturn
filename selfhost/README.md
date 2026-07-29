# saturn-selfhost

Run the Saturn visualizer as a **local libkrun microVM** — the same OCI image we
deploy to Fly, booted in a microVM (libkrun standing in for Fly's Firecracker),
with persistent state on the host and the agent-unreadable `/data/state` DB
layout. The compiled engine lives at `crates/saturn-selfhost`; the shell script
here remains its **behavioral spec**.

## Packaged release (Linux, x86_64)

End users install the packaged build — no nix, no Docker, no root:

```sh
curl -fsSL https://raw.githubusercontent.com/Zer0dot/saturn-selfhost/main/install.sh | bash
saturn up
```

The AppImage/tarball bundles `libkrun.so` (BLK=1 NET=1), `libkrunfw.so.5`,
`passt` (the userspace network backend), and `mkfs.ext4`/`e2fsck`/`resize2fs`;
`saturn up` preflights `/dev/kvm` + user-namespace availability and prints the
exact fix for anything missing. Escape hatches: `SATURN_MKFS_EXT4` /
`SATURN_E2FSCK` / `SATURN_RESIZE2FS` (explicit e2fsprogs binaries), `SATURN_PASST`
(explicit passt binary), `SATURN_FORCE_TARBALL=1` (installer skips the AppImage),
`SATURN_VERSION` / `SATURN_INSTALL_DIR` on the installer.

### Data volume size (`--size`)

Agent state lives on a sparse ext4 image (`~/.saturn/data.img`, 8 GiB by
default — apparent size only; host blocks are consumed as written). Grow it
with:

```sh
saturn up --size 32        # GiB; env: SATURN_DATA_SIZE_GIB
```

Growth happens offline before boot (`e2fsck -f -p` + `resize2fs`) and is
**grow-only** — a smaller value than the current image is refused. Sizing far
beyond the host's free space is on you: ext4 will happily promise space the
host can't back.

### Runtime limits (`--cap`, `--tool-rounds`)

```sh
saturn up --cap 20           # max agents on the canvas; 0 = uncapped (env: SATURN_CAP)
saturn up --tool-rounds 250  # max tool-call rounds per agent turn (env: SATURN_TOOL_ROUNDS)
```

Unset, both keep the image defaults (50 agents, 100 rounds per turn).

### Networking & isolation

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
2. Per release: dispatch `tenant-image.yml` with tag `selfhost-vX.Y.Z` (the
   image ref the release notes pin), make sure the ghcr package is public, then
   dispatch `selfhost-release.yml` with `version=X.Y.Z`. Use `dry_run=true` to
   exercise test→build→smoke without publishing.
3. The workflow creates GitHub Release `selfhost-vX.Y.Z` on the public repo
   (AppImage + tarball + SHA256SUMS + GPL corresponding-source notes) and syncs
   `install.sh` there.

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
`--mount` / `SATURN_MOUNTS` work identically (same syntax, same isolation
caveats).

The tap's `Formula/saturn.rb` is CI-synced from
`selfhost/package/homebrew/Formula/saturn.rb` in this repo; it installs the signed
bundle into `libexec` and wraps `bin/saturn` with an exec-script so Homebrew never
re-signs the Mach-O.

## Reference script quick start (Linux, x86_64)

```sh
./saturn-selfhost up        # build image if needed → boot → prints http://localhost:8080
./saturn-selfhost status
./saturn-selfhost logs
./saturn-selfhost down
./saturn-selfhost nuke      # delete VM + image + ~/.saturn for a clean slate
```

First run: log in (display-name, loopback — no Google), paste a provider key
(the tiers default to `kimi-k2.6`/`kimi-k3`), type a goal. State persists in `~/.saturn`
across restarts; secrets persist in `~/.config/saturn-selfhost/secrets.env`.

**Requirements:** `nix` + `/dev/kvm` + hardware virtualization. The script
re-execs itself inside a pinned `nix shell` for `krunvm`/`buildah`/`skopeo`
(libkrun ≥ 1.17.4 — 1.15.x panics on kernel ≥ 6.18). Pin `SATURN_NIXPKGS` to a
commit for reproducible builds. Docker + buildx are used for the image build.

## What each step does (= what the compiled launcher will do via libkrun)

| Script step | Compiled-binary equivalent |
|---|---|
| `nix shell …#krunvm` re-exec | bundle libkrun ≥1.17.4 (BLK=1 NET=1) + libkrunfw + passt in the artifact |
| `build-image.sh` + `skopeo copy` → containers-storage | bake the OCI image in; unpack to a rootfs on first run (the genuinely new piece) |
| `krunvm create -v ~/.saturn:/data --port` | `krun_set_root` + virtiofs data mount + `krun_add_net_unixstream` (passt, disables TSI) + passt `-t` host->guest forward |
| generate/persist secrets `0600` outside `/data` | same, in the app data dir |
| `--env …/data/state/…` + `/etc/hosts` seed + entrypoint | staged `0600` env file on a `bootenv` virtio-fs share, sourced-then-unmounted by init + seed `/etc/hosts`+`/etc/resolv.conf` + guest netns setup + `krun_set_exec` |
| port-free check | refuses boot on a conflicting host-loopback listener (the forwarded host port would shadow the guest) |

Known shortcuts the compiled version removes: krunvm takes env via **argv**
(visible in `ps`) — the launcher delivers env over a dedicated `bootenv`
virtio-fs share, never argv/envp (libkrun serializes both onto the world-readable
guest kernel cmdline, where `/proc/cmdline` would leak the secrets to the agent
user); the init preamble mounts the share, sources the `0600` env file, and
unmounts it before any Saturn process starts. `krun_set_exec` gets one harmless
non-secret env var (a NULL envp would fall back to the full host env). We also
wrap the entrypoint with a one-line `/etc/hosts` seed because krunvm doesn't
auto-run the image `ENTRYPOINT` and the guest has no `localhost` — the launcher
does both natively.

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
   PLATFORM=linux/arm64 NO_PUSH=1 IMAGE_REPO=localhost/saturn-selfhost IMAGE_TAG=latest \
     ./scripts/build-image.sh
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
