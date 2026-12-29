//! Regression tests for `lifecycle::terminate` — interrupt signaling and
//! workspace reaping (including the boot orphan sweep).
//!
//! Terminating an Executing agent must signal its interrupt watch channel, or
//! the in-flight executor finishes its LLM round and every queued tool call
//! (orphan spawns, stray messages). Cause is always `InterruptCause::Terminated`
//! so the executor halts without writing a tombstone into the final history.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use axum::http::StatusCode;
use saturn::config::WorkspaceConfig;
use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType};
use saturn::events::{EventBus, SystemEvent};
use saturn::interrupt::InterruptCause;
use saturn::lifecycle::TerminateOutcome;
use saturn::workspace::{reap_orphan_agent_dirs, reap_orphans_at_boot, remove_agent_dir};
use sqlx::SqlitePool;
use tempfile::TempDir;

use crate::common::{
    advance_clock, agent_row, callback_row, create_test_agent, create_test_callback, drain,
    empty_interrupt_map, test_app_with_config, test_config, test_pool, wait_until, Api,
    WAIT_DEADLINE,
};
use crate::support::{set_status, watch_agent};

fn workspace(tmp: &TempDir, enabled: bool) -> WorkspaceConfig {
    WorkspaceConfig {
        enabled,
        root: root(tmp),
        ..Default::default()
    }
}

fn root(tmp: &TempDir) -> String {
    tmp.path().display().to_string()
}

/// Creates `<tmp>/agents/<id>` and returns it.
fn agent_dir(tmp: &TempDir, id: &str) -> PathBuf {
    let dir = tmp.path().join("agents").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Terminates `id` under `ws` with no live turns, dropping its events.
async fn terminate_in(pool: &SqlitePool, ws: &WorkspaceConfig, id: &str) -> TerminateOutcome {
    let (events, _) = EventBus::channel(16);
    saturn::lifecycle::terminate(pool, &events, ws, &empty_interrupt_map(), id, "test")
        .await
        .unwrap()
}

fn git(repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git must be on PATH")
}

/// A git repo at `repo` with one commit and a worktree at `worktree`.
fn repo_with_worktree(repo: &Path, worktree: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q", "."]);
    git(
        repo,
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let worktree = worktree.to_str().unwrap();
    git(repo, &["worktree", "add", "-q", worktree, "-b", "feat"]);
}

#[tokio::test]
async fn terminate_from_each_live_status_signals_terminated_once() {
    for (status, watched) in [
        (AgentStatus::Idle, false),
        (AgentStatus::Errored, false),
        (AgentStatus::Executing, true),
    ] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "victim", None).await;
        if status != AgentStatus::Idle {
            set_status(&pool, &agent.id, status.clone()).await;
        }
        let (events, _rx) = EventBus::channel(16);
        let imap = empty_interrupt_map();
        let rx = watched.then(|| watch_agent(&imap, &agent.id));
        let ws = WorkspaceConfig::default();
        let terminate =
            || saturn::lifecycle::terminate(&pool, &events, &ws, &imap, &agent.id, "test");

        assert!(terminate().await.unwrap().transitioned, "{status:?}");
        assert_eq!(
            agent_row(&pool, &agent.id).await.status,
            AgentStatus::Terminated,
            "{status:?}"
        );
        if let Some(mut rx) = rx {
            assert!(
                rx.has_changed().unwrap(),
                "watch channel must report a change after terminate"
            );
            assert_eq!(
                *rx.borrow_and_update(),
                Some(InterruptCause::Terminated),
                "terminate always signals Terminated — no caller-supplied cause"
            );
        }
        // Fresh watch: a repeated identical signal is invisible on the old one.
        let rx = watched.then(|| watch_agent(&imap, &agent.id));
        assert!(
            !terminate().await.unwrap().transitioned,
            "{status:?}: second terminate is a no-op on an already-terminated agent"
        );
        if let Some(rx) = rx {
            assert!(
                !rx.has_changed().unwrap(),
                "a second terminate must not signal again"
            );
        }
    }
}

