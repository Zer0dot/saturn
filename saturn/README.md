# Saturn Runtime

Multi-agent orchestration with concurrent LLM agents, shared files, message
passing, and automatic context management.

## Connect a service

Ask a persistent agent to install a common integration. Follow the provider guide
for permissions, verification and removal. Use Saturn's credential or authorization
form, never chat, for tokens, client secrets or codes.

- [Discord](docs/integrations/discord.md) — channel mentions or DMs, owner only by default; optional sender list or everyone
- [Slack](docs/integrations/slack.md) — pair by private DM, then optionally add workspace members
- [Gmail](docs/integrations/gmail.md) — search threads and read mail on demand
- [Bubbles](docs/integrations/bubbles.md) — work on shared pages and approved comments
- [Google Calendar](docs/integrations/google-calendar.md) — look up events on demand

## Start Saturn

Run the launcher from the **repository root**, not `cargo run` from this
crate. `./dev.sh` builds the native stack. Agents run as your OS user, with
access to your files. `./dev.sh --vm` boots the packaged guest instead.
See [local setup](../README.md#run-locally) and [isolation](../selfhost/ISOLATION.md).

Run `cargo test` and `cargo test --no-default-features` in `saturn/` for
the hosted and open-auth configurations respectively.

The options below belong to the runtime binary, not the launcher.

## CLI Usage

```
Usage: saturn [-q|--quiet] [--default-model tier] [-p port] [--max-concurrent n] [message]

Options:
  -q, --quiet              Show INFO logs only
  --default-model <tier>   Default model tier: cheap, normal, powerful
  -p, --port <port>        HTTP API port (default: 3000)
  --max-concurrent <n>     Dispatcher cap for this run (>=1); overrides but
                           does not persist the saved setting
```

### Model Selection

The CLI selects a **default tier**, never a model. It overrides the run-wide default used for the positional-message root and later agents without explicit models. Map tiers to concrete model IDs in
`saturn.toml`:

```toml
[tiers]
cheap = "claude-haiku-4-5"      # defaults
normal = "kimi-k2.6"
powerful = "claude-opus-4-8"
```

A value may be a built-in ID ([model catalog](src/config/models.rs)), a `[models.*]` alias, or a
namespaced genai name such as `openai::gpt-4o`. Values must be concrete—there
are no floating aliases—so pinned agents stay pinned. Set per-agent overrides
through the API (`model` on `POST /agents` or `PUT /agents/{id}`) or settings UI, not the CLI.

Built-in Kimi models use `https://api.moonshot.ai/v1/`. Add the Moonshot key in
Settings; no config edit is required.

## Configuration

### Environment Variables

Precedence, lowest to highest: built-in defaults → working-directory
`saturn.toml` → `SATURN_` environment variables → CLI. Environment names use
`__` between sections:

```bash
export SATURN_DISPATCHER__DEFAULT_MODEL=normal
export SATURN_API__PORT=3000
```

Keep signing and storage keys stable across restarts. The launcher or
deployment supplies them. For fields and defaults, see [configuration sections](src/config/sections.rs)
and [configuration loading](src/config/mod.rs).

### Custom Model Providers

Define a model under `[models.<alias>]`, then reference the alias in a
tier mapping or on an individual agent. Use `byok_provider` for a saved
key or `api_key_env` for an environment variable, never both.

#### Moonshot-compatible endpoint

Map a tier to `kimi` to use a custom endpoint with the saved Moonshot key:

```toml
[models.kimi]
adapter = "openai"
model_name = "kimi-k2.6"
endpoint = "https://moonshot.internal/v1"
byok_provider = "moonshot"     # mutually exclusive with api_key_env
# api_key_env = "MOONSHOT_API_KEY"
```

#### Ollama (Local Models)

```toml
[models.local]
adapter = "ollama"
model_name = "llama3:70b"      # defaults to localhost:11434; no key
```

Run `ollama serve`, then map a tier to `local`.

#### Groq

```toml
[models.groq]
adapter = "groq"
model_name = "llama-3.3-70b-versatile"
api_key_env = "GROQ_API_KEY"
```

#### Together AI

```toml
[models.together]
adapter = "openai"
model_name = "meta-llama/Llama-3-70b-chat-hf"
endpoint = "https://api.together.xyz/v1/"
api_key_env = "TOGETHER_API_KEY"
```

## API

- [HTTP routes](docs/api/http.md): agents, messages, tools and settings under `/api/v1`.
- [Events](docs/api/sse.md): subscribe to `/api/v1/events` for live updates.
- [Data models](docs/api/models.md): shared request and response types.
