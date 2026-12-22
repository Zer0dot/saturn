use super::*;
use crate::tools::ssrf_guard::{validate_url_resolving_async, HostGrants};
use std::net::SocketAddr;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    client_async_tls_with_config, tungstenite::protocol::WebSocketConfig, MaybeTlsStream,
    WebSocketStream,
};

pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

// The provider checks its own hostname allowlist. Never let a library follow
// redirects or re-resolve the validated destination, or log a capability URL.
pub(super) async fn connect(url: &str) -> Result<Socket, String> {
    let endpoint = url::Url::parse(url).map_err(|_| "Invalid socket address")?;
    if endpoint.scheme() != "wss"
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.fragment().is_some()
        || endpoint.port().is_some()
    {
        return Err("Expected a secure provider socket".into());
    }
    let host = endpoint.host_str().ok_or("Missing socket host")?;
    tokio::time::timeout(Duration::from_secs(12), async {
        let ips = validate_url_resolving_async(&format!("https://{host}/"), &HostGrants::none())
            .await
            .map_err(|_| "Socket host unavailable")?;
        let addrs: Vec<_> = ips.into_iter().map(|ip| SocketAddr::new(ip, 443)).collect();
        let tcp = TcpStream::connect(&addrs[..])
            .await
            .map_err(|_| "Socket connection failed")?;
        let _ = tcp.set_nodelay(true);
        let options = WebSocketConfig::default()
            .max_message_size(Some(2 * 1024 * 1024))
            .max_frame_size(Some(2 * 1024 * 1024));
        let (ws, _) = client_async_tls_with_config(url, tcp, Some(options), None)
            .await
            .map_err(|_| "Secure WebSocket handshake failed")?;
        Ok(ws)
    })
    .await
    .map_err(|_| "Socket connection timed out")?
}

pub(super) async fn slack_open(app: &str) -> Result<Value, String> {
    if !app.starts_with("xapp-") || !app.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("Expected a Slack app token starting with xapp-".into());
    }
    let (status, bytes) = crate::tools::http_integration::bounded_response(
        "https://slack.com/api/apps.connections.open",
        "POST",
        crate::credentials::AuthKind::Bearer,
        Some(app),
        &[],
        None,
        false,
        Duration::from_secs(10),
        &HostGrants::none(),
        16384,
        true,
    )
    .await?;
    if status != 200 {
        return Err("Slack Socket Mode unavailable".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "Invalid Socket Mode response".into())
}

pub(super) async fn discord_gateway(bot: &str) -> Result<Value, String> {
    let headers = crate::tools::mcp_catalog::find_by_slug("discord")
        .and_then(|c| c.watcher?.http_poll)
        .ok_or("Missing Discord configuration")?;
    let body = chat_request(
        Chat::Discord,
        "https://discord.com/api/v10/gateway/bot",
        Some(bot),
        &headers.request.headers,
        None,
        Duration::from_secs(10),
    )
    .await?;
    serde_json::from_str(&body).map_err(|_| "Invalid Discord gateway response".into())
}

/// A connected loopback client and server socket.
#[cfg(test)]
pub(super) async fn pair() -> (Socket, Socket) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::join!(
        async {
            let stream = TcpStream::connect(address).await.unwrap();
            tokio_tungstenite::client_async(
                format!("ws://{address}/"),
                MaybeTlsStream::Plain(stream),
            )
            .await
            .unwrap()
            .0
        },
        async {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(MaybeTlsStream::Plain(stream))
                .await
                .unwrap()
        }
    )
}
