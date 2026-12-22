//! The web_search backends (Tavily, Exa) against a wiremock server: the
//! outgoing request shape (auth header, body) and the response translation
//! into the shared SearchResponse. A request the matchers reject gets 404.

use saturn::config::{ExaConfig, TavilyConfig};
use saturn::tools::web_search::exa::search as exa_search;
use saturn::tools::web_search::tavily::search as tavily_search;
use saturn::tools::web_search::types::SearchRequest;
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockBuilder, MockServer, ResponseTemplate};

fn req(query: &str) -> SearchRequest {
    SearchRequest {
        query: query.into(),
        max_results: 5,
    }
}

/// A server answering POSTs that match `given` with `reply`.
async fn server(given: MockBuilder, reply: ResponseTemplate) -> MockServer {
    let mock = MockServer::start().await;
    given.respond_with(reply).mount(&mock).await;
    mock
}

fn posted(body: Value) -> MockBuilder {
    Mock::given(method("POST")).and(body_partial_json(body))
}

fn json_reply(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

#[tokio::test]
async fn tavily_sends_bearer_token_and_translates_response() {
    let body = json!({"query": "rust async", "max_results": 5, "search_depth": "basic",
        "include_answer": true});
    let given = posted(body)
        .and(path("/"))
        .and(header("authorization", "Bearer test-key"));
    let reply = json_reply(
        json!({"query": "rust async", "answer": "Use tokio.", "results": [
            {"title": "Tokio", "url": "https://tokio.rs", "content": "async runtime", "score": 0.91}
        ]}),
    );
    let mock = server(given, reply).await;

    let cfg = TavilyConfig::default();
    let resp = tavily_search("test-key", &mock.uri(), &req("rust async"), &cfg, 5000)
        .await
        .expect("tavily search");

    assert_eq!(resp.query, "rust async");
    assert_eq!(resp.results.len(), 1);
    assert_eq!(resp.results[0].title, "Tokio");
    assert_eq!(resp.results[0].url, "https://tokio.rs");
    assert_eq!(resp.results[0].content, "async runtime");
    assert_eq!(resp.results[0].score, Some(0.91));
    assert_eq!(resp.answer.as_deref(), Some("Use tokio."));
}

#[tokio::test]
async fn exa_sends_api_key_header_and_translates_response() {
    let body = json!({"query": "rust async", "numResults": 5, "type": "auto",
        "contents": {"text": true}});
    let given = posted(body)
        .and(path("/"))
        .and(header("x-api-key", "exa-key"));
    let reply = json_reply(json!({"results": [
        {"title": "Tokio", "url": "https://tokio.rs", "text": "async runtime", "score": 0.88},
        {"title": null, "url": "https://example.com/no-title", "text": null, "score": null}
    ]}));
    let mock = server(given, reply).await;

    let cfg = ExaConfig::default();
    let resp = exa_search("exa-key", &mock.uri(), &req("rust async"), &cfg, 5000)
        .await
        .expect("exa search");

    // Exa's response omits the query; we carry it through from the request.
    assert_eq!(resp.query, "rust async");
    assert_eq!(resp.results.len(), 2);

    assert_eq!(resp.results[0].title, "Tokio");
    assert_eq!(resp.results[0].url, "https://tokio.rs");
    assert_eq!(resp.results[0].content, "async runtime");
    assert_eq!(resp.results[0].score, Some(0.88));

    // Null title/text coerce to empty strings; null score drops to None.
    assert_eq!(resp.results[1].title, "");
    assert_eq!(resp.results[1].url, "https://example.com/no-title");
    assert_eq!(resp.results[1].content, "");
    assert_eq!(resp.results[1].score, None);

    // Exa backend never hits /answer; response.answer is always None.
    assert!(resp.answer.is_none());
}

#[tokio::test]
async fn tavily_honors_tuning_overrides() {
    let given = posted(json!({"search_depth": "advanced", "include_answer": false}));
    let reply = json_reply(json!({"query": "x", "results": [], "answer": null}));
    let mock = server(given, reply).await;
    let cfg = TavilyConfig {
        search_depth: "advanced".into(),
        include_answer: false,
    };
    tavily_search("k", &mock.uri(), &req("x"), &cfg, 5000)
        .await
        .expect("tavily search");
}

#[tokio::test]
async fn exa_honors_tuning_overrides() {
    let given = posted(json!({"type": "neural", "contents": {"text": false}}));
    let mock = server(given, json_reply(json!({"results": []}))).await;
    let cfg = ExaConfig {
        search_type: "neural".into(),
        include_text: false,
    };
    exa_search("k", &mock.uri(), &req("x"), &cfg, 5000)
        .await
        .expect("exa search");
}

#[tokio::test]
async fn tavily_error_status_is_surfaced() {
    let reply = ResponseTemplate::new(401).set_body_string("unauthorized");
    let mock = server(Mock::given(method("POST")), reply).await;
    let cfg = TavilyConfig::default();
    let err = tavily_search("bad-key", &mock.uri(), &req("x"), &cfg, 5000)
        .await
        .unwrap_err();
    assert!(err.contains("Tavily API error"), "{err}");
    assert!(err.contains("401"), "{err}");
}

#[tokio::test]
async fn exa_error_status_is_surfaced() {
    let reply = ResponseTemplate::new(403).set_body_string("forbidden");
    let mock = server(Mock::given(method("POST")), reply).await;
    let cfg = ExaConfig::default();
    let err = exa_search("bad-key", &mock.uri(), &req("x"), &cfg, 5000)
        .await
        .unwrap_err();
    assert!(err.contains("Exa API error"), "{err}");
    assert!(err.contains("403"), "{err}");
}
