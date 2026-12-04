//! The query-shape counts reach the exporter as integers.
//!
//! `query.unknown_keys` and `query.ids_count` are counts, recorded from `u64`s. `tracing-opentelemetry`
//! has no `record_u64`, so a `u64` is exported as a string, which a trace backend cannot compare or
//! sum. This asserts the exported attribute's value type, through the real provider and the real
//! `root_span!` field set. `query.limit` is an `i64` and always exported as one; it is asserted
//! beside them as the control.
//!
//! One test, in its own file: it installs the process-global test provider, which installs once.

use axum::http::Request;
use opentelemetry::Value;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

#[test]
fn query_shape_counts_export_as_integers() {
    let exporter = InMemorySpanExporter::default();
    assert!(
        temper_telemetry::export::install_test_provider(exporter.clone()),
        "a provider was already installed — this test owns the process"
    );
    let layer = temper_telemetry::export::test_export_layer().expect("provider installed");
    let _guard = tracing_subscriber::registry().with(layer).set_default();

    let request = Request::builder()
        .uri("/api/resources?limit=5&ids=a,b,c&not_a_documented_key=1")
        .body(())
        .expect("request builds");
    let span = temper_telemetry::root_span!("http_request", request);
    temper_api::query_shape::record(&span, request.uri().query());
    drop(span);

    temper_telemetry::force_flush_spans();

    let spans = exporter.get_finished_spans().expect("finished spans");
    let span = spans
        .iter()
        .find(|s| {
            s.attributes
                .iter()
                .any(|kv| kv.key.as_str() == "path" && kv.value.as_str() == "/api/resources")
        })
        .unwrap_or_else(|| panic!("no exported root span; exported: {spans:?}"));
    // Every field is checked before failing, so one wrong field cannot hide another.
    let wrong: Vec<String> = [
        ("query.limit", Value::I64(5)),
        ("query.unknown_keys", Value::I64(1)),
        ("query.ids_count", Value::I64(3)),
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
        "each count must export as an integer, not the string a u64 becomes: {wrong:#?}"
    );
}
