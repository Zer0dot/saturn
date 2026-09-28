//! Regression tests for `lifecycle::terminate` — interrupt signaling and
//! workspace reaping (including the boot orphan sweep).
//!
//! Terminating an Executing agent must signal its interrupt watch channel, or
//! the in-flight executor finishes its LLM round and every queued tool call
//! (orphan spawns, stray messages). Cause is always `InterruptCause::Terminated`
//! so the executor halts without writing a tombstone into the final history.

use saturn::config::WorkspaceConfig;
use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use tokio::sync::{broadcast, watch};

#[tokio::test]
async fn terminate_signals_terminated_cause_for_executing_agent() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
    db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();

    // Mirror the dispatcher's watch-sender insert; keep rx to observe the signal.
    let (tx, mut rx) = watch::channel::<Option<InterruptCause>>(None);
    imap.lock().unwrap().insert(agent.id.clone(), tx.into());

    let outcome = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();
    assert!(outcome.transitioned);

    assert!(
        rx.has_changed().unwrap(),
        "watch channel must report a change after terminate"
    );
    assert_eq!(
        *rx.borrow_and_update(),
        Some(InterruptCause::Terminated),
        "terminate always signals Terminated — no caller-supplied cause"
    );

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn terminate_succeeds_from_errored_status() {
    // Errored agents must be terminatable, not just idle/executing ones.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "errored-fork", None).await;
    db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Errored)
        .await
        .unwrap();

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();

    let outcome = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();
    assert!(
        outcome.transitioned,
        "terminate must move an errored agent to terminated"
    );

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn terminate_is_noop_when_already_terminated() {
    // Idempotent: second terminate reports transitioned=false (API maps to 409).
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "twice", None).await;

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();

    let first = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();
    assert!(first.transitioned);

    let second = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();
    assert!(
        !second.transitioned,
        "second terminate is a no-op on an already-terminated agent"
    );
}

#[tokio::test]
async fn terminate_fails_outgoing_asks_and_notifies_persistent_responder() {
    // Terminating an asker mid-ask must fail the callback so the responder
    // doesn't work for (and deliver to) a dead inbox; the responder lives on.
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::Agent(asker.id.clone()),
        Some(&responder.id),
        60,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(64);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();

    let outcome = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &asker.id, "forced")
        .await
        .unwrap();
    assert!(outcome.transitioned);
    assert_eq!(
        outcome.outgoing_asks_failed, 1,
        "the asker's pending outgoing ask must be failed"
    );

    let cb_after = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(cb_after.status, db::CallbackStatus::Failed);
    assert_eq!(cb_after.fail_reason.as_deref(), Some("asker_terminated"));

    let inbox = db::get_agent_inbox(&pool, &responder.id, false)
        .await
        .unwrap();
    assert!(
        inbox
            .iter()
            .any(|m| m.msg_type == db::MessageType::CallbackFailed
                && m.callback_id.as_deref() == Some(cb.id.as_str())),
        "responder must get a callback_failed inbox notice"
    );

    let mut saw_failed_sse = false;
    while let Ok(ev) = events_rx.try_recv() {
        if let SystemEvent::CallbackFailed { id, reason } = ev {
            if id == cb.id && reason == "asker_terminated" {
                saw_failed_sse = true;
            }
        }
    }
    assert!(
        saw_failed_sse,
        "CallbackFailed SSE must carry asker_terminated"
    );

    let responder_after = db::get_agent(&pool, &responder.id).await.unwrap().unwrap();
    assert_eq!(
        responder_after.status,
        AgentStatus::Idle,
        "a persistent responder must not cascade-terminate"
    );
}

