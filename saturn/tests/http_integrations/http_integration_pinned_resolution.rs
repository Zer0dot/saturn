//! Proves `pin_resolution` actually binds the connection to the addresses the
//! guard checked. Without it, reqwest re-resolves between validation and
//! connect and a rebinding host lands the request somewhere unchecked — a
//! source-grep can't tell whether the reqwest key matches, but this can.

use saturn::tools::ssrf_guard::pin_resolution;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A name that cannot resolve: if the pin is applied the request still lands
/// on the mock, and if it silently no-ops the request fails DNS instead.
#[tokio::test]
async fn pinned_client_reaches_the_pinned_address_for_an_unresolvable_host() {
    let server = MockServer::start().await;
    let port = server.address().port();
    Mock::given(method("GET"))
        .and(path("/ping"))
        .respond_with(ResponseTemplate::new(200).set_body_string("pong"))
        .mount(&server)
        .await;

    let url = format!("http://pinned.invalid:{port}/ping");
    let addrs = vec![std::net::IpAddr::from([127, 0, 0, 1])];
    let client = pin_resolution(reqwest::Client::builder(), &url, &addrs)
        .build()
        .unwrap();

    let resp = client.get(&url).send().await.expect(
        "pin must route the unresolvable host to the checked address; \
         a DNS error here means pin_resolution silently no-opped",
    );
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.text().await.unwrap(), "pong");
}

/// The same URL without the pin must fail — otherwise the test above proves
/// nothing (the host could have been resolvable all along).
#[tokio::test]
async fn unpinned_client_cannot_reach_the_same_host() {
    let server = MockServer::start().await;
    let port = server.address().port();
    let url = format!("http://pinned.invalid:{port}/ping");

    let client = reqwest::Client::builder().build().unwrap();
    assert!(
        client.get(&url).send().await.is_err(),
        "control: the host must be unresolvable without the pin"
    );
}
