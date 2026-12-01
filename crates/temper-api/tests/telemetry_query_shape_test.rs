#![cfg(feature = "test-db")]
//! A list call's root span says which call it was — the query parameter keys and the bounded
//! values — and never what the caller searched for.
//!
//! The span is read as the exporter received it, through the real router. Its own test binary,
//! because the provider and the subscriber are process-global (see `telemetry_link_test`).

mod common;

use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};
use sqlx::PgPool;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

fn attribute(span: &SpanData, key: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| kv.value.as_str().into_owned())
}

/// Every string a span carries anywhere a reader of the trace could see it: its name, its
/// attributes (keys and values), and its events' names and attributes.
fn every_string(span: &SpanData) -> Vec<String> {
    let mut out = vec![span.name.to_string()];
    for kv in &span.attributes {
        out.push(kv.key.as_str().to_string());
        out.push(kv.value.as_str().into_owned());
    }
    for event in span.events.iter() {
        out.push(event.name.to_string());
        for kv in &event.attributes {
            out.push(kv.key.as_str().to_string());
            out.push(kv.value.as_str().into_owned());
        }
    }
    out
}

fn list_span<'s>(spans: &'s [SpanData], keys: &str) -> &'s SpanData {
    spans
        .iter()
        .find(|s| {
            attribute(s, "http.route").as_deref() == Some("/api/resources")
                && attribute(s, "method").as_deref() == Some("GET")
                && attribute(s, "query.keys").as_deref() == Some(keys)
        })
        .unwrap_or_else(|| panic!("no GET /api/resources span with query.keys={keys}: {spans:#?}"))
}

// FAILS IF: the list span does not name the parameters sent and their bounded values, does not
// count the rows it answered with or the bytes of the body, or if any free-text value the caller
// sent — a tag, a search term, a context ref, an id, an unknown key — reaches any exported span.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_list_span_names_its_call_and_carries_no_free_text(pool: PgPool) {
    let exporter = InMemorySpanExporter::default();
    assert!(
        temper_telemetry::export::install_test_provider(exporter.clone()),
        "a provider was already installed — this test owns the process"
    );
    let layer = temper_telemetry::export::test_export_layer()
        .expect("the layer must exist once a provider is installed");
    tracing_subscriber::registry().with(layer).init();

    let app = common::setup_test_app(pool.clone()).await;
    let email = format!("query-shape-{}@example.com", uuid::Uuid::new_v4());
    let (profile, ctx) = common::fixtures::create_test_profile_with_context(&pool, &email).await;
    let event = common::seed_genesis_event(&pool, profile, ctx).await;
    let resource =
        common::seed_resource(&pool, ctx, profile, event, "Shape Probe", "research").await;
    let token = common::generate_test_jwt(&format!("test|{profile}"), &email);
    let other_id = uuid::Uuid::now_v7();

    // The bounded call: limit, offset, sections and two ids, one of them visible.
    let response = app
        .client
        .get(app.url(&format!(
            "/api/resources?limit=5&offset=0&sections=open-meta&ids={resource},{other_id}"
        )))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("request sent");
    assert_eq!(response.status().as_u16(), 200);
    let body = response.bytes().await.expect("body");

    // The free-text call: every value here is something only the caller should know.
    const TAG: &str = "zanzibar-tag-qqx";
    const TERM: &str = "quokka-search-qqx";
    const CONTEXT: &str = "@nobody-qqx/hidden-qqx";
    const UNKNOWN_KEY: &str = "secretkeyqqx";
    let response = app
        .client
        .get(app.url("/api/resources"))
        .query(&[
            ("tags", TAG),
            ("q", TERM),
            ("context_ref", CONTEXT),
            ("doc_type_name", "task"),
            ("stage", "backlog"),
            (UNKNOWN_KEY, "valueqqx"),
        ])
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("request sent");
    let _ = response.bytes().await;

    let spans = exporter.get_finished_spans().expect("exporter readable");

    let bounded = list_span(&spans, "ids,limit,offset,sections");
    assert_eq!(attribute(bounded, "query.limit").as_deref(), Some("5"));
    assert_eq!(attribute(bounded, "query.offset").as_deref(), Some("0"));
    assert_eq!(
        attribute(bounded, "query.sections").as_deref(),
        Some("open-meta")
    );
    assert_eq!(attribute(bounded, "query.ids_count").as_deref(), Some("2"));
    assert_eq!(attribute(bounded, "rows_returned").as_deref(), Some("1"));
    assert_eq!(
        attribute(bounded, "http.response.body.size").as_deref(),
        Some(body.len().to_string().as_str()),
        "the body size is the bytes the client received: {bounded:#?}"
    );
    assert_eq!(attribute(bounded, "query.unknown_keys"), None);

    let free = list_span(&spans, "context_ref,doc_type_name,q,stage,tags");
    assert_eq!(attribute(free, "query.unknown_keys").as_deref(), Some("1"));

    let forbidden = [
        TAG.to_string(),
        TERM.to_string(),
        "nobody-qqx".to_string(),
        "hidden-qqx".to_string(),
        UNKNOWN_KEY.to_string(),
        "valueqqx".to_string(),
        resource.to_string(),
        other_id.to_string(),
    ];
    for span in &spans {
        for value in every_string(span) {
            for needle in &forbidden {
                assert!(
                    !value.contains(needle.as_str()),
                    "`{needle}` reached a span ({}): {span:#?}",
                    span.name
                );
            }
        }
    }
}