/// Terminating an asker mid-ask fails the callback so the responder does not
/// deliver to a dead inbox; the responder lives on.
#[tokio::test]
async fn terminate_fails_outgoing_asks_and_notifies_persistent_responder() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let cb = create_test_callback(&pool, &asker.id, Some(&responder.id), 60).await;
    let (events_tx, mut events_rx) = EventBus::channel(64);

    let outcome = saturn::lifecycle::terminate(
        &pool,
        &events_tx,
        &WorkspaceConfig::default(),
        &empty_interrupt_map(),
        &asker.id,
        "forced",
    )
    .await
    .unwrap();
    assert!(outcome.transitioned);
    assert_eq!(
        outcome.outgoing_asks_failed, 1,
        "the asker's pending outgoing ask must be failed"
    );

    let cb_after = callback_row(&pool, &cb.id).await;
    assert_eq!(cb_after.status, CallbackStatus::Failed);
    assert_eq!(cb_after.fail_reason.as_deref(), Some("asker_terminated"));
    let inbox = db::get_agent_inbox(&pool, &responder.id, false)
        .await
        .unwrap();
    assert!(
        inbox
            .iter()
            .any(|m| m.msg_type == MessageType::CallbackFailed
                && m.callback_id.as_deref() == Some(cb.id.as_str())),
        "responder must get a callback_failed inbox notice"
    );
    assert!(
        drain(&mut events_rx).iter().any(|ev| matches!(ev,
            SystemEvent::CallbackFailed { id, reason }
                if *id == cb.id && reason == "asker_terminated")),
        "CallbackFailed SSE must carry asker_terminated"
    );
    assert_eq!(
        agent_row(&pool, &responder.id).await.status,
        AgentStatus::Idle,
        "a persistent responder must not cascade-terminate"
    );
}

/// Self-termination inside the agent's own tool call: terminate signals the
/// watch the executor races the tool against, so cleanup cannot ride the
/// dropped future.
#[tokio::test]
async fn terminate_reaps_workspace_when_the_agent_interrupts_itself() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "self-reaper", None).await;
    set_status(&pool, &agent.id, AgentStatus::Executing).await;
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp, true);
    let dir = agent_dir(&tmp, &agent.id);
    std::fs::write(dir.join("target-bloat"), b"compilation output").unwrap();
    let (events_tx, _events_rx) = EventBus::channel(16);
    let imap = empty_interrupt_map();
    let mut rx = watch_agent(&imap, &agent.id);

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
    wait_until(
        "workspace must be reaped even when terminate cancels its own turn",
        WAIT_DEADLINE,
        || async { !dir.exists() },
    )
    .await;
}

#[tokio::test]
async fn terminate_reaps_the_workspace_only_when_isolation_is_on() {
    for (enabled, reaped, why) in [
        (true, true, "terminate must remove the agent workspace"),
        (
            false,
            false,
            "with isolation off the dir isn't Saturn's to delete",
        ),
    ] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "reaped", None).await;
        let tmp = TempDir::new().unwrap();
        let dir = agent_dir(&tmp, &agent.id);
        std::fs::create_dir_all(dir.join("nested")).unwrap();

        terminate_in(&pool, &workspace(&tmp, enabled), &agent.id).await;
        assert_eq!(dir.exists(), !reaped, "{why}");
    }
}