#[tokio::test]
async fn terminate_is_noop_when_agent_has_no_interrupt_channel() {
    // Idle agents have no InterruptMap entry; terminate succeeds with a no-op signal.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "idle-victim", None).await;

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();

    let outcome = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();
    assert!(outcome.transitioned);

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn terminate_reaps_workspace_when_the_agent_interrupts_itself() {
    // Self-termination inside the agent's own tool call: the executor races
    // the tool future against this agent's interrupt watch, and terminate
    // signals that channel itself — cleanup must not ride the dropped future.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "self-reaper", None).await;
    db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();

    let tmp = tempfile::TempDir::new().unwrap();
    let ws = WorkspaceConfig {
        enabled: true,
        root: tmp.path().display().to_string(),
        ..Default::default()
    };
    let agent_dir = tmp.path().join("agents").join(&agent.id);
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join("target-bloat"), b"compilation output").unwrap();

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let imap = crate::common::empty_interrupt_map();
    let (tx, mut rx) = watch::channel::<Option<InterruptCause>>(None);
    imap.lock().unwrap().insert(agent.id.clone(), tx.into());

    // Mirrors `executor::streaming`'s biased tool-vs-interrupt select!.
    let winner = tokio::select! {
        biased;
        r = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test") => {
            r.unwrap();
            "terminate"
        }
        _ = rx.changed() => "interrupt",
    };
    assert_eq!(
        winner, "interrupt",
        "the self-signal must cancel terminate, or this stops testing cancellation"
    );

    // The reap finishes on the blocking pool after the future is dropped.
    for _ in 0..100 {
        if !agent_dir.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        !agent_dir.exists(),
        "workspace must be reaped even when terminate cancels its own turn"
    );
}

#[tokio::test]
async fn terminate_reaps_workspace_on_the_uninterrupted_path() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "reaped", None).await;

    let tmp = tempfile::TempDir::new().unwrap();
    let ws = WorkspaceConfig {
        enabled: true,
        root: tmp.path().display().to_string(),
        ..Default::default()
    };
    let agent_dir = tmp.path().join("agents").join(&agent.id);
    std::fs::create_dir_all(agent_dir.join("nested")).unwrap();

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let imap = crate::common::empty_interrupt_map();
    saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();

    assert!(
        !agent_dir.exists(),
        "terminate must remove the agent workspace"
    );
}

#[tokio::test]
async fn boot_reap_removes_only_dirs_without_a_live_agent() {
    let pool = crate::common::test_pool().await;
    let live = crate::common::create_test_agent(&pool, "alive", None).await;
    let dead = crate::common::create_test_agent(&pool, "dead", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();

    let tmp = tempfile::TempDir::new().unwrap();
    let agents = tmp.path().join("agents");
    let unknown = uuid::Uuid::new_v4().to_string();
    for name in [&live.id, &dead.id, &unknown, &"not-a-uuid".to_string()] {
        std::fs::create_dir_all(agents.join(name)).unwrap();
    }

    let keep: std::collections::HashSet<String> = db::list_live_agent_ids(&pool)
        .await
        .unwrap()
        .into_iter()
        .collect();
    let reaped =
        saturn::workspace::reap_orphan_agent_dirs(&tmp.path().display().to_string(), &keep);

    assert_eq!(reaped, 2, "terminated + unknown-id dirs are reaped");
    assert!(
        agents.join(&live.id).exists(),
        "live agent keeps its workspace"
    );
    assert!(
        !agents.join(&dead.id).exists(),
        "terminated agent's leftovers go"
    );
    assert!(!agents.join(&unknown).exists(), "dirs with no agent row go");
    assert!(
        agents.join("not-a-uuid").exists(),
        "non-UUID entries are never Saturn-created; leave operator data alone"
    );
}

#[tokio::test]
async fn boot_reap_leaves_id_spellings_saturn_never_creates() {
    let pool = crate::common::test_pool().await;
    crate::common::create_test_agent(&pool, "alive", None).await;

    let tmp = tempfile::TempDir::new().unwrap();
    let agents = tmp.path().join("agents");
    let id = uuid::Uuid::new_v4();
    let spellings = [
        id.hyphenated().to_string().to_uppercase(),
        id.simple().to_string(),
        format!("{{{}}}", id.hyphenated()),
        format!("urn:uuid:{}", id.hyphenated()),
    ];
    for name in &spellings {
        std::fs::create_dir_all(agents.join(name)).unwrap();
    }
    // A plain file can't be an agent workspace, so it is never counted.
    let stray_file = agents.join(uuid::Uuid::new_v4().to_string());
    std::fs::write(&stray_file, b"x").unwrap();

    let keep = std::collections::HashSet::new();
    let reaped =
        saturn::workspace::reap_orphan_agent_dirs(&tmp.path().display().to_string(), &keep);

    assert_eq!(reaped, 0, "only the exact created-id spelling is reapable");
    for name in &spellings {
        assert!(agents.join(name).exists(), "{name} must survive");
    }
    assert!(
        stray_file.exists(),
        "a file named like an id is not a workspace"
    );
}

#[tokio::test]
async fn boot_sweep_skips_a_canvas_with_no_agent_rows() {
    // A fresh or unmounted database looks like "every workspace is orphaned";
    // deleting real agent work on a misconfigured volume is unrecoverable.
    let pool = crate::common::test_pool().await;

    let tmp = tempfile::TempDir::new().unwrap();
    let orphan = tmp
        .path()
        .join("agents")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&orphan).unwrap();

    let ws = WorkspaceConfig {
        enabled: true,
        root: tmp.path().display().to_string(),
        ..Default::default()
    };
    let reaped = saturn::workspace::reap_orphans_at_boot(&pool, &ws)
        .await
        .unwrap();

    assert_eq!(reaped, 0);
    assert!(orphan.exists(), "an empty agents table must reap nothing");
}

