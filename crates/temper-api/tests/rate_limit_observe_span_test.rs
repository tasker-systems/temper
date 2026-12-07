#![cfg(feature = "test-db")]
//! Observe mode's trace: a call past its budget is admitted, and the request's span carries one
//! `rate_limit.would_refuse` event naming the door, the budget and the principal. Read as the
//! exporter received it, through the real router. Its own test binary, because the provider and
//! the subscriber are process-global (see `telemetry_link_test`).

mod common;

use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};
use sqlx::PgPool;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use uuid::Uuid;

use temper_services::rate_limit::{Budget, RateLimitConfig, RateLimitMode};

fn events_named<'s>(spans: &'s [SpanData], name: &str) -> Vec<&'s opentelemetry::trace::Event> {
    spans
        .iter()
        .flat_map(|span| span.events.iter())
        .filter(|event| event.name == name)
        .collect()
}

fn attribute(event: &opentelemetry::trace::Event, key: &str) -> Option<String> {
    event
        .attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| kv.value.as_str().into_owned())
}

// FAILS IF: observe refuses a call past the budget, or the calls past it leave no exported event,
// or the event stops naming the door, its numbers and the principal, or an admitted call inside
// the budget is reported as one that would be refused. And FAILS IF a counter statement that errors
// in observe fails the request, or leaves no `rate_limit.counter_error` event naming the door and
// the error.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn observe_admits_and_traces_each_call_it_would_refuse(pool: PgPool) {
    let exporter = InMemorySpanExporter::default();
    assert!(
        temper_telemetry::export::install_test_provider(exporter.clone()),
        "a provider was already installed — this test owns the process"
    );
    let layer = temper_telemetry::export::test_export_layer()
        .expect("the layer must exist once a provider is installed");
    tracing_subscriber::registry().with(layer).init();

    let app = common::setup_test_app_with_state(pool.clone(), |state| {
        let mut config = (*state.config).clone();
        let mut limits = RateLimitConfig::with_mode(RateLimitMode::Observe);
        limits.list = Some(Budget {
            max: 2,
            window_secs: 3600,
            burst: 2,
        });
        // A burst past Postgres's interval range: the counter statement errors on every call.
        // Boot refuses such a burst; it is built directly here to make the counter fail.
        limits.graph = Some(Budget {
            max: 1,
            window_secs: 3600,
            burst: 10_000_000_000,
        });
        config.rate_limit = Some(limits);
        state.config = std::sync::Arc::new(config);
    })
    .await;
    let email = format!("observe-{}@example.com", Uuid::new_v4());
    let (profile, _ctx) = common::fixtures::create_test_profile_with_context(&pool, &email).await;
    let token = common::generate_test_jwt(&format!("test|{profile}"), &email);

    for call in 0..5 {
        let resp = app
            .client
            .get(app.url("/api/resources"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("request sent");
        assert_eq!(
            resp.status().as_u16(),
            200,
            "call {call}: observe refuses nothing"
        );
        let _ = resp.bytes().await;
    }

    let resp = app
        .client
        .get(app.url("/api/graph/home"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("request sent");
    assert!(
        resp.status().is_success(),
        "observe admits a call its counter could not count: {}",
        resp.status()
    );
    let _ = resp.bytes().await;

    temper_telemetry::export::force_flush_spans();
    let spans = exporter.get_finished_spans().expect("exporter readable");
    let would = events_named(&spans, "rate_limit.would_refuse");
    assert_eq!(
        would.len(),
        3,
        "the three calls past a burst of two, and only those"
    );
    for event in would {
        assert_eq!(attribute(event, "door").as_deref(), Some("list"));
        assert_eq!(attribute(event, "max").as_deref(), Some("2"));
        assert_eq!(attribute(event, "window_secs").as_deref(), Some("3600"));
        assert_eq!(attribute(event, "burst").as_deref(), Some("2"));
        assert_eq!(attribute(event, "mode").as_deref(), Some("observe"));
        assert_eq!(
            attribute(event, "profile_id").as_deref(),
            Some(profile.to_string().as_str())
        );
    }
    assert!(
        events_named(&spans, "rate_limit.refused").is_empty(),
        "observe never records a refusal"
    );
    let failed = events_named(&spans, "rate_limit.counter_error");
    assert_eq!(failed.len(), 1, "the one call whose counter failed");
    assert_eq!(attribute(failed[0], "door").as_deref(), Some("graph"));
    assert_eq!(attribute(failed[0], "mode").as_deref(), Some("observe"));
    let error = attribute(failed[0], "error").expect("the event names the error");
    assert!(
        error.contains("out of range"),
        "the database's own error: {error}"
    );
}
