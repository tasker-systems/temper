#![cfg(feature = "test-db")]
//! **A `find-about-within` stage with no bound is refused through `POST /api/query`, naming both
//! repairs; the same stage with a bound runs.**
//!
//! Without its set the act would run as `find-about-anywhere`'s unscoped draw and answer `200`,
//! `answered`, `complete` for a question the caller scoped and the plan did not. Asserted at the
//! HTTP door because the reason is what a caller matches on; MCP `run_query` relays to this route.
//!
//! Both plans carry a unit-norm query vector, so neither needs the server's embedder and the only
//! difference between them is the bound.

mod common;

use reqwest::StatusCode;
use serde_json::{json, Value};
use sqlx::PgPool;

/// One returned `find-about-within` stage, with `inputs` as given.
fn plan(inputs: Value) -> Value {
    let component = 1.0_f32 / (768.0_f32).sqrt();
    json!({
        "stages": [
            { "name": "about", "act": "find-about-within",
              "intention": { "query": "kestrel migration routes",
                             "embedding": vec![component; 768] },
              "inputs": inputs,
              "terms": { "limit": 5 } }
        ],
        "outcome": { "returns": [ { "stage": "about", "with": [] } ] }
    })
}

#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn an_unbounded_find_about_within_is_refused_and_a_bound_one_runs(pool: PgPool) {
    let app = common::setup_test_app(pool).await;
    let email = format!("unbounded-within-{}@example.com", uuid::Uuid::new_v4());
    let (profile, ctx) =
        common::fixtures::create_test_profile_with_context(&app.pool, &email).await;
    let token = common::generate_test_jwt(&format!("test|{profile}"), &email);
    let event = common::seed_genesis_event(&app.pool, profile, ctx).await;
    common::seed_resource(&app.pool, ctx, profile, event, "A resource", "concept").await;

    let post = |body: Value| {
        let app = &app;
        let token = token.clone();
        async move {
            let resp = app
                .client
                .post(app.url("/api/query"))
                .header("Authorization", format!("Bearer {token}"))
                .json(&body)
                .send()
                .await
                .expect("POST /api/query");
            let status = resp.status();
            (status, resp.json::<Value>().await.expect("a JSON body"))
        }
    };

    // Control: bounded to the caller's context, the stage runs.
    let (status, body) = post(plan(json!([
        { "from": "caller", "as": "bound", "ids": { "kind": "context", "ids": [ctx] } }
    ])))
    .await;
    assert_eq!(status, StatusCode::OK, "a bound stage must run: {body}");

    let (status, body) = post(plan(json!([]))).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unbounded find-about-within must be refused, never answered: {body}"
    );
    assert_eq!(body["error"]["code"], temper_core::error::PLAN_REFUSED_CODE);
    let refusals = body["error"]["details"]["refusals"]
        .as_array()
        .expect("the refusals ride the details");
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    assert_eq!(refusals[0]["reason"], "missing_bound");
    assert_eq!(refusals[0]["stage"], "about");
    let detail = refusals[0]["detail"].as_str().expect("a detail");
    assert!(
        detail.contains("`find-about-anywhere`") && detail.contains("bound"),
        "the detail names both repairs: {detail}"
    );
}
