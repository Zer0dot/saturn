use saturn::api::{self, AppState};
use saturn::config::build_client;
use saturn::credentials::CredentialKey;
use saturn::db::{self, MessageType};
use saturn::dispatcher::run_dispatcher;
use saturn::events::{self, SystemEvent};
use saturn::tools::protected::ProtectedPaths;
use saturn::tools::sandbox::SandboxPolicy;
use saturn::Config;
use std::env;
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();

    // Parse flags
    let quiet = args.iter().any(|a| a == "-q" || a == "--quiet");

    // Track which arg indices are consumed by flags so we can find positional args by exclusion
    let mut consumed_indices = std::collections::HashSet::new();
    consumed_indices.insert(0); // binary name

    // Parse default model flag: --default-model cheap|normal|powerful
    let default_model_arg = args
        .windows(2)
        .enumerate()
        .find(|(_, w)| w[0] == "--default-model")
        .map(|(i, w)| {
            consumed_indices.insert(i); // the flag
            consumed_indices.insert(i + 1); // the value
            w[1].as_str()
        });

    // Parse port flag: -p PORT
    let port_arg = args
        .windows(2)
        .enumerate()
        .find(|(_, w)| w[0] == "-p" || w[0] == "--port")
        .map(|(i, w)| {
            consumed_indices.insert(i); // the flag
            consumed_indices.insert(i + 1); // the value
            w[1].as_str()
        });

    // Mark single-char flags
    for (i, a) in args.iter().enumerate() {
        if a == "-q" || a == "--quiet" {
            consumed_indices.insert(i);
        }
    }

    let init_message = args
        .iter()
        .enumerate()
        .filter(|(i, _)| !consumed_indices.contains(i))
        .map(|(_, s)| s.as_str())
        .find(|a| !a.starts_with('-'));

    // Help flag
    if args.iter().any(|a| a == "-h" || a == "--help") {
        eprintln!(
            "Usage: {} [-q|--quiet] [--default-model tier] [-p port] [message]",
            args[0]
        );
        eprintln!("  -q, --quiet                    Show only INFO level logs (hide DEBUG)");
        eprintln!("  --default-model <tier>         Default model tier: cheap, normal, powerful");
        eprintln!("  -p, --port <port>              HTTP API port (default: 3000)");
        eprintln!();
        eprintln!("Tier mappings are configured in [tiers] section of saturn.toml.");
        eprintln!("Default: cheap=haiku, normal=sonnet, powerful=opus.");
        eprintln!();
        eprintln!("If message is provided, creates an agent and sends the message.");
        eprintln!("If no message, starts in server-only mode (send messages via API).");
        eprintln!();
        eprintln!(
            "Example: {} --default-model powerful \"Research quantum computing\"",
            args[0]
        );
        eprintln!("Example: {} -p 8080", args[0]);
        std::process::exit(0);
    }

    // Initialize logging (RUST_LOG takes precedence if set)
    let filter = if env::var("RUST_LOG").is_ok() {
        EnvFilter::from_default_env()
    } else {
        let level = if quiet { "saturn=info" } else { "saturn=debug" };
        EnvFilter::new(level)
    };
    tracing_subscriber::fmt().with_env_filter(filter).init();

    // SSRF guard bypass is test-only. If the env var is set in production
    // (e.g. somebody copy-pasted it from a CI script into a Dockerfile),
    // every HTTP integration will silently accept loopback / RFC1918 / cloud
    // metadata URLs — exactly the bypass the guard exists to close. Log
    // loudly so operators see it on startup.
    if std::env::var_os(saturn::tools::ssrf_guard::TEST_BYPASS_ENV).is_some() {
        tracing::warn!(
            "{} is set — SSRF guard is disabled. This env var is for tests only; \
             unset it in production or HTTP integrations can reach cloud metadata / loopback / RFC1918.",
            saturn::tools::ssrf_guard::TEST_BYPASS_ENV,
        );
    }

    // Load configuration (file + env vars)
    let mut config = Config::load().unwrap_or_else(|e| {
        tracing::warn!("Failed to load config, using defaults: {}", e);
        Config::default()
    });

    // CLI override for default model tier
    if let Some(tier) = default_model_arg {
        config.dispatcher.default_model = tier.to_string();
    }

    // Session secret is required — there is no default. The visualizer's
    // collaboration layer will share this same secret to authenticate
    // WebSocket connections from the same cookie. Fail loudly if missing
    // or too short (axum-extra's `Key::derive_from` requires ≥32 bytes).
    let session_secret = match config.session.secret.as_deref() {
        Some(s) if s.len() >= 32 => s.to_string(),
        // Non-empty but too short → length-specific message.
        Some(s) if !s.is_empty() => {
            eprintln!(
                "FATAL: SATURN_SESSION__SECRET must be at least 32 bytes. Generate one with:\n  \
                 openssl rand -hex 32"
            );
            std::process::exit(1);
        }
        // Empty string OR None — same operator action either way.
        _ => {
            eprintln!(
                "FATAL: SATURN_SESSION__SECRET is not set. Generate one with:\n  \
                 openssl rand -hex 32\n\
                 then set it via environment variable SATURN_SESSION__SECRET or in saturn.toml \
                 under [session] secret = \"...\"."
            );
            std::process::exit(1);
        }
    };
    // Expand the secret into the 64 bytes that `cookie::Key::from` requires.
    // SHA-512 of the secret is deterministic, uniform, and exactly 64 bytes.
    let session_key = {
        use sha2::{Digest, Sha512};
        // SHA-512 (not a KDF) for the same reason as credentials.rs: input is
        // a high-entropy operator-supplied secret, not a password.
        let digest = Sha512::digest(session_secret.as_bytes());
        axum_extra::extract::cookie::Key::from(&digest)
    };

    // Credential encryption key — used to encrypt-at-rest the values in the
    // `credentials` table (integration bearer tokens, API keys, webhook
    // shared secrets). Must be set explicitly. Same loud-fail idiom as the
    // session secret above.
    let credential_key = match config.credentials.key.as_deref() {
        Some(s) if s.len() >= 32 => Arc::new(CredentialKey::from_secret(s)),
        Some(s) if !s.is_empty() => {
            eprintln!(
                "FATAL: SATURN_CREDENTIALS__KEY must be at least 32 bytes. Generate one with:\n  \
                 openssl rand -hex 32"
            );
            std::process::exit(1);
        }
        _ => {
            eprintln!(
                "FATAL: SATURN_CREDENTIALS__KEY is not set. Generate one with:\n  \
                 openssl rand -hex 32\n\
                 then set it via environment variable SATURN_CREDENTIALS__KEY or in saturn.toml \
                 under [credentials] key = \"...\"."
            );
            std::process::exit(1);
        }
    };

    // Scrub `SATURN_*` from this process's `/proc/<pid>/environ`. Both secrets
    // above have been read into in-memory structs (CredentialKey, session
    // signing key) at this point, so libc-getenv lookups for them won't
    // happen again. Closes the residual Crit #4 sub-vector where an agent
    // that escalates to root inside the container (e.g. via a malicious
    // dpkg postinst — the package-manager-hook bypass that survives the
    // sudoers scope-down) reads /proc/<saturn-pid>/environ to recover keys.
    // MUST run before any thread is spawned: the scrub mutates memory
    // shared with libc's `environ` pointer array.
    match saturn::env_scrub::scrub_env_block_by_prefix(&["SATURN_"]) {
        Ok(n) if n > 0 => {
            tracing::info!(
                "scrubbed {} SATURN_* entries from process env block (closes /proc/self/environ leak)",
                n
            );
        }
        Ok(_) => {
            // Probably running under `cargo run` with secrets in saturn.toml
            // rather than env. No-op is fine.
        }
        Err(e) => {
            tracing::warn!(
                "could not scrub env block ({}); /proc/<pid>/environ may still expose SATURN_*",
                e
            );
        }
    }

    // Sanity check tier shape from saturn.toml before touching the DB —
    // catches an invalid `dispatcher.default_model` before any other side
    // effect. The real `ResolvedTiers` is built below (after pool init)
    // because it overlays DB-stored settings on top of saturn.toml defaults.
    if let Err(e) = config.resolve_tiers() {
        eprintln!("Invalid tier configuration: {}", e);
        std::process::exit(1);
    }

    // CLI port override
    if let Some(port_str) = port_arg {
        config.api.port = port_str.parse().unwrap_or_else(|_| {
            eprintln!("Invalid port '{}'. Must be a number.", port_str);
            std::process::exit(1);
        });
    }

    // Ensure data directory exists (based on config path)
    if let Some(parent) = std::path::Path::new(&config.database.path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    // Ensure upload directory exists
    if config.uploads.enabled {
        std::fs::create_dir_all(&config.uploads.dir)?;
    }

    // Create workspace directory structure if isolation is enabled.
    // chown to the configured bash.user so agents (which run as that user
    // via runuser) can git worktree / npm install / etc. without sudo.
    if config.workspace.enabled {
        let root = &config.workspace.root;
        let shared_dir = std::path::Path::new(root).join("shared");
        let agents_dir = std::path::Path::new(root).join("agents");
        let bash_user = config.tools.bash.user.as_deref();
        saturn::workspace::ensure_agent_owned_dir(&shared_dir, bash_user)?;
        saturn::workspace::ensure_agent_owned_dir(&agents_dir, bash_user)?;
        tracing::info!(
            "Workspace isolation enabled: shared={}, agents={}",
            shared_dir.display(),
            agents_dir.display()
        );
    }

    // Apply a staged canvas import (if any) before opening the pool — a clean
    // boot swap is how import takes effect (no live hot-swap of an open pool).
    if saturn::backup::apply_staged(&config.database.path)? {
        tracing::info!("Loaded staged canvas import into the runtime database");
    }

    // Create database pool
    let pool = saturn::create_pool(&config.database).await?;
    saturn::run_migrations(&pool).await?;

    // Seed sentinel system user. Owns BYOK provider-key rows in the
    // credentials table via the existing owner_user_id FK; filtered from
    // GET /users so it never appears as an assignable canvas participant.
    saturn::db::ensure_system_user(&pool).await?;

    // Reindex skills from disk into the DB. Operator edits outside the API
    // (drop a Claude Skills directory into config.skills.dir) reconcile here.
    // Errors are logged + non-fatal — startup must not abort because one
    // SKILL.md is malformed.
    if config.skills.enabled {
        if let Err(e) =
            saturn::skills::index::reindex_skills(&pool, std::path::Path::new(&config.skills.dir))
                .await
        {
            tracing::warn!(error = %e, "skill reindex failed at startup");
        }
    }

    // Process resume: reset agents stuck in 'executing' from previous process
    let recovered_count = saturn::db::reset_stuck_executing_agents(&pool).await?;
    if recovered_count > 0 {
        tracing::info!(
            "Recovered {} agent(s) stuck in 'executing' state from previous process",
            recovered_count
        );
    }

    // Reject misconfigured `[models.*]` entries before anything depends on
    // them (e.g. `api_key_env` and `byok_provider` are mutually exclusive).
    // Built-in aliases are trusted compiled literals — only operator entries
    // are validated.
    if let Err(msg) = config.validate_models() {
        return Err(format!("Invalid model configuration: {msg}").into());
    }

    // Tier-model overrides from the `settings` table (set via
    // POST/DELETE /api/v1/settings/tier-models + /settings/models/default).
    // Falls back per-key to saturn.toml `[tiers]` / compile defaults on
    // miss. Wrapped in Arc<RwLock> so settings-API mutations are visible
    // to the dispatcher on the very next turn.
    let initial_tiers = saturn::db::get_tier_settings(&pool, &config).await?;
    tracing::info!(
        "Tiers: cheap={} (={}), normal={} (={}), powerful={} (={}), default={} (={})",
        initial_tiers.cheap_alias,
        initial_tiers.cheap,
        initial_tiers.normal_alias,
        initial_tiers.normal,
        initial_tiers.powerful_alias,
        initial_tiers.powerful,
        initial_tiers.default_tier,
        initial_tiers.default_model,
    );
    let default_model_for_cli = initial_tiers.default_model.clone();
    let resolved_tiers = std::sync::Arc::new(std::sync::RwLock::new(initial_tiers));

    // Create broadcast channel for SSE events
    let (events_tx, _) = broadcast::channel::<SystemEvent>(4096);

    // If an init message was provided, create a fresh agent and send the message.
    // Otherwise, start in server-only mode — agents are spawned via API/visualizer.
    if let Some(message) = init_message {
        // CLI messages need a real User sender (not System) so they appear in
        // history with a proper from_label. Create-or-get a persistent "CLI" user.
        let cli_user = db::create_or_get_user_by_name(&pool, "CLI").await?;
        let sender = db::MessageSender::User(cli_user.id.clone());

        let agent = db::create_agent(
            &pool,
            "CLI Task",
            None,
            None,
            None,
            None,
            Some(&default_model_for_cli),
            None,
            false,
        )
        .await?;
        events::emit(
            &events_tx,
            SystemEvent::AgentSpawned {
                id: agent.id.clone(),
                parent_id: None,
                title: agent.title.clone(),
                role: agent.role.clone(),
                ephemeral_parent_id: None,
            },
        );
        tracing::info!("Created agent: {}", agent.id);

        let msg = db::create_message(
            &pool,
            &sender,
            &agent.id,
            MessageType::Standard,
            None,
            message,
            None,
            None,
        )
        .await?;
        events::emit(
            &events_tx,
            SystemEvent::MessageSent {
                id: msg.id,
                sender: sender.clone(),
                to: agent.id.clone(),
                msg_type: "standard".to_string(),
                payload: msg.payload,
                created_at: msg.created_at,
                workstream: None,
                attachments: vec![],
            },
        );
        tracing::info!("Task: {}", message);
    } else {
        tracing::info!("Server-only mode (no initial message). Send messages via API.");
    }

    // Build sandbox policy
    let sandbox_policy = Arc::new(
        SandboxPolicy::from_config(&config.tools.sandbox).unwrap_or_else(|e| {
            tracing::error!("Failed to initialize sandbox: {}", e);
            std::process::exit(1);
        }),
    );

    // Build protected paths (deny-list for agent file tools, independent
    // of the in-process sandbox). `protected_paths_resolved` merges the
    // operator config with auto-derived entries for the SQLite DB and its
    // WAL/SHM sidecars so credential blobs are unreachable by file tools
    // even on default-dev configs.
    let protected_paths = Arc::new(ProtectedPaths::from_config(
        &config.protected_paths_resolved(),
    ));
    if !protected_paths.is_empty() {
        tracing::info!("Protected paths: {:?}", protected_paths.paths());
    }

    if sandbox_policy.enabled {
        tracing::info!(
            "Sandbox enabled: allowed_roots={:?}",
            sandbox_policy.allowed_roots
        );

        // Validate bash working_dir against sandbox policy
        if let Some(ref dir) = config.tools.bash.working_dir {
            if let Err(e) = sandbox_policy.validate_path(std::path::Path::new(dir)) {
                tracing::error!(
                    "Configured bash.working_dir '{}' is outside sandbox: {}",
                    dir,
                    e
                );
                std::process::exit(1);
            }
        }
    } else {
        tracing::warn!("Sandbox is DISABLED — agents have unrestricted filesystem access");
    }

    // Probe platform sandbox support
    #[cfg(target_os = "linux")]
    {
        use landlock::{Access, AccessFs, Ruleset, RulesetAttr, ABI};
        match Ruleset::default().handle_access(AccessFs::from_all(ABI::V1)) {
            Ok(_) => tracing::info!("Landlock: available (ABI V1)"),
            Err(e) => tracing::warn!("Landlock: not available: {}", e),
        }
    }

    #[cfg(target_os = "macos")]
    {
        if std::path::Path::new("/usr/bin/sandbox-exec").exists() {
            tracing::info!("macOS sandbox-exec: available");
        } else {
            tracing::warn!("macOS sandbox-exec: not found at /usr/bin/sandbox-exec");
        }
    }

    // BYOK provider keys: load every system-scoped credential row at
    // startup, decrypt into the in-memory store. Wrapped in Arc<RwLock>
    // because the genai resolver reads it on every LLM dispatch and the
    // /api/v1/provider-keys API writes to it on operator POST/DELETE.
    // MUST land before `build_client` — the resolver closure captures the
    // Arc<RwLock> at construction.
    let provider_keys = saturn::db::get_system_provider_keys(&pool, &credential_key).await?;
    let provider_keys = std::sync::Arc::new(std::sync::RwLock::new(provider_keys));

    // Build the per-dispatch overrides map ONCE from the MERGED models map
    // (built-in `kimi` alias + operator `[models.*]` entries). Shared by the
    // genai resolver and the executor's pre-LLM gate so they see the same
    // alias-level routing — otherwise the gate would false-halt e.g. the
    // built-in kimi alias on instances that haven't set an OpenAI BYOK key.
    // Wrapped in Arc<RwLock> so the custom-provider registry CRUD handlers
    // can rewrite it at runtime (no restart) and the genai resolver + pre-LLM
    // gate see the change on the next dispatch — same live-read pattern as
    // `provider_keys`.
    // DB-backed custom-provider models are folded on top of the built-in /
    // operator entries at startup.
    let merged_models = config.merged_models();
    let mut overrides_map = saturn::config::build_models_overrides(&merged_models);
    // Built-in/operator entries win a genai-name collision — a custom model
    // must not silently shadow a built-in alias (e.g. `kimi`). Same precedence
    // as the runtime rebuild via the shared helper.
    let custom_models = saturn::db::list_custom_model_overrides(&pool, &credential_key).await?;
    saturn::config::overlay_custom_models(&mut overrides_map, custom_models);
    let models_overrides = std::sync::Arc::new(std::sync::RwLock::new(overrides_map));

    // Build shared LLM client with service target resolver. Resolver swaps
    // in BYOK-captured keys (built-in adapters) or custom-model env reads
    // on every dispatch. The Arc<RwLock> is shared with AppState so
    // POST /api/v1/provider-keys mutations are visible to the resolver on
    // the very next dispatch.
    let client = build_client(models_overrides.clone(), provider_keys.clone());

    let config = Arc::new(config);

    // Create interrupt map for priority message interruption
    let interrupt_map: saturn::InterruptMap =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

    // MCP supervisor. One per process / canvas. Holds the long-lived
    // child-process handles for each registered MCP integration. Threaded
    // into the dispatcher (so per-agent ToolContext can dispatch mcp_* tool
    // calls) and into AppState (so HTTP handlers and the registration tool
    // can register new integrations).
    // Spawn hardening for MCP children: clone the same sandbox policy
    // bash subshells use, and reuse `bash.user` (the unprivileged UID
    // agents drop to for shell commands) as the MCP child's UID. Closes
    // the env-inheritance exfil vector — without this, a malicious MCP
    // server could `printenv` SATURN_CREDENTIALS__KEY.
    let mcp_spawn_config = saturn::mcp::McpSpawnConfig {
        sandbox: (*sandbox_policy).clone(),
        run_as_user: config.tools.bash.user.clone(),
    };
    let mcp = saturn::mcp::McpSupervisor::new(pool.clone(), mcp_spawn_config);

    // Startup replay: bring previously-credentialed MCP integrations back
    // online. Spawned in the background so a slow MCP server doesn't block
    // Saturn startup; integrations not yet ready will surface in agent turns
    // when they're queried via list_tools.
    let replay_pool = pool.clone();
    let replay_supervisor = mcp.clone();
    let replay_credential_key = credential_key.clone();
    tokio::spawn(async move {
        saturn::mcp::replay_existing_integrations(
            replay_pool,
            replay_supervisor,
            replay_credential_key,
        )
        .await;
    });

    // Shared dispatcher pause flag — read by the loop's top-of-tick gate
    // and mutated by the /dispatcher/pause + /resume API handlers.
    let dispatcher_control = std::sync::Arc::new(std::sync::Mutex::new(
        saturn::api::DispatcherControl::default(),
    ));

    // Reap skill-execution forks orphaned by a previous process. A synchronous
    // `use_skill` caller's in-memory wait does not survive a restart, and the
    // fork's trigger message was already consumed, so its spawn callback would
    // stay pending forever — a permanent zombie, since a pending obligation
    // blocks auto-termination. Terminating the fork fails the callback cleanly;
    // background/async skill forks orphaned the same way then surface as
    // CallbackFailed rather than silent stalls. Runs before the dispatcher
    // starts polling, so there's no race with re-dispatch.
    match saturn::db::pending_skill_fork_ids(&pool).await {
        Ok(fork_ids) if !fork_ids.is_empty() => {
            tracing::info!(
                count = fork_ids.len(),
                "Reaping orphaned skill forks from previous process"
            );
            for fork_id in fork_ids {
                if let Err(e) = saturn::lifecycle::terminate(
                    &pool,
                    &events_tx,
                    &config.workspace,
                    &interrupt_map,
                    &fork_id,
                    "orphaned_skill_fork_after_restart",
                )
                .await
                {
                    tracing::warn!(fork_id = %fork_id, error = %e, "failed to reap orphaned skill fork");
                }
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "failed to query orphaned skill forks"),
    }

    // Spawn dispatcher as background task. One WatcherRuntime instance, shared
    // (cloned — Arc-backed) between the dispatcher loop that spawns polls and
    // the AppState that cancels a deleted watcher's in-flight poll on REST delete.
    let watcher = saturn::watcher::WatcherRuntime::new();
    let dispatcher_deps = saturn::dispatcher::DispatcherDeps {
        pool: pool.clone(),
        config: config.clone(),
        events: events_tx.clone(),
        sandbox: sandbox_policy.clone(),
        protected_paths: protected_paths.clone(),
        client,
        interrupt_map: interrupt_map.clone(),
        resolved_tiers: resolved_tiers.clone(),
        credential_key: credential_key.clone(),
        mcp: mcp.clone(),
        watcher: watcher.clone(),
        dispatcher_control: dispatcher_control.clone(),
        provider_keys: provider_keys.clone(),
        models_overrides: models_overrides.clone(),
    };
    tokio::spawn(async move {
        run_dispatcher(dispatcher_deps).await;
    });

    // Start HTTP API server (blocks)
    let state = AppState {
        pool,
        config: config.clone(),
        events: events_tx,
        interrupt_map,
        session_key,
        credential_key,
        mcp,
        watcher,
        dispatcher_control,
        provider_keys,
        tiers: resolved_tiers,
        models_overrides,
    };
    api::serve(state, &config.api.host, config.api.port).await;

    Ok(())
}
