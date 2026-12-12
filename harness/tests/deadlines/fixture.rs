use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) struct Reply {
    pub(super) wire: String,
    pub(super) delay: Duration,
    pub(super) hold: bool,
}

impl Reply {
    pub(super) fn json(body: &str) -> Self {
        Self {
            wire: format!(
                // The fake server serves exactly one request per socket.
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
            delay: Duration::ZERO,
            hold: false,
        }
    }

    pub(super) fn held_headers() -> Self {
        Self {
            wire: String::new(),
            hold: true,
            ..Self::json("")
        }
    }

    pub(super) fn stalled_body() -> Self {
        Self {
            wire: "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n[".into(),
            hold: true,
            ..Self::json("")
        }
    }
}
pub(super) struct Server {
    pub(super) base: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) async fn fake_server(reply: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let reply = Arc::new(reply);
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (mut socket, _) = accepted.unwrap();
                    let reply = reply.clone();
                    connections.spawn(async move {
                        let mut request = Vec::new();
                        while !request.ends_with(b"\r\n\r\n") {
                            let byte = socket.read_u8().await.unwrap();
                            request.push(byte);
                        }
                        let request = String::from_utf8(request).unwrap();
                        let length = request.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        }).unwrap_or(0);
                        let mut body = vec![0; length];
                        socket.read_exact(&mut body).await.unwrap();
                        let path = request.split_whitespace().nth(1).unwrap();
                        let response = reply(path);
                        tokio::time::sleep(response.delay).await;
                        let _ = socket.write_all(response.wire.as_bytes()).await;
                        if response.hold {
                            std::future::pending::<()>().await;
                        }
                    });
                }
                completed = connections.join_next(), if !connections.is_empty() => {
                    completed.unwrap().unwrap();
                }
            }
        }
    });
    Server { base, task }
}
