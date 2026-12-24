//! Process-group authority lasts only while our private leader is unreaped.
//!
//! Do not expose the Child or call Tokio wait/try_wait while cleanup is armed:
//! those reap, releasing the numeric group ID even if output pipes are pending.
//! WNOWAIT observes exit without releasing that reservation. Signal the owned
//! group once, *then* reap. Clean one-shot completion instead relinquishes group
//! authority before reaping so intentionally backgrounded work can survive.
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::{FromRawFd, OwnedFd};
use std::process::Output;
use std::time::Duration;
#[cfg(target_os = "linux")]
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};

const REAP_TIMEOUT: Duration = Duration::from_secs(2);
const EXIT_POLL: Duration = Duration::from_millis(10);

pub(crate) struct OwnedProcess {
    // Must be spawned with kill_on_drop(false): this owner orders group effects
    // before reaping; Tokio must not independently signal after lost ownership.
    child: Option<Child>,
    group: Option<u32>,
    #[cfg(test)]
    signal_override: Option<Box<dyn FnMut(i32) -> io::Result<()> + Send>>,
}

impl OwnedProcess {
    pub(crate) fn new(child: Child) -> Self {
        let group = child.id();
        Self {
            child: Some(child),
            group,
            #[cfg(test)]
            signal_override: None,
        }
    }

    /// Leader pid for display filtering only; never a signalling authority.
    pub(crate) fn id(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.as_mut()?.stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.as_mut()?.stdout.take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.as_mut()?.stderr.take()
    }

    /// A readiness observation, never a reap. ECHILD/unknown identity
    /// refuses future signals, rather than falling back to numeric liveness.
    pub(crate) fn try_exited(&mut self) -> io::Result<bool> {
        let result = self.observe_exit();
        if result.is_err() {
            self.group = None;
        }
        result
    }

    fn observe_exit(&mut self) -> io::Result<bool> {
        let pid = self
            .group
            .ok_or_else(|| io::Error::other("process ownership unavailable"))?;
        if self.child.as_ref().and_then(Child::id) != Some(pid) {
            return Err(io::Error::other("process leader already reaped"));
        }
        loop {
            // SAFETY: an exclusive, private Child owns this direct child. No
            // external reaper is permitted. WNOWAIT leaves its PID reserved even
            // after exit, including while stdout/stderr or registry locks wait.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == 0 {
                return Ok(unsafe { info.si_pid() } != 0);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    pub(crate) async fn wait_exited(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if !self.try_exited()? {
            if let Some(Ok(exit)) = self.group.map(exit_notice) {
                let _ = exit.readable().await;
            }
        }
        // Elsewhere, or where pidfds are unavailable, only polling sees it.
        while !self.try_exited()? {
            tokio::time::sleep(EXIT_POLL).await;
        }
        Ok(())
    }

    /// Consume authority before any await/reap. Refuse signals if ownership is
    /// absent or indeterminate. Checking an owned unreaped Child is not a
    /// kill(0)/proc/PID-reuse check: its lifetime itself reserves the identifier.
    pub(crate) fn terminate(&mut self) {
        if self.group.is_none() || self.try_exited().is_err() {
            self.group = None;
            return;
        }
        let pid = self.group.take().expect("validated owned leader");
        #[cfg(test)]
        let result = match self.signal_override.as_mut() {
            Some(signal) => signal(pid as i32),
            None => signal_group(pid as i32),
        };
        #[cfg(not(test))]
        let result = signal_group(pid as i32);
        if let Err(error) = result {
            tracing::warn!(%error, "owned process group termination failed");
        }
        // The direct leader is still owned/unreaped, even if it left its
        // initial group. Kill it as well; no group retry or numeric fallback
        // after ownership loss. No await/reap occurred between these effects.
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
    }

    pub(crate) async fn terminate_and_reap(&mut self) {
        self.terminate();
        if let Some(child) = self.child.take() {
            reap(child).await;
        }
    }

    /// Only the foreground caller's disposition decides whether the old `cmd &`
    /// escape survives. Managed handles retain group authority through cleanup.
    pub(crate) async fn finish_capture(
        &mut self,
        managed: bool,
    ) -> io::Result<std::process::ExitStatus> {
        if managed {
            self.terminate();
        } else {
            self.group = None;
        }
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| io::Error::other("missing child"))?;
        child.wait().await
    }

    pub(crate) async fn wait_with_output(&mut self) -> io::Result<Output> {
        let stdout = self.take_stdout();
        let stderr = self.take_stderr();
        self.wait_output(stdout, stderr).await
    }

    async fn wait_output<R: AsyncRead + Unpin, S: AsyncRead + Unpin>(
        &mut self,
        stdout: Option<R>,
        stderr: Option<S>,
    ) -> io::Result<Output> {
        // Unlike Tokio Child::wait_with_output, the exit future DOES NOT REAP
        // before pipe EOF. Error/timeout/cancellation therefore retain authority.
        let (_, stdout, stderr) =
            tokio::try_join!(self.wait_exited(), read_pipe(stdout), read_pipe(stderr),)?;
        // All output and exit observed successfully: preserve intentional
        // background work by relinquishing group authority *before* final reap.
        self.group = None;
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| io::Error::other("missing child"))?;
        let status = child.wait().await?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }
}

