# Saturn App

Saturn App — web-based real-time visualizer for Saturn agent swarms. Dioxus 0.7 WASM client + Axum server (Cargo workspace).

## Architecture

Two crates: `saturn-app-client` (UI, talks to Saturn at localhost:3000 via REST + SSE) and `saturn-app-server` (multiplayer presence + static asset host).

## Build / Run

Agent-capable development runs the complete stack in the packaged managed VM:

```sh
SATURN_VM_LAUNCHER=/path/to/packaged/saturn ./dev.sh
# Optional Linux project share:
./dev.sh --mount "$PWD":/data/workspace/project
```

Direct native/same-UID runtime execution is unsupported and fails closed.
See [selfhost setup](selfhost/README.md) and
[the enforced isolation contract](selfhost/ISOLATION.md). Local frontend/core
compilation is still supported; compiling does not start agent tools.

Workspace-wide:

```sh
cargo build
cargo clippy -p saturn-app-client --target wasm32-unknown-unknown
cargo fmt
cargo test
```

## Further Reading

See `CLAUDE.md` for project context, conventions, and full architecture. See `SPEC.md` for the v1 feature spec.
