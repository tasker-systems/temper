//! `HttpClient::send` retry-with-backoff behavior.
//!
//! These tests use `wiremock` to serve mock responses so the retry loop can be
//! exercised deterministically without real network traffic. They verify the
//! cold-start resilience contract: safe (idempotent) requests retry transient
//! 5xx failures; writes never do; and retries are bounded.

use std::time::{Duration, Instant};

use reqwest::Method;
use temper_client::error::ClientError;
use temper_client::http::HttpClient;
use temper_workflow::operations::Surface;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn get_retries_on_5xx_then_succeeds() {
    let server = MockServer::start().await;

    // First two GETs: 500. Third: 200. up_to_n_times caps the 500 mock so the
    // 200 mock answers the third attempt.
    Mock::given(method("GET"))
        .and(path("/api/resources"))
        .respond_with(ResponseTemplate::new(500).set_body_string("Internal Server Error"))
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/resources"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::CliCloud, None)
        .expect("test server URL (loopback) validates");
    let req = client.get("/api/resources");
    let resp = client
        .send(&Method::GET, "/api/resources", req, None)
        .await
        .expect("GET should succeed after retrying the cold-start 500s");
    assert!(resp.status().is_success());
    // wiremock verifies .expect(n) on drop: exactly 3 requests were made.
}

#[tokio::test]
async fn get_exhausts_retries_and_returns_server_error() {
    let server = MockServer::start().await;

    // Persistent 500: every attempt fails. expect(3) asserts the loop is
    // bounded at MAX_ATTEMPTS and does not retry forever.
    Mock::given(method("GET"))
        .and(path("/api/resources"))
        .respond_with(ResponseTemplate::new(503).set_body_string("Service Unavailable"))
        .expect(3)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::CliCloud, None)
        .expect("test server URL (loopback) validates");
    let req = client.get("/api/resources");
    let err = client
        .send(&Method::GET, "/api/resources", req, None)
        .await
        .expect_err("persistent 5xx should propagate after exhausting retries");
    assert!(matches!(err, ClientError::Server { status: 503, .. }));
}

#[tokio::test]
async fn post_does_not_retry_on_5xx() {
    let server = MockServer::start().await;

    // A write that 500s must be sent exactly once — retrying could duplicate a
    // server-side effect.
    Mock::given(method("POST"))
        .and(path("/api/ingest"))
        .respond_with(ResponseTemplate::new(500).set_body_string("Internal Server Error"))
        .expect(1)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::CliCloud, None)
        .expect("test server URL (loopback) validates");
    let req = client.post("/api/ingest");
    let err = client
        .send(&Method::POST, "/api/ingest", req, None)
        .await
        .expect_err("POST 500 should propagate without retrying");
    assert!(matches!(err, ClientError::Server { status: 500, .. }));
}

#[tokio::test]
async fn sends_surface_header_on_every_request() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/health"))
        .and(header("X-Temper-Surface", "cli"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::CliCloud, None)
        .expect("test server URL (loopback) validates");
    let req = client.get("/api/health");
    // The `header` matcher plus `.expect(1)` asserts `X-Temper-Surface: cli` was sent;
    // the mock verifies on drop.
    let _ = client.send(&Method::GET, "/api/health", req, None).await;
}

#[tokio::test]
async fn sdk_client_sends_sdk_marker() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/health"))
        .and(header("X-Temper-Surface", "sdk"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::Sdk, None)
        .expect("test server URL (loopback) validates");
    let req = client.get("/api/health");
    let _ = client.send(&Method::GET, "/api/health", req, None).await;
}

/// The body a write cut off by the server's lock bound answers with.
fn resource_busy() -> ResponseTemplate {
    ResponseTemplate::new(503).set_body_string(
        serde_json::json!({
            "error": {
                "code": temper_core::error::RESOURCE_BUSY_CODE,
                "message": "the resource is busy; nothing was applied, retry the request"
            }
        })
        .to_string(),
    )
}

/// A `RESOURCE_BUSY` answer naming its own `Retry-After`.
fn resource_busy_after(secs: u64) -> ResponseTemplate {
    resource_busy().insert_header("Retry-After", secs.to_string().as_str())
}

/// A `429` carries the server's `Retry-After` to the caller, and is sent once: the client never
/// re-sends a rate-limit refusal itself.
///
/// FAILS IF the wait is read from the body (the server's body is the JSON error envelope, so the
/// old body parse fell back to 60 s), or if a `429` becomes retry-eligible.
#[tokio::test]
async fn a_429_reports_its_retry_after_header_and_is_not_resent() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/resources"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "3")
                .set_body_string(
                    serde_json::json!({
                        "error": {"code": "RATE_LIMITED", "message": "too many requests"}
                    })
                    .to_string(),
                ),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::CliCloud, None)
        .expect("test server URL (loopback) validates");
    let req = client.get("/api/resources");
    let err = client
        .send(&Method::GET, "/api/resources", req, None)
        .await
        .expect_err("a 429 propagates");
    assert!(
        matches!(err, ClientError::RateLimited { retry_after, .. } if retry_after == Duration::from_secs(3)),
        "{err:?}"
    );
}

