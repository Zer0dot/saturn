use super::*;
use crate::tools::child_process::OwnedProcess;
use tokio::io::AsyncRead;

async fn capture<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    session: Arc<Session>,
    file: Arc<AsyncMutex<tokio::fs::File>>,
    stderr: bool,
) -> std::io::Result<()> {
    let Some(mut pipe) = pipe else {
        return Ok(());
    };
    let mut stream_file = tokio::fs::File::create(session.artifact.path().join(if stderr {
        "stderr"
    } else {
        "stdout"
    }))
    .await?;
    let mut buffer = [0; 8192];
    loop {
        let count = pipe.read(&mut buffer).await?;
        if count == 0 {
            // Tokio File::write_all can leave its blocking write in flight.
            // Publish completion only after each original stream is durable to reads.
            return stream_file.flush().await;
        }
        if session
            .bytes
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                n.checked_add(count as u64).filter(|n| *n <= OUTPUT_LIMIT)
            })
            .is_err()
        {
            return Err(std::io::Error::other(
                "shell output exceeded 64 MiB; process stopped",
            ));
        }
        stream_file.write_all(&buffer[..count]).await?;
        file.lock().await.write_all(&buffer[..count]).await?;
        let mut out = session.output.lock().unwrap();
        let preview = if stderr {
            &mut out.stderr
        } else {
            &mut out.stdout
        };
        let keep = count.min((PREVIEW + 1).saturating_sub(preview.len()));
        preview.extend_from_slice(&buffer[..keep]);
    }
}
pub(super) async fn run(
    mut child: OwnedProcess,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    file: tokio::fs::File,
    session: Arc<Session>,
    timeout: Duration,
) {
    let file = Arc::new(AsyncMutex::new(file));
    let mut readers = tokio::spawn({
        let session = session.clone();
        let file = file.clone();
        async move {
            tokio::try_join!(
                capture(stdout, session.clone(), file.clone(), false),
                capture(stderr, session, file, true)
            )
            .map(|_| ())
        }
    });
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut exited = false;
    let mut drained = false;
    let mut error = None;
    let mut state = "unknown";
    loop {
        if session.kill.load(Ordering::SeqCst) {
            state = "cancelled";
            error = Some("shell process killed".into());
            break;
        }
        if exited && session.managed.load(Ordering::SeqCst) {
            child.terminate();
        }
        if exited && drained {
            state = "exited";
            break;
        }
        tokio::select! {
            result=child.wait_exited(), if !exited => { match result { Ok(())=>exited=true,Err(e)=>{error=Some(e.to_string());break;} } }
            result=&mut readers, if !drained => { drained=true; match result { Ok(Ok(()))=>{},other=>{error=Some(format!("shell capture failed: {other:?}"));break;} } }
            _=session.changed.notified()=>{}
            _=&mut deadline=>{state="timed_out";error=Some(format!("Command timed out after {}ms",timeout.as_millis()));break;}
        }
    }
    let code = if error.is_some() {
        child.terminate_and_reap().await;
        -1
    } else {
        child
            .finish_capture(session.managed.load(Ordering::SeqCst))
            .await
            .map(|s| s.code().unwrap_or(-1))
            .unwrap_or(-1)
    };
    if !drained {
        readers.abort();
        let _ = readers.await;
    }
    if let Err(flush_error) = file.lock().await.flush().await {
        error = Some(format!("shell combined output flush failed: {flush_error}"));
    }
    *session.stdin.lock().await = None;
    {
        let mut out = session.output.lock().unwrap();
        out.state = Some(state);
        out.exit_code = Some(code);
        out.error = error;
    }
    session.done.store(true, Ordering::SeqCst);
    session.finished.notify_waiters();
    session.push().await;
}

/// Dropping the *tool future* promotes, never kills, its runtime-owned process.
pub(crate) struct Foreground(pub Arc<Session>, pub bool);
impl Drop for Foreground {
    fn drop(&mut self) {
        if self.1 {
            self.0.promote();
        }
    }
}
