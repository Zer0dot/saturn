//! One-line REST calls: `api.get(uri).await.ok()` asserts 200 and returns
//! the JSON body; failures name the call and print the response body.

use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::Value;
use sqlx::SqlitePool;
use tower::ServiceExt;

/// A router plus the cookie each request carries; an empty cookie is anonymous.
#[derive(Clone)]
pub struct Api {
    pub app: Router,
    pub cookie: String,
}

/// One response; `body` is parsed JSON, or `Null` for an empty or plain body.
pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
    pub text: String,
    call: String,
}

impl Api {
    pub fn new(app: &Router, cookie: &str) -> Self {
        Self {
            app: app.clone(),
            cookie: cookie.to_string(),
        }
    }

    pub fn anon(app: &Router) -> Self {
        Self::new(app, "")
    }

    /// Logs `name` in on `app`, creating the user on first use.
    pub async fn login(app: &Router, name: &str) -> Self {
        let cookie = super::make_test_cookie(app, name).await.unwrap();
        Self::new(app, &cookie)
    }

    /// A fresh [`super::test_app_authed`] app as `test_user`.
    pub async fn authed() -> (Self, SqlitePool) {
        let (app, pool, cookie) = super::test_app_authed().await;
        (Self::new(&app, &cookie), pool)
    }

    pub async fn get(&self, uri: &str) -> Reply {
        self.call(Method::GET, uri, None).await
    }

    pub async fn post(&self, uri: &str, body: Value) -> Reply {
        self.call(Method::POST, uri, Some(body)).await
    }

    pub async fn put(&self, uri: &str, body: Value) -> Reply {
        self.call(Method::PUT, uri, Some(body)).await
    }

    pub async fn patch(&self, uri: &str, body: Value) -> Reply {
        self.call(Method::PATCH, uri, Some(body)).await
    }

    pub async fn delete(&self, uri: &str) -> Reply {
        self.call(Method::DELETE, uri, None).await
    }

    pub async fn call(&self, method: Method, uri: &str, body: Option<Value>) -> Reply {
        let cookie = (!self.cookie.is_empty()).then_some(self.cookie.as_str());
        self.send(super::request(method, uri, cookie, body.as_ref()))
            .await
    }

    /// Sends a hand-built request, e.g. one with custom headers.
    pub async fn send(&self, request: Request<Body>) -> Reply {
        let call = format!("{} {}", request.method(), request.uri());
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let declared_json = headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v.to_str().unwrap_or_default().contains("json"));
        let body = match serde_json::from_slice(&bytes) {
            Ok(body) => body,
            Err(e) if declared_json && !bytes.is_empty() => {
                panic!("{call} -> {status}: JSON body does not parse ({e}): {text}")
            }
            Err(_) => Value::Null,
        };
        Reply {
            status,
            headers,
            body,
            text,
            call,
        }
    }
}

impl Reply {
    /// Asserts `status` and returns the body.
    #[track_caller]
    pub fn is(self, status: StatusCode) -> Value {
        assert_eq!(self.status, status, "{}: {}", self.call, self.text);
        self.body
    }

    #[track_caller]
    pub fn ok(self) -> Value {
        self.is(StatusCode::OK)
    }

    /// Asserts an API error: `status` with `{"code": code}`.
    #[track_caller]
    pub fn code(self, status: StatusCode, code: &str) -> Value {
        assert_eq!(self.status, status, "{}: {}", self.call, self.text);
        assert_eq!(self.body["code"], code, "{}: {}", self.call, self.text);
        self.body
    }

    /// A header's value; panics with the call and body when it is missing.
    #[track_caller]
    pub fn header(&self, name: &str) -> &str {
        match self.headers.get(name) {
            Some(value) => value.to_str().unwrap(),
            None => panic!(
                "{} -> {}: no `{name}` header: {}",
                self.call, self.status, self.text
            ),
        }
    }
}
