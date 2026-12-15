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
    let cli = parse_args(&args);

    if cli.help {
        eprintln!(
            "Usage: {} [-q|--quiet] [--default-model tier] [-p port] [--max-concurrent n] [message]",
            args[0]
        );
        eprintln!("  -q, --quiet                    Show only INFO level logs (hide DEBUG)");
        eprintln!("  --default-model <tier>         Default model tier: cheap, normal, powerful");
        eprintln!("  -p, --port <port>              HTTP API port (default: 3000)");
        eprintln!(
            "  --max-concurrent <n>           Dispatcher concurrency cap for this run (>=1);"
        );
        eprintln!("                                 overrides the saved setting, not persisted");
        eprintln!();
        eprintln!("Tier mappings are configured in [tiers] section of saturn.toml.");
        // Read from the defaults rather than restated, or it drifts silently.
        let t = saturn::config::TiersConfig::default();
        eprintln!(
            "Default: cheap={}, normal={}, powerful={}.",
            t.cheap, t.normal, t.powerful
        );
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

    // Config loads before tracing init so `[logging]` can add a file sink;
    // the failure arm must eprintln — tracing macros are no-ops pre-init.
    let mut config =
        Config::load().map_err(|e| format!("FATAL: invalid runtime configuration: {e}"))?;
    saturn::config::take_secrets_file(&mut config).map_err(|e| format!("FATAL: {e}"))?;
    // Same-UID native agents must not read secrets via /proc/<pid>/environ or mem.
    #[cfg(target_os = "linux")]
    if config.selfhost.native {
        // SAFETY: prctl with integer arguments has no memory effects.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    }

    // RUST_LOG takes precedence over the quiet-flag default filter.
    let filter = if env::var("RUST_LOG").is_ok() {
        EnvFilter::from_default_env()
    } else {
        let level = if cli.quiet {
            "saturn=info"
        } else {
            "saturn=debug"
        };
        EnvFilter::new(level)
    };
    // Guard must live for the whole process or buffered file lines are lost.
    let _log_guard = init_tracing(filter, config.logging.dir.as_deref());

    // SSRF-guard bypass is test-only; in prod it would let HTTP integrations
    // reach loopback/RFC1918/cloud metadata — warn loudly at startup.
    if std::env::var_os(saturn::tools::ssrf_guard::TEST_BYPASS_ENV).is_some() {
        tracing::warn!(
            "{} is set — SSRF guard is disabled. This env var is for tests only; \
             unset it in production or HTTP integrations can reach cloud metadata / loopback / RFC1918.",
            saturn::tools::ssrf_guard::TEST_BYPASS_ENV,
        );
    }

    if let Some(tier) = cli.default_model {
        config.dispatcher.default_model = tier.to_string();
    }

    // Required, no default; shared with the visualizer collab layer for the
    // same session cookie. Must be ≥32 bytes or fail loudly.
    let session_secret = require_secret(
        config.session.secret.as_deref(),
        "SATURN_SESSION__SECRET",
        "session",
        "secret",
    )
    .to_string();
    let session_key = saturn::config::derive_session_key(&session_secret);

    // Encrypts-at-rest the `credentials` table; required, same loud-fail idiom.
    let credential_key = Arc::new(CredentialKey::from_secret(require_secret(
        config.credentials.key.as_deref(),
        "SATURN_CREDENTIALS__KEY",
        "credentials",
        "key",
    )));

    let key_tags = saturn::db::user_store::KeyTags::new(
        config.credentials.key.as_deref().unwrap_or_default(),
        &session_secret,
    );

    // Scrub SATURN_* from /proc/self/environ so a root-escalated agent can't
    // recover secrets from environ. MUST run before any thread spawns —
    // mutates memory shared with libc's `environ` array.
    match saturn::env_scrub::scrub_env_block_by_prefix(&["SATURN_"]) {
        Ok(n) if n > 0 => {
            tracing::info!(
                "scrubbed {} SATURN_* entries from process env block (closes /proc/self/environ leak)",
                n
            );
        }
        Ok(_) => {
            // No entries — secrets likely came from saturn.toml, not env.
        }
        Err(e) => {
            tracing::warn!(
                "could not scrub env block ({}); /proc/<pid>/environ may still expose SATURN_*",
                e
            );
        }
    }

    // Validate tier shape before any side effect; the real ResolvedTiers is
    // built after pool init (it overlays DB-stored settings).
    if let Err(e) = config.resolve_tiers() {
        eprintln!("Invalid tier configuration: {}", e);
        std::process::exit(1);
    }

    // Fail boot on a malformed edge-proof secret rather than panicking a
    // request path or silently 403ing the fleet at runtime.
    #[cfg(feature = "hosted")]
    if let Err(msg) = config.tenant.validate_edge_proof() {
        eprintln!("FATAL: invalid SATURN_TENANT__EDGE_PROOF: {msg}");
        std::process::exit(1);
    }

    if let Some(port_str) = cli.port {
        config.api.port = port_str.parse().unwrap_or_else(|_| {
            eprintln!("Invalid port '{}'. Must be a number.", port_str);
            std::process::exit(1);
        });
    }

    // Validated up front; applied after the DB-stored cap loads (flag wins
    // for this launch, never persisted).
    let max_concurrent_flag: Option<usize> = cli.max_concurrent.map(|s| {
        parse_dispatcher_cap(s).unwrap_or_else(|| {
            eprintln!("Invalid --max-concurrent '{}'. Must be an integer >= 1.", s);
            std::process::exit(1);
        })
    });

    if let Err(message) = config.validate_bash() {
        return Err(format!("Invalid bash configuration: {message}").into());
    }
    config.api.validate_path_prefix()?;
    config.paths.validate_canvas_id()?;

    saturn::tools::agent_ns::initialize_runtime(&config)
        .await
        .map_err(|e| format!("FATAL: isolation startup refused: {e}"))?;

    // Refuse a newer DB before the import swap or the writable WAL open.
    let staged = check_startup_schema(&config.database).await?;

    if let Some(parent) = std::path::Path::new(&config.database.path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    if config.uploads.enabled {
        std::fs::create_dir_all(&config.uploads.dir)?;
    }

    // chown to bash.user so agents (which run as that user via runuser)
    // can git worktree / npm install / etc. without sudo.
    if config.workspace.enabled {
        let root = &config.workspace.root;
        let shared_dir = std::path::Path::new(root).join("shared");
        let agents_dir = std::path::Path::new(root).join("agents");
        let bash_user = config.tools.bash.user.as_deref();
        saturn::workspace::ensure_agent_owned_dir(&shared_dir, bash_user)?;
        saturn::workspace::ensure_agents_container(std::path::Path::new(root))?;
        tracing::info!(
            "Workspace isolation enabled: shared={}, agents={}",
            shared_dir.display(),
            agents_dir.display()
        );
    }

    // Apply a staged canvas import (if any) before opening the pool — a clean
    // boot swap is how import takes effect (no live hot-swap of an open pool).
    if staged && saturn::backup::apply_staged(&config.database.path)? {
        tracing::info!("Loaded staged canvas import into the runtime database");
    }

    // Canvas ladder, then the host-level user store (identity, provider
    // credentials, skills catalog) shared by every canvas runtime.
    let user_store_path = config.user_store_path();
    // A store given explicitly is one shared between canvases: refuse to
    // touch it with secrets other than the ones it was shared under.
    let store_is_explicit = config
        .paths
        .user_store
        .as_deref()
        .is_some_and(|p| !p.is_empty());
    let pool = match saturn::db::user_store::open_with_keys(
        &config.database,
        user_store_path.as_deref(),
        &config.paths.canvas_id,
        Some((&key_tags, store_is_explicit)),
    )
    .await
    {
        Ok(pool) => pool,
        Err(saturn::db::user_store::UserStoreError::KeyMismatch) => {
            eprintln!(
                "FATAL: SATURN_CREDENTIALS__KEY/SESSION__SECRET does not match the shared user store"
            );
            std::process::exit(1);
        }
        Err(saturn::db::user_store::UserStoreError::CanvasMigration(e)) => {
            return Err(format!("FATAL: opening runtime database: {e}").into());
        }
        Err(e) => return Err(e.into()),
    };

    #[cfg(target_os = "linux")]
    if let Err(error) = saturn::backup::import_new::recover_at_boot(&config, &pool).await {
        tracing::warn!(%error, "canvas import recovery is pending");
    }

    // Seed sentinel system user: owns BYOK provider-key rows (owner_user_id
    // FK), filtered from GET /users so it's never an assignable participant.
    saturn::db::ensure_system_user(&pool).await?;
    if let Err(error) = saturn::agent_processes::instance(&pool).await {
        tracing::warn!(%error, "process owner marker unavailable; the sweep retries");
    }
    saturn::tools::agent_ns::require_native_approval(&pool, &config)
        .await
        .map_err(|e| format!("FATAL: native startup refused: {e}"))?;

    // Reindex skills from disk (reconciles operator edits outside the API);
    // errors are non-fatal so a malformed SKILL.md can't abort startup.
    if config.skills.enabled {
        if let Err(e) = saturn::skills::index::reindex_skills(
            &pool,
            std::path::Path::new(&config.skills.dir),
            &config.skills.canvas_id,
        )
        .await
        {
            tracing::warn!(error = %e, "skill reindex failed at startup");
        }
    }

    // Reclaim workspaces whose agent is gone (cleanup lost to a crash, or a
    // replaced database); safe only here, before the dispatcher can spawn.
    let reaped = saturn::workspace::reap_orphans_at_boot(&pool, &config.workspace).await?;
    if reaped > 0 {
        tracing::info!("Reaped {} orphaned agent workspace(s)", reaped);
    }

    // Process resume: reset agents stuck mid-turn from previous process
    let recovered_count = saturn::db::reset_stuck_executing_agents(&pool).await?;
    if recovered_count > 0 {
        tracing::info!(
            "Recovered {} agent(s) stuck mid-turn (executing/reconnecting) from previous process",
            recovered_count
        );
    }

    // Reject misconfigured `[models.*]` entries (e.g. mutually exclusive
    // `api_key_env`/`byok_provider`) before anything depends on them; only
    // operator entries are validated — built-ins are trusted literals.
    if let Err(msg) = config.validate_models() {
        return Err(format!("Invalid model configuration: {msg}").into());
    }

    // BYOK provider keys: decrypt every system-scoped row into an in-memory
    // Arc<RwLock> (genai resolver reads it per dispatch, provider-keys API
    // writes it). MUST land before `build_client` — its closure captures the Arc.
    let provider_keys = saturn::db::get_system_provider_keys(&pool, &credential_key).await?;
    let provider_keys = std::sync::Arc::new(std::sync::RwLock::new(provider_keys));

    let (events_tx, _) = broadcast::channel::<SystemEvent>(4096);

    // Discovered provider models from `settings`; loaded before tiers so a
    // tier pinned to a discovered id still validates. Arc<RwLock> — a
    // background refresh (one per keyed provider) swaps it live.
    let discovered_models =
        saturn::model_discovery::init_discovered_models(&pool, &config, &provider_keys, &events_tx)
            .await?;

    // Tier-model overrides from `settings` (falls back per-key to
    // saturn.toml `[tiers]` / compile defaults). Arc<RwLock> so settings-API
    // mutations are visible to the dispatcher on the very next turn.
    let initial_tiers = {
        let discovered = discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        // The override map is built further down, but a tier pinned to a
        // custom model must validate here or it silently reverts at boot.
        let mut custom = saturn::config::ModelOverridesMap::default();
        saturn::config::overlay_custom_models(
            &mut custom,
            saturn::db::list_custom_model_overrides(
                &pool,
                &credential_key,
                config.selfhost.managed_providers(),
            )
            .await?,
        );
        saturn::db::seed_tier_efforts(&pool, &config, &discovered, &custom).await?;
        saturn::db::get_tier_settings(&pool, &config, &discovered, &custom).await?
    };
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

    // CLI arg spawns a fresh agent and sends the message; else server-only mode.
    if let Some(message) = cli.init_message {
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
                avatar_path: None,
            },
        );
        tracing::info!("Created agent: {}", agent.id);

        let msg = db::create_message(
            &pool,
            &sender,
            &agent.id,
            MessageType::Standard,
            db::Urgency::Normal,
            None,
            message,
            None,
            None,
        )
        .await?;
        events::emit_message_sent(&events_tx, &msg);
        tracing::info!("Task: {}", message);
    } else {
        tracing::info!("Server-only mode (no initial message). Send messages via API.");
    }

    let sandbox_policy = Arc::new(
        SandboxPolicy::from_config(&config.tools.sandbox).unwrap_or_else(|e| {
            tracing::error!("Failed to initialize sandbox: {}", e);
            std::process::exit(1);
        }),
    );

    // Deny-list for agent file tools, independent of the in-process sandbox.
    // `protected_paths_resolved` merges operator config with auto-derived
    // SQLite DB + WAL/SHM entries so credential blobs stay unreachable.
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

    // Merged-models overrides map, shared (same model routing) by the genai
    // resolver and pre-LLM gate — else the gate could false-halt a built-in
    // like `kimi-k3`. Arc<RwLock>: custom-provider CRUD rewrites it live.
    let merged_models = config.merged_models();
    let mut overrides_map = saturn::config::build_models_overrides(&merged_models);
    // Built-in/operator entries win a genai-name collision — a custom model
    // can't shadow a built-in (e.g. `kimi-k3`).
    let custom_models = saturn::db::list_custom_model_overrides(
        &pool,
        &credential_key,
        config.selfhost.managed_providers(),
    )
    .await?;
    saturn::config::overlay_custom_models(&mut overrides_map, custom_models);

    let models_overrides = std::sync::Arc::new(std::sync::RwLock::new(overrides_map));

    // Resolver swaps in BYOK-captured keys or custom-model env reads per
    // dispatch; Arc<RwLock> shared with AppState so provider-keys API
    // mutations are visible on the very next dispatch.
    let client = build_client(models_overrides.clone(), provider_keys.clone());

    let config = Arc::new(config);

    let interrupt_map: saturn::InterruptMap =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

    // MCP supervisor: one per canvas, holds long-lived child-process handles,
    // shared by the dispatcher (mcp_* dispatch) and AppState. Spawns MCP
    // children under bash.user's UID to close a SATURN_CREDENTIALS__KEY leak.
    let mcp_spawn_config = saturn::mcp::McpSpawnConfig {
        sandbox: (*sandbox_policy).clone(),
        run_as_user: config.tools.bash.user.clone(),
        command_policy: Some(config.mcp.clone()),
    };
    let mcp =
        saturn::mcp::McpSupervisor::with_events(pool.clone(), mcp_spawn_config, events_tx.clone());
    // Per-model context overrides from `settings`; Arc<RwLock> so settings-API
    // writes reach the dispatcher on the very next turn.
    let model_context = saturn::db::get_model_context_overrides(&pool).await?;
    let model_context = std::sync::Arc::new(std::sync::RwLock::new(model_context));
    let launch_judges = saturn::executor::launch_judges(
        client.clone(),
        provider_keys.clone(),
        models_overrides.clone(),
        model_context.clone(),
        discovered_models.clone(),
        config.clone(),
        resolved_tiers.clone(),
    );
    saturn::approval::set_launch_judges(launch_judges.clone());
    saturn::approval::set_launch_protected(protected_paths.clone());
    mcp.set_judges(launch_judges.clone());

    // Replay credentialed MCP integrations in the background so a slow
    // server doesn't block startup; not-yet-ready ones surface via list_tools.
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

    boot_reap(&pool, &events_tx, &config, &interrupt_map).await;
    tokio::spawn(saturn::executor::recover_authorization(
        pool.clone(),
        events_tx.subscribe(),
        config.selfhost.native,
        launch_judges,
    ));

    // Live dispatcher cap: `--max-concurrent` > stored setting > saturn.toml.
    // Settings writes land in the atomic; the loop reads it every tick.
    let stored_cap = saturn::db::get_dispatcher_cap(&pool, &config).await?;
    let dispatcher_cap = Arc::new(std::sync::atomic::AtomicUsize::new(initial_dispatcher_cap(
        max_concurrent_flag,
        stored_cap,
    )));

    // One Arc-backed WatcherRuntime shared between the dispatcher loop (spawns
    // polls) and AppState (cancels an in-flight poll on REST delete).
    let watcher = saturn::watcher::WatcherRuntime::new();
    let demos = saturn::api::demos::DemoRegistry::default();
    demos.set_private_origins(saturn::api::demos::origin::enabled(&config));
    let _demo_lifecycle = demos.bind_lifecycle(pool.clone(), events_tx.subscribe());
    let github_reconcile = saturn::github_reconcile::ReconcileCache::new();
    let github_pat_reconcile = saturn::github_reconcile::PatReconcileCache::new();
    let user_store = saturn::user_store_sync::UserStoreSync::for_pool(
        &pool,
        &credential_key,
        &config,
        &provider_keys,
        &models_overrides,
        &github_reconcile,
        &github_pat_reconcile,
    )
    .await?;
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
        demos: demos.clone(),
        watcher: watcher.clone(),
        dispatcher_control: dispatcher_control.clone(),
        dispatcher_cap: dispatcher_cap.clone(),
        provider_keys: provider_keys.clone(),
        models_overrides: models_overrides.clone(),
        model_context: model_context.clone(),
        discovered_models: discovered_models.clone(),
        user_store: user_store.clone(),
    };
    tokio::spawn(async move {
        run_dispatcher(dispatcher_deps).await;
    });

    let state = AppState {
        pool,
        config: config.clone(),
        events: events_tx,
        interrupt_map,
        session_key,
        credential_key,
        mcp,
        demos,
        watcher,
        dispatcher_control,
        dispatcher_cap,
        provider_keys,
        tiers: resolved_tiers,
        models_overrides,
        model_context,
        model_context_write: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        discovered_models,
        github_reconcile,
        github_pat_reconcile,
        user_store,
        codex_login: saturn::api::auth_codex::CodexLoginState::default(),
    };
    // Keys/models may have shifted while down — re-point any tier stuck on a
    // model that can no longer dispatch before serving.
    api::heal_broken_tiers(&state).await;
    if config.selfhost.codex_oauth {
        let refresh_state = state.clone();
        tokio::spawn(async move {
            saturn::api::auth_codex::run_refresh_loop(refresh_state).await;
        });
    }
    api::serve(state, &config.api.host, config.api.port).await;

    Ok(())
}