#[tokio::test]
async fn boot_reap_removes_only_dirs_without_a_live_agent() {
    let pool = test_pool().await;
    let live = create_test_agent(&pool, "alive", None).await;
    let dead = create_test_agent(&pool, "dead", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();
    let tmp = TempDir::new().unwrap();
    let unknown = new_id();
    for name in [&live.id, &dead.id, &unknown, "not-a-uuid"] {
        agent_dir(&tmp, name);
    }
    let agents = tmp.path().join("agents");

    let keep: HashSet<String> = db::list_live_agent_ids(&pool)
        .await
        .unwrap()
        .into_iter()
        .collect();
    let reaped = reap_orphan_agent_dirs(&root(&tmp), &keep);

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
    let tmp = TempDir::new().unwrap();
    let id = uuid::Uuid::new_v4();
    let spellings = [
        id.hyphenated().to_string().to_uppercase(),
        id.simple().to_string(),
        format!("{{{}}}", id.hyphenated()),
        format!("urn:uuid:{}", id.hyphenated()),
    ];
    let dirs: Vec<PathBuf> = spellings.iter().map(|name| agent_dir(&tmp, name)).collect();
    // A plain file can't be an agent workspace, so it is never counted.
    let stray_file = tmp.path().join("agents").join(new_id());
    std::fs::write(&stray_file, b"x").unwrap();

    let reaped = reap_orphan_agent_dirs(&root(&tmp), &HashSet::new());

    assert_eq!(reaped, 0, "only the exact created-id spelling is reapable");
    for dir in &dirs {
        assert!(dir.exists(), "{} must survive", dir.display());
    }
    assert!(
        stray_file.exists(),
        "a file named like an id is not a workspace"
    );
}

enum Rows {
    None,
    Dead,
    Alive,
}

/// A fresh or unmounted database looks like "every workspace is orphaned";
/// deleting real agent work on a misconfigured volume is unrecoverable.
#[tokio::test]
async fn boot_sweep_needs_agent_rows_and_isolation() {
    for (rows, enabled, reaped, why) in [
        (
            Rows::None,
            true,
            0,
            "an empty agents table must reap nothing",
        ),
        (
            Rows::Dead,
            true,
            1,
            "an all-terminated canvas is still swept",
        ),
        (Rows::Alive, false, 0, "isolation off sweeps nothing"),
    ] {
        let pool = test_pool().await;
        let name = match rows {
            Rows::None => new_id(),
            Rows::Dead => {
                let dead = create_test_agent(&pool, "dead", None).await;
                db::force_terminate_agent(&pool, &dead.id).await.unwrap();
                dead.id
            }
            Rows::Alive => {
                create_test_agent(&pool, "alive", None).await;
                new_id()
            }
        };
        let tmp = TempDir::new().unwrap();
        let dir = agent_dir(&tmp, &name);

        let got = reap_orphans_at_boot(&pool, &workspace(&tmp, enabled))
            .await
            .unwrap();
        assert_eq!(got, reaped, "{why}");
        assert_eq!(dir.exists(), reaped == 0, "{why}");
    }
}

#[test]
fn boot_reap_returns_zero_when_the_agents_dir_is_missing() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(reap_orphan_agent_dirs(&root(&tmp), &HashSet::new()), 0);
}

/// `git worktree remove` must run against the worktree, not Saturn's cwd, or
/// the source repo keeps an entry pointing at the deleted path.
#[test]
fn reaping_deregisters_the_worktree_from_its_parent_repo() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let dir = agent_dir(&tmp, &new_id());
    let wt = dir.join("checkout");
    repo_with_worktree(&repo, &wt);
    assert!(wt.join(".git").exists(), "worktree setup failed");

    assert!(remove_agent_dir(&dir, "test-agent"));

    let list = git(&repo, &["worktree", "list"]);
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

/// An agent can hang `git worktree remove` with a FIFO in its own `.git`; the
/// reap thread is uncancellable, so the dispatcher and the next boot's sweep
/// would both wedge behind it.
#[cfg(unix)]
#[test]
fn a_wedged_git_cannot_stall_the_reap_forever() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("agents").join(new_id());
    // git only reaches the config read from a repo-shaped dir; without
    // objects/ and refs/ it bails early and never blocks.
    let trap = dir.join("trap/.git");
    std::fs::create_dir_all(trap.join("objects")).unwrap();
    std::fs::create_dir_all(trap.join("refs")).unwrap();
    std::fs::write(trap.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
    let made = Command::new("mkfifo")
        .arg(trap.join("config"))
        .status()
        .expect("mkfifo must be on PATH");
    assert!(made.success(), "mkfifo failed");

    let start = std::time::Instant::now();
    assert!(remove_agent_dir(&dir, "wedged"));
    let elapsed = start.elapsed();

    assert!(!dir.exists(), "the workspace must still be removed");
    assert!(
        elapsed >= std::time::Duration::from_secs(1),
        "git returned too fast to have been trapped — this no longer tests the deadline"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(60),
        "reap did not bound the wedged git: {elapsed:?}"
    );
}

