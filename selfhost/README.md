# saturn-selfhost

Run Saturn locally with one command (launcher: `crates/saturn-selfhost`).

- `saturn up` runs **natively** (default): the runtime, `saturn-app-server` and Caddy start as host processes under your user.
- `saturn --vm up` (or `SATURN_MODE=vm`) boots the **local libkrun microVM**: the published OCI image, with persistent host state and the agent-unreadable `/data/state` DB layout.
- Read [ISOLATION.md](ISOLATION.md) before choosing.
- The web client loads its fonts from Google Fonts. Without that connection it uses your system's fonts.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/Zer0dot/saturn/main/selfhost/package/install.sh | bash
~/.local/bin/saturn up
```

The first start downloads the matching native bundle, or with `saturn --vm up` the published image. The short `saturn` needs `~/.local/bin` on your `PATH`; it isn't on a new Mac's, so run the line the installer prints.

| Platform | Notes |
|---|---|
| Linux x86_64 | No nix, Docker or root. `--vm` needs `/dev/kvm` |
| macOS 14+ on Apple Silicon | No root. Installs to `~/.local/share/saturn-selfhost` and adds `~/Applications/Saturn.app`. Intel Macs unsupported |

- `saturn update` replaces the launcher in place, after checking it against the release's `SHA256SUMS`.
- The Linux AppImage/tarball bundles `libkrun.so` (BLK=1 NET=1), `libkrunfw.so.5`, `passt` and `mkfs.ext4`/`e2fsck`/`resize2fs`. `saturn --vm up` preflights `/dev/kvm` and user namespaces and prints the exact fix for anything missing.
- Escape hatches: `SATURN_MKFS_EXT4` / `SATURN_E2FSCK` / `SATURN_RESIZE2FS` / `SATURN_PASST` (explicit binaries); installer `SATURN_FORCE_TARBALL=1` (Linux: skip the AppImage), `SATURN_VERSION`, `SATURN_INSTALL_DIR`.
- macOS: `--vm` needs the `com.apple.security.hypervisor` entitlement in the launcher's ad-hoc signature. Do not re-sign, strip or edit the installed files. The release is not notarized, so Gatekeeper blocks an archive downloaded with a browser; use the command above.
- Moving from the old Homebrew package: run the command above, then `brew uninstall saturn`. Canvases and keys stay. Re-add Saturn to the Dock from `~/Applications`.

### Uninstall

Close every Saturn window, then stop Saturn:

```sh
~/.local/bin/saturn down
```

To also delete every canvas and saved key, run this before removing the files:

```sh
~/.local/bin/saturn nuke
```

Then remove the program and the desktop window's profile (its login cookies, cache and diagnostics).

macOS:

```sh
rm -rf ~/.local/bin/saturn ~/.local/share/saturn-selfhost ~/Applications/Saturn.app ~/Library/Caches/saturn-selfhost
rm -rf ~/Library/Application\ Support/com.zer0dot.saturn ~/Library/{WebKit,Caches,HTTPStorages}/com.zer0dot.saturn
rm -rf ~/Library/HTTPStorages/com.zer0dot.saturn.binarycookies ~/Library/Preferences/com.zer0dot.saturn.plist
```

Linux:

```sh
rm -rf ~/.local/bin/saturn ~/.local/share/saturn-selfhost ~/.cache/saturn-selfhost
rm -rf ~/.local/share/saturn ~/.local/share/saturn-window ~/.cache/saturn-window
rm -f ~/.local/share/applications/saturn.desktop ~/.local/share/icons/hicolor/scalable/apps/saturn.svg
```

## Desktop windows

- `saturn` or `saturn up` opens the packaged desktop client; relaunch to focus a window or reopen one after closing the last. The runtime keeps running until `saturn down`.
- **Ctrl+T** new window, **Ctrl+W** close it (also ⌘ on macOS). **Ctrl +** / **Ctrl −** / **Ctrl 0** zoom (also ⌘). Ctrl+scroll zooms the app; Alt+scroll (Option) zooms the Work map. Page zoom persists across windows and launches.
- Rebind keys in **Settings → Keyboard Shortcuts**; changes apply to all open Saturn windows immediately, not your browser.
- Linux: the installer adds a desktop-menu entry (including drun). The AppImage/tarball include WebKitGTK (its sandbox needs unprivileged user namespaces). For graphics issues, close the windows and run `LIBGL_ALWAYS_SOFTWARE=1 saturn`.
- macOS: open Saturn from Spotlight or `~/Applications`. That app only starts the installed launcher, so it needs no update of its own. The first start shows nothing until its download ends; run `saturn up` in a terminal to watch it. Agents get the `PATH` of whatever started Saturn; from Spotlight or Finder that is the system's plus Homebrew, `~/.local/bin` and `~/.cargo/bin`.
- `saturn --browser` uses your system browser, as does the launcher on WSL and whenever the desktop client cannot start (including unpackaged builds). `--no-open` or `SATURN_NO_OPEN=1` suppresses both. Linux without a display stays headless except on WSL.

### Switching UIs

- Published images include both interfaces; no custom build flags needed.
- Desktop windows open the new UI. For legacy actions run `saturn up --browser` (`./dev.sh --browser` in development).
- Browsers default to legacy: append `?ui-production=1` (or `&ui-production=1` after an existing query) for the new UI; remove it and reload to go back. Both use the same backend and data.

### If the canvas freezes

Choose **Copy diagnostics** in the recovery prompt or Settings (Live updates; Connection in the legacy UI). The native window can still offer Copy and Reload when WebKit stops responding; Reload is manual, can lose unsaved edits and may not act until WebKit responds. Nothing is uploaded.

- The clipboard holds the latest incident across this port's windows, then the current window's live samples. Only incidents go to disk: up to five in `health.bin` under `$XDG_DATA_HOME/saturn/<port>` (default `~/.local/share/saturn/<port>`) or `~/Library/Application Support/com.zer0dot.saturn/<port>`. If storage fails, the latest incident may survive only until exit.
- Samples cover about one foreground minute at 5 s intervals. Differences in event, history-update and pagination totals give rates; rows reflect the last history projection. WASM memory is in 64 KiB pages, not process RSS. Ping measures WebKit response; probe measures UI scheduling.
- A missing heartbeat and a missed render are observations, not root causes. A recovered delay includes its duration. A recent pagination or burst marker means activity started, not that it caused the stall. Abrupt hangs can lose the last sample; not every trap reaches the error hook.
- `source` is a numeric file key, line and column. In the matching `web` revision run `python3 selfhost/package/resolve-ui-panic.py KEY` to locate the client source. Key 0 means unknown or external. A source checkout can include local edits; the desktop helper revision may be unknown.

## Native mode (default)

Native agents run as your UID with no VM boundary and **no confidentiality boundary**: `secrets.env` and the native databases stay readable through an agent shell ([ISOLATION.md](ISOLATION.md#native-mode)). Use `--vm` for real isolation.

| Topic | Behavior |
|---|---|
| Bundle | `bin/{saturn,saturn-app-server,caddy}`, static client in `web/`, `saturn.native.toml`. A release launcher runs the bundle of its own version (`saturn-native-<version>-<os>-<arch>.tar.gz`, linux-x86_64 / macos-aarch64) from `<data dir>/native/bundle/<version>`. The first native `up` downloads it from the matching release and verifies it against that release's `SHA256SUMS`; `saturn update` fetches the new launcher's bundle. The newest other version is kept for rollback. Offline with no bundle, `up` fails and names the previous bundle, if any, to run via `SATURN_NATIVE_BUNDLE` |
| Local bundle | `SATURN_NATIVE_BUNDLE=<dir>` overrides the release bundle (required for development launchers). `./dev.sh` builds one at `target/native-bundle`; `selfhost/package/build-native-bundle.sh` builds the release tarball |
| State | `<SATURN_HOME or ~/.saturn>/native/`: `state/` (DBs), `uploads/`, `skills/`, `workspace/{agents,shared}`, `logs/` (`native.log` + runtime logs), generated `saturn.toml` + `Caddyfile`. Separate from the VM data image; nothing migrates between them |
| Processes | A detached supervisor (pid in `<run dir>/native.pid`) runs the three binaries for Default. It restarts `saturn` on its canvas-import exit (75) and stops the stack on other Default exits. `saturn down` stops everything, including each canvas's agent process groups |
| Other canvases | Each registered canvas runs its own runtime and app server on dynamic loopback ports, including after a restart; switching doesn't stop them. DBs in `state/canvases/<id>/`, uploads and workspaces in `canvases/<id>/`; login and skills are shared. Removing a canvas stops its pair and revokes routing; files stay on disk |
| Ports | App on `--port` (default 8080, loopback plus `--bind`); runtime and app server on loopback `SATURN_NATIVE_API_PORT` (3000) and `SATURN_NATIVE_VIZ_PORT` (3100) |
| Mode memory | `up` records a flag-chosen or default backend in `<data dir>/launcher-mode` (a `SATURN_MODE` choice is never recorded), so `status`, `logs` and `update` act on it; `down` and `nuke` stop whichever backend runs. An install with a VM data image stays on the VM: `SATURN_MODE=native` is refused and only `--native` starts a separate native canvas |
| Concurrency | `up` holds `<run dir>/launcher.lock` for both backends; `down` also reaps a native stack whose supervisor died |
| Mounts | `--mount` dirs are listed to agents by host path and passed to auto-approval as workspace-like dirs; `:ro` is refused (not enforceable) |
| VM-only | Import as a new canvas; `saturn tailnet` |

## Options

| Command | Effect | Env |
|---|---|---|
| `saturn up --size 32` | Data image GiB, grow-only | `SATURN_DATA_SIZE_GIB` |
| `saturn up --cap 20` | Max agents on the canvas; 0 = uncapped | `SATURN_CAP` |
| `saturn up --tool-rounds 250` | Max tool-call rounds per agent turn | `SATURN_TOOL_ROUNDS` |
| `saturn up --max-concurrent 10` | Max agents executing at once | `SATURN_MAX_CONCURRENT` |
| `saturn up --bind 0.0.0.0` | Extra non-loopback forward | `SATURN_BIND` |
| `saturn up --mount ~/code` | Share a host dir (see below) | `SATURN_MOUNTS` |

- Unset limits keep the image defaults (50 agents, 100 rounds per turn, 50 concurrent). `--max-concurrent` sets the config default; a cap saved in app settings wins until cleared there.
- **Data image:** agent state lives on a sparse ext4 image (`~/.saturn/data-locked.img` on Linux, `data.img` on macOS; 8 GiB by default, apparent size only). Growth runs offline before boot (`e2fsck -f -p` + `resize2fs`) and is **grow-only**: a smaller value is refused. Sizing beyond the host's free space is on you; ext4 will promise space the host can't back.
- **Imports** default to 2 GiB compressed and 25 GiB expanded; these limits do not grow the image. Large imports need room on the guest volume for the upload, extracted files and staging, plus host space to back the sparse image. Native mode uses the host volume directly. Re-export with an updated Saturn if the archive used GNU sparse members.

## Upgrading and Linux canvas recovery

Merging source does not change a published or cached image. Fetch a release with `saturn down` and `saturn update`.

- Image: `ghcr.io/zer0dot/saturn:latest`, or whatever `SATURN_IMAGE` / `--image` names. The retired `ghcr.io/zer0dot/saturn-tenant:latest` is replaced by the default.

On Linux, an installation still on `data.img` needs this one-time migration before `saturn up`, even with only the Default canvas:

1. Stop the old VM and disable any service that can restart it.
2. Install the updated launcher and image together, keeping the same data and config paths.
3. Run `saturn -V` and confirm **both** launcher and cached image report the same new release (`saturn update` can pull the image while warning that the launcher update failed).
4. `saturn recover-canvas-data`, then `saturn up`.

- The recovery command refuses an image open for writing. It copies the stopped `data.img` to a separate sparse `data-locked.img`; the original is unchanged. Keep `data.img` as an offline backup, but never boot it with an old launcher after adoption: the copies no longer share updates.
- Keep the new image's xattrs in offline backups. Use ext4, XFS or Btrfs on a disk owned by one host; shared storage, remote block devices (e.g. iSCSI LUNs) and parallel writable mounts are unsupported.
- Later Linux boots reuse the locked image and recover child canvases after a whole-VM stop or crash, including host power loss with intact storage. Recovery does not cover unknown supervisor records or macOS.

## VM networking and access

See [ISOLATION.md](ISOLATION.md) for worker namespaces, immutable guest source, browser authority and app previews; the host/guest network below is an additional boundary.

| Topic | Behavior |
|---|---|
| Network device | A real virtio-net device backed by host-side **passt** (Linux) or **gvproxy** (macOS, `krun_add_net_unixgram` + VFKIT), so guest `127.0.0.1` stays guest-internal. libkrun's default TSI would turn it into the *host* loopback and expose host services to every agent |
| Egress | LLM and integration hosts work through NAT. passt's guest→host mappings are off (`--map-host-loopback none`, `--map-guest-addr none`); gvproxy's host-access conveniences (`host.containers.internal`, gateway forwarding) are not wired. Only the launcher can add or change port forwards |
| Ingress | `http://localhost:<port>` reaches the guest through a forward bound to host `127.0.0.1` only (not LAN) |
| Port conflicts | `saturn up` **refuses to boot** while another host-loopback listener holds the port (a local `./dev.sh`, a stray `dx serve`): that process would shadow the guest. Stop it or pass `--port <free port>` |
| Boot | The launcher pulls the image with `oci-client` (no buildah/skopeo) and boots it through `krun-sys` FFI (BLK=1 NET=1), without `krunvm` |
| Secrets at boot | Never in argv/envp, which libkrun puts on the world-readable guest kernel cmdline. Env is a `0600` file on a dedicated `bootenv` virtio-fs share, sourced then unmounted by init before any Saturn process starts. `krun_set_exec` gets one harmless env var: a NULL envp would pass the full host env |

