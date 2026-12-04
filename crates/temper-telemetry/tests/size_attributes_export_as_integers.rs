//! The root span's sizes reach the exporter as integers, so a trace backend can sum them.
//!
//! `rows_returned` and `http.response.body.size` exist to be added up — bytes per account is the
//! reason the body size is recorded at all. Recorded as a `u64`, both were exported as strings:
//! `tracing-opentelemetry` has no `record_u64`, so the value took the `Debug` path. A string still
//! matches `!= nil`, so the field looked present while `> 0` and `sum_over_time` saw nothing.
//!
//! So this asserts the exported attribute's **value type**, not that a field was recorded: it drives
//! a real request through `traced_request` and the real `root_span!` macro, flushes the real batch
//! provider, and reads the `Value` that came out.

#![cfg(feature = "test-support")]

use axum::body::Body;
use axum::http::Request;
use axum::routing::get;
use axum::{Extension, Router};
use opentelemetry::Value;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use temper_telemetry::ResponseRows;
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

const BODY: &str = "three rows";

async fn list() -> (Extension<ResponseRows>, &'static str) {
    (Extension(ResponseRows(3)), BODY)
}

#[test]
fn rows_returned_and_body_size_export_as_integers() {
    let exporter = InMemorySpanExporter::default();
    assert!(
        temper_telemetry::export::install_test_provider(exporter.clone()),
        "the test provider must install once per process (one test per binary)"
    );
    let layer = temper_telemetry::export::test_export_layer().expect("provider installed");
    let _guard = tracing_subscriber::registry().with(layer).set_default();

    let app = Router::new()
        .route("/list", get(list))
        .layer(axum::middleware::from_fn(|request, next| {
            temper_telemetry::traced_request(request, next, |request: &Request<Body>| {
                temper_telemetry::root_span!("http_request", request)
            })
        }));

    // Current-thread, so the request runs on the thread the subscriber is set on.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(app.oneshot(Request::builder().uri("/list").body(Body::empty()).unwrap()))
        .expect("request completes");

    temper_telemetry::force_flush_spans();

    let spans = exporter.get_finished_spans().expect("finished spans");
    let span = spans
        .iter()
        .find(|s| s.name.as_ref() == "GET /list")
        .unwrap_or_else(|| panic!("no exported root span; exported: {spans:?}"));
    // Every field is checked before failing, so one wrong field cannot hide another.
    let wrong: Vec<String> = [
        ("rows_returned", Value::I64(3)),
        ("http.response.body.size", Value::I64(BODY.len() as i64)),
    ]
    .into_iter()
    .filter_map(|(key, expected)| {
        let got = span
            .attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .map(|kv| kv.value.clone());
        (got.as_ref() != Some(&expected))
            .then(|| format!("`{key}`: expected {expected:?}, got {got:?}"))
    })
    .collect();
    assert!(
        wrong.is_empty(),
        "each size must export as an integer, not the string a u64 becomes: {wrong:#?}"
    );
}
