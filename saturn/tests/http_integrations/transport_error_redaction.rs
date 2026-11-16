use saturn::credentials::AuthKind;
use saturn::tools::http_integration::send_guarded_request;
use saturn::tools::ssrf_guard::HostGrants;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn credential_url(listener: &TcpListener) -> String {
    // Loopback fixtures; this binary already runs with the SSRF test bypass.
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    format!(
        "http://user:password-sentinel@{}/path-sentinel?token=query-sentinel",
        listener.local_addr().unwrap()
    )
}

async fn request(url: &str, timeout: Duration) -> Result<(u16, String), String> {
    send_guarded_request(
        url,
        "GET",
        AuthKind::None,
        None,
        &[],
        None,
        false,
        timeout,
        &HostGrants::none(),
    )
    .await
}

fn assert_redacted(error: &str) {
    assert!(error.starts_with("HTTP request failed:"), "{error}");
    for secret in [
        "password-sentinel",
        "path-sentinel",
        "query-sentinel",
        "http://",
    ] {
        assert!(!error.contains(secret), "{error}");
    }
}

#[tokio::test]
async fn shared_transport_connection_errors_omit_credential_urls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = credential_url(&listener);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0; 4096];
        assert!(stream.read(&mut buf).await.unwrap() > 0);
    });
    let error = request(&url, Duration::from_secs(5)).await.unwrap_err();
    server.await.unwrap();
    assert_redacted(&error);
}

#[tokio::test]
async fn shared_transport_timeout_errors_omit_credential_urls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = credential_url(&listener);
    let (release, hold) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        tokio::select! {
            _ = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0; 4096];
                let _ = stream.read(&mut buf).await;
                std::future::pending::<()>().await;
                drop(stream);
            } => {},
            _ = hold => {},
        }
    });
    let error = request(&url, Duration::from_millis(100)).await.unwrap_err();
    let _ = release.send(());
    server.await.unwrap();
    assert_redacted(&error);
}

#[tokio::test]
async fn shared_transport_preserves_status_and_response_body() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = credential_url(&listener);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0; 4096];
        assert!(stream.read(&mut buf).await.unwrap() > 0);
        stream
            .write_all(b"HTTP/1.1 418 I'm a teapot\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
            .await
            .unwrap();
    });
    let response = request(&url, Duration::from_secs(5)).await.unwrap();
    server.await.unwrap();
    assert_eq!(response, (418, "{\"ok\":true}".into()));
}
