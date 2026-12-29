# Bare runtime image, built by scripts/docker-rebuild.sh. Nothing publishes or
# starts it: the runtime refuses to boot outside the launcher.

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

# GitHub CLI, authenticated by the GH_TOKEN passed at runtime.
RUN curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg \
      | dd of=/usr/share/keyrings/githubcli-archive-keyring.gpg \
    && echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" \
      | tee /etc/apt/sources.list.d/github-cli.list > /dev/null \
    && apt-get update && apt-get install -y gh \
    && apt-get clean && rm -rf /var/lib/apt/lists/*

# Node.js 20 LTS: Ubuntu 24.04's Node 18 is too old for current JS tooling.
RUN curl -fsSL https://deb.nodesource.com/setup_20.x | bash - \
    && apt-get install -y --no-install-recommends nodejs \
    && apt-get clean && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Staged by scripts/docker-rebuild.sh; the build context is the repo root.
COPY saturn/target/docker-bin/saturn /usr/local/bin/saturn

# Sandbox off, API on 0.0.0.0; agent execution needs the namespace anchor.
COPY saturn/saturn.docker.toml /app/saturn.toml

# The tenant image's launcher; ROLE=runtime selects the single-process branch.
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

# What `gh auth setup-git` writes; it needs a logged-in gh at build time.
# The bash tool injects GH_TOKEN and the commit identity per call.
RUN runuser -u agent -- git config --global credential.https://github.com.helper '!gh auth git-credential' \
    && runuser -u agent -- git config --global credential.https://gist.github.com.helper '!gh auth git-credential' \
    && runuser -u agent -- git config --global init.defaultBranch main

# Root-only private state, so agent shells can't touch the database.
RUN mkdir -p /data/state && chmod 0700 /data/state

# Agent-owned on purpose: agents read uploads and write derived files back.
RUN mkdir -p /data/uploads && chown agent:agent /data/uploads && chmod 0755 /data/uploads

# First mount seeds the named volume; the entrypoint fixes /data ownership
# without moving existing contents.
VOLUME ["/data"]

EXPOSE 3000

# Isolation readiness precedes server startup.
ENV ROLE=runtime
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
