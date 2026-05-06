# AMS Visualizer

AMS Visualizer — web-based real-time visualizer for AMS agent swarms. Dioxus 0.7 WASM client + Axum server (Cargo workspace).

## Architecture

Two crates: `ams-visualizer-client` (UI, talks to AMS at localhost:3000 via REST + SSE) and `ams-visualizer-server` (multiplayer presence + static asset host).

## Build / Run

Client (Dioxus WASM dev server with hot reload):

```sh
cd crates/ams-visualizer-client && dx serve --platform web
```

Server (Axum, binds 127.0.0.1:3100 by default; override via `VIZ_SERVER_BIND`):

```sh
cargo run -p ams-visualizer-server
```

Workspace-wide:

```sh
cargo build
cargo clippy -p ams-visualizer-client --target wasm32-unknown-unknown
cargo fmt
cargo test
```

## Further Reading

See `CLAUDE.md` for project context, conventions, and full architecture. See `SPEC.md` for the v1 feature spec.
