# Packaged VM helpers

Shared by `.github/workflows/selfhost-canvas-recovery.yml` and `../verify-canvas-recovery.py`.

- `run.py --capacity-stage prepare|admit --expected-sha SHA --workflow-sha SHA`: runner admission before the exact-head OCI build.
  - Runs only on a GitHub-hosted Ubuntu 24.04 x86_64 runner. `prepare` snapshots `/`, `RUNNER_TEMP` and Docker's data root, removes a fixed list of unused preloaded SDKs (≤480 s), and snapshots again; `admit` re-measures after tool setup.
  - Fails closed on an unknown or changed filesystem layout, or less than **40 GiB** available on any measured filesystem after setup.
  - Writes a schema-1 receipt (`canvas-authority-capacity.json` in `RUNNER_TEMP`) bound to the candidate/workflow SHAs and run/attempt; only status `admitted` permits the build.
- `run.py` also provides the disposable launcher helpers (`launcher_env`, `tls_registry`, `port`, `wait_for`, `output`) that `verify-canvas-recovery.py` imports.
- `protocol.py`: literal 40-character SHA checks, single-platform image manifest/config validation, atomic private JSON receipts.

Local tests (no Docker, KVM, build or boot):

```
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover \
  -s selfhost/package/canvas_authority_vm -p 'test_*.py'
```