/// `git worktree remove --force` deletes the resolved target, so following an
/// agent-planted symlink would turn termination into host deletion.
#[cfg(unix)]
#[test]
fn detach_never_follows_a_symlink_out_of_the_workspace() {
    let tmp = TempDir::new().unwrap();
    let precious = tmp.path().join("precious");
    let dir = agent_dir(&tmp, &new_id());
    repo_with_worktree(&tmp.path().join("host-repo"), &precious);
    std::fs::write(precious.join("untracked.txt"), b"do not delete").unwrap();
    assert!(precious.join(".git").exists(), "worktree setup failed");

    std::os::unix::fs::symlink(&precious, dir.join("escape")).unwrap();
    assert!(remove_agent_dir(&dir, "attacker"));

    assert!(
        precious.is_dir(),
        "the symlink target outside the workspace was deleted"
    );
    assert!(
        precious.join("untracked.txt").exists(),
        "untracked work in the symlink target was destroyed"
    );
    assert!(!dir.exists(), "the agent dir itself must still go");
}

#[cfg(unix)]
#[test]
fn a_symlinked_agent_dir_is_never_reaped() {
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("elsewhere");
    std::fs::create_dir_all(real.join("keep")).unwrap();
    let agents = tmp.path().join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    let link = agents.join(new_id());
    std::os::unix::fs::symlink(&real, &link).unwrap();

    assert!(!remove_agent_dir(&link, "linked"));
    assert_eq!(reap_orphan_agent_dirs(&root(&tmp), &HashSet::new()), 0);
    assert!(real.join("keep").exists(), "the link target must survive");
    assert!(link.exists(), "the link itself is not Saturn's to remove");
}

fn reaps_a_leaf_under(tmp: &TempDir) {
    let id = new_id();
    let leaf = agent_dir(tmp, &id);
    std::fs::write(leaf.join("private"), "reclaim").unwrap();
    assert!(remove_agent_dir(&leaf, &id));
    assert!(!leaf.exists());
}

#[cfg(unix)]
#[test]
fn relative_workspace_root_reaps_terminated_leaf() {
    let tmp = tempfile::Builder::new()
        .prefix("relative-workspace-")
        .tempdir_in(".")
        .unwrap();
    reaps_a_leaf_under(&tmp);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_var_system_alias_reaps_without_following_workspace_symlinks() {
    let tmp = tempfile::Builder::new()
        .prefix("var-workspace-")
        .tempdir_in("/var/tmp")
        .unwrap();
    reaps_a_leaf_under(&tmp);
}

#[cfg(unix)]
#[tokio::test]
async fn termination_reclaims_blocks_and_preserves_a_live_workspace() {
    use std::os::unix::fs::MetadataExt;
    let pool = test_pool().await;
    let dead = create_test_agent(&pool, "dead-with-files", None).await;
    let live = create_test_agent(&pool, "live-with-files", None).await;
    let tmp = TempDir::new().unwrap();
    let dead_dir = agent_dir(&tmp, &dead.id);
    let live_dir = agent_dir(&tmp, &live.id);
    let file = dead_dir.join("private-temp.bin");
    std::fs::write(&file, vec![42_u8; 2 * 1024 * 1024]).unwrap();
    let allocated = std::fs::metadata(&file).unwrap().blocks() * 512;
    assert!(allocated >= 2 * 1024 * 1024, "fixture must allocate blocks");
    std::fs::write(live_dir.join("retained"), "still active").unwrap();

    // Unlinking allocated blocks does not establish physical device TRIM.
    let outcome = terminate_in(&pool, &workspace(&tmp, true), &dead.id).await;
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
}

/// Copied package-store trees keep their read-only directories.
#[cfg(unix)]
#[tokio::test]
async fn termination_removes_read_only_trees_but_nothing_they_link_to() {
    use std::os::unix::fs::PermissionsExt;
    let chmod = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "read-only-tree", None).await;
    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep"), "safe").unwrap();
    chmod(&outside, 0o555);
    let dir = agent_dir(&tmp, &agent.id);
    let package = dir.join("base/store/package");
    let sealed = package.join("sealed");
    std::fs::create_dir_all(&sealed).unwrap();
    for parent in [&package, &sealed] {
        std::fs::write(parent.join("file"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, parent.join("link")).unwrap();
    }
    chmod(&sealed, 0o000);
    chmod(&package, 0o555);
    chmod(package.parent().unwrap(), 0o555);

    let outcome = terminate_in(&pool, &workspace(&tmp, true), &agent.id).await;

    assert!(outcome.workspace_cleaned && !dir.exists());
    let mode = std::fs::metadata(&outside).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o555);
    assert_eq!(
        std::fs::read_to_string(outside.join("keep")).unwrap(),
        "safe"
    );
    chmod(&outside, 0o755);
}

