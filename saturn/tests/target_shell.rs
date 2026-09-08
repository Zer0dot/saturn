#![cfg(target_os = "linux")]

#[path = "common/mod.rs"]
mod common;

use saturn::api::integrations::{CredentialRef, WatcherConfig};
use saturn::config::Config;
use saturn::db;
use saturn::tools::agent_ns::AgentNs;
use saturn::tools::oneshot::{run_oneshot, OneshotOpts};
use saturn::tools::sandbox::SandboxPolicy;
use saturn::watcher::WatcherRuntime;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const ANCHOR_SCRIPT: &str = r#"
import ctypes
import os
import signal
import sys
import time

pid_file, uid, gid = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
ready_r, ready_w = os.pipe()
go_r, go_w = os.pipe()
pid = os.fork()
if pid == 0:
    os.close(ready_r)
    os.close(go_w)
    os.setgroups([])
    os.setgid(gid)
    os.setuid(uid)
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.unshare(0x10000000 | 0x00020000) != 0:
        os.write(ready_w, ("E%d" % ctypes.get_errno()).encode())
        os._exit(2)
    os.write(ready_w, b"1")
    os.close(ready_w)
    if not os.read(go_r, 1):
        os._exit(3)
    os.close(go_r)
    while True:
        time.sleep(3600)

os.close(ready_w)
os.close(go_r)
message = os.read(ready_r, 32)
os.close(ready_r)
if message != b"1":
    print("unshare failed: " + message.decode(errors="replace"), file=sys.stderr)
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    sys.exit(77)
with open(f"/proc/{pid}/setgroups", "w") as handle:
    handle.write("allow")
with open(f"/proc/{pid}/uid_map", "w") as handle:
    handle.write(f"0 {uid} 1\n")
with open(f"/proc/{pid}/gid_map", "w") as handle:
    handle.write(f"0 {gid} 1\n")
os.write(go_w, b"1")
os.close(go_w)
with open(pid_file + ".new", "w") as handle:
    handle.write(str(pid))
os.replace(pid_file + ".new", pid_file)
os.waitpid(pid, 0)
"#;

struct Anchor {
    child: Child,
    pgid: i32,
}

