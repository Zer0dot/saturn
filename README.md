# Saturn App

Saturn App — web-based real-time visualizer for Saturn agent swarms. Dioxus 0.7 WASM client + Axum server (Cargo workspace).

## Architecture

Two crates: `saturn-app-client` (UI, talks to Saturn at localhost:3000 via REST + SSE) and `saturn-app-server` (multiplayer presence + static asset host).

## Build / Run

Client (Dioxus WASM dev server with hot reload):

```sh
cd crates/saturn-app-client && dx serve --platform web
```

Server (Axum, binds 127.0.0.1:3100 by default; override via `VIZ_SERVER_BIND`):

```sh
cargo run -p saturn-app-server
```

Workspace-wide:

```sh
cargo build
cargo clippy -p saturn-app-client --target wasm32-unknown-unknown
cargo fmt
cargo test
```

## Further Reading

See `CLAUDE.md` for project context, conventions, and full architecture. See `SPEC.md` for the v1 feature spec.
