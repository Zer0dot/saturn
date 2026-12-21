# Saturn Runtime

Multi-agent orchestration with concurrent LLM agents, shared files, message passing, and automatic context management.

## Connect a service

Ask a persistent agent to install a common integration. Follow the provider guide for permissions, verification and removal. Use Saturn's credential or authorization form, never chat, for tokens, client secrets or codes.

- [Discord](docs/integrations/discord.md) — channel mentions or DMs, owner only by default; optional sender list or everyone
- [Slack](docs/integrations/slack.md) — pair by private DM, then optionally add workspace members
- [Gmail](docs/integrations/gmail.md) — search threads and read mail on demand
- [Bubbles](docs/integrations/bubbles.md) — work on shared pages and approved comments
- [Google Calendar](docs/integrations/google-calendar.md) — look up events on demand

## Start Saturn

- Run the launcher from the **repository root**, not `cargo run` here: `./dev.sh` builds the native stack (agents run as your OS user, with access to your files); `./dev.sh --vm` boots the packaged guest. See [local setup](../README.md#run-locally) and [isolation](../selfhost/ISOLATION.md).
- Tests: `cargo test` (hosted) and `cargo test --no-default-features` (open auth) in `saturn/`.
- API: [HTTP routes](docs/api/http.md) under `/api/v1`, [events](docs/api/sse.md) at `/api/v1/events`, [data models](docs/api/models.md).

## Runtime binary CLI

These options belong to the runtime binary, not the launcher.

```
Usage: saturn [-q|--quiet] [--default-model tier] [-p port] [--max-concurrent n] [message]

  -q, --quiet              Show INFO logs only
  --default-model <tier>   Default model tier: cheap, normal, powerful
  -p, --port <port>        HTTP API port (default: 3000)
  --max-concurrent <n>     Dispatcher cap for this run (>=1); overrides but
                           does not persist the saved setting
```

The CLI selects a **default tier**, never a model: the run-wide default for the positional-message root and later agents without explicit models. Per-agent models are set through the API (`model` on `POST /agents` or `PUT /agents/{id}`) or the settings UI.

## Configuration

- Precedence, lowest to highest: built-in defaults → working-directory `saturn.toml` → `SATURN_` env vars (`__` between sections, e.g. `SATURN_DISPATCHER__DEFAULT_MODEL=normal`, `SATURN_API__PORT=3000`) → CLI.
- Keep signing and storage keys stable across restarts; the launcher or deployment supplies them.
- Fields and defaults: [sections](src/config/sections.rs), [loading](src/config/mod.rs).

### Models

Map tiers to concrete model IDs in `saturn.toml` (defaults shown):

```toml
[tiers]
cheap = "claude-haiku-4-5"
normal = "kimi-k2.6"
powerful = "claude-opus-4-8"
```

- A value is a built-in ID ([model catalog](src/config/models.rs)), a `[models.*]` alias, or a namespaced genai name such as `openai::gpt-4o`. Values must be concrete (no floating aliases), so pinned agents stay pinned.
- Built-in Kimi models use `https://api.moonshot.ai/v1/`; add the Moonshot key in Settings, no config edit needed.

### Custom model providers

Define `[models.<alias>]`, then use the alias in a tier mapping or on an agent. Use `byok_provider` (a saved key) or `api_key_env` (an environment variable), never both.

```toml
[models.kimi]
adapter = "openai"
model_name = "kimi-k2.6"
endpoint = "https://moonshot.internal/v1"
byok_provider = "moonshot"
```

| Provider | `adapter` | `model_name` example | `endpoint` | Key |
|---|---|---|---|---|
| Moonshot-compatible | `openai` | `kimi-k2.6` | your endpoint | `byok_provider = "moonshot"` |
| Ollama (run `ollama serve`) | `ollama` | `llama3:70b` | default `localhost:11434` | none |
| Groq | `groq` | `llama-3.3-70b-versatile` | default | `api_key_env = "GROQ_API_KEY"` |
| Together AI | `openai` | `meta-llama/Llama-3-70b-chat-hf` | `https://api.together.xyz/v1/` | `api_key_env = "TOGETHER_API_KEY"` |