#[cfg(unix)]
#[tokio::test]
async fn a_stuck_workspace_is_retried_after_a_doubling_delay() {
    let pool = test_pool().await;
    let dead = create_test_agent(&pool, "stuck", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp, true);
    let dir = agent_dir(&tmp, &dead.id);
    std::fs::remove_dir(&dir).unwrap();
    std::os::unix::fs::symlink(tmp.path(), &dir).unwrap();
    let retry = || async {
        saturn::lifecycle::retry_terminated_workspaces(&pool, &ws)
            .await
            .unwrap()
    };
    // Paused only while advancing: the pool's timeouts need a running clock.
    let pass_a_minute = || async {
        tokio::time::pause();
        advance_clock(std::time::Duration::from_secs(60)).await;
        tokio::time::resume();
    };

    assert_eq!(retry().await, 0);
    pass_a_minute().await;
    assert_eq!(retry().await, 0);
    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    pass_a_minute().await;
    assert_eq!(retry().await, 0, "the second failure waits two minutes");
    assert!(dir.exists());
    pass_a_minute().await;
    assert_eq!(retry().await, 1);
    assert!(!dir.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn failed_cleanup_is_observable_and_retryable_without_reterminating() {
    let pool = test_pool().await;
    let dead = create_test_agent(&pool, "retry-victim", None).await;
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp, true);
    let outside = tmp.path().join("operator-data");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep"), "safe").unwrap();
    let path = agent_dir(&tmp, &dead.id);
    std::fs::remove_dir(&path).unwrap();
    std::os::unix::fs::symlink(&outside, &path).unwrap();

    let first = terminate_in(&pool, &ws, &dead.id).await;
    assert!(first.transitioned && !first.workspace_cleaned);
    assert_eq!(
        std::fs::read_to_string(outside.join("keep")).unwrap(),
        "safe"
    );
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("leftover"), "private").unwrap();
    let retry = terminate_in(&pool, &ws, &dead.id).await;
    assert!(!retry.transitioned && retry.workspace_cleaned);
    assert!(!path.exists());
    assert!(outside.join("keep").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn terminate_api_reports_pending_cleanup_and_allows_retry() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config();
    cfg.workspace = workspace(&tmp, true);
    let (app, pool) = test_app_with_config(cfg).await;
    let api = Api::login(&app, "term_api").await;
    let dead = create_test_agent(&pool, "api-dead", None).await;
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let dir = agent_dir(&tmp, &dead.id);
    std::fs::remove_dir(&dir).unwrap();
    std::os::unix::fs::symlink(&outside, &dir).unwrap();
    let uri = format!("/api/v1/agents/{}/terminate", dead.id);

    let first = api.call(axum::http::Method::POST, &uri, None).await;
    assert_eq!(first.is(StatusCode::ACCEPTED)["workspace_cleaned"], false);
    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("leftover"), "remove").unwrap();
    let retry = api.call(axum::http::Method::POST, &uri, None).await;
    assert_eq!(retry.ok()["workspace_cleaned"], true);
    assert!(!dir.exists());
    assert_eq!(
        agent_row(&pool, &dead.id).await.status,
        AgentStatus::Terminated
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_agents_parent_cannot_redirect_cleanup() {
    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside");
    let agents = tmp.path().join("agents");
    let id = new_id();
    let unrelated = outside.join(&id);
    std::fs::create_dir_all(&unrelated).unwrap();
    std::fs::write(unrelated.join("user-file"), "safe").unwrap();
    std::os::unix::fs::symlink(&outside, &agents).unwrap();
    assert!(!remove_agent_dir(&agents.join(&id), &id));
    assert_eq!(
        std::fs::read_to_string(unrelated.join("user-file")).unwrap(),
        "safe"
    );
}

#[tokio::test]
async fn retry_scan_cleans_only_terminated_agent_rows() {
    let pool = test_pool().await;
    let live = create_test_agent(&pool, "live-retry", None).await;
    let dead = create_test_agent(&pool, "dead-retry", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();
    let tmp = TempDir::new().unwrap();
    let live_dir = agent_dir(&tmp, &live.id);
    let dead_dir = agent_dir(&tmp, &dead.id);
    std::fs::write(live_dir.join("keep"), "live").unwrap();
    std::fs::write(dead_dir.join("remove"), "private").unwrap();

    let cleaned = saturn::lifecycle::retry_terminated_workspaces(&pool, &workspace(&tmp, true))
        .await
        .unwrap();
    assert_eq!(cleaned, 1);
    assert!(!dead_dir.exists());
    assert_eq!(
        std::fs::read_to_string(live_dir.join("keep")).unwrap(),
        "live"
    );
}

#[cfg(unix)]
#[test]
fn writable_agents_container_fails_closed_and_preserves_a_live_directory() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let agents = tmp.path().join("agents");
    let live = agent_dir(&tmp, &new_id());
    let terminated = agent_dir(&tmp, &new_id());
    std::fs::write(live.join("active"), "safe").unwrap();
    std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(!remove_agent_dir(&terminated, "terminated"));
    // Even if an agent swaps the sibling while the container is writable,
    // neither location is a permissible deletion target.
    std::fs::rename(&terminated, agents.join("previous-dead")).unwrap();
    std::fs::rename(&live, &terminated).unwrap();
    assert!(!remove_agent_dir(&terminated, "terminated"));
    assert_eq!(
        std::fs::read_to_string(terminated.join("active")).unwrap(),
        "safe"
    );
}

#[tokio::test]
async fn termination_status_waits_for_restore_workspace_gate() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "terminate-gate", None).await;
    let responder = create_test_agent(&pool, "gate-responder", None).await;
    let asker = MessageSender::Agent(agent.id.clone());
    let callback =
        db::create_callback(&pool, db::NewCallback::new(&asker, Some(&responder.id), 60))
            .await
            .unwrap();
    let tmp = TempDir::new().unwrap();
    let ws = workspace(&tmp, true);
    let dir = agent_dir(&tmp, &agent.id);
    std::fs::write(dir.join("old-private"), "remove me").unwrap();
    let gate = saturn::workspace::lock_agent_workspace(&agent.id).await;
    let (events, mut rx) = EventBus::channel(32);
    let interrupts = empty_interrupt_map();
    let termination =
        saturn::lifecycle::terminate(&pool, &events, &ws, &interrupts, &agent.id, "test");
    tokio::pin!(termination);

    // Held at the workspace gate: no terminal status, callback change or event.
    assert!(futures::poll!(termination.as_mut()).is_pending());
    assert_eq!(agent_row(&pool, &agent.id).await.status, AgentStatus::Idle);
    assert_eq!(
        callback_row(&pool, &callback.id).await.status,
        CallbackStatus::Pending
    );
    assert!(
        rx.try_recv().is_err(),
        "a held admission cannot publish terminal or callback events"
    );
    drop(gate);
    let outcome = termination.await.unwrap();
    assert!(outcome.transitioned && outcome.workspace_cleaned);
    assert!(!dir.exists());
    assert_eq!(
        agent_row(&pool, &agent.id).await.status,
        AgentStatus::Terminated
    );
}

#[tokio::test]
async fn creation_after_termination_does_not_recreate_workspace() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "creator-race", None).await;
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("agents").join(&agent.id);
    let gate = saturn::workspace::lock_agent_workspace(&agent.id).await;
    let (pool2, dir2, id) = (pool.clone(), dir.clone(), agent.id.clone());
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
