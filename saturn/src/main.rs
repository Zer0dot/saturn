use saturn::api::{self, AppState};
use saturn::config::build_client;
use saturn::credentials::CredentialKey;
use saturn::db;
use saturn::dispatcher::run_dispatcher;
use saturn::events::SystemEvent;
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

    // Loaded before tracing init, so failures cannot use tracing macros.
    let mut config =
        Config::load().map_err(|e| format!("FATAL: invalid runtime configuration: {e}"))?;
    saturn::config::take_secrets_file(&mut config).map_err(|e| format!("FATAL: {e}"))?;
    // Same-UID native agents must not read secrets via /proc/<pid>/environ or mem.
    #[cfg(target_os = "linux")]
    if config.selfhost.native {
        // SAFETY: prctl with integer arguments has no memory effects.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    }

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
    // Dropping the guard loses buffered file lines.
    let _log_guard = init_tracing(filter, config.logging.dir.as_deref());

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

    // Shared with the visualizer collab layer for the same session cookie.
    let session_secret = require_secret(
        config.session.secret.as_deref(),
        "SATURN_SESSION__SECRET",
        "session",
        "secret",
    )
    .to_string();
    let session_key = saturn::config::derive_session_key(&session_secret);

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

    // Mutates libc's `environ` in place: runs before any task can read it.
    match saturn::env_scrub::scrub_env_block_by_prefix(&["SATURN_"]) {
        Ok(0) => {}
        Ok(n) => {
            tracing::info!(
                "scrubbed {} SATURN_* entries from process env block (closes /proc/self/environ leak)",
                n
            );
        }
        Err(e) => {
            tracing::warn!(
                "could not scrub env block ({}); /proc/<pid>/environ may still expose SATURN_*",
                e
            );
        }
    }

    // Shape only: the live tiers overlay DB settings once the pool is open.
    if let Err(e) = config.resolve_tiers() {
        eprintln!("Invalid tier configuration: {}", e);
        std::process::exit(1);
    }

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

    // A staged canvas import takes effect only here, before the pool opens.
    if staged && saturn::backup::apply_staged(&config.database.path)? {
        tracing::info!("Loaded staged canvas import into the runtime database");
    }

    let user_store_path = config.user_store_path();
    // An explicit store is shared between canvases: refuse foreign secrets.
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

    saturn::db::ensure_system_user(&pool).await?;
    if let Err(error) = saturn::agent_processes::instance(&pool).await {
        tracing::warn!(%error, "process owner marker unavailable; the sweep retries");
    }
    saturn::tools::agent_ns::require_native_approval(&pool, &config)
        .await
        .map_err(|e| format!("FATAL: native startup refused: {e}"))?;

    // Non-fatal: a malformed SKILL.md must not abort startup.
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

    // Safe only before the dispatcher can spawn agents.
    let reaped = saturn::workspace::reap_orphans_at_boot(&pool, &config.workspace).await?;
    if reaped > 0 {
        tracing::info!("Reaped {} orphaned agent workspace(s)", reaped);
    }

    let recovered_count = saturn::db::reset_stuck_executing_agents(&pool).await?;
    if recovered_count > 0 {
        tracing::info!(
            "Recovered {} agent(s) stuck mid-turn (executing/reconnecting) from previous process",
            recovered_count
        );
    }

    if let Err(msg) = config.validate_models() {
        return Err(format!("Invalid model configuration: {msg}").into());
    }

    // `build_client` captures this Arc; API writes reach the next dispatch.
    let provider_keys = saturn::db::get_system_provider_keys(&pool, &credential_key).await?;
    let provider_keys = std::sync::Arc::new(std::sync::RwLock::new(provider_keys));

    let (events_tx, _) = broadcast::channel::<SystemEvent>(4096);

    // Loaded before tiers so a tier pinned to a discovered id validates.
    let discovered_models =
        saturn::model_discovery::init_discovered_models(&pool, &config, &provider_keys, &events_tx)
            .await?;

    let custom_models = saturn::db::list_custom_model_overrides(
        &pool,
        &credential_key,
        config.selfhost.codex_oauth,
    )
    .await?;
    let initial_tiers = {
        let discovered = discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        // A tier pinned to a custom model must validate or it reverts at boot.
        let mut custom = saturn::config::ModelOverridesMap::default();
        saturn::config::overlay_custom_models(&mut custom, custom_models.clone());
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

    if let Some(message) = cli.init_message {
        let cli_user = db::create_or_get_user_by_name(&pool, "CLI").await?;
        let sender = db::MessageSender::User(cli_user.id.clone());

        let agent = db::create_agent(
            &pool,
            db::NewAgent {
                model: Some(&default_model_for_cli),
                ..db::NewAgent::new("CLI Task")
            },
        )
        .await?;
        tracing::info!("Created agent: {}", agent.id);

        db::create_message(&pool, db::NewMessage::new(&sender, &agent.id, message)).await?;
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

    #[cfg(target_os = "macos")]
    {
        if std::path::Path::new("/usr/bin/sandbox-exec").exists() {
            tracing::info!("macOS sandbox-exec: available");
        } else {
            tracing::warn!("macOS sandbox-exec: not found at /usr/bin/sandbox-exec");
        }
    }

    // One map for the genai resolver and the pre-LLM gate, or the gate could
    // false-halt a built-in; built-ins win a name collision with custom ones.
    let mut overrides_map = saturn::config::build_models_overrides(&config.merged_models());
    saturn::config::overlay_custom_models(&mut overrides_map, custom_models);
    let models_overrides = std::sync::Arc::new(std::sync::RwLock::new(overrides_map));

    let client = build_client(models_overrides.clone(), provider_keys.clone());

    let config = Arc::new(config);

    let interrupt_map: saturn::InterruptMap =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

    // MCP children run as bash.user so they cannot read the credential key.
    let mcp_spawn_config = saturn::mcp::McpSpawnConfig {
        sandbox: (*sandbox_policy).clone(),
        run_as_user: config.tools.bash.user.clone(),
        command_policy: Some(config.mcp.clone()),
    };
    let mcp =
        saturn::mcp::McpSupervisor::with_events(pool.clone(), mcp_spawn_config, events_tx.clone());
    let model_context = saturn::db::get_model_context_overrides(&pool).await?;
    let model_context = std::sync::Arc::new(std::sync::RwLock::new(model_context));
    let (launch_judges, scouts) = saturn::executor::launch_classifiers(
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
    mcp.set_judges(launch_judges);

    // In the background so a slow MCP server cannot block startup.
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

    let dispatcher_control = std::sync::Arc::new(std::sync::Mutex::new(
        saturn::api::DispatcherControl::default(),
    ));

    boot_reap(&pool, &events_tx, &config, &interrupt_map).await;
    tokio::spawn(saturn::executor::recover_authorization(
        pool.clone(),
        events_tx.subscribe(),
        config.selfhost.native,
        scouts,
    ));

    let stored_cap = saturn::db::get_dispatcher_cap(&pool, &config).await?;
    let dispatcher_cap = Arc::new(std::sync::atomic::AtomicUsize::new(initial_dispatcher_cap(
        max_concurrent_flag,
        stored_cap,
    )));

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
    // Keys or models may have changed while the runtime was down.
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

/// The first occurrence of a value flag wins; `-q` and `-h` count anywhere.
/// The message is the first non-flag argument that is not a flag's value.
fn parse_args(args: &[String]) -> CliArgs<'_> {
    let has = |names: &[&str]| args.iter().any(|a| names.contains(&a.as_str()));
    let value_index = |names: &[&str]| {
        let flag = args
            .windows(2)
            .position(|w| names.contains(&w[0].as_str()))?;
        Some(flag + 1)
    };
    let default_model = value_index(&["--default-model"]);
    let port = value_index(&["-p", "--port"]);
    let max_concurrent = value_index(&["--max-concurrent"]);
    let init_message = (1..args.len()).find(|i| {
        !args[*i].starts_with('-') && ![default_model, port, max_concurrent].contains(&Some(*i))
    });
    let text = |i: usize| args[i].as_str();
    CliArgs {
        quiet: has(&["-q", "--quiet"]),
        help: has(&["-h", "--help"]),
        default_model: default_model.map(text),
        port: port.map(text),
        max_concurrent: max_concurrent.map(text),
        init_message: init_message.map(text),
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
    // A restart loses the synchronous `use_skill` caller's wait.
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

/// The flag wins for this launch only; it is never persisted.
fn initial_dispatcher_cap(flag: Option<usize>, stored_cap: usize) -> usize {
    flag.unwrap_or(stored_cap)
}

/// Stdout tracing plus a daily `saturn.log` in `dir`. The file layer is
/// pinned to info: debug output (tool-arg dumps) must never reach disk.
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
        let cases: &[(&[&str], CliArgs)] = &[
            (
                &["-q", "-p", "8080", "--default-model", "cheap", "hi there"],
                CliArgs {
                    quiet: true,
                    port: Some("8080"),
                    default_model: Some("cheap"),
                    init_message: Some("hi there"),
                    ..CliArgs::default()
                },
            ),
            (
                &["--max-concurrent", "3", "--port", "9"],
                CliArgs {
                    max_concurrent: Some("3"),
                    port: Some("9"),
                    ..CliArgs::default()
                },
            ),
            (
                &["--help"],
                CliArgs {
                    help: true,
                    ..CliArgs::default()
                },
            ),
            (
                &["hi", "-p", "9"],
                CliArgs {
                    port: Some("9"),
                    init_message: Some("hi"),
                    ..CliArgs::default()
                },
            ),
            (
                &["-p", "8080", "-p", "9090", "msg"],
                CliArgs {
                    port: Some("8080"),
                    init_message: Some("9090"),
                    ..CliArgs::default()
                },
            ),
            (
                &["--default-model", "-q"],
                CliArgs {
                    quiet: true,
                    default_model: Some("-q"),
                    ..CliArgs::default()
                },
            ),
            (
                &["-p", "--help"],
                CliArgs {
                    help: true,
                    port: Some("--help"),
                    ..CliArgs::default()
                },
            ),
            (&["--port"], CliArgs::default()),
        ];
        for (rest, expected) in cases {
            let a = argv(&[&["saturn"], *rest].concat());
            assert_eq!(&parse_args(&a), expected, "{rest:?}");
        }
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