async fn check_startup_schema(database: &saturn::config::DatabaseConfig) -> Result<bool, String> {
    let path = &database.path;
    if let Some(uri) = path.strip_prefix("file:") {
        if is_memory_db_uri(uri) {
            return Ok(false);
        }
        return Err(
            "FATAL: [database] path must be a filesystem path, not a disk SQLite URI".into(),
        );
    }
    let timeout = std::time::Duration::from_secs(database.busy_timeout_secs);
    let live = db::check_schema_at_path(path, timeout).await;
    if let Err(ref error) = live {
        if !error.is_corrupt_database() {
            return Err(format!("FATAL: runtime database {path:?}: {error}"));
        }
    }

    let staged = saturn::backup::import_path(path);
    let present = db::check_staged_schema(&staged, timeout)
        .await
        .map_err(|e| format!("FATAL: runtime database {staged:?}: {e}"))?;
    // A readable, compatible staged import can still restore a corrupt canvas.
    if !present {
        live.map_err(|e| format!("FATAL: runtime database {path:?}: {e}"))?;
    }
    Ok(present)
}

fn is_memory_db_uri(uri: &str) -> bool {
    let uri = uri.split('#').next().unwrap_or(uri);
    let (name, query) = uri.split_once('?').unwrap_or((uri, ""));
    (name == ":memory:" || query.split('&').any(|param| param == "mode=memory"))
        && query
            .split('&')
            .all(|param| matches!(param, "" | "mode=memory" | "cache=shared" | "cache=private"))
}

