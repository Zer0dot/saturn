//! A local, already provisioned Linux container engine. No context selection,
//! pulls, bind mounts, agent-supplied Docker flags, or inherited CLI settings.
use std::{
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

const IMAGE: &str = "rust@sha256:fdb91abf3cb33f1ebc84a76461d2472fd8cf606df69c181050fa7474bade2895";
const ERROR: &str = "protected build unavailable";
type Result<T> = std::result::Result<T, &'static str>;

// Check actual kernel limits before unpacking any source. No tool arguments are
// interpolated here; argv is forwarded verbatim after the command name.
const BOOT: &str = r#"set -eu
cd /sys/fs/cgroup
test "$(cat memory.max)" = 1073741824
test "$(cat memory.swap.max)" = 0
test "$(cat pids.max)" = 64
test "$(cat cpu.max)" = '200000 100000'
mkdir /tmp/project /tmp/home
cd /tmp/project
tar --no-same-owner --no-same-permissions -xf -
exec "$@"
"#;

pub(super) struct Runtime(PathBuf);

fn launcher(candidate: &Path) -> Option<PathBuf> {
    let path = candidate.canonicalize().ok()?;
    if !path.is_file() || path.file_name()? != "docker" {
        return None;
    }
    for ancestor in path.ancestors() {
        let meta = ancestor.symlink_metadata().ok()?;
        // A sticky, root-owned directory also protects the next root-owned component.
        let sticky = meta.is_dir() && meta.mode() & 0o1000 != 0;
        if meta.uid() != 0 || meta.mode() & 0o6000 != 0 || (!sticky && meta.mode() & 0o022 != 0) {
            return None;
        }
    }
    Some(path)
}

impl Runtime {
    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.0);
        cmd.current_dir("/")
            .env_clear()
            .env("HOME", "/nonexistent")
            .args([
                "--config",
                "/nonexistent",
                "--host",
                "unix:///var/run/docker.sock",
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    pub(super) async fn detect() -> Option<Self> {
        let socket = Path::new("/var/run/docker.sock").metadata().ok()?;
        if !socket.file_type().is_socket()
            || (socket.uid() != 0
                && !(cfg!(target_os = "macos") && socket.uid() == unsafe { libc::geteuid() }))
        {
            return None;
        }
        let runtime = Self(
            std::env::split_paths(&std::env::var_os("PATH")?)
                .filter(|p| p.is_absolute())
                .find_map(|p| launcher(&p.join("docker")))?,
        );
        timeout(Duration::from_secs(3), async {
            let info = runtime
                .command()
                .args([
                    "info",
                    "--format",
                    "{{.OSType}} {{.MemoryLimit}} {{.PidsLimit}} {{.CgroupVersion}}",
                ])
                .output()
                .await
                .ok()?;
            if !info.status.success() || info.stdout != b"linux true true 2\n" {
                return None;
            }
            runtime
                .command()
                .args(["image", "inspect", "--format", "{{.Id}}", IMAGE])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .ok()?
                .success()
                .then_some(runtime)
        })
        .await
        .ok()?
    }

    pub(super) async fn run(
        self,
        archive: Vec<u8>,
        argv: Vec<String>,
        timeout_ms: u64,
        permit: tokio::sync::SemaphorePermit<'static>,
    ) -> Result<Output> {
        // The caller can disappear at any await. An independent owner completes
        // creation (never starts a cancelled job) and retains capacity until the
        // daemon confirms removal, even if the attached CLI died first.
        let (mut result, receive) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let deadline =
                tokio::time::Instant::now() + Duration::from_millis(timeout_ms.min(120_000));
            let name = format!("saturn-check-{}", uuid::Uuid::new_v4());
            let Ok(child) = self.create(&argv, &name) else {
                drop(permit);
                let _ = result.send(Err(ERROR));
                return;
            };
            let id = match timeout(Duration::from_secs(30), child.wait_with_output()).await {
                Ok(Ok(output)) if output.status.success() => container_id(&output.stdout),
                _ => None,
            };
            let Some(id) = id else {
                let _ = result.send(Err(ERROR));
                self.reconcile(&name).await;
                drop(permit);
                return;
            };
            let outcome = tokio::select! {
                biased;
                _ = result.closed() => Err(ERROR),
                _ = tokio::time::sleep_until(deadline) => Err("protected build timed out"),
                output = self.start(&id, archive) => output,
            };
            if self.remove(&id).await {
                drop(permit);
                let _ = result.send(outcome);
            } else {
                let _ = result.send(Err("protected build cleanup unconfirmed"));
                self.reconcile(&name).await;
                drop(permit);
            }
        });
        receive.await.map_err(|_| ERROR)?
    }

    fn create(&self, argv: &[String], name: &str) -> Result<tokio::process::Child> {
        let mut cmd = self.command();
        cmd.args([
            "create",
            "--name",
            name,
            "--label",
            &format!("saturn.owner={name}"),
            "--pull=never",
            "--interactive",
            "--network=none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--user=nobody",
            "--log-driver=none",
            "--pids-limit=64",
            "--memory=1g",
            "--memory-swap=1g",
            "--cpus=2",
            "--tmpfs=/tmp:exec,nosuid,nodev,size=256m",
            "--env=HOME=/tmp/home",
            "--env=CARGO_HOME=/tmp/cargo",
            "--env=CARGO_NET_OFFLINE=true",
            "--env=CARGO_BUILD_JOBS=2",
            "--env=PYTHONDONTWRITEBYTECODE=1",
            "--entrypoint=/usr/bin/timeout",
            IMAGE,
            "--signal=KILL",
            "120",
            "/bin/sh",
            "-c",
            BOOT,
            "offline",
        ])
        .args(argv);
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| ERROR)
    }

    // Creation is separate from start. An ambiguous create cannot execute code;
    // still reconcile a delayed daemon acknowledgement before reusing capacity.
    async fn reconcile(&self, name: &str) {
        let mut absent = 0;
        loop {
            let mut cmd = self.command();
            cmd.args([
                "ps",
                "--all",
                "--quiet",
                "--no-trunc",
                "--filter",
                &format!("label=saturn.owner={name}"),
                "--filter",
                &format!("name=^/{name}$"),
            ]);
            match timeout(Duration::from_secs(5), cmd.output()).await {
                Ok(Ok(out)) if out.status.success() && out.stdout.is_empty() => {
                    absent += 1;
                    if absent >= 4 {
                        return;
                    }
                }
                Ok(Ok(out)) if out.status.success() => {
                    absent = 0;
                    if let Some(id) = container_id(&out.stdout) {
                        if self.remove(&id).await {
                            return;
                        }
                    }
                }
                _ => absent = 0,
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn start(&self, id: &str, archive: Vec<u8>) -> Result<Output> {
        let mut cmd = self.command();
        cmd.args(["start", "--attach", "--interactive", id]);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| ERROR)?;
        let mut stdin = child.stdin.take().ok_or(ERROR)?;
        let stdout = child.stdout.take().ok_or(ERROR)?;
        let stderr = child.stderr.take().ok_or(ERROR)?;
        let (_, status, stdout, stderr) = tokio::try_join!(
            async move { stdin.write_all(&archive).await.map_err(|_| ERROR) },
            async { child.wait().await.map_err(|_| ERROR) },
            capture(stdout),
            capture(stderr)
        )?;
        if status.code().is_none() || status.code() == Some(125) {
            return Err(ERROR);
        }
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }

    async fn remove(&self, id: &str) -> bool {
        for _ in 0..3 {
            let mut command = self.command();
            command
                .args(["rm", "--force", id])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if matches!(timeout(Duration::from_secs(5), command.status()).await, Ok(Ok(status)) if status.success())
            {
                return true;
            }
        }
        false
    }
}

fn container_id(bytes: &[u8]) -> Option<String> {
    let id = std::str::from_utf8(bytes).ok()?.trim();
    (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_owned())
}

async fn capture(reader: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    const MAX: u64 = 256 * 1024;
    let mut data = Vec::new();
    reader
        .take(MAX + 1)
        .read_to_end(&mut data)
        .await
        .map_err(|_| ERROR)?;
    if data.len() as u64 > MAX {
        return Err("protected build output limit exceeded");
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn failed_spawn_and_lost_create_ack_recover_capacity() {
        use std::os::unix::fs::PermissionsExt;
        static CAP: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("fixture");
        let attempt = || async {
            let permit = timeout(Duration::from_secs(5), CAP.acquire())
                .await
                .unwrap()
                .unwrap();
            Runtime(script.clone())
                .run(Vec::new(), Vec::new(), 5000, permit)
                .await
        };
        assert!(attempt().await.is_err());
        assert_eq!(CAP.available_permits(), 1);
        std::fs::write(&script, r#"#!/bin/sh
cd "${0%/*}" || exit 2
case "$5" in
 create) echo "$7" > owned; exit 1;;
 ps) read -r name < owned; case "$*" in *"label=saturn.owner=$name"*) printf '%064d\n' 2;; *) exit 1;; esac;;
 rm) : > removed;;
 *) exit 2;;
