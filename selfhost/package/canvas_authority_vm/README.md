# Private packaged canvas-authority check

Manual opt-in only. This is a verification lane, **not** a release workflow or
permission to run one. Product fixes and the browser driver belong to the P7
owner. Do not run this in parallel with another packaged proof for the candidate.

## Ready-to-dispatch interface (separate authorization required)

1. Integrate this harness and `scripts/selfhost-canvas-authority-smoke.cjs` with
   the reviewed P7 source. Keep the PR draft until its independent review/gates.
2. GitHub must first register this **new workflow on the default branch**.
   Do not require a premerge `workflow_dispatch` of an unregistered file.
3. Once separately authorized, dispatch `selfhost-canvas-authority-vm.yml` from
   that default workflow with `candidate_sha` equal to the **full literal reviewed
   composed 40-character SHA**. A version, tag, PR number, moving branch or short
   SHA is not accepted. The candidate must contain this harness and the driver.
   Capture both workflow SHA and candidate SHA; they are separate identities.
4. One `packaged-authority` job runs on disposable `ubuntu-24.04` Linux amd64.
   No automatic retries or second matrix leg. Read-only `contents` permission,
   no repository/registry/provider credentials, GHCR push, release, tag, channel
   change, install onto an external host, or deployment. The browser opts into
   `ui-production=1`; it does not change the installed UI default.

## Actual path

Before installing tools, the disposable GitHub-hosted runner prints available
bytes on the build filesystem before and after removing the four preinstalled
SDK paths allowlisted by `ci.yml` (.NET, Android, GHC and CodeQL). No workspace or
credential paths are removed. The job requires accessible `/dev/kvm`, user
namespaces, Docker/buildx, at least 32 GiB free disk and 4 GiB available RAM
**before** heavy builds. Insufficient space still fails preflight; there is no
larger/paid runner fallback. Budget: at most 120 minutes,
one cold single-architecture guest build, one packaged-launcher build, one boot,
one browser proof. Dependencies require normal public build downloads; no live
provider interaction is part of acceptance.

The canonical Docker `tenant` target uses open-auth flags and the production
UI feature, exporting a same-job gzip OCI archive. A fresh loopback-only HTTPS
registry receives it via skopeo. A generated one-day CA/server certificate is
trusted only by this job's clients (`SSL_CERT_FILE` for the unmodified launcher;
a separate CA-only `--cert-dir` for skopeo, excluding all private keys). TLS
verification is never disabled. The code validates
single-platform manifest/config digests, amd64/linux, source revision and codecs,
then passes an immutable **manifest digest**, not its local staging tag, to the
launcher. No HTTP transport/product import patch is needed.

The canonical `build-appdir.sh` builds the tarball inside Ubuntu 22.04, preserving
the packaged glibc floor and bundled libkrun/libkrunfw/passt path. Its extracted
`AppRun up` boots the actual guest with a fresh private HOME/config/cache/runtime/
data directory, generated launcher credentials, 8 GiB disposable data disk,
2 vCPUs and 3072 MiB VM RAM. No host credentials, mounts or provider OAuth are
forwarded. A job-local `xdg-open` captures the **actual** launcher URL privately
(0600, exclusive creation), without manufacturing/replacing its operator token.
`localhost` matches the launcher's canonical origin; bind remains 127.0.0.1.

The owner-provided driver is invoked once:

```
node scripts/selfhost-canvas-authority-smoke.cjs \
  --base-url http://localhost:PORT \
  --initial-url-file PRIVATE_FILE --receipt PRIVATE_JSON
```

It must return schema 1, `passed: true`, numeric Chromium version, the served
WASM SHA256, and exactly these true boolean checks:

- `launcher_default`, `default_protected`, `create_and_switch`
- `child_scoped_grant`, `child_protected`, `github_unconfigured_domain_gate`
- `reload_new_tab_direct`, `second_canvas_isolation`, `invite_member_only`
- `default_retained`

Missing, skipped, false, nonboolean or unexpected checks fail closed. The served
WASM hash must match the one bundle in the actual pulled rootfs. This tests the
unconfigured GitHub domain gate, not live GitHub credentials or a configured
provider. It is Linux packaged-local authority proof, not macOS/Windows/Tailnet,
WebSocket, released-image installation or publication proof.

## Evidence and teardown

Only a closed sanitized receipt is uploaded (7-day retention). It records exact
candidate/workflow/run/attempt identities, completed checks, Chromium, image
manifest/config digests, OCI archive/launcher tarball/binary/fixture hashes and
sizes, served WASM hash, phase and cleanup result. The artifact step separately
asserts its immutable artifact ID and SHA256 in the job summary. Review both;
an uploaded failure receipt is **not** PASS. Private command/browser/registry
logs, fragment URLs, cookies, credentials, stores, registry and VM state are not
uploaded. Private build output is intentionally not streamed into Actions logs.

A finally handler plus an always-run cleanup step shuts down only this attempt's
VM/registry/builder/container and removes owned temporary state. Hard runner
termination can bypass in-process cleanup; GitHub disposes the runner. TLS,
Docker, resource, boot and browser failures are blockers, not grounds to run
another public lane or claim the original synthetic fixture cleared packaging.

Local inexpensive checks (no Docker/KVM/build/boot):

```
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover \
  -s selfhost/package/canvas_authority_vm -p 'test_*.py'
```
