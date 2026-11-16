# Probe fixtures

`pre-user-store/` is a canvas database (as a text dump) and its skills directory,
written by the runtime at fa1772e7, before the user store existed. It holds one
user, one provider key, one GitHub token and one skill; the secrets are fake and
sealed under the public test key in `two_runtime_probe.py`.

To record it again, check out the commit to record from, make `two_runtimes` in
`packaging-smoke.py` pass `--make-fixture` to the probe, run the boundary job, and
unpack the base64 tarball printed between `FIXTURE-BEGIN` and `FIXTURE-END` here.
