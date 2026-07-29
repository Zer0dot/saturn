# Saturn Runtime

A multi-agent orchestration system that runs concurrent LLM-powered agents with
shared filesystem access, message passing, and automatic context management.

## Quick Start

```bash
# Run with a task (creates a root agent and sends the message)
cargo run -- "Summarize the files in this directory"

# Run in server-only mode (interact via HTTP API)
cargo run

# Select a model
cargo run -- -m haiku "Calculate 2+2"
cargo run -- -m opus "Design a system architecture"
```

## CLI Usage

```
Usage: saturn [-q|--quiet] [-m model] [-p port] [message]

Options:
  -q, --quiet          Show only INFO level logs (hide DEBUG)
  -m, --model <model>  Select model (default: sonnet)
  -p, --port <port>    HTTP API port (default: 3000)
```

### Model Selection

Built-in aliases:

| Alias   | Model              | Provider              |
|---------|--------------------|-----------------------|
| haiku   | claude-haiku-4-5   | Anthropic             |
| sonnet  | claude-sonnet-4-6  | Anthropic             |
| opus    | claude-opus-4-7    | Anthropic             |
| kimi    | kimi-k2.6          | Moonshot AI (BYOK)    |

The `kimi` alias points at `https://api.moonshot.ai/v1/`; provide your
Moonshot key via the BYOK settings UI (`POST /api/v1/provider-keys
{provider: "moonshot", value: "sk-..."}`) — no `saturn.toml` edit needed.

You can also pass genai model names directly:

```bash
cargo run -- -m openai::gpt-4o "hello"
cargo run -- -m ollama::llama3 "hello"
```

