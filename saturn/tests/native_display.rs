#![cfg(target_os = "linux")]

use saturn::tools::{
    agent_ns,
    oneshot::{run_oneshot, OneshotError, OneshotOpts},
    sandbox::SandboxPolicy,
};
use std::time::Duration;

#[tokio::test]
async fn native_shell_refuses_before_any_side_effect_without_sandbox_or_judge() {
    let mut config = saturn::Config::default();
    config.selfhost.native = true;
    config.selfhost.operator_token = Some("x".repeat(32));
    agent_ns::initialize_runtime(&config).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sandbox = SandboxPolicy::default();
    let options = |command| OneshotOpts {
        command,
        timeout: Duration::from_secs(30),
        working_dir: Some(dir.path()),
        sandbox: &sandbox,
        run_as_user: None,
        agent_ns: None,
        user_path_additions: &[],
        extra_env: &[],
        stdin: None,
    };
    let result = run_oneshot(options("touch started; ./Xvfb -displayfd 1")).await;
    assert!(matches!(result, Err(OneshotError::Setup(_))));
    assert!(!dir.path().join("started").exists());
    let mut watcher = options("./xvfb-run -a true");
    watcher.extra_env = &[("AUTO_DISPLAY", "1")];
    assert!(matches!(
        run_oneshot(watcher).await,
        Err(OneshotError::Setup(_))
    ));
    let docs = run_oneshot(options("echo 'Xvfb -displayfd 1'"))
        .await
        .unwrap();
    assert_eq!(docs.stdout, b"Xvfb -displayfd 1\n");
}
