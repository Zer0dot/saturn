# Saturn Runtime

Multi-agent orchestration with concurrent LLM agents, shared files, message
passing, and automatic context management.

## Quick start

Use the packaged VM launcher (or the hosted tenant deployment), not a native
runtime process. From the repository root, `./dev.sh` / `./run.sh` launch the
whole managed stack; set `SATURN_VM_LAUNCHER` to its packaged executable.
See [setup](../selfhost/README.md) and [isolation](../selfhost/ISOLATION.md).

The runtime CLI below is an **internal guest entrypoint**. Missing, stale or
invalid worker isolation refuses startup; there is no unrestricted fallback.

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

A value may be a built-in ID (`config/models.rs`), a `[models.*]` alias, or a
namespaced genai name such as `openai::gpt-4o`. Values must be concrete—there
are no floating aliases—so pinned agents stay pinned. Set per-agent overrides
through the API (`model` on `POST`/`PUT /agents`) or settings UI, not the CLI.

Built-in Kimi models use `https://api.moonshot.ai/v1/`. Add the Moonshot key in
BYOK settings or through the API; no config edit is required:

```bash
curl -X POST http://127.0.0.1:3000/api/v1/provider-keys \
  -H 'content-type: application/json' \
  --cookie '__Host-saturn_session=...' \
  -d '{"provider":"moonshot","value":"sk-your-moonshot-key"}'
```

## Configuration

### Environment Variables

Precedence, lowest to highest: built-in defaults → working-directory
`saturn.toml` → `SATURN_` environment variables → CLI. Environment names use
`__` between sections:

```bash
export SATURN_DISPATCHER__DEFAULT_MODEL=claude-haiku-4-5
export SATURN_API__PORT=8080
export SATURN_TOOLS__WEB_SEARCH__KEYS__TAVILY=tvly-your-key
export SATURN_TOOLS__SANDBOX__ENABLED=false
```

Startup fails unless both secrets are set:

```bash
export SATURN_SESSION__SECRET=$(openssl rand -hex 32)     # cookie signing
export SATURN_CREDENTIALS__KEY=$(openssl rand -hex 32)    # secret encryption
```

### Full Configuration Reference

```toml
[database]
path = "data/saturn.db"
busy_timeout_secs = 30
max_connections = 10

[dispatcher]
poll_interval_ms = 500
max_concurrent = 5
default_model = "normal"      # "cheap" | "normal" | "powerful" only
idle_timeout_secs = 60        # Auto-terminate agents idle this long

[tools]
search_default_limit = 10

[tools.bash]
default_timeout_ms = 30000
max_timeout_ms = 900000
# working_dir = "/some/path"   # optional; defaults to CWD

[tools.read_file]
max_lines = 2000

[tools.web_search]
provider = "tavily"           # Fallback: "tavily" | "exa"
max_results = 5
timeout_ms = 30000

# Keys and provider normally come from /api/v1/web-search (encrypted in DB);
# DB values override these fallbacks. Environment alternatives:
# SATURN_TOOLS__WEB_SEARCH__KEYS__TAVILY=tvly-...
# SATURN_TOOLS__WEB_SEARCH__KEYS__EXA=exa-...
# [tools.web_search.keys]
# tavily = "tvly-..."
# exa = "exa-..."
# [tools.web_search.tavily]
# search_depth = "basic"       # "basic" | "advanced"
# include_answer = true        # Request Tavily AI summary
# [tools.web_search.exa]
# search_type = "auto"         # "auto" | "neural" | "keyword" | "fast" | ...
# include_text = true          # Recommended: return Exa snippets

[tools.sandbox]
enabled = true                # Landlock (Linux) / Seatbelt (macOS)
# allowed_paths = ["/home/user/projects"]  # read/write roots; defaults to CWD

[context]
max_tokens = 200000           # Model context window
compact_threshold = 180000    # Trigger history compaction

[api]
port = 3000
host = "127.0.0.1"
```

### Custom Model Providers

Any OpenAI-compatible provider (including Kimi, Groq, Together) and local
Ollama models can use `[models.*]`:

```toml
[models.<alias>]
adapter = "..."       # openai, ollama, anthropic, gemini, groq, ...
model_name = "..."    # provider's model name
endpoint = "..."      # optional custom URL
api_key_env = "..."   # optional key environment variable

[tiers]
normal = "<alias>"    # or select the alias per agent through the API
```

#### Example: Kimi (Moonshot AI)

**Kimi:** built-in alias and normal-tier default. To pin another version, use a
private endpoint, or use operator-managed auth, override it (operator entries
win):

```toml
[models.kimi]
adapter = "openai"
model_name = "kimi-k2.6"
endpoint = "https://moonshot.internal/v1"
byok_provider = "moonshot"     # mutually exclusive with api_key_env
# api_key_env = "MOONSHOT_API_KEY"
```

#### Example: Ollama (Local Models)

**Ollama:**

```toml
[models.local]
adapter = "ollama"
model_name = "llama3:70b"      # defaults to localhost:11434; no key
```

Run `ollama serve`, then map a tier to `local`.

#### Example: Groq

**Groq:**

```toml
[models.groq]
adapter = "groq"
model_name = "llama-3.3-70b-versatile"
api_key_env = "GROQ_API_KEY"
```

#### Example: Together AI

**Together:**

```toml
[models.together]
adapter = "openai"
model_name = "meta-llama/Llama-3-70b-chat-hf"
endpoint = "https://api.together.xyz/v1/"
api_key_env = "TOGETHER_API_KEY"
```

## HTTP API

The REST API defaults to `http://127.0.0.1:3000`.

| Method | Path | Description |
|---|---|---|
| GET | `/agents` | List all agents |
| GET | `/agents/:id` | Get agent details |
| POST | `/agents/:id/inbox` | Send a message |
| GET | `/agents/:id/inbox` | Get agent inbox |
| POST | `/agents/:id/priority` | Send priority message |
| POST | `/agents/:id/terminate` | Terminate agent |
| GET | `/graph` | Agent hierarchy graph |
| GET | `/workstreams` | List workstreams |
| GET | `/events` | SSE stream |

## Architecture

The dispatcher repeatedly auto-terminates timed-out agents, pings unfulfilled
callbacks, finds unprocessed messages, then dispatches up to `max_concurrent`
agents. Each agent has its own history and can spawn agents, message peers, and
use tools (shell, files, web search). History compacts automatically above the
token threshold.
