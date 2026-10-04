# Saturn Runtime — Ubuntu 24.04 runtime image.
#
# The binary is built inside a Debian-based container (required on NixOS —
# a host `cargo build` bakes a /nix/store/ interpreter path into the ELF
# that doesn't exist in ubuntu:24.04) and staged at target/docker-bin/saturn.
# scripts/docker-rebuild.sh does that; it is the supported entry point, since
# a bare `docker build` here bakes whatever binary was staged last.
#
# The image builds from the REPO ROOT so the shared docker/entrypoint.sh is in
# context (it lives outside saturn/):
#   docker build -f saturn/Dockerfile -t saturn:latest <repo-root>
#   docker run -d -p 3000:3000 \
#     -v saturn-data:/app/data \
#     -v saturn-uploads:/app/uploads \
#     -v saturn-workspace:/workspace \
#     --env-file .env --name saturn saturn:latest
#
# Launch goes through docker/entrypoint.sh with ROLE=runtime (single saturn
# process under the import-restart supervisor), NOT a bare `saturn` — so the
# canvas-import restart works here exactly as in the prod tenant image.

FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive

# Baseline toolchain — agents install anything else they need at runtime.
RUN apt-get update && apt-get install -y --no-install-recommends \
      sudo \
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
# protected_paths = ["data"], bash drops privileges to the `agent` user.
COPY saturn/saturn.docker.toml /app/saturn.toml

# Shared launcher — same script the prod tenant image uses. ROLE=runtime
# selects the single-process supervisor branch.
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh

# Create an unprivileged `agent` user. The bash tool drops to this user
# via `runuser` so agent-run shell commands physically cannot touch
# /app/data (which stays owned by root, mode 0700).
RUN useradd --create-home --home-dir /workspace --shell /bin/bash agent \
    && mkdir -p /workspace/shared /workspace/agents \
    && chown root:agent /workspace \
    && chown root:root /workspace/agents \
    && chown agent:agent /workspace/shared \
    && chmod 1775 /workspace \
    && chmod 0755 /workspace/agents /workspace/shared

# Scoped passwordless sudo for the agent user. We allow only the package
# managers agents legitimately need mid-task (apt-get / dpkg / npm / pip).
# Critically, this denies `sudo cat /proc/1/environ` — the one-line
# bypass that would otherwise reach the Saturn server process's env vars
# (SATURN_CREDENTIALS__KEY, SATURN_SESSION__SECRET, provider API keys) even
# when every other defense is in place. Absolute paths defeat
# PATH-hijack attacks where the agent drops a fake `apt-get` in its
# workspace. `!setenv` blocks env passthrough (LD_PRELOAD, PYTHONPATH,
# etc.) into the elevated process.
RUN printf 'Cmnd_Alias PKG_INSTALL = /usr/bin/apt-get, /usr/bin/dpkg, /usr/bin/npm, /usr/bin/pip, /usr/bin/pip3\nDefaults!PKG_INSTALL !setenv\nagent ALL=(root) NOPASSWD: PKG_INSTALL\n' > /etc/sudoers.d/agent \
    && chmod 0440 /etc/sudoers.d/agent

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
RUN sudo -u agent git config --global credential.https://github.com.helper '!gh auth git-credential' \
    && sudo -u agent git config --global credential.https://gist.github.com.helper '!gh auth git-credential' \
    && sudo -u agent git config --global init.defaultBranch main

# /app/data holds Saturn's private state (SQLite DB). Root-only, so agents
# can't corrupt the database even via shell commands.
RUN mkdir -p /app/data && chmod 0700 /app/data

# /app/uploads is agent-accessible on purpose. Agents need to read the
# files users uploaded (via read_upload) and optionally write derived
# files back (e.g. a scaled image to attach to a message). Owned by
# the agent user so bash commands running as `agent` can read/write,
# while Saturn itself (root) can always write new uploads regardless.
RUN mkdir -p /app/uploads && chown agent:agent /app/uploads && chmod 0755 /app/uploads

# /workspace persists legacy HOME tools/config and agent worktrees across
# image rebuilds. On first mount Docker seeds the named volume; the entrypoint
# makes its parent root-owned/sticky without moving existing contents.
VOLUME ["/app/data", "/app/uploads", "/workspace"]

EXPOSE 3000

# Saturn runs as root inside the container. This is fine — the container
# is the security boundary, and root is required to `runuser` into the
# `agent` user for bash commands.
#
# Launch via the shared entrypoint in single-process mode. The import-restart
# supervisor (exit 75 → relaunch in-place) lives there, so a canvas import
# self-recovers without any container restart policy.
ENV ROLE=runtime
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