/// A `RESOURCE_BUSY` re-send waits what the server said, not a constant: `Retry-After: 0` is
/// re-sent at once, so three attempts finish well inside one old 2 s wait.
///
/// FAILS IF the retry loop waits a hard-coded delay instead of the header (three attempts at the
/// old 2 s took 4 s), or the header's value does not reach the surfaced error.
#[tokio::test]
async fn resource_busy_retries_after_the_servers_retry_after_not_a_constant() {
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/api/resources/r"))
        .respond_with(resource_busy_after(0))
        .expect(3)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::CliCloud, None)
        .expect("test server URL (loopback) validates");
    let req = client.patch("/api/resources/r");
    let started = Instant::now();
    let err = client
        .send(&Method::PATCH, "/api/resources/r", req, None)
        .await
        .expect_err("a persistent RESOURCE_BUSY surfaces after the attempts run out");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "Retry-After: 0 was not honoured; three attempts took {:?}",
        started.elapsed()
    );
    assert!(
        matches!(err, ClientError::ResourceBusy { retry_after, .. } if retry_after == Duration::ZERO),
        "{err:?}"
    );
}

/// The other direction: a `Retry-After` longer than the old constant is waited out in full.
///
/// FAILS IF the re-send goes out before the server's 3 s (the old constant re-sent at 2 s).
#[tokio::test]
async fn resource_busy_waits_a_retry_after_longer_than_the_old_constant() {
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/api/resources/r"))
        .respond_with(resource_busy_after(3))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/api/resources/r"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::CliCloud, None)
        .expect("test server URL (loopback) validates");
    let req = client.patch("/api/resources/r");
    let started = Instant::now();
    client
        .send(&Method::PATCH, "/api/resources/r", req, None)
        .await
        .expect("a RESOURCE_BUSY write is retried and lands");
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "re-sent after {:?}, before the server's Retry-After of 3 s",
        started.elapsed()
    );
}

/// An unkeyed write the server answered `RESOURCE_BUSY` is sent again, because the server applied
/// nothing, and lands on the retry.
///
/// FAILS IF a `RESOURCE_BUSY` is mapped as an ordinary `Server` error (a write never retries one),
/// or if `may_retry` keeps the write budget of 1 for it.
#[tokio::test]
async fn patch_retries_resource_busy_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/api/resources/r"))
        .respond_with(resource_busy())
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/api/resources/r"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::CliCloud, None)
        .expect("test server URL (loopback) validates");
    let req = client.patch("/api/resources/r");
    let resp = client
        .send(&Method::PATCH, "/api/resources/r", req, None)
        .await
        .expect("a RESOURCE_BUSY write is retried and lands");
    assert!(resp.status().is_success());
}

/// A persistent `RESOURCE_BUSY` is retried a bounded number of times, then surfaces typed.
#[tokio::test]
async fn patch_exhausts_resource_busy_retries_and_surfaces_it() {
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/api/resources/r"))
        .respond_with(resource_busy())
        .expect(3)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::CliCloud, None)
        .expect("test server URL (loopback) validates");
    let req = client.patch("/api/resources/r");
    let err = client
        .send(&Method::PATCH, "/api/resources/r", req, None)
        .await
        .expect_err("a persistent RESOURCE_BUSY surfaces after the attempts run out");
    assert!(matches!(err, ClientError::ResourceBusy { .. }), "{err:?}");
}

/// A 503 that is NOT `RESOURCE_BUSY` is still an ordinary server error: a write sends it once.
#[tokio::test]
async fn patch_does_not_retry_a_plain_503() {
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/api/resources/r"))
        .respond_with(ResponseTemplate::new(503).set_body_string("Service Unavailable"))
        .expect(1)
        .mount(&server)
        .await;

    let client = HttpClient::new(&server.uri(), None, Surface::CliCloud, None)
        .expect("test server URL (loopback) validates");
    let req = client.patch("/api/resources/r");
    let err = client
        .send(&Method::PATCH, "/api/resources/r", req, None)
        .await
        .expect_err("a plain 503 write propagates without retrying");
    assert!(matches!(err, ClientError::Server { status: 503, .. }));
}

/// A keyed update is retried on a 5xx as a keyed create is: a repeat writes nothing. An unkeyed one
/// is sent once.
#[tokio::test]
async fn an_update_is_retried_only_under_its_key() {
    for (key, sends) in [(Some(uuid::Uuid::now_v7()), 3), (None, 1)] {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(502))
            .expect(sends)
            .mount(&server)
            .await;
        let client = temper_client::TemperClient::with_token(
            &server.uri(),
            None,
            Surface::CliCloud,
            "token".to_string(),
            std::sync::Arc::new(temper_client::auth::MemoryTokenStore::empty()),
        )
        .expect("a client");
        let request = temper_core::types::resource::ResourceUpdateRequest {
            body_append: Some("more\n".to_string()),
            idempotency_key: key,
            ..Default::default()
        };
        client
            .resources()
            .update(uuid::Uuid::now_v7(), &request)
            .await
            .expect_err("the 502 surfaces");
    }
}