esac
"#).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(attempt().await.is_err());
        let _slot = timeout(Duration::from_secs(5), CAP.acquire())
            .await
            .unwrap()
            .unwrap();
        assert!(tmp.path().join("removed").exists());
    }
    use super::*;
    #[tokio::test]
    async fn supervisor_owns_late_creation_and_abnormal_cli_exit_until_removal() {
        use std::os::unix::fs::PermissionsExt;
        static CAP: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        for cancel in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let script = tmp.path().join("fixture");
            std::fs::write(
                &script,
                r#"#!/bin/sh
cd "${0%/*}" || exit 2
case "$5" in
 create) : > creating; while [ ! -f proceed ]; do :; done; printf '%064d\n' 1;;
 start) : > started; exit 125;;
 rm) : > removing; while [ ! -f finish ]; do :; done; : > removed;;
 *) exit 2;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let wait = |name: &'static str| {
                let marker = tmp.path().join(name);
                async move {
                    timeout(Duration::from_secs(5), async {
                        while !marker.is_file() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                }
            };
            let mut task = tokio::spawn(Runtime(script).run(
                Vec::new(),
                Vec::new(),
                20000,
                CAP.acquire().await.unwrap(),
            ));
            wait("creating").await;
            if cancel {
                task.abort();
                assert!((&mut task).await.unwrap_err().is_cancelled());
            }
            std::fs::write(tmp.path().join("proceed"), "").unwrap();
            wait("removing").await;
            assert_eq!(CAP.available_permits(), 0);
            assert_eq!(tmp.path().join("started").exists(), !cancel);
            std::fs::write(tmp.path().join("finish"), "").unwrap();
            if !cancel {
                assert!(task.await.unwrap().is_err());
            }
            let _permit = timeout(Duration::from_secs(5), CAP.acquire())
                .await
                .unwrap()
                .unwrap();
            assert!(tmp.path().join("removed").exists());
        }
    }
    static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    use crate::tools::protected::ProtectedPaths;
    use crate::tools::protected_build::{snapshot, Kind};

    #[tokio::test]
    async fn capture_refuses_oversized_output() {
        assert!(capture(vec![0; 256 * 1024 + 1].as_slice()).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires local Docker with the pinned offline image"]
    async fn offline_python_cannot_observe_host_or_persist_scratch() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().canonicalize().unwrap();
        let outside = ws.join("outside");
        std::fs::write(&outside, "private fixture").unwrap();
        let folder = ws.join("demo");
        std::fs::create_dir(&folder).unwrap();
        let body = format!(
            r#"
import unittest, os, pathlib
class Isolation(unittest.TestCase):
    def test_workspace(self):
        self.assertNotEqual(os.getuid(), 0)
        self.assertFalse(pathlib.Path({outside:?}).exists())
        self.assertFalse(pathlib.Path('/var/run/docker.sock').exists())
        self.assertEqual(os.listdir('/sys/class/net'), ['lo'])
        self.assertNotIn('WS',os.environ)
        self.assertEqual(os.getenv('HOME'),'/tmp/home')
        self.assertEqual(pathlib.Path('/proc/self/status').read_text().split('CapEff:')[1].split()[0], '0000000000000000')
        scratch=pathlib.Path('generated')
        self.assertFalse(scratch.exists())
        scratch.write_text('private')
"#
        );
        std::fs::write(folder.join("test_project.py"), body).unwrap();
        for _ in 0..2 {
            let inputs = snapshot::stage(
                &ws,
                Path::new("demo"),
                &ProtectedPaths::default(),
                Kind::Python,
            )
            .unwrap();
            let output = Runtime::detect()
                .await
                .unwrap()
                .run(
                    inputs.archive,
                    vec!["python3".into(), "-m".into(), "unittest".into()],
                    30000,
                    SLOT.acquire().await.unwrap(),
                )
                .await
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("Ran 1 test"));
            assert!(!folder.join("generated").exists());
        }
    }
}
