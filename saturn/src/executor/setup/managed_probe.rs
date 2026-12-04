//! Kernel-gated queued-message and cleanup consumer regression.
use super::*;
use crate::tools::{ToolContext, ToolResult};
use serde_json::{json, Value};
use std::path::Path;

async fn tool(executor: &ExecutorContext, caller: &Agent, name: &str, args: Value) -> Value {
    match tool_result(executor, caller, name, args).await {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("managed tool failed: {error}"),
        ToolResult::SuccessWithBinary(..) => panic!("unexpected binary tool result"),
    }
}

async fn tool_result(
    executor: &ExecutorContext,
    caller: &Agent,
    name: &str,
    args: Value,
) -> ToolResult {
    let ctx = ToolContext {
        pool: &executor.pool,
        agent_id: &caller.id,
        config: &executor.tools_config,
        workspace: &executor.workspace_config,
        limits: &executor.limits_config,
        skills: &executor.skills_config,
        mcp_config: &executor.mcp_config,
        api: &executor.api_config,
        events: &executor.events,
        sandbox: &executor.sandbox,
        protected_paths: &executor.protected_paths,
        uploads_dir: &executor.uploads_dir,
        injected_integrations: &[],
        resolved_tiers: &executor.resolved_tiers,
        workspace_dir: executor.workspace_dir.as_deref(),
        shared_dir: executor.shared_dir.as_deref(),
        github: None,
        github_config: &executor.github_config,
        credential_key: &executor.credential_key,
        mcp: &executor.mcp,
        demos: executor.demos.clone(),
        mcp_namespace_map: &Default::default(),
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &executor.interrupt_map,
        sync_parked: &executor.sync_parked,
        watcher_runtime: &executor.watcher_runtime,
    };
    crate::tools::execute_tool(&ctx, name, &args).await
}