#[tokio::test]
async fn boot_sweep_runs_when_every_agent_is_terminated() {
    // The empty-table guard must not swallow the ordinary all-dead canvas.
    let pool = crate::common::test_pool().await;
    let dead = crate::common::create_test_agent(&pool, "dead", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();

    let tmp = tempfile::TempDir::new().unwrap();
    let agent_dir = tmp.path().join("agents").join(&dead.id);
    std::fs::create_dir_all(&agent_dir).unwrap();

    let ws = WorkspaceConfig {
        enabled: true,
        root: tmp.path().display().to_string(),
        ..Default::default()
    };
    let reaped = saturn::workspace::reap_orphans_at_boot(&pool, &ws)
        .await
        .unwrap();

    assert_eq!(reaped, 1);
    assert!(!agent_dir.exists());
}

#[tokio::test]
async fn boot_sweep_is_a_noop_when_workspace_isolation_is_off() {
    let pool = crate::common::test_pool().await;
    crate::common::create_test_agent(&pool, "alive", None).await;

    let tmp = tempfile::TempDir::new().unwrap();
    let orphan = tmp
        .path()
        .join("agents")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&orphan).unwrap();

    let ws = WorkspaceConfig {
        enabled: false,
        root: tmp.path().display().to_string(),
        ..Default::default()
    };
    assert_eq!(
        saturn::workspace::reap_orphans_at_boot(&pool, &ws)
            .await
            .unwrap(),
        0
    );
    assert!(orphan.exists());
}

#[test]
fn boot_reap_returns_zero_when_the_agents_dir_is_missing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let keep = std::collections::HashSet::new();
    assert_eq!(
        saturn::workspace::reap_orphan_agent_dirs(&tmp.path().display().to_string(), &keep),
        0
    );
}

#[tokio::test]
async fn terminate_leaves_the_workspace_when_isolation_is_off() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "untouched", None).await;

    let tmp = tempfile::TempDir::new().unwrap();
    let ws = WorkspaceConfig {
        enabled: false,
        root: tmp.path().display().to_string(),
        ..Default::default()
    };
    let agent_dir = tmp.path().join("agents").join(&agent.id);
    std::fs::create_dir_all(&agent_dir).unwrap();

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let imap = crate::common::empty_interrupt_map();
    saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();

    assert!(
        agent_dir.exists(),
        "with isolation off the dir isn't Saturn's to delete"
    );
}

