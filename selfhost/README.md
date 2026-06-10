# saturn-selfhost

Run the Saturn visualizer as a **local libkrun microVM** — the same OCI image we
deploy to Fly, booted in a microVM (libkrun standing in for Fly's Firecracker),
with persistent state on the host and the agent-unreadable `/data/state` DB
layout. This is the shell **stand-in / behavioral spec** for the eventual single
compiled executable.

## Quick start (Linux, x86_64)

```sh
./saturn-selfhost up        # build image if needed → boot → prints http://localhost:8080
./saturn-selfhost status
./saturn-selfhost logs
./saturn-selfhost down
./saturn-selfhost nuke      # delete VM + image + ~/.saturn for a clean slate
```

First run: log in (display-name, loopback — no Google), paste a provider key
(the tiers default to `kimi-k2.6`), type a goal. State persists in `~/.saturn`
across restarts; secrets persist in `~/.config/saturn-selfhost/secrets.env`.

**Requirements:** `nix` + `/dev/kvm` + hardware virtualization. The script
re-execs itself inside a pinned `nix shell` for `krunvm`/`buildah`/`skopeo`
(libkrun ≥ 1.17.4 — 1.15.x panics on kernel ≥ 6.18). Pin `SATURN_NIXPKGS` to a
commit for reproducible builds. Docker + buildx are used for the image build.

## What each step does (= what the compiled launcher will do via libkrun)

| Script step | Compiled-binary equivalent |
|---|---|
| `nix shell …#krunvm` re-exec | bundle libkrun ≥1.17.4 + libkrunfw in the artifact |
| `build-image.sh` + `skopeo copy` → containers-storage | bake the OCI image in; unpack to a rootfs on first run (the genuinely new piece) |
| `krunvm create -v ~/.saturn:/data --port` | `krun_set_root` + virtiofs data mount + `krun_set_port_map` |
| generate/persist secrets `0600` outside `/data` | same, in the app data dir |
| `--env …/data/state/…` + `/etc/hosts` seed + entrypoint | `krun_set_env` + seed `/etc/hosts`+`/etc/resolv.conf` + `krun_set_exec` |
| port-free check | same (no silent shadow by a stray `:8080` listener) |

Known shortcuts the compiled version removes: krunvm takes env via **argv**
(visible in `ps`) — the launcher will use `krun_set_env`; and we wrap the
entrypoint with a one-line `/etc/hosts` seed because krunvm doesn't auto-run the
image `ENTRYPOINT` and the guest has no `localhost` — the launcher does both
natively.

## Mac (Apple Silicon) validation

Goal: confirm the same image boots + serves + keeps the DB agent-unreadable on
**Hypervisor.framework** (a different memory path than Linux KVM, so the
kernel-6.18 finding doesn't transfer — it needs its own pass). ~15 min.

> ⚠️ Mac specifics below are best-effort (validated on Linux, not Mac yet) — flag
> anything that diverges so we fix the runbook.

1. **Install krunvm** (pulls libkrun/libkrunfw): `brew install krunvm`.
2. **Build the arm64 image natively** (Apple Silicon builds arm64 with no
   emulation). Needs Docker/Podman + this repo + the Saturn source. From the
   repo root, with the Saturn runtime at `~/projects/ams`:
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