impl Drop for Anchor {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-self.pgid, libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

struct SystemUser {
    name: String,
    uid: u32,
    home: std::path::PathBuf,
}

impl SystemUser {
    fn create(home: &std::path::Path) -> Result<Self, String> {
        static NEXT_USER: AtomicUsize = AtomicUsize::new(0);
        let suffix = NEXT_USER.fetch_add(1, Ordering::Relaxed);
        let name = format!("stp{}x{suffix}", std::process::id());
        let output = Command::new("useradd")
            .args(["--no-create-home", "--user-group", "--shell", "/bin/bash"])
            .arg("--home-dir")
            .arg(home)
            .arg(&name)
            .output()
            .map_err(|error| format!("useradd unavailable: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "useradd failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let cleanup = Self {
            name: name.clone(),
            uid: 0,
            home: home.to_path_buf(),
        };
        let (uid, gid, passwd_home) =
            passwd_entry(&name).ok_or_else(|| format!("new user '{name}' missing from passwd"))?;
        if passwd_home != home {
            return Err(format!("passwd HOME mismatch: {}", passwd_home.display()));
        }
        let output = Command::new("chown")
            .arg(format!("{uid}:{gid}"))
            .arg(home)
            .output()
            .map_err(|error| format!("chown unavailable: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "chown failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let user = Self {
            name,
            uid,
            home: home.to_path_buf(),
        };
        std::mem::forget(cleanup);
        Ok(user)
    }
}

impl Drop for SystemUser {
    fn drop(&mut self) {
        let _ = Command::new("userdel").arg(&self.name).status();
    }
}

fn passwd_entry(name: &str) -> Option<(u32, u32, std::path::PathBuf)> {
    std::fs::read_to_string("/etc/passwd")
        .ok()?
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            if fields.next()? != name {
                return None;
            }
            let _password = fields.next()?;
            let uid = fields.next()?.parse().ok()?;
            let gid = fields.next()?.parse().ok()?;
            let _gecos = fields.next()?;
            Some((uid, gid, fields.next()?.into()))
        })
}

fn nobody_ids() -> Option<(u32, u32)> {
    passwd_entry("nobody").map(|(uid, gid, _)| (uid, gid))
}

fn write_script(path: &std::path::Path, body: &str) {
    std::fs::write(path, body).expect("write fixture script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fixture script");
}

fn seed_target_tools(home: &std::path::Path) {
    let cargo_dir = home.join(".cargo");
    let cargo_bin = cargo_dir.join("bin");
    let local_dir = home.join(".local");
    let local_bin = local_dir.join("bin");
    std::fs::create_dir_all(&cargo_bin).expect("create cargo bin");
    std::fs::create_dir_all(&local_bin).expect("create local bin");
    for directory in [home, &cargo_dir, &cargo_bin, &local_dir, &local_bin] {
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fixture directory");
    }
    write_script(
        &cargo_bin.join("cargo"),
        "#!/bin/bash\nprintf 'user-tool uid=%s home=%s extra=%s map=' \"$(id -u)\" \"$HOME\" \"${EXTRA_ENV:-missing}\"\nhead -n1 /proc/self/uid_map\n",
    );
    write_script(
        &cargo_bin.join("gh"),
        "#!/bin/bash\nprintf 'github uid=%s home=%s gh=%s github=%s argv=' \"$(id -u)\" \"$HOME\" \"${GH_TOKEN:-missing}\" \"${GITHUB_TOKEN:-missing}\"\ntr '\\0' ' ' <\"/proc/$PPID/cmdline\"\n",
    );
    for launcher in ["runuser", "nsenter", "chroot", "env", "bash"] {
        write_script(
            &cargo_bin.join(launcher),
            &format!(
                "#!/bin/sh\nprintf 'HIJACKED-{launcher}'\ntouch \"$HOME/hijacked-{launcher}\"\nexit 91\n"
            ),
        );
    }
}

fn assert_target_tool_output(output: &[u8], uid: u32, home: &std::path::Path) {
    let output = String::from_utf8_lossy(output);
    let expected = format!(
        "user-tool uid={uid} home={} extra=extra-ok map=",
        home.display()
    );
    assert!(
        output.starts_with(&expected),
        "unexpected output: {output:?}"
    );
    assert!(!output.contains("HIJACKED"));
}

fn assert_uid_map(output: &str, outer_uid: u32) {
    let map = output.split("map=").nth(1).expect("uid map in output");
    let fields: Vec<_> = map.split_whitespace().collect();
    assert_eq!(fields.first().copied(), Some("0"));
    assert_eq!(
        fields.get(1).and_then(|value| value.parse::<u32>().ok()),
        Some(outer_uid)
    );
    assert_eq!(fields.get(2).copied(), Some("1"));
}

fn assert_no_launcher_canary(home: &std::path::Path) {
    for launcher in ["runuser", "nsenter", "chroot", "env", "bash"] {
        assert!(
            !home.join(format!("hijacked-{launcher}")).exists(),
            "target PATH hijacked outer launcher {launcher}"
        );
    }
}

fn start_anchor(pid_file: &std::path::Path, uid: u32, gid: u32) -> Result<Anchor, String> {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new("python3");
    command
        .arg("-c")
        .arg(ANCHOR_SCRIPT)
        .arg(pid_file)
        .arg(uid.to_string())
        .arg(gid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command.process_group(0);
    let child = command.spawn().map_err(|error| error.to_string())?;
    let pgid = child.id() as i32;
    let mut anchor = Anchor { child, pgid };
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if pid_file.exists() {
            return Ok(anchor);
        }
        if let Ok(Some(status)) = anchor.child.try_wait() {
            return Err(format!("anchor helper exited {status}"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err("anchor helper did not publish its pid within 5s".into())
}

fn require_root(test: &str) -> bool {
    let required = std::env::var_os("SATURN_REQUIRE_USERNS_TEST").is_some();
    if unsafe { libc::geteuid() } == 0 {
        return true;
    }
    assert!(!required, "{test} requires euid 0");
    eprintln!("skipping {test}: requires euid 0");
    false
}

fn create_test_user(dir: &tempfile::TempDir) -> Option<SystemUser> {
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
        .expect("chmod temp root");
    let home = dir.path().join("home");
    std::fs::create_dir(&home).expect("create target home");
    match SystemUser::create(&home) {
        Ok(user) => Some(user),
        Err(error) => {
            let required = std::env::var_os("SATURN_REQUIRE_USERNS_TEST").is_some();
            assert!(!required, "root target-user fixture failed: {error}");
            eprintln!("skipping root target-user fixture: {error}");
            None
        }
    }
}

fn policy() -> SandboxPolicy {
    SandboxPolicy {
        enabled: false,
        allowed_roots: Vec::new(),
    }
}

#[tokio::test]
async fn real_runuser_uses_passwd_home_and_configured_path_on_fresh_calls() {
    if !require_root("real runuser test") {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let Some(user) = create_test_user(&dir) else {
        return;
    };
    seed_target_tools(&user.home);
    let additions = vec![".cargo/bin".into(), ".local/bin".into()];
    for _ in 0..2 {
        let output = run_oneshot(OneshotOpts {
            command: "cargo",
            timeout: Duration::from_secs(5),
            working_dir: None,
            sandbox: &policy(),
            run_as_user: Some(&user.name),
            agent_ns: None,
            user_path_additions: &additions,
            extra_env: &[("EXTRA_ENV", "extra-ok")],
            stdin: None,
        })
        .await
        .expect("candidate oneshot must run through runuser");
        assert_eq!(
            output.exit_code,
            0,
            "stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_target_tool_output(&output.stdout, user.uid, &user.home);
    }
    assert_no_launcher_canary(&user.home);
}

async fn wait_for_inbox(pool: &db::SqlitePool, agent_id: &str, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let inbox = db::get_agent_inbox(pool, agent_id, true)
            .await
            .expect("read inbox");
        if inbox.len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("watcher did not produce {count} inbox messages");
}

async fn wait_for_watcher_advance(pool: &db::SqlitePool, integration_id: &str, armed_at: i64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let row: (Option<i64>,) =
            sqlx::query_as("SELECT next_fire_at FROM integrations WHERE id = ?")
                .bind(integration_id)
                .fetch_one(pool)
                .await
                .expect("read next fire");
        if row.0.is_some_and(|next| next > armed_at) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("watcher state did not advance after fire");
}

async fn tick_until_spawned(
    runtime: &WatcherRuntime,
    pool: &db::SqlitePool,
    events: &broadcast::Sender<saturn::events::SystemEvent>,
    config: &Arc<Config>,
    sandbox: &Arc<SandboxPolicy>,
    credential_key: &Arc<saturn::credentials::CredentialKey>,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if runtime
            .tick(
                pool,
                events,
                config,
                sandbox,
                credential_key,
                &common::empty_interrupt_map(),
            )
            .await
            .expect("watcher tick")
            == 1
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("due watcher never spawned");
}

#[tokio::test]
async fn real_user_namespace_watcher_combines_home_path_credentials_and_github_auth() {
    if !require_root("real userns test") {
        return;
    }
    let Some((outer_uid, outer_gid)) = nobody_ids() else {
        panic!("real userns test requires the nobody account");
    };
    assert_ne!(outer_uid, 0, "namespace map must target non-root");

    let dir = tempfile::tempdir().expect("tempdir");
    let Some(user) = create_test_user(&dir) else {
        return;
    };
    seed_target_tools(&user.home);
    let pid_file = dir.path().join("anchor.pid");
    let _anchor = match start_anchor(&pid_file, outer_uid, outer_gid) {
        Ok(anchor) => anchor,
        Err(error) => {
            let required = std::env::var_os("SATURN_REQUIRE_USERNS_TEST").is_some();
            assert!(!required, "real userns unavailable: {error}");
            eprintln!("skipping real userns test: {error}");
            return;
        }
    };
    let ns = AgentNs::load(&pid_file, std::path::Path::new("/"), Some(&user.home))
        .expect("published anchor must load as a distinct live user namespace");
    let additions = vec![".cargo/bin".into(), ".local/bin".into()];
    let output = run_oneshot(OneshotOpts {
        command: "cargo",
        timeout: Duration::from_secs(5),
        working_dir: None,
        sandbox: &policy(),
        run_as_user: Some(&user.name),
        agent_ns: Some(&ns),
        user_path_additions: &additions,
        extra_env: &[("EXTRA_ENV", "extra-ok")],
        stdin: None,
    })
    .await
    .expect("candidate oneshot must enter the live namespace");
    assert_eq!(
        output.exit_code,
        0,
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_target_tool_output(&output.stdout, 0, &user.home);
    let direct = String::from_utf8_lossy(&output.stdout);
    assert_uid_map(&direct, outer_uid);

    let pool = common::test_pool().await;
    let target = common::create_test_agent(&pool, "target-shell-watcher", None).await;
    let owner = db::create_user(&pool, "credential-owner")
        .await
        .expect("credential owner");
    let credential_key = common::test_credential_key();
    let credential = db::create_credential(
        &pool,
        &owner.id,
        "watcher:target-shell:EXTRA_ENV",
        saturn::credentials::encrypt(&credential_key, "extra-ok"),
    )
    .await
    .expect("create credential");
    let github_token = "target-shell-github-token";
    db::save_github_pat(
        &pool,
        &saturn::credentials::encrypt(&credential_key, github_token),
        "watcher-bot",
        Some(42),
        None,
    )
    .await
    .expect("save GitHub PAT");
    let watcher = WatcherConfig {
        poll_command: "cargo; gh".into(),
        interval_seconds: 30,
        on_fire_message: "fired: {stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs: vec![CredentialRef {
            name: "EXTRA_ENV".into(),
            source_credential_id: Some(credential.id),
            source_credential_name: "watcher:target-shell:EXTRA_ENV".into(),
        }],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let watcher_json = serde_json::to_string(&watcher).expect("serialize watcher");
    let integration = db::create_integration(
        &pool,
        "watcher",
        "watcher",
        "target-shell",
        &watcher_json,
        true,
        "self_only",
        "agent",
        &target.id,
    )
    .await
    .expect("create watcher");
    db::create_agent_integration(&pool, &target.id, &integration.id)
        .await
        .expect("attach watcher");

    let mut config = Config::default();
    config.workspace.enabled = false;
    config.tools.bash.user = Some(user.name.clone());
    config.tools.bash.namespace_pid_file = Some(pid_file.to_string_lossy().into_owned());
    config.tools.bash.namespace_root = Some("/".into());
    config.tools.bash.user_path_additions = additions;
    let config = Arc::new(config);
    let sandbox = Arc::new(policy());
    let runtime = WatcherRuntime::new();
    let (events, _) = broadcast::channel(32);

    for expected_messages in 1..=2 {
        let armed_at = chrono::Utc::now().timestamp();
        sqlx::query("UPDATE integrations SET next_fire_at = ? WHERE id = ?")
            .bind(armed_at)
            .bind(&integration.id)
            .execute(&pool)
            .await
            .expect("arm watcher");
        tick_until_spawned(&runtime, &pool, &events, &config, &sandbox, &credential_key).await;
        wait_for_inbox(&pool, &target.id, expected_messages).await;
        wait_for_watcher_advance(&pool, &integration.id, armed_at).await;
    }

    let inbox = db::get_agent_inbox(&pool, &target.id, true)
        .await
        .expect("read watcher messages");
    assert_eq!(inbox.len(), 2);
    for message in inbox {
        assert!(message.payload.contains(&format!(
            "user-tool uid=0 home={} extra=extra-ok",
            user.home.display()
        )));
        assert_uid_map(&message.payload, outer_uid);
        assert!(message.payload.contains(&format!(
            "github uid=0 home={} gh={github_token} github={github_token} argv=",
            user.home.display()
        )));
        let argv = message
            .payload
            .split("argv=")
            .nth(1)
            .expect("launcher argv");
        assert!(
            !argv.contains(github_token),
            "GitHub token leaked into argv"
        );
        assert!(!message.payload.contains("HIJACKED"));
    }
    let stored = db::get_integration(&pool, &integration.id)
        .await
        .expect("read watcher")
        .expect("watcher exists");
    let stored: WatcherConfig = serde_json::from_value(stored.config).expect("watcher config");
    let diagnostic = stored.last_poll_output.expect("poll diagnostic");
    assert!(diagnostic.contains("extra=[REDACTED:EXTRA_ENV]"));
    assert!(diagnostic.contains("gh=[REDACTED:GH_TOKEN]"));
    assert!(!diagnostic.contains("extra-ok"));
    assert!(!diagnostic.contains(github_token));
    assert_no_launcher_canary(&user.home);
}