#[tokio::test]
async fn reaping_deregisters_the_worktree_from_its_parent_repo() {
    // `git worktree remove` must run against the worktree, not Saturn's cwd,
    // or the source repo keeps an entry pointing at the deleted path.
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let agent_dir = tmp
        .path()
        .join("agents")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();

    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("git must be on PATH")
    };
    git(&["init", "-q", "."]);
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ]);
    let wt = agent_dir.join("checkout");
    git(&["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "feat"]);
    assert!(wt.join(".git").exists(), "worktree setup failed");

    assert!(saturn::workspace::remove_agent_dir(
        &agent_dir,
        "test-agent"
    ));

    let list = git(&["worktree", "list"]);
    let listed = String::from_utf8_lossy(&list.stdout);
    assert!(
        listed.contains("repo"),
        "positive control: the repo itself must still be listed, got {listed:?}"
    );
    assert!(
        !listed.contains("checkout"),
        "stale worktree entry survived: {listed}"
    );
}

#[cfg(unix)]
#[test]
fn a_wedged_git_cannot_stall_the_reap_forever() {
    // An agent can hang `git worktree remove` indefinitely with a FIFO in its
    // own `.git`; the reap thread is uncancellable, so the dispatcher and the
    // next boot's sweep would both wedge behind it.
    let tmp = tempfile::TempDir::new().unwrap();
    let agent_dir = tmp
        .path()
        .join("agents")
        .join(uuid::Uuid::new_v4().to_string());
    // git only reaches the config read from a repo-shaped dir; without
    // objects/ and refs/ it bails early and never blocks.
    let trap = agent_dir.join("trap/.git");
    std::fs::create_dir_all(trap.join("objects")).unwrap();
    std::fs::create_dir_all(trap.join("refs")).unwrap();
    std::fs::write(trap.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
    let fifo = trap.join("config");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo must be on PATH");
    assert!(made.success(), "mkfifo failed");

    let start = std::time::Instant::now();
    assert!(saturn::workspace::remove_agent_dir(&agent_dir, "wedged"));
    let elapsed = start.elapsed();

    assert!(!agent_dir.exists(), "the workspace must still be removed");
    assert!(
        elapsed >= std::time::Duration::from_secs(1),
        "git returned too fast to have been trapped — this no longer tests the deadline"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(60),
        "reap did not bound the wedged git: {elapsed:?}"
    );
}

#[cfg(unix)]
#[test]
fn detach_never_follows_a_symlink_out_of_the_workspace() {
    // `git worktree remove --force` deletes the resolved target, so following
    // an agent-planted symlink would turn termination into host deletion.
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = tmp.path().join("host-repo");
    let precious = tmp.path().join("precious");
    let agent_dir = tmp
        .path()
        .join("agents")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();

    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("git must be on PATH")
    };
    git(&["init", "-q", "."]);
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ]);
    git(&[
        "worktree",
        "add",
        "-q",
        precious.to_str().unwrap(),
        "-b",
        "feat",
    ]);
    std::fs::write(precious.join("untracked.txt"), b"do not delete").unwrap();
    assert!(precious.join(".git").exists(), "worktree setup failed");

    std::os::unix::fs::symlink(&precious, agent_dir.join("escape")).unwrap();
    assert!(saturn::workspace::remove_agent_dir(&agent_dir, "attacker"));

    assert!(
        precious.is_dir(),
        "the symlink target outside the workspace was deleted"
    );
    assert!(
        precious.join("untracked.txt").exists(),
        "untracked work in the symlink target was destroyed"
    );
    assert!(!agent_dir.exists(), "the agent dir itself must still go");
}