#[derive(Debug, Default, PartialEq)]
struct CliArgs<'a> {
    quiet: bool,
    help: bool,
    default_model: Option<&'a str>,
    port: Option<&'a str>,
    max_concurrent: Option<&'a str>,
    init_message: Option<&'a str>,
}

/// The value after the first of `names`, marking both indices consumed.
fn flag_value<'a>(
    args: &'a [String],
    names: &[&str],
    consumed: &mut std::collections::HashSet<usize>,
) -> Option<&'a str> {
    let i = args
        .windows(2)
        .position(|w| names.contains(&w[0].as_str()))?;
    consumed.insert(i);
    consumed.insert(i + 1);
    Some(args[i + 1].as_str())
}

/// Positional message = first unconsumed non-flag arg after the binary name.
fn parse_args(args: &[String]) -> CliArgs<'_> {
    let is_quiet = |a: &String| a == "-q" || a == "--quiet";
    let mut consumed = std::collections::HashSet::from([0]);
    let default_model = flag_value(args, &["--default-model"], &mut consumed);
    let port = flag_value(args, &["-p", "--port"], &mut consumed);
    let max_concurrent = flag_value(args, &["--max-concurrent"], &mut consumed);
    for (i, a) in args.iter().enumerate() {
        if is_quiet(a) {
            consumed.insert(i);
        }
    }
    let init_message = args
        .iter()
        .enumerate()
        .filter(|(i, _)| !consumed.contains(i))
        .map(|(_, s)| s.as_str())
        .find(|a| !a.starts_with('-'));
    CliArgs {
        quiet: args.iter().any(is_quiet),
        help: args.iter().any(|a| a == "-h" || a == "--help"),
        default_model,
        port,
        max_concurrent,
        init_message,
    }
}

