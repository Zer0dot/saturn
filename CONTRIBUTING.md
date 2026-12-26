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

Open an issue, write to z@zer0dot.xyz or ask
[@zer0dots on Twitter](https://x.com/zer0dots). Report vulnerabilities
privately: [SECURITY.md](SECURITY.md).
