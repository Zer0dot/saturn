//! `POST /custom-providers/{id}/discover` end to end against a fake upstream:
//! the request-time SSRF check, pinned connection, recording, the empty-listing
//! refusal and the wire-protocol gate. Sets the loopback bypass for wiremock.

use axum::http::StatusCode;
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::support::allow_loopback;
use crate::common::Api;

async fn create(api: &Api, base_url: &str, protocol: &str) -> String {
    let body = json!({
        "display_name": format!("Fake {protocol}"),
        "base_url": base_url,
        "api_key": "sk-upstream",
        "wire_protocol": protocol,
    });
    let created = api.post("/api/v1/custom-providers", body).await;
    created.is(StatusCode::CREATED)["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn discover_lists_records_refuses_empty_and_gates_on_wire_protocol() {
    allow_loopback();
    let upstream = MockServer::start().await;
    let listing = json!({"data": [{"id": "m2"}, {"id": "m1"}, {"id": "m2"}]});
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", "Bearer sk-upstream"))
        .respond_with(ResponseTemplate::new(200).set_body_json(listing))
        .up_to_n_times(1)
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&upstream)
        .await;
    let (api, _pool) = Api::authed().await;
    let base = format!("{}/v1/", upstream.uri());
    let id = create(&api, &base, "openai").await;
    let discover = format!("/api/v1/custom-providers/{id}/discover");

    let body = api.post(&discover, json!({})).await.ok();
    assert_eq!(body["changed"], true);
    assert_eq!(body["discovery"]["models"], json!(["m2", "m1"]));

    let empty = api.post(&discover, json!({})).await;
    assert_eq!(
        empty.status,
        StatusCode::BAD_GATEWAY,
        "an empty listing is never a success"
    );
    let providers = api.get("/api/v1/custom-providers").await.ok();
    let mine = providers["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id.as_str())
        .unwrap()
        .clone();
    assert_eq!(mine["discovery"]["models"], json!(["m2", "m1"]));

    let native = create(&api, &base, "anthropic").await;
    let hits = upstream.received_requests().await.unwrap().len();
    let uri = format!("/api/v1/custom-providers/{native}/discover");
    let refused = api.post(&uri, json!({})).await;
    refused.code(StatusCode::BAD_REQUEST, "discovery_unsupported");
    assert_eq!(upstream.received_requests().await.unwrap().len(), hits);
}

async fn supports_images(api: &Api, genai: &str) -> bool {
    api.get("/api/v1/models").await.ok()["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["genai_name"] == genai)
        .unwrap_or_else(|| panic!("{genai} listed"))["supports_images"]
        .as_bool()
        .unwrap()
}

async fn pdf_native(pool: &sqlx::SqlitePool, genai: &str) -> bool {
    let key = saturn::credentials::CredentialKey::from_secret("modalities-test");
    let overrides = saturn::db::list_custom_model_overrides(pool, &key, false)
        .await
        .unwrap();
    let (_, entry) = overrides.iter().find(|(name, _)| name == genai).unwrap();
    let target = saturn::media_capabilities::MediaTarget {
        model: genai,
        reported: entry.input_modalities,
        user: Default::default(),
    };
    saturn::media_capabilities::supports_native(target, "application/pdf")
}

#[tokio::test]
async fn rediscovery_flips_media_routing_and_a_base_url_edit_drops_it() {
    allow_loopback();
    let upstream = MockServer::start().await;
    let listing = json!({"data": [{
        "id": "vendor/reader",
        "architecture": {"input_modalities": ["text", "image", "file"]},
    }]});
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(listing))
        .mount(&upstream)
        .await;
    let (api, pool) = Api::authed().await;
    let id = create(&api, &format!("{}/v1/", upstream.uri()), "openai").await;
    let model = json!({"model_id": "vendor/reader", "display_label": "Reader"});
    let uri = format!("/api/v1/custom-providers/{id}/models");
    api.post(&uri, model).await.is(StatusCode::CREATED);
    let genai = "openai::vendor/reader";
    assert!(!supports_images(&api, genai).await);

    let discover = format!("/api/v1/custom-providers/{id}/discover");
    api.post(&discover, json!({})).await.ok();
    assert!(supports_images(&api, genai).await);
    assert!(pdf_native(&pool, genai).await);

    let moved = json!({
        "display_name": "Moved",
        "base_url": format!("{}/v2/", upstream.uri()),
        "wire_protocol": "openai",
    });
    let uri = format!("/api/v1/custom-providers/{id}");
    api.put(&uri, moved).await.is(StatusCode::NO_CONTENT);
    assert!(!supports_images(&api, genai).await);
    assert!(!pdf_native(&pool, genai).await);
    assert!(saturn::db::get_custom_discovery(&pool, &id)
        .await
        .unwrap()
        .is_none());
}