/// A required ≥32-byte secret; exits the process when missing or short.
fn require_secret<'a>(value: Option<&'a str>, env_var: &str, section: &str, key: &str) -> &'a str {
    match value {
        Some(s) if s.len() >= 32 => s,
        Some(s) if !s.is_empty() => {
            eprintln!(
                "FATAL: {env_var} must be at least 32 bytes. Generate one with:\n  \
                 openssl rand -hex 32"
            );
            std::process::exit(1);
        }
        _ => {
            eprintln!(
                "FATAL: {env_var} is not set. Generate one with:\n  \
                 openssl rand -hex 32\n\
                 then set it via environment variable {env_var} or in saturn.toml \
                 under [{section}] {key} = \"...\"."
            );
            std::process::exit(1);
        }
    }
}

/// Fail forks a restart orphaned; must run before the dispatcher starts.
async fn boot_reap(
    pool: &sqlx::SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    config: &Config,
    interrupt_map: &saturn::InterruptMap,
) {
    // The synchronous `use_skill` caller's wait is lost, so their spawn
    // callback would stay pending forever unless failed here.
    match saturn::db::pending_skill_fork_ids(pool).await {
        Ok(fork_ids) if !fork_ids.is_empty() => {
            tracing::info!(
                count = fork_ids.len(),
                "Reaping orphaned skill forks from previous process"
            );
            for fork_id in fork_ids {
                if let Err(e) = saturn::lifecycle::terminate(
                    pool,
                    events_tx,
                    &config.workspace,
                    interrupt_map,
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

    // Forks whose auto-termination can no longer fire: errored mid-turn,
    // setup interrupted by a crash, or a terminate lost after callback resolve.
    match saturn::lifecycle::reap_orphaned_forks(pool, events_tx, &config.workspace, interrupt_map)
        .await
    {
        Ok(0) => {}
        Ok(n) => tracing::info!(count = n, "Reaped orphaned ephemeral forks"),
        Err(e) => tracing::warn!(error = %e, "failed to reap orphaned forks"),
    }
}

/// A `--max-concurrent` value: an integer >= 1, else `None`.
fn parse_dispatcher_cap(s: &str) -> Option<usize> {
    s.parse::<usize>().ok().filter(|n| *n >= 1)
}

/// Boot cap: the flag wins over the stored/config value for this launch
/// only — it is never persisted.
fn initial_dispatcher_cap(flag: Option<usize>, stored_cap: usize) -> usize {
    flag.unwrap_or(stored_cap)
}

/// Stdout tracing with `filter`, plus a daily-rolling `saturn.log` in `dir`
/// when set. The file layer is pinned to info — debug output (tool-arg
/// dumps) must never persist to disk. Returns the writer guard to hold.
fn init_tracing(
    filter: EnvFilter,
    dir: Option<&str>,
) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;

    let stdout = tracing_subscriber::fmt::layer().with_filter(filter);
    let registry = tracing_subscriber::registry().with(stdout);
    let Some(dir) = dir else {
        registry.init();
        return None;
    };
    if let Err(e) = std::fs::create_dir_all(dir) {
        registry.init();
        tracing::warn!("log dir {dir} unavailable ({e}); file sink disabled");
        return None;
    }
    let (writer, guard) =
        tracing_appender::non_blocking(tracing_appender::rolling::daily(dir, "saturn.log"));
    let file = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(false)
        .with_filter(EnvFilter::new("saturn=info"));
    registry.with(file).init();
    Some(guard)
}

#[cfg(test)]
mod tests {
    use super::{initial_dispatcher_cap, parse_args, parse_dispatcher_cap, CliArgs};

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_args_excludes_flag_values_from_the_message() {
        let a = argv(&[
            "saturn",
            "-q",
            "-p",
            "8080",
            "--default-model",
            "cheap",
            "hi there",
        ]);
        assert_eq!(
            parse_args(&a),
            CliArgs {
                quiet: true,
                port: Some("8080"),
                default_model: Some("cheap"),
                init_message: Some("hi there"),
                ..CliArgs::default()
            }
        );
        let a = argv(&["saturn", "--max-concurrent", "3", "--port", "9"]);
        let cli = parse_args(&a);
        assert_eq!(cli.max_concurrent, Some("3"));
        assert_eq!(cli.port, Some("9"));
        assert_eq!(cli.init_message, None);
        assert!(parse_args(&argv(&["saturn", "--help"])).help);
    }

    #[test]
    fn parse_dispatcher_cap_accepts_positive_integers_only() {
        assert_eq!(parse_dispatcher_cap("1"), Some(1));
        assert_eq!(parse_dispatcher_cap("50"), Some(50));
        assert_eq!(parse_dispatcher_cap("0"), None);
        assert_eq!(parse_dispatcher_cap("-3"), None);
        assert_eq!(parse_dispatcher_cap("five"), None);
        assert_eq!(parse_dispatcher_cap(""), None);
    }

    #[test]
    fn boot_flag_overrides_stored_cap_for_the_launch() {
        assert_eq!(initial_dispatcher_cap(Some(2), 8), 2);
        assert_eq!(initial_dispatcher_cap(None, 8), 8);
    }
}
