# syntax=docker/dockerfile:1.7
#
# Saturn-tenant image: runtime + visualizer behind Caddy. The final `tenant`
# stage is the public image selfhosters pull; tenant-image.yml publishes it to
# ghcr. docker/entrypoint.sh picks the processes to start from $ROLE. The
# client ships both UIs: legacy by default, ?ui-production=1 opts in.

# -----------------------------------------------------------------------------
# Stage 1: Rust + dx WASM builder.
# Builds all artifacts:
#   /usr/local/bin/saturn               (from saturn/ in this repo)
#   /usr/local/bin/saturn-app-server    (this workspace)
#   /usr/local/bin/saturn-supervisor    (this workspace)
#   /app/static/web/public/             (dx WASM bundle for the client)
#   /licenses/                          (licenses of all of the above and RTK)
#
# Cache mounts on /usr/local/cargo/registry and per-workspace target dirs
# keep warm rebuilds in the ~60s range. Cold builds are ~5-10min.
# -----------------------------------------------------------------------------
FROM rust:1-bookworm AS builder

ENV CARGO_TERM_COLOR=always

# pkg-config + libssl-dev for crates that pull openssl-sys
# (genai, reqwest in some configs). sqlite is bundled via sqlx / rusqlite
# features, so no libsqlite3-dev.
RUN apt-get update && apt-get install -y --no-install-recommends \
      pkg-config \
      libssl-dev \
    && rm -rf /var/lib/apt/lists/*

RUN rustup target add wasm32-unknown-unknown

# Pin dx CLI version — keep in sync with the local dev install so builds are
# reproducible across `dx serve` (local) and this Dockerfile.
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=cargo-registry \
    --mount=type=cache,target=/usr/local/cargo/git,id=cargo-git \
    cargo install --locked --version 0.7.9 dioxus-cli

# --- Saturn runtime (in-repo at saturn/) ---
WORKDIR /build/saturn
COPY saturn/ .
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=cargo-registry \
    --mount=type=cache,target=/usr/local/cargo/git,id=cargo-git \
    --mount=type=cache,target=/build/saturn/target,id=saturn-target \
    cargo build --release --bin saturn \
    && cp target/release/saturn /usr/local/bin/saturn

# --- Visualizer server-side binaries ---
WORKDIR /build/visualizer
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=cargo-registry \
    --mount=type=cache,target=/usr/local/cargo/git,id=cargo-git \
    --mount=type=cache,target=/build/visualizer/target,id=viz-target \
    cargo build --release -p saturn-app-server -p saturn-supervisor \
    && cp target/release/saturn-app-server /usr/local/bin/saturn-app-server \
    && cp target/release/saturn-supervisor /usr/local/bin/saturn-supervisor

# --- Visualizer WASM bundle ---
# Shares the viz-target cache with the cargo build above so dx warm-loads.
# Because target/ is a cache mount, dx's web/public output accumulates hashed
# assets across builds; wipe it before building so the image ships exactly one
# consistent set. The compiled wasm in target/wasm32-* is cached, so the
# rebundle stays cheap.
ARG SATURN_WASM_REVISION=unknown
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=cargo-registry \
    --mount=type=cache,target=/usr/local/cargo/git,id=cargo-git \
    --mount=type=cache,target=/build/visualizer/target,id=viz-target \
    cd crates/saturn-app-client \
    && rm -rf /build/visualizer/target/dx/saturn-app-client/release/web/public \
    && export SATURN_WASM_REVISION="$(printf %.12s "$SATURN_WASM_REVISION")" \
    && dx build --release --platform web --no-default-features --features web,ui-production \
    && mkdir -p /app/static/web \
    && cp -R /build/visualizer/target/dx/saturn-app-client/release/web/public /app/static/web/

# --- Licenses ---
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=cargo-registry \
    --mount=type=cache,target=/usr/local/cargo/git,id=cargo-git \
    selfhost/package/image-notices.sh /licenses

# -----------------------------------------------------------------------------
# Stage 2: tenant — Ubuntu 24.04 runtime (the public ghcr image).
# Isolated agent package root, gh + node + python toolchains, plus Caddy
# for the tenant-role reverse proxy + static serving.
# -----------------------------------------------------------------------------
FROM ubuntu:24.04 AS tenant

ENV DEBIAN_FRONTEND=noninteractive

# Baseline toolchain — agents install anything else they need at runtime as
# root inside their own user namespace (see docker/agent-ns.py).
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates \
      procps \
      util-linux \
      slirp4netns \
      curl \
      wget \
      gnupg \
      git \
      jq \
      build-essential \
      pkg-config \
      python3 \
      python3-pip \
      python3-venv \
      poppler-utils \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

COPY docker/rtk/ /tmp/saturn-rtk/
RUN bash /tmp/saturn-rtk/install.sh && rm -r /tmp/saturn-rtk

# GitHub CLI — agents use `gh` for PR creation, reviews, etc.
RUN curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg \
      | dd of=/usr/share/keyrings/githubcli-archive-keyring.gpg \
    && echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" \
      | tee /etc/apt/sources.list.d/github-cli.list > /dev/null \
    && apt-get update && apt-get install -y gh \
    && apt-get clean && rm -rf /var/lib/apt/lists/*

# Node.js 20 LTS. Ubuntu 24.04 ships Node 18 (too old for Vite 8 / React 19).
RUN curl -fsSL https://deb.nodesource.com/setup_20.x | bash - \
    && apt-get install -y --no-install-recommends nodejs \
    && apt-get clean && rm -rf /var/lib/apt/lists/*

# Caddy — used only in tenant role for /api → Saturn, its socket → viz-server,
# /* → static WASM. Pinned to 2.8.4 (Aug 2024 release, stable). Arch comes from
# `dpkg --print-architecture` (amd64|arm64, matching Caddy's release asset
# naming) rather than the buildx TARGETARCH arg, so the download is
# arch-correct under both buildx and a plain `docker build`.
RUN ARCH="$(dpkg --print-architecture)" \
    && curl -fsSL "https://github.com/caddyserver/caddy/releases/download/v2.8.4/caddy_2.8.4_linux_${ARCH}.tar.gz" \
      -o /tmp/caddy.tgz \
    && tar -xzf /tmp/caddy.tgz -C /usr/local/bin/ caddy \
    && mkdir -p /usr/share/licenses/saturn \
    && tar -xzf /tmp/caddy.tgz -O LICENSE > /usr/share/licenses/saturn/caddy-LICENSE \
    && rm /tmp/caddy.tgz \
    && chmod +x /usr/local/bin/caddy

WORKDIR /app

# Binaries from the builder stage.
COPY --from=builder /usr/local/bin/saturn            /usr/local/bin/saturn
COPY --from=builder /usr/local/bin/saturn-app-server /usr/local/bin/saturn-app-server
COPY --from=builder /usr/local/bin/saturn-supervisor /usr/local/bin/saturn-supervisor

# Static WASM bundle (served by Caddy in tenant role).
COPY --from=builder /app/static /app/static

# Licenses of everything above that is not an Ubuntu or Node.js package, which
# keep theirs in /usr/share/doc. The build fails if one is missing.
COPY --from=builder /licenses /usr/share/licenses/saturn
RUN --mount=type=bind,source=selfhost/package,target=/tmp/package \
    cd /usr/share/licenses/saturn \
    && python3 /tmp/package/go-notices.py caddy /usr/local/bin/caddy > caddy-THIRD-PARTY-NOTICES.txt \
    && curl -fsSL --retry 3 -o gh-LICENSE \
      "https://raw.githubusercontent.com/cli/cli/v$(dpkg-query -W -f='${Version}' gh)/LICENSE" \
    && gh licenses > gh-THIRD-PARTY-NOTICES.txt \
    && /tmp/package/check-licenses.sh . \
      saturn-LICENSE icon-credits.md rust-std-COPYRIGHT.html rtk-LICENSE caddy-LICENSE gh-LICENSE \
      "caddy-THIRD-PARTY-NOTICES.txt:Go modules in caddy$" \
      "gh-THIRD-PARTY-NOTICES.txt:GitHub CLI third-party dependencies" \
      "THIRD-PARTY-NOTICES.txt:Rust crates in saturn$" \
      "THIRD-PARTY-NOTICES.txt:Rust crates in saturn-app-server$" \
      "THIRD-PARTY-NOTICES.txt:Rust crates in saturn-supervisor$" \
      "THIRD-PARTY-NOTICES.txt:Rust crates in web (WebAssembly client)$" \
      "THIRD-PARTY-NOTICES.txt:Rust crates in rtk$"

# Saturn baseline config; docker/entrypoint.sh exports the /data path overrides.
COPY saturn/saturn.docker.toml /app/saturn.toml

# Caddyfile + entrypoint.
COPY docker/Caddyfile     /app/Caddyfile
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
COPY docker/sqlite-temp.py /usr/local/bin/sqlite-temp.py
COPY docker/agent-ns.py   /usr/local/bin/agent-ns.py
COPY docker/tool-job.c /tmp/tool-job.c
RUN mkdir -p /usr/local/libexec && cc -std=gnu11 -O2 -Wall -Wextra -Werror /tmp/tool-job.c -o /usr/local/libexec/saturn-tool-init && rm /tmp/tool-job.c
COPY docker/tests/isolation_probe.py /usr/local/bin/isolation-probe.py
RUN chmod +x /usr/local/bin/entrypoint.sh /usr/local/bin/agent-ns.py \
    && touch /usr/local/share/saturn-canvas-custody-v1

# Keep the released HOME on the volume so existing user-installed tools,
# caches, and config remain reachable after a workspace-layout upgrade.
# The volume mount shadows anything baked into the image here.
RUN useradd --home-dir /data/workspace --shell /bin/bash agent

# No sudoers grant for the agent. Package installs go through the boot-time
# user namespace, where the agent is uid 0 over its own overlay root; an
# `apt-get`/`dpkg` grant here would hand out real root instead, since both
# take config that runs arbitrary commands (APT::Update::Pre-Invoke, and
# dpkg maintainer scripts).

# Note: the agent's gitconfig (credential helper for transparent `gh auth
# git-credential` over HTTPS, default branch = main) is NOT written here — the
# agent user's $HOME is /data/workspace on the volume, not at build time.
# entrypoint.sh seeds /data/workspace/.gitconfig on first boot, idempotently.

# `/data` is the single volume mount. Layout, populated by entrypoint.sh on
# first boot:
#   /data/state/          root:root 0700  (private state dir — agent-unreadable)
#   /data/state/saturn.db root:root 0644  (Saturn sqlite — sensitive)
#   /data/state/viz.db    root:root 0644  (viz-server sqlite — positions table)
#   /data/uploads/        agent:agent 0755 (user files; agents read via read_upload)
#   /data/skills/         root:root 0755   (skill files; runtime-created, agent file tools blocked)
#   /data/workspace/        root:agent 1775 (sticky agent-writable HOME)
#   /data/workspace/agents/ root:root 0755 (agent leaves are agent-owned)
#   /data/workspace/shared/ agent:agent 0755 (shared scratch)
#
# The DBs are protected from agent reads by the 0700 /data/state directory: the
# unprivileged `agent` user the bash tool drops to cannot traverse it, so the
# 0644 DB files inside are unreachable. docker/entrypoint.sh points
# SATURN_DATABASE__PATH / VIZ_DB_PATH into /data/state; uploads + workspace
# leaves and shared scratch stay agent-owned.
VOLUME ["/data"]

EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