### App previews

- `publish_app` previews open on a private origin, `http://app-<id>.localhost:<port>`: ES modules, cookies and the allow-listed CDNs work ([how it is guarded](ISOLATION.md#private-app-origins-native-and-vm)).
- Browsers on another machine (`--bind`, Tailnet) and non-default canvases get the sandboxed in-page viewer, where they do not.

### Tailnet browsers (no pairing)

- Set `SATURN_API__EXTERNAL_BASE_URL=https://<this-node>.<tailnet>.ts.net` for both `saturn up` and `saturn tailnet`.
- Keep `saturn tailnet` running on the host and point Tailscale Serve at the `unix:/…/serve.sock` backend it prints (needs a Serve version with Unix-socket support). It never changes Serve configuration itself.
- Any remote **human-owned tailnet node** may log in by name. Funnel, tagged nodes, this host's own tailnet addresses and missing/offline identity fail closed. Local browsers keep using the launcher.
- Keep the socket directory host-only; never mount it or launcher state into Saturn. Direct Serve → `localhost:8080` keeps browser-capability protection.
- Stop the proxy before removing a stale socket; the guest and local launcher keep running independently.

### Remote access (`--bind`)

- The forward binds `127.0.0.1` by default. `--bind <addr>` (e.g. your Tailscale IP, or `0.0.0.0`) adds a non-loopback forward; `http://localhost:<port>` keeps working on this host.
- From the other machine open `http://<that address>:<port>` and authorize that exact browser origin with the operator bootstrap capability from the trusted host; name login alone grants no administration ([ISOLATION.md](ISOLATION.md#human-browsers-and-remote-access)).
- Use an encrypted/trusted network (e.g. a tailnet); plain HTTP does not protect the capability or session on the wire.
- ChatGPT (Codex) sign-in from another machine: OpenAI redirects the consent tab to `localhost:1455` on the *browser's* machine, so it shows a connection error. Paste that tab's address into the **Complete** box under Settings → Providers (shown while a sign-in is pending) and Saturn finishes the sign-in.

### Local workspace mounts (`--mount`, Linux VM)

By default the guest sees no host files; agents work inside the isolated `/data` volume. `--mount` shares a host directory over virtio-fs:

```sh
saturn up --mount ~/code                         # → /data/workspace/code (rw)
saturn up --mount ~/code:/data/workspace/proj    # explicit guest path
saturn up --mount ~/notes:ro                     # read-only share
saturn up --mount ~/a --mount ~/b                # repeatable
```

- Forms: `HOST`, `HOST:GUEST`, `HOST:ro`, `HOST:GUEST:ro`. GUEST defaults to `/data/workspace/<basename-of-HOST>` and must be absolute; HOST must be an existing directory. Paths containing `:` (or `,` via env) are unsupported.
- `SATURN_MOUNTS` takes comma-separated entries; any `--mount` flag replaces the env list.
- ⚠️ **This drops the microVM's file isolation for the shared directory.** Every `--mount` prints a warning on boot: agents can read (and, unless `:ro`, write) real host files there. Symlinks inside the share still cannot reach host files outside it. Only files owned by the user running `saturn` round-trip cleanly; others appear as `nobody` (65534) and are unwritable.
- macOS: `--mount` / `SATURN_MOUNTS` are unsupported (secondary virtio-fs shares do not attach on Hypervisor.framework). Omit mounts to boot.

## Dev build (Linux x86_64)

Inside the pinned devShell (`nix develop ./selfhost`; needs `/dev/kvm` and libkrun ≥ 1.17.4, since 1.15.x panics on kernel ≥ 6.18):

```sh
cargo build -p saturn-selfhost --features libkrun
./target/debug/saturn-selfhost up      # pull image if needed → boot → http://localhost:8080
./target/debug/saturn-selfhost status
./target/debug/saturn-selfhost logs
./target/debug/saturn-selfhost down
./target/debug/saturn-selfhost nuke    # delete VM + image + ~/.saturn
```

First run: log in by display name, paste a provider key (tiers default to `kimi-k2.6`/`kimi-k3`), type a goal. State persists in `~/.saturn`; secrets in `~/.config/saturn-selfhost/secrets.env` (macOS: `~/Library/Application Support/saturn-selfhost/secrets.env`).

## Building and releasing (maintainers)

- `package/build-in-docker.sh`: clean-room build inside pinned `ubuntu:22.04` (the artifact's glibc floor), output in `dist/`. `package/build-appdir.sh` is the underlying builder (CI runs it in `ubuntu:22.04`). Version pins live in `package/versions.env`.
- `package/third-party-notices.sh` writes the Rust crate licenses into every bundle. A crate whose license `package/about.toml` does not accept fails the build, so dry-run the release workflow (or label the PR `release-check`) after a dependency change. `package/go-notices.py` does the same for the Go modules in Caddy and gvproxy, and `package/check-licenses.sh` fails a bundle that lacks a notice.
- `package/image-notices.sh` runs the same generator inside the image build, plus RTK. The image keeps the result with the Caddy and GitHub CLI notices in `/usr/share/licenses/saturn`, and its build fails without them.
- Prereq (once): the ghcr package `saturn` must be public before step 3; the publish script refuses otherwise. A new ghcr package starts private.
- `package/install.sh` is served from `main`, so an edit reaches users on merge: it must always work with the published Latest release.

1. Dispatch `selfhost-release.yml` with `version=X.Y.Z` (`dry_run=true` runs test→build→smoke without pushing or publishing). It builds and smoke-boots image `:selfhost-vX.Y.Z`, tags the source commit `selfhost-vX.Y.Z` and creates a DRAFT release for it (AppImage, tarballs, SHA256SUMS, licenses and corresponding-source notes).
2. Review the notes (edit in the UI, but don't publish there).
3. From a checkout of main with `gh` logged in, run `selfhost/publish-release.py X.Y.Z` (`--release-id N` pins the draft). It publishes that draft by ID as Latest (refusing anything but the step-1 draft), dispatches `selfhost-promote.yml` with `version=X.Y.Z` to move `:latest` (what `saturn update` pulls), waits, and checks that ghcr `:latest` has the digest of `:selfhost-vX.Y.Z`. Failures exit non-zero with the current state and the retry command; rerunning is safe and skips an already-published release.

- Nothing moves `:latest` on a schedule: a draft published from the GitHub UI stays off `:latest` until the script (or that dispatch) runs.
- The script uses your `gh` login, which needs rights to publish releases and dispatch workflows on `Zer0dot/saturn`.
- The retag runs in `selfhost-promote.yml`, not locally. If Actions can't run, the release is published, `:latest` stays put, and the script prints the retry command.
- Promotion never moves `:latest` to an older version. To roll back, mark the older release Latest and dispatch `selfhost-promote.yml` with `allow_downgrade=true`.

## Verify VM clock after sleep or a VPN change

Use a disposable Linux x86_64 KVM or Apple Silicon HVF install with no real canvas data or host shares. Record launcher version, host OS/kernel, backend and image digest. On macOS use the candidate bundle, not a launcher linked to stock libkrun: the bundled PL031 RTC must follow host realtime.

1. Boot in VM mode; `saturn logs` should show `[clock-sync:kvm]` or `[clock-sync:hvf]` and `host clock ready`. Without a usable KVM virtual PTP clock the guest still boots but local clock repair is unavailable.
2. Before each event, start a guest shell tool in the disposable VM, e.g. `python3 -u -c 'import time; exec("for i in range(36):\n print(i, time.time(), time.monotonic(), flush=True)\n time.sleep(5)")' > clock-samples.txt` (sequence, guest Unix time, guest monotonic time; no network). Record host `date +%s` before the event, right after it, and with a new guest sample.
3. Test **sleep/wake without a VPN change**, then **VPN off/on without sleep**. After execution resumes, the guest should be within 3 s of host time in the next two 5 s polls. Record clock corrections or source failures from `saturn logs`. Check local `/health` and guest DNS/egress separately: an advancing heartbeat with bad time is not a vCPU freeze, and a failed health probe alone cannot tell stalled execution from a broken forward.
4. `saturn down`.