Or use custom aliases defined in `saturn.toml` (see [Custom Model Providers](#custom-model-providers)).

## Configuration

Saturn loads configuration from multiple sources, in priority order:

1. **Defaults** (built into the code)
2. **`saturn.toml`** (in the working directory)
3. **Environment variables** (`SATURN_` prefix)
4. **CLI arguments**

### Environment Variables

Any config option can be set via an environment variable. Use `SATURN_` as the
prefix and `__` as the section separator:

```bash
export SATURN_DISPATCHER__DEFAULT_MODEL=claude-haiku-4-5
export SATURN_API__PORT=8080
export SATURN_TOOLS__WEB_SEARCH__KEYS__TAVILY=tvly-your-key
export SATURN_TOOLS__SANDBOX__ENABLED=false
```

**Required (no defaults; startup fails loudly if missing):**

```bash
export SATURN_SESSION__SECRET=$(openssl rand -hex 32)     # Cookie signing key
export SATURN_CREDENTIALS__KEY=$(openssl rand -hex 32)    # Encrypts integration secrets at rest
```

### Full Configuration Reference

```toml
# saturn.toml

[database]
path = "data/saturn.db"        # SQLite database path
busy_timeout_secs = 30       # SQLite busy timeout
max_connections = 10          # Connection pool size

[dispatcher]
poll_interval_ms = 500        # How often to check for ready agents
max_concurrent = 5            # Max agents executing in parallel
default_model = "normal"      # Default tier ("cheap" | "normal" | "powerful") or raw model ID
idle_timeout_secs = 60        # Auto-terminate idle agents after this

[tools]
search_default_limit = 10     # Default limit for search_agents results

[tools.bash]
default_timeout_ms = 30000    # Default bash command timeout
max_timeout_ms = 120000       # Maximum allowed bash timeout
# working_dir = "/some/path" # Default working directory (optional)

[tools.read_file]
max_lines = 2000              # Max lines returned by read_file

[tools.web_search]
provider = "tavily"           # Fallback provider: "tavily" or "exa"
max_results = 5               # Results per search
timeout_ms = 30000            # HTTP request timeout

# Fallback per-provider API keys. Keys and the active provider are normally
# managed live via the settings API/UI (`/api/v1/web-search`, encrypted in
# the DB); DB values win over these. Env-var form:
#   SATURN_TOOLS__WEB_SEARCH__KEYS__TAVILY=tvly-...
#   SATURN_TOOLS__WEB_SEARCH__KEYS__EXA=exa-...
# [tools.web_search.keys]
# tavily = "tvly-..."
# exa    = "exa-..."

# Per-provider tuning. Each provider reads its own section.
# [tools.web_search.tavily]
# search_depth = "basic"     # "basic" or "advanced"
# include_answer = true      # ask Tavily for an AI summary alongside results

# [tools.web_search.exa]
# search_type = "auto"       # "auto" | "neural" | "keyword" | "fast" | ...
# include_text = true        # opt-in for Exa to return snippet text (recommended)

[tools.sandbox]
enabled = true                # Filesystem sandbox (Landlock on Linux, sandbox-exec on macOS)
# allowed_paths = ["/home/user/projects"]  # Allowed read/write roots (defaults to CWD)

[context]
max_tokens = 200000           # Model context window size
compact_threshold = 180000    # Trigger history compaction above this

[api]
port = 3000                   # HTTP API port
host = "127.0.0.1"           # HTTP API bind address
```

### Custom Model Providers

Saturn supports any OpenAI-compatible provider (Kimi, Groq, Together, etc.) and
local models (Ollama) through the `[models.*]` configuration.

Each entry defines an alias that maps to a provider:

```toml
[models.<alias>]
adapter = "..."       # genai adapter: openai, ollama, anthropic, gemini, groq, etc.
model_name = "..."    # Model name as the provider knows it
endpoint = "..."      # Custom API endpoint URL (optional)
api_key_env = "..."   # Env var holding the API key (optional)
```

Once defined, use the alias with `-m`:

```bash
cargo run -- -m kimi "Explain quantum computing"
cargo run -- -m local "Summarize this file"
```

#### Example: Kimi (Moonshot AI)

`kimi` is a built-in alias — no `saturn.toml` entry required. POST your
Moonshot key to the BYOK endpoint and run:

```bash
curl -X POST http://127.0.0.1:3000/api/v1/provider-keys \
  -H 'content-type: application/json' \
  --cookie '__Host-saturn_session=...' \
  -d '{"provider": "moonshot", "value": "sk-your-moonshot-key"}'

cargo run -- -m kimi "Hello from Kimi!"
```

To override the built-in (pin a newer model version, point at a private
Moonshot deployment, or fall back to operator-env auth), add a
`[models.kimi]` stanza — operator entries win over the built-in:

```toml
[models.kimi]
adapter = "openai"
model_name = "kimi-k2.6"
endpoint = "https://moonshot.internal/v1"
byok_provider = "moonshot"   # BYOK store; mutually exclusive with api_key_env
# api_key_env = "MOONSHOT_API_KEY"  # alternative: operator env-managed key
```

#### Example: Ollama (Local Models)

Run models locally with [Ollama](https://ollama.com/):

```toml
[models.local]
adapter = "ollama"
model_name = "llama3:70b"
# ollama defaults to localhost:11434, no API key needed
```

```bash
ollama serve  # start Ollama in another terminal
cargo run -- -m local "Hello from Llama!"
```

#### Example: Groq

```toml
[models.groq]
adapter = "groq"
model_name = "llama-3.3-70b-versatile"
api_key_env = "GROQ_API_KEY"
```

#### Example: Together AI

```toml
[models.together]
adapter = "openai"
model_name = "meta-llama/Llama-3-70b-chat-hf"
endpoint = "https://api.together.xyz/v1/"
api_key_env = "TOGETHER_API_KEY"
```

## HTTP API

When running, Saturn exposes a REST API for managing agents and messages.
Default: `http://127.0.0.1:3000`

Key endpoints:

| Method | Path                          | Description                |
|--------|-------------------------------|----------------------------|
| GET    | `/agents`                     | List all agents            |
| GET    | `/agents/:id`                 | Get agent details          |
| POST   | `/agents/:id/inbox`           | Send a message to an agent |
| GET    | `/agents/:id/inbox`           | Get agent inbox            |
| POST   | `/agents/:id/priority`        | Send priority message      |
| POST   | `/agents/:id/terminate`       | Terminate an agent         |
| GET    | `/graph`                      | Agent hierarchy graph      |
| GET    | `/workstreams`                | List workstreams           |
| GET    | `/events`                     | SSE event stream           |

## Architecture

Saturn runs a **dispatcher loop** that continuously:

1. Auto-terminates idle agents past their timeout
2. Pings agents with unfulfilled callback obligations
3. Finds agents with unprocessed messages
4. Dispatches them for LLM execution (up to `max_concurrent`)

Each agent has its own conversation history, can spawn child agents, send
messages to other agents, and use tools (bash, file I/O, web search). History
is automatically compacted when it exceeds the configured token threshold.
