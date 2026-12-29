# Contributing

Bug reports, fixes and focused features are welcome. For anything larger than a
contained change, open an issue first so we can agree on the approach.

## Build and run

`./dev.sh` builds the runtime, app server and web client, then starts the stack
as your own user. Prerequisites and the VM mode: [README](README.md#run-locally).
Agents run real commands on your machine; read
[isolation](selfhost/ISOLATION.md) first.

The Rust version is pinned in `rust-toolchain.toml`. `saturn/` and `harness/`
are separate Cargo roots: run Cargo inside them.

### Test prerequisites

CI runs the full test suite on Linux and only selected tests on macOS. Besides
the Rust toolchain you need:

- A C/C++ compiler and `cmake`, to build dependencies.
- `bash`, `git`, `python3` and `mkfs.ext4` (e2fsprogs). Install them from
  your distribution: some tests call `/bin/bash`, `/usr/bin/id` and
  `/usr/bin/python3` by path.
- A checkout on ext4, XFS or Btrfs. The launcher's disk image tests refuse other
  filesystems, including a container's overlayfs.

Some tests skip themselves when a tool is missing, and say so under
`cargo test -- --nocapture`. The main ones:

| Without | Skipped |
|---|---|
| Caddy, exactly 2.8.4 | proxy boundary tests |
| A `python3` with pidfd support (a standalone one, such as uv's, can lack it) | agent namespace and launcher script tests that pin a process |
| Landlock (Linux 5.13 or later) | file sandbox enforcement tests |
| `jq` | one HTTP polling watcher test |
| `SATURN_RTK_TEST_BIN`, a path to RTK | tests against the real RTK |
| Root | target user shell tests |

CI provides them. With the `CI` variable set, a missing Caddy or pidfd fails
instead of skipping. On x86-64 Linux, `.github/scripts/install-test-caddy.sh`
installs the pinned Caddy over `/usr/local/bin/caddy` with `sudo`; elsewhere take
it from the [2.8.4 release](https://github.com/caddyserver/caddy/releases/tag/v2.8.4)
and put it first on `PATH`.

## Checks

Run what your change touches before opening a pull request. CI runs these plus
platform and isolation jobs.

```sh
# Web client, app server, launcher, supervisor
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p saturn-app-client --target wasm32-unknown-unknown -- -D warnings
cargo test --workspace

# Web client, the desktop default UI (`ui-production`)
cargo clippy -p saturn-app-client --no-default-features \
  --features web,ui-production --all-targets -- -D warnings
cargo clippy -p saturn-app-client --no-default-features \
  --features web,ui-production --target wasm32-unknown-unknown -- -D warnings
cargo test -p saturn-app-client --no-default-features --features web,ui-production

# Runtime, then the same three commands in harness/
cd saturn
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

- `python3 scripts/check.py quick --base origin/main` is a fast preflight, not the
  full set: it skips `ui-production` and runs only library tests in `saturn/` and
  `harness/`. `plan` instead of `quick` prints what CI selects.
- Client changes: read [DIOXUS.md](DIOXUS.md) first.

## Tests

- Every behaviour change ships with a Rust test. A bug fix ships with a
  regression test that fails without the fix.
- Test behaviour through public APIs, not source text. [TESTING.md](TESTING.md)
  has the rules and the shared fixtures.

## Commits and pull requests

- One-line conventional commits: `fix: keep the draft when a save fails`.
- Keep a pull request to one topic, say what changed and how you checked it, and
  update the docs it makes wrong (`saturn/docs/api/` for API changes).
- Contributions are licensed under the [MIT License](LICENSE).

## Questions

Please [open an issue](https://github.com/Zer0dot/saturn/issues) first. If your
question doesn't fit one, write to z@zer0dot.xyz or ask
[@zer0dots on Twitter](https://x.com/zer0dots). Report vulnerabilities
privately: [SECURITY.md](SECURITY.md).
