//! SSRF rejection on the REST CRUD (`POST`/`PUT .../integrations`) surface,
//! reachable by any authenticated user.

use crate::common::{create_test_agent, http_create_body, Api};
use axum::http::StatusCode;
use serde_json::json;

#[tokio::test]
async fn rest_post_rejects_metadata_loopback_and_rfc1918_urls() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let uri = format!("/api/v1/agents/{}/integrations", agent.id);
    for (name, url, ip) in [
        (
            "leak",
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
            "169.254.169.254",
        ),
        ("loopback", "http://127.0.0.1/admin", "127.0.0.1"),
        ("internal", "http://10.0.0.5/internal-admin", "10.0.0.5"),
    ] {
        let body = api.post(&uri, http_create_body(name, url)).await;
        let msg = body.is(StatusCode::BAD_REQUEST)["error"].to_string();
        assert!(
            msg.contains("URL rejected") && msg.contains(ip),
            "{name}: expected a URL rejection citing {ip}, got: {msg}"
        );
    }
}

/// PUT runs the same gate, so a benign integration cannot later be edited to
/// point at cloud metadata (fail-fast on update is the documented contract).
#[tokio::test]
async fn rest_put_rejects_url_swap_to_metadata() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let uri = format!("/api/v1/agents/{}/integrations", agent.id);
    // example.com resolves in typical environments: a stand-in reachable host.
    let benign = http_create_body("benign", "https://example.com/v1/things");
    let created = api.post(&uri, benign).await.is(StatusCode::CREATED);
    let int_id = created["id"].as_str().unwrap();

    let patch = json!({
        "config_patch": {
            "kind": "http",
            "url": "http://169.254.169.254/latest/meta-data/"
        }
    });
    let reply = api.put(&format!("{uri}/{int_id}"), patch).await;
    let msg = reply.is(StatusCode::BAD_REQUEST)["error"].to_string();
    assert!(
        msg.contains("URL rejected") && msg.contains("169.254.169.254"),
        "expected URL-rejection error citing the metadata IP, got: {msg}"
    );
}
