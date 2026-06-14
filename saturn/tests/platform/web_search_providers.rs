//! Tests for the web_search backends (Tavily, Exa). Each backend is exercised
//! against a wiremock server so we assert both the outgoing request shape (auth
//! header, body) and the response translation into the shared SearchResponse.

use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use saturn::config::{ExaConfig, TavilyConfig};
use saturn::tools::web_search::exa::search as exa_search;
use saturn::tools::web_search::tavily::search as tavily_search;
use saturn::tools::web_search::types::SearchRequest;

#[tokio::test]
async fn tavily_sends_bearer_token_and_translates_response() {
    let mock = MockServer::start().await;

    let response_body = serde_json::json!({
        "query": "rust async",
        "results": [
            {
                "title": "Tokio",
                "url": "https://tokio.rs",
                "content": "async runtime",
                "score": 0.91
            }
        ],
        "answer": "Use tokio."
    });

    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("authorization", "Bearer test-key"))
        .and(body_partial_json(serde_json::json!({
            "query": "rust async",
            "max_results": 5,
            "search_depth": "basic",
            "include_answer": true
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
        .mount(&mock)
        .await;

    let req = SearchRequest {
        query: "rust async".into(),
        max_results: 5,
    };
    let resp = tavily_search(
        "test-key",
        &mock.uri(),
        &req,
        &TavilyConfig::default(),
        5000,
    )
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
async fn tavily_error_status_is_surfaced() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
        .mount(&mock)
        .await;

    let req = SearchRequest {
        query: "x".into(),
        max_results: 5,
    };
    let err = tavily_search("bad-key", &mock.uri(), &req, &TavilyConfig::default(), 5000)
        .await
        .unwrap_err();
    assert!(err.contains("Tavily API error"));
    assert!(err.contains("401"));
}

#[tokio::test]
async fn exa_sends_api_key_header_and_translates_response() {
    let mock = MockServer::start().await;

    let response_body = serde_json::json!({
        "results": [
            {
                "title": "Tokio",
                "url": "https://tokio.rs",
                "text": "async runtime",
                "score": 0.88
            },
            {
                "title": null,
                "url": "https://example.com/no-title",
                "text": null,
                "score": null
            }
        ]
    });

    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("x-api-key", "exa-key"))
        .and(body_partial_json(serde_json::json!({
            "query": "rust async",
            "numResults": 5,
            "type": "auto",
            "contents": { "text": true }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
        .mount(&mock)
        .await;

    let req = SearchRequest {
        query: "rust async".into(),
        max_results: 5,
    };
    let resp = exa_search("exa-key", &mock.uri(), &req, &ExaConfig::default(), 5000)
        .await
        .expect("exa search");

    // Exa doesn't echo the query in its response; we carry it through from the
    // request.
    assert_eq!(resp.query, "rust async");
    assert_eq!(resp.results.len(), 2);

    // First result: all fields populated.
    assert_eq!(resp.results[0].title, "Tokio");
    assert_eq!(resp.results[0].url, "https://tokio.rs");
    assert_eq!(resp.results[0].content, "async runtime");
    assert_eq!(resp.results[0].score, Some(0.88));

    // Second result: null title and text coerce to empty strings, null score drops.
    assert_eq!(resp.results[1].title, "");
    assert_eq!(resp.results[1].url, "https://example.com/no-title");
    assert_eq!(resp.results[1].content, "");
    assert_eq!(resp.results[1].score, None);

    // Exa doesn't hit its /answer endpoint in this backend — answer is always None.
    assert!(resp.answer.is_none());
}

#[tokio::test]
async fn tavily_honors_tuning_overrides() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(serde_json::json!({
            "search_depth": "advanced",
            "include_answer": false
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": "x",
            "results": [],
            "answer": null
        })))
        .mount(&mock)
        .await;

    let req = SearchRequest {
        query: "x".into(),
        max_results: 5,
    };
    let cfg = TavilyConfig {
        search_depth: "advanced".into(),
        include_answer: false,
    };
    tavily_search("k", &mock.uri(), &req, &cfg, 5000)
        .await
        .expect("tavily search");
}

#[tokio::test]
async fn exa_honors_tuning_overrides() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(serde_json::json!({
            "type": "neural",
            "contents": { "text": false }
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "results": [] })),
        )
        .mount(&mock)
        .await;

    let req = SearchRequest {
        query: "x".into(),
        max_results: 5,
    };
    let cfg = ExaConfig {
        search_type: "neural".into(),
        include_text: false,
    };
    exa_search("k", &mock.uri(), &req, &cfg, 5000)
        .await
        .expect("exa search");
}

#[tokio::test]
async fn exa_error_status_is_surfaced() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
        .mount(&mock)
        .await;

    let req = SearchRequest {
        query: "x".into(),
        max_results: 5,
    };
    let err = exa_search("bad-key", &mock.uri(), &req, &ExaConfig::default(), 5000)
        .await
        .unwrap_err();
    assert!(err.contains("Exa API error"));
    assert!(err.contains("403"));
}