#[cfg(unix)]
#[test]
fn a_symlinked_agent_dir_is_never_reaped() {
    let tmp = tempfile::TempDir::new().unwrap();
    let real = tmp.path().join("elsewhere");
    std::fs::create_dir_all(real.join("keep")).unwrap();
    let agents = tmp.path().join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    let link = agents.join(uuid::Uuid::new_v4().to_string());
    std::os::unix::fs::symlink(&real, &link).unwrap();

    assert!(!saturn::workspace::remove_agent_dir(&link, "linked"));
    assert_eq!(
        saturn::workspace::reap_orphan_agent_dirs(
            &tmp.path().display().to_string(),
            &std::collections::HashSet::new()
        ),
        0
    );
    assert!(real.join("keep").exists(), "the link target must survive");
    assert!(link.exists(), "the link itself is not Saturn's to remove");
}

#[cfg(unix)]
#[test]
fn relative_workspace_root_reaps_terminated_leaf() {
    let tmp = tempfile::Builder::new()
        .prefix("relative-workspace-")
        .tempdir_in(".")
        .unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let leaf = tmp.path().join("agents").join(&id);
    std::fs::create_dir_all(&leaf).unwrap();
    std::fs::write(leaf.join("private"), "reclaim").unwrap();
    assert!(saturn::workspace::remove_agent_dir(&leaf, &id));
    assert!(!leaf.exists());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_var_system_alias_reaps_without_following_workspace_symlinks() {
    let tmp = tempfile::Builder::new()
        .prefix("var-workspace-")
        .tempdir_in("/var/tmp")
        .unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let leaf = tmp.path().join("agents").join(&id);
    std::fs::create_dir_all(&leaf).unwrap();
    std::fs::write(leaf.join("private"), "reclaim").unwrap();
    assert!(saturn::workspace::remove_agent_dir(&leaf, &id));
    assert!(!leaf.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn termination_reclaims_blocks_and_preserves_a_live_workspace() {
    use std::os::unix::fs::MetadataExt;
    let pool = crate::common::test_pool().await;
    let dead = crate::common::create_test_agent(&pool, "dead-with-files", None).await;
    let live = crate::common::create_test_agent(&pool, "live-with-files", None).await;
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = WorkspaceConfig {
        enabled: true,
        root: tmp.path().display().to_string(),
        ..Default::default()
    };
    let dead_dir = tmp.path().join("agents").join(&dead.id);
    let live_dir = tmp.path().join("agents").join(&live.id);
    std::fs::create_dir_all(&dead_dir).unwrap();
    std::fs::create_dir_all(&live_dir).unwrap();
    let file = dead_dir.join("private-temp.bin");
    std::fs::write(&file, vec![42_u8; 2 * 1024 * 1024]).unwrap();
    let allocated = std::fs::metadata(&file).unwrap().blocks() * 512;
    assert!(allocated >= 2 * 1024 * 1024, "fixture must allocate blocks");
    std::fs::write(live_dir.join("retained"), "still active").unwrap();
    let (events, _) = broadcast::channel(16);
    let outcome = saturn::lifecycle::terminate(
        &pool,
        &events,
        &ws,
        &crate::common::empty_interrupt_map(),
        &dead.id,
        "test",
    )
    .await
    .unwrap();
    assert!(outcome.transitioned && outcome.workspace_cleaned);
    assert!(!dead_dir.exists());
    assert_eq!(
        std::fs::read_to_string(live_dir.join("retained")).unwrap(),
        "still active"
    );
    std::fs::write(live_dir.join("usable"), "yes").unwrap();
    assert_eq!(
        std::fs::read_to_string(live_dir.join("usable")).unwrap(),
        "yes"
    );
    // Unlinking allocated blocks does not establish physical device TRIM.
}

#[cfg(unix)]
#[tokio::test]
async fn failed_cleanup_is_observable_and_retryable_without_reterminating() {
    let pool = crate::common::test_pool().await;
    let dead = crate::common::create_test_agent(&pool, "retry-victim", None).await;
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = WorkspaceConfig {
        enabled: true,
        root: tmp.path().display().to_string(),
        ..Default::default()
    };
    let agents = tmp.path().join("agents");
    std::fs::create_dir(&agents).unwrap();
    let outside = tmp.path().join("operator-data");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep"), "safe").unwrap();
    let path = agents.join(&dead.id);
    std::os::unix::fs::symlink(&outside, &path).unwrap();
    let (events, _) = broadcast::channel(16);
    let imap = crate::common::empty_interrupt_map();
    let first = saturn::lifecycle::terminate(&pool, &events, &ws, &imap, &dead.id, "test")
        .await
        .unwrap();
    assert!(first.transitioned && !first.workspace_cleaned);
    assert_eq!(
        std::fs::read_to_string(outside.join("keep")).unwrap(),
        "safe"
    );
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("leftover"), "private").unwrap();
    let retry = saturn::lifecycle::terminate(&pool, &events, &ws, &imap, &dead.id, "retry")
        .await
        .unwrap();
    assert!(!retry.transitioned && retry.workspace_cleaned);
    assert!(!path.exists());
    assert!(outside.join("keep").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn terminate_api_reports_pending_cleanup_and_allows_retry() {
    use axum::http::{Method, StatusCode};
    use tower::ServiceExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let mut cfg = crate::common::test_config();
    cfg.workspace.enabled = true;
    cfg.workspace.root = tmp.path().display().to_string();
    let (app, pool) = crate::common::test_app_with_config(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "term_api")
        .await
        .unwrap();
    let dead = crate::common::create_test_agent(&pool, "api-dead", None).await;
    let dir = tmp.path().join("agents").join(&dead.id);
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, &dir).unwrap();
    let uri = format!("/api/v1/agents/{}/terminate", dead.id);
    let first = app
        .clone()
        .oneshot(crate::common::req(Method::POST, &uri, &cookie))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::ACCEPTED);
    assert_eq!(
        crate::common::body_json(first).await["workspace_cleaned"],
        false
    );
    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("leftover"), "remove").unwrap();
    let retry = app
        .clone()
        .oneshot(crate::common::req(Method::POST, &uri, &cookie))
        .await
        .unwrap();
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(
        crate::common::body_json(retry).await["workspace_cleaned"],
        true
    );
    assert!(!dir.exists());
    assert_eq!(
        db::get_agent(&pool, &dead.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Terminated
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_agents_parent_cannot_redirect_cleanup() {
    let tmp = tempfile::TempDir::new().unwrap();
    let outside = tmp.path().join("outside");
    let agents = tmp.path().join("agents");
    let id = uuid::Uuid::new_v4().to_string();
    let unrelated = outside.join(&id);
    std::fs::create_dir_all(&unrelated).unwrap();
    std::fs::write(unrelated.join("user-file"), "safe").unwrap();
    std::os::unix::fs::symlink(&outside, &agents).unwrap();
    assert!(!saturn::workspace::remove_agent_dir(&agents.join(&id), &id));
    assert_eq!(
        std::fs::read_to_string(unrelated.join("user-file")).unwrap(),
        "safe"
    );
}

#[tokio::test]
async fn retry_scan_cleans_only_terminated_agent_rows() {
    let pool = crate::common::test_pool().await;
    let live = crate::common::create_test_agent(&pool, "live-retry", None).await;
    let dead = crate::common::create_test_agent(&pool, "dead-retry", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = WorkspaceConfig {
        enabled: true,
        root: tmp.path().display().to_string(),
        ..Default::default()
    };
    let agents = tmp.path().join("agents");
    std::fs::create_dir_all(agents.join(&live.id)).unwrap();
    std::fs::create_dir_all(agents.join(&dead.id)).unwrap();
    std::fs::write(agents.join(&live.id).join("keep"), "live").unwrap();
    std::fs::write(agents.join(&dead.id).join("remove"), "private").unwrap();
    assert_eq!(
        saturn::lifecycle::retry_terminated_workspaces(&pool, &ws)
            .await
            .unwrap(),
        1
    );
    assert!(!agents.join(&dead.id).exists());
    assert_eq!(
        std::fs::read_to_string(agents.join(&live.id).join("keep")).unwrap(),
        "live"
    );
}

#[cfg(unix)]
#[test]
fn writable_agents_container_fails_closed_and_preserves_a_live_directory() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let agents = tmp.path().join("agents");
    let live = agents.join(uuid::Uuid::new_v4().to_string());
    let terminated = agents.join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir(&terminated).unwrap();
    std::fs::write(live.join("active"), "safe").unwrap();
    std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(!saturn::workspace::remove_agent_dir(
        &terminated,
        "terminated"
    ));
    // Even if an agent swaps the sibling while the container is writable,
    // neither location is a permissible deletion target.
    std::fs::rename(&terminated, agents.join("previous-dead")).unwrap();
    std::fs::rename(&live, &terminated).unwrap();
    assert!(!saturn::workspace::remove_agent_dir(
        &terminated,
        "terminated"
    ));
    assert_eq!(
        std::fs::read_to_string(terminated.join("active")).unwrap(),
        "safe"
    );
}

#[tokio::test]
async fn termination_status_waits_for_restore_workspace_gate() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "terminate-gate", None).await;
    let responder = crate::common::create_test_agent(&pool, "gate-responder", None).await;
    db::create_callback(
        &pool,
        &db::MessageSender::Agent(agent.id.clone()),
        Some(&responder.id),
        60,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = WorkspaceConfig {
        enabled: true,
        root: tmp.path().display().to_string(),
        ..Default::default()
    };
    let dir = tmp.path().join("agents").join(&agent.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("old-private"), "remove me").unwrap();
    let gate = saturn::workspace::lock_agent_workspace(&agent.id).await;
    let (events, mut rx) = broadcast::channel(32);
    let pool2 = pool.clone();
    let id = agent.id.clone();
    let task = tokio::spawn(async move {
        saturn::lifecycle::terminate(
            &pool2,
            &events,
            &ws,
            &crate::common::empty_interrupt_map(),
            &id,
            "test",
        )
        .await
        .unwrap()
    });
    // The callback event proves termination passed its pre-transition work.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if matches!(rx.recv().await.unwrap(), SystemEvent::CallbackFailed { .. }) {
                break;
            }
        }
    })
    .await
    .expect("termination reached the transition gate");
    // If the DB flip is outside the gate, it becomes visible while cleanup
    // waits on the lock. Polling is bounded, not a timing-dependent sleep.
    let premature = tokio::time::timeout(std::time::Duration::from_millis(150), async {
        loop {
            if db::get_agent(&pool, &agent.id)
                .await
                .unwrap()
                .unwrap()
                .status
                == AgentStatus::Terminated
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        premature.is_err(),
        "termination DB status bypassed the restore gate"
    );
    assert!(!task.is_finished());
    drop(gate);
    let outcome = task.await.unwrap();
    assert!(outcome.transitioned && outcome.workspace_cleaned);
    assert!(!dir.exists());
    assert_eq!(
        db::get_agent(&pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Terminated
    );
}

#[tokio::test]
async fn creation_after_termination_does_not_recreate_workspace() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "creator-race", None).await;
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("agents").join(&agent.id);
    let gate = saturn::workspace::lock_agent_workspace(&agent.id).await;
    let pool2 = pool.clone();
    let dir2 = dir.clone();
    let id = agent.id.clone();
    let ensure = tokio::spawn(async move {
        saturn::workspace::ensure_live_agent_dir(&pool2, &dir2, &id, None)
            .await
            .unwrap()
    });
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();
    drop(gate);
    assert!(!ensure.await.unwrap());
    assert!(!dir.exists());
}