/// Turns readable once `pid` exits; neither it nor its drop reaps.
#[cfg(target_os = "linux")]
fn exit_notice(pid: u32) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: plain syscall; the caller still owns `pid` unreaped, so the
    // number cannot name another process.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
    AsyncFd::with_interest(fd, tokio::io::Interest::READABLE)
}

fn signal_group(pid: i32) -> io::Result<()> {
    // SAFETY: only called with our private, still-unreaped leader's group.
    if unsafe { libc::kill(-pid, libc::SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

async fn read_pipe<R: AsyncRead + Unpin>(pipe: Option<R>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

async fn reap(mut child: Child) {
    if tokio::time::timeout(REAP_TIMEOUT, child.wait())
        .await
        .is_err()
    {
        // Tokio owns background zombie reaping on Child drop. No further
        // numeric signaling after authority has been consumed.
        tracing::warn!("owned process leader reap exceeded deadline");
    }
}

impl Drop for OwnedProcess {
    fn drop(&mut self) {
        self.terminate();
        if let Some(child) = self.child.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(reap(child));
            }
            // Outside a runtime, Tokio's Child drop hands zombie collection to
            // its orphan reaper. kill_on_drop is false; no stale signal follows.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};

    fn child(command: &str) -> OwnedProcess {
        let mut cmd = tokio::process::Command::new("/bin/bash");
        cmd.args(["-c", command])
            .process_group(0)
            .kill_on_drop(false)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        OwnedProcess::new(cmd.spawn().unwrap())
    }

    fn intercept(process: &mut OwnedProcess, deliver: bool) -> Arc<Mutex<Vec<i32>>> {
        let signals = Arc::new(Mutex::new(Vec::new()));
        let recorded = signals.clone();
        process.signal_override = Some(Box::new(move |pid| {
            recorded.lock().unwrap().push(pid);
            if deliver {
                signal_group(pid)
            } else {
                Ok(())
            }
        }));
        signals
    }

    /// This runtime has no timer, so an `EXIT_POLL` sleep would panic.
    #[cfg(target_os = "linux")]
    #[test]
    fn waiting_for_an_exit_neither_polls_nor_reaps() {
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        runtime.enable_io().build().unwrap().block_on(async {
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.args(["-c", "read -r _; exit 3"])
                .process_group(0)
                .kill_on_drop(false)
                .stdin(Stdio::piped());
            let mut process = OwnedProcess::new(cmd.spawn().unwrap());
            let (pid, stdin) = (process.id(), process.take_stdin());
            assert!(!process.try_exited().unwrap(), "stdin holds the leader");
            let end = async { drop(stdin) };
            tokio::join!(process.wait_exited(), end).0.unwrap();
            assert_eq!(process.id(), pid, "waiting must not reap");
            assert_eq!(process.finish_capture(false).await.unwrap().code(), Some(3));
        });
    }

    #[tokio::test]
    async fn reaped_real_child_refuses_cached_group_effect() {
        let mut process = child("exit 0");
        let signals = intercept(&mut process, false);
        process.child.as_mut().unwrap().wait().await.unwrap();
        assert!(process.id().is_none(), "real Tokio wait must have reaped");
        assert!(
            process.group.is_some(),
            "cached group must still be armed for regression"
        );
        process.terminate_and_reap().await;
        drop(process);
        assert!(signals.lock().unwrap().is_empty(), "no signal after reap");
    }

    #[tokio::test]
    async fn reaped_real_child_drop_refuses_cached_group_effect() {
        let mut process = child("exit 0");
        let signals = intercept(&mut process, false);
        process.child.as_mut().unwrap().wait().await.unwrap();
        assert!(process.group.is_some());
        drop(process);
        assert!(signals.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn live_owned_leader_cleanup_is_bounded_and_reaped() {
        let mut process = child("sleep 60 & wait");
        let signals = intercept(&mut process, true);
        let pid = process.id().unwrap();
        tokio::time::timeout(REAP_TIMEOUT, process.terminate_and_reap())
            .await
            .unwrap();
        assert_eq!(*signals.lock().unwrap(), vec![pid as i32]);
        assert!(process.id().is_none());
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[tokio::test]
    async fn externally_reaped_real_child_refuses_even_with_cached_tokio_id() {
        let mut process = child("exit 0");
        process.wait_exited().await.unwrap();
        let pid = process.id().unwrap();
        let signals = intercept(&mut process, false);
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(pid as i32, &mut status, 0) },
            pid as i32
        );
        assert_eq!(
            process.id(),
            Some(pid),
            "Tokio has not observed external reap"
        );
        let error = process.observe_exit().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
        drop(process);
        assert!(
            signals.lock().unwrap().is_empty(),
            "unknown ownership must refuse"
        );
    }

    #[tokio::test]
    async fn nonreaping_exit_reserves_owned_group_until_once_only_cleanup() {
        let mut process = child("exit 7");
        let pid = process.id().unwrap();
        let signals = intercept(&mut process, true);
        process.wait_exited().await.unwrap();
        assert!(process.try_exited().unwrap());
        assert_eq!(process.id(), Some(pid));
        process.terminate_and_reap().await;
        process.terminate_and_reap().await;
        drop(process);
        assert_eq!(*signals.lock().unwrap(), vec![pid as i32]);
    }

    #[tokio::test]
    async fn held_pipe_timeout_retains_unreaped_leader_until_owned_cleanup() {
        let mut process = child("exit 0");
        process.wait_exited().await.unwrap();
        let pid = process.id().unwrap();
        let signals = intercept(&mut process, true);
        let (reader, _held_writer) = tokio::io::duplex(8);
        let result = tokio::time::timeout(
            Duration::from_millis(30),
            process.wait_output(Some(reader), None::<tokio::io::Empty>),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(process.id(), Some(pid), "EOF wait must not reap the leader");
        assert!(process.try_exited().unwrap());
        process.terminate_and_reap().await;
        assert_eq!(*signals.lock().unwrap(), vec![pid as i32]);
    }

    struct BrokenPipe;
    impl AsyncRead for BrokenPipe {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Err(io::Error::other("injected output failure")))
        }
    }

    #[tokio::test]
    async fn output_io_failure_retains_ownership_and_cleans_once() {
        let mut process = child("exit 0");
        process.wait_exited().await.unwrap();
        let pid = process.id().unwrap();
        let signals = intercept(&mut process, true);
        let error = process
            .wait_output(Some(BrokenPipe), None::<tokio::io::Empty>)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("injected output failure"));
        assert_eq!(process.id(), Some(pid));
        process.terminate_and_reap().await;
        assert_eq!(*signals.lock().unwrap(), vec![pid as i32]);
    }

    #[tokio::test]
    async fn cancelled_pipe_wait_drop_signals_before_reap() {
        let mut process = child("exit 0");
        process.wait_exited().await.unwrap();
        let pid = process.id().unwrap();
        let signals = intercept(&mut process, true);
        let (reader, _held_writer) = tokio::io::duplex(8);
        let (ready, started) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            ready.send(()).unwrap();
            process
                .wait_output(Some(reader), None::<tokio::io::Empty>)
                .await
        });
        started.await.unwrap();
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(*signals.lock().unwrap(), vec![pid as i32]);
        tokio::time::timeout(REAP_TIMEOUT, async {
            while unsafe { libc::kill(pid as i32, 0) } == 0 {
                tokio::time::sleep(EXIT_POLL).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn clean_output_reaps_and_disarms_without_group_effect() {
        let mut process = child("printf hello; printf err >&2; exit 9");
        let signals = intercept(&mut process, false);
        let output = process.wait_with_output().await.unwrap();
        assert_eq!(output.stdout, b"hello");
        assert_eq!(output.stderr, b"err");
        assert_eq!(output.status.code(), Some(9));
        assert!(process.id().is_none());
        drop(process);
        assert!(signals.lock().unwrap().is_empty());
    }
}
