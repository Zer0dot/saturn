# Isolated runtime component image for disposable guest/hosted tests.
# Local development boots the whole tenant image through dev.sh, never this image
# alongside host-owned Caddy or visualizer processes.

FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive

# Baseline toolchain — agents install anything else they need at runtime.
RUN apt-get update && apt-get install -y --no-install-recommends \
      util-linux \
      slirp4netns \
      procps \
      ca-certificates \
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
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

COPY docker/rtk/ /tmp/saturn-rtk/
RUN bash /tmp/saturn-rtk/install.sh && rm -r /tmp/saturn-rtk

# GitHub CLI — agents use `gh` for PR creation, reviews, etc.
# Authenticated via GH_TOKEN env var passed to the container.
RUN curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg \
      | dd of=/usr/share/keyrings/githubcli-archive-keyring.gpg \
    && echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" \
      | tee /etc/apt/sources.list.d/github-cli.list > /dev/null \
    && apt-get update && apt-get install -y gh \
    && apt-get clean && rm -rf /var/lib/apt/lists/*

# Node.js 20 LTS (+ bundled npm). Ubuntu 24.04 ships Node 18, which is too old
# for current JS tooling (Vite 8 / React 19 require >= 20.11). Installing at
# build time saves ~2 minutes of NodeSource bootstrap per fresh canvas spin-up.
RUN curl -fsSL https://deb.nodesource.com/setup_20.x | bash - \
    && apt-get install -y --no-install-recommends nodejs \
    && apt-get clean && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Prebuilt binary staged by scripts/docker-rebuild.sh (dev-fast or release);
# path is repo-root-relative (build context = root).
COPY saturn/target/docker-bin/saturn /usr/local/bin/saturn

# Docker-specific config: sandbox off, API bound to 0.0.0.0,
# agent execution requires the isolated namespace anchor.
COPY saturn/saturn.docker.toml /app/saturn.toml

# Shared launcher — same script the prod tenant image uses. ROLE=runtime
# selects the single-process supervisor branch.
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
COPY docker/sqlite-temp.py /usr/local/bin/sqlite-temp.py
COPY docker/agent-ns.py /usr/local/bin/agent-ns.py
COPY docker/tool-job.c /tmp/tool-job.c
RUN mkdir -p /usr/local/libexec && cc -std=gnu11 -O2 -Wall -Wextra -Werror /tmp/tool-job.c -o /usr/local/libexec/saturn-tool-init && rm /tmp/tool-job.c
COPY docker/tests/isolation_probe.py /usr/local/bin/isolation-probe.py
RUN chmod +x /usr/local/bin/entrypoint.sh /usr/local/bin/agent-ns.py

# This UID backs namespace-root, never trusted core root.
RUN useradd --create-home --home-dir /data/workspace --shell /bin/bash agent \
    && mkdir -p /data/workspace/shared /data/workspace/agents \
    && chown root:agent /data/workspace \
    && chown root:root /data/workspace/agents \
    && chown agent:agent /data/workspace/shared \
    && chmod 1775 /data/workspace \
    && chmod 0755 /data/workspace/agents /data/workspace/shared

# Configure git to use gh's credential helper for the agent user. At runtime,
# the bash tool injects `GH_TOKEN` from the canvas's GitHub connection, and
# `gh auth git-credential` reads that env var — so `git push` / `git clone`
# over HTTPS authenticate transparently without any per-agent setup.
#
# We write the gitconfig entries directly rather than using `gh auth setup-git`
# because the latter requires an already-logged-in gh account at build time
# (which we can't have — the token is injected at runtime). The entries below
# are exactly what `gh auth setup-git` would produce.
#
# Commit identity (user.name / user.email) is NOT set globally here; it comes
# from `GIT_AUTHOR_NAME` / `GIT_AUTHOR_EMAIL` env vars injected per-bash-call
# based on the connected GitHub account's profile.
RUN runuser -u agent -- git config --global credential.https://github.com.helper '!gh auth git-credential' \
    && runuser -u agent -- git config --global credential.https://gist.github.com.helper '!gh auth git-credential' \
    && runuser -u agent -- git config --global init.defaultBranch main

# /data/state holds Saturn's private state (SQLite DB). Root-only, so agents
# can't corrupt the database even via shell commands.
RUN mkdir -p /data/state && chmod 0700 /data/state

# /data/uploads is agent-accessible on purpose. Agents need to read the
# files users uploaded (via read_upload) and optionally write derived
# files back (e.g. a scaled image to attach to a message). Owned by
# the agent user so bash commands running as `agent` can read/write,
# while Saturn itself (root) can always write new uploads regardless.
RUN mkdir -p /data/uploads && chown agent:agent /data/uploads && chmod 0755 /data/uploads

# /data/workspace persists legacy HOME tools/config and agent worktrees across
# image rebuilds. On first mount Docker seeds the named volume; the entrypoint
# makes its parent root-owned/sticky without moving existing contents.
VOLUME ["/data"]

EXPOSE 3000

# Runtime-only guest component; isolation readiness precedes server startup.
ENV ROLE=runtime
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