pub(crate) async fn run(bash: crate::config::BashConfig) {
    let config = crate::Config {
        tools: crate::config::ToolsConfig {
            bash,
            ..Default::default()
        },
        uploads: crate::config::UploadsConfig {
            dir: "/data/uploads".into(),
            ..Default::default()
        },
        selfhost: crate::config::SelfhostConfig {
            managed_vm: true,
            operator_token: Some("disposable-probe-operator-0000000000000000".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    crate::tools::agent_ns::initialize_runtime(&config)
        .await
        .unwrap();
    crate::mcp::assert_managed_environment_is_inner();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    db::run_migrations(&pool).await.unwrap();
    let executor = ExecutorContext {
        pool: pool.clone(),
        model: Arc::new("test".into()),
        reasoning_effort: Arc::new("off".into()),
        tools_config: {
            let mut tools = config.tools.clone();
            tools.read_file.max_binary_read_bytes = 4;
            tools
        },
        workspace_config: Default::default(),
        mcp_config: config.mcp.clone(),
        limits_config: config.limits.clone(),
        skills_config: config.skills.clone(),
        api_config: config.api.clone(),
        context_config: config.context.clone(),
        max_output_tokens: None,
        max_output_override: None,
        uploads_dir: config.uploads.dir.clone(),
        events: tokio::sync::broadcast::channel(64).0,
        sandbox: Default::default(),
        protected_paths: Default::default(),
        client: genai::Client::new().expect("genai client builds"),
        resolved_tiers: Arc::new(config.resolve_tiers().unwrap()),
        workspace_dir: Some("/data/workspace".into()),
        shared_dir: Some("/data/workspace/shared".into()),
        credential_key: Arc::new(crate::credentials::CredentialKey::from_secret(
            "disposable-test-key-00000000000000000000000",
        )),
        mcp: crate::mcp::McpSupervisor::new(pool.clone(), Default::default()),
        demos: Default::default(),
        interrupt_map: Default::default(),
        provider_keys: Arc::new(std::sync::RwLock::new(
            crate::provider_keys::ProviderKeys::empty(),
        )),
        models_overrides: Default::default(),
        model_context: Default::default(),
        discovered_models: Default::default(),
        scout_tracker: crate::skills::scout::new_tracker(),
        skills_prompt_cache: crate::skills::prompt_cache::new_cache(),
        sync_parked: crate::skills::sync_wait::new_parked(),
        watcher_runtime: crate::watcher::WatcherRuntime::new(),
        github_config: config.github.clone(),
        github_token_cache: crate::github_app::GithubTokenCache::new(),
        token_ratio: Default::default(),
        selfhost_native: false,
        config: Arc::new(config.clone()),
    };
    let sender = db::create_agent(
        &pool,
        "queued-probe-sender",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    let recipient = db::create_agent(
        &pool,
        "queued-probe-recipient",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    // R2-1 uses the actual dispatched binary read_file, not merely a helper
    // length assertion. Keep the oversized fixture small (a 1 MiB sparse inode).
    let bounded = format!("/data/workspace/read-limit-{}.png", uuid::Uuid::new_v4());
    let write_path = bounded.clone();
    crate::tools::agent_fs::with_agent_fs(config.tools.bash.user.as_deref(), move || {
        crate::tools::agent_fs::write_regular(Path::new(&write_path), b"abcd")
    })
    .await
    .unwrap()
    .unwrap();
    match tool_result(&executor, &sender, "read_file", json!({"path": bounded})).await {
        ToolResult::SuccessWithBinary(metadata, parts) => {
            assert_eq!(metadata["size_bytes"], 4);
            assert_eq!(parts.len(), 1);
        }
        ToolResult::Error(error) => panic!("managed exact-limit binary read failed: {error}"),
        ToolResult::Success(_) => panic!("managed exact-limit read returned text"),
    }
    let grow_path = bounded.clone();
    crate::tools::agent_fs::with_agent_fs(config.tools.bash.user.as_deref(), move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&grow_path)?
            .set_len(1024 * 1024)
    })
    .await
    .unwrap()
    .unwrap();
    match tool_result(&executor, &sender, "read_file", json!({"path": bounded})).await {
        ToolResult::Error(error) => assert!(error.contains("exceeds limit of 4 bytes")),
        _ => panic!("managed oversized binary was not rejected"),
    }
    crate::tools::agent_fs::with_agent_fs(config.tools.bash.user.as_deref(), move || {
        std::fs::remove_file(&bounded)
    })
    .await
    .unwrap()
    .unwrap();
    println!("MANAGED_BINARY_CEILING=PASS positive=4 sparse-oversize=1048576");
    let core_directory = format!("/run/queued-consumer-probe-{}", std::process::id());
    std::fs::create_dir(&core_directory).unwrap();
    let sentinel = Path::new(&core_directory).join("core-sentinel.txt");
    let core_bytes = b"core-only-consumer-sentinel";
    std::fs::write(&sentinel, core_bytes).unwrap();
    let fixtures: &[(&str, &[u8])] = &[
        ("txt", b"positive worker attachment"),
        (
            "png",
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/deepseek_image/one_pixel.png"
            )),
        ),
        ("pdf", b"%PDF-1.4\npositive worker PDF\n%%EOF\n"),
    ];
    for mode in 0..3 {
        for (extension, bytes) in fixtures {
            let path = format!("/data/uploads/queued-consumer-{mode}.{extension}");
            let worker_path = path.clone();
            crate::tools::agent_fs::with_agent_fs(None, move || {
                crate::tools::agent_fs::write_regular(Path::new(&worker_path), bytes)
            })
            .await
            .unwrap()
            .unwrap();
            let (caller, target, args) = if mode == 2 {
                let ask = tool(
                    &executor,
                    &sender,
                    "send_message",
                    json!({"to_agent":recipient.id,"payload":"request", "request_callback":true}),
                )
                .await;
                (
                    &recipient,
                    &sender,
                    json!({"callback_id":ask["callback_id"],"payload":"[attachment:1]","attachments":[path]}),
                )
            } else {
                (
                    &sender,
                    &recipient,
                    json!({"to_agent":recipient.id,"payload":if mode==0 {"[attachment:1]"} else {"append attachment"},"request_callback":mode==1,"attachments":[path]}),
                )
            };
            let sent = tool(&executor, caller, "send_message", args).await;
            // Read back serialized attachment paths from the in-memory queued row.
            // This covers delayed consumption, not process restart or DB durability.
            let message = db::get_message(&pool, sent["message_id"].as_str().unwrap())
                .await
                .unwrap()
                .unwrap();
            let positive = executor
                .setup_messages(target, vec![message.clone()])
                .await
                .unwrap();
            assert!(positive[0].user_parts.iter().any(|part| match part {
                ContentPart::Text(text) =>
                    *extension == "txt"
                        && text.contains("sha256=")
                        && !text.contains("positive worker attachment"),
                ContentPart::Binary(_) => *extension != "txt",
                _ => false,
            }));
            let swapped = path.clone();
            let core_path = sentinel.clone();
            crate::tools::agent_fs::with_agent_fs(None, move || {
                std::fs::remove_file(&swapped)?;
                std::os::unix::fs::symlink(core_path, swapped)
            })
            .await
            .unwrap()
            .unwrap();
            let rejected = executor.setup_messages(target, vec![message]).await;
            assert!(
                rejected.is_err(),
                "queued replaced attachment must not resolve core bytes"
            );
            assert!(!rejected
                .err()
                .unwrap()
                .to_string()
                .contains(std::str::from_utf8(core_bytes).unwrap()));
            let cleanup_path = path.clone();
            crate::tools::agent_fs::with_agent_fs(None, move || std::fs::remove_file(cleanup_path))
                .await
                .unwrap()
                .unwrap();
        }
    }
    // Generated watcher basenames must not authorize removal through a replaced
    // .watcher parent, and ordinary overflow deletion must still work.
    for redirect in [true, false] {
        let integration = db::create_integration(
            &pool,
            "watcher",
            "watcher",
            "consumer-probe",
            "{}",
            true,
            "self_only",
            "agent",
            &sender.id,
        )
        .await
        .unwrap();
        let leaf = format!("{}.last_output", integration.id);
        let core_file = Path::new(&core_directory).join(&leaf);
        std::fs::write(&core_file, core_bytes).unwrap();
        let root = core_directory.clone();
        let worker_leaf = leaf.clone();
        crate::tools::agent_fs::with_agent_fs(None, move || -> std::io::Result<()> {
            let parent = Path::new("/data/workspace/.watcher");
            if parent.symlink_metadata().is_ok() {
                std::fs::remove_dir_all(parent)?;
            }
            if redirect {
                std::os::unix::fs::symlink(root, parent)?;
            } else {
                std::fs::create_dir_all(parent)?;
                crate::tools::agent_fs::write_regular(
                    &parent.join(worker_leaf),
                    b"ordinary overflow",
                )?;
            }
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
        tool(
            &executor,
            &sender,
            "delete_watcher",
            json!({"integration_id":integration.id}),
        )
        .await;
        assert_eq!(std::fs::read(&core_file).unwrap(), core_bytes);
        let worker_file = format!("/data/workspace/.watcher/{leaf}");
        assert!(
            !crate::tools::agent_fs::with_agent_fs(None, move || Path::new(&worker_file).exists())
                .await
                .unwrap()
        );
        std::fs::remove_file(core_file).unwrap();
    }
    std::fs::remove_file(sentinel).unwrap();
    std::fs::remove_dir(core_directory).unwrap();
    println!("SATURN_QUEUED_CONSUMERS_PROBE=PASS");
}
