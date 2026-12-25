#![cfg(feature = "test-db")]
//! The OIDC sign-in connector doors (`/api/admin/oidc/connectors`), through HTTP.
//!
//! - a caller who is not a system admin cannot read, set or remove a connector: answered 403, with
//!   no row written and nothing recorded; the bite probe is the same request from an admin, which
//!   succeeds, so the refusal was the gate's and not the router's;
//! - an admin's set and remove each write the row and append exactly one `oidc_connector_changed`
//!   record naming the actor and the values; a repeated set records nothing;
//! - a provider tag other than the deployment's `AUTH_PROVIDER_NAME` is refused with nothing
//!   written;
//! - two connectors are never active at once: activating a second is refused while the first is.

mod common;

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

/// The test app's `AUTH_PROVIDER_NAME` (`common::setup_test_app`).
const PROVIDER: &str = "test-provider";

async fn profile_of_sub(pool: &PgPool, sub: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT profile_id FROM kb_profile_auth_links WHERE auth_provider_user_id = $1",
    )
    .bind(sub)
    .fetch_one(pool)
    .await
    .expect("provisioned profile")
}

/// Provision `sub` through its first sign-in and approve its standing; `admin` also grants
/// governance.
async fn provision(app: &common::TestApp, sub: &str, admin: bool) -> (String, Uuid) {
    let token = common::generate_test_jwt(sub, &format!("{}@x.test", sub.replace('|', "-")));
    let resp = app
        .client
        .get(app.url("/api/profile"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("provisioning request");
    assert_eq!(resp.status().as_u16(), 200, "first sign-in must provision");
    let profile = profile_of_sub(&app.pool, sub).await;
    if admin {
        common::fixtures::make_test_admin(&app.pool, profile).await;
    } else {
        common::fixtures::approve_standing(&app.pool, profile).await;
    }
    (token, profile)
}

fn connector(issuer: &str, tag: &str, active: bool) -> Value {
    json!({
        "issuer": issuer,
        "client_id": "upstream-app",
        "provider_tag": tag,
        "verified_email_sub_prefixes": ["google-oauth2|"],
        "active": active,
    })
}

async fn rows(pool: &PgPool) -> Vec<(String, bool)> {
    sqlx::query_as("SELECT connector_key, is_active FROM kb_oidc_idp ORDER BY connector_key")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn records(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT e.payload FROM kb_events e JOIN kb_event_types t ON t.id = e.event_type_id \
          WHERE t.name = 'oidc_connector_changed' ORDER BY e.id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// FAILS IF a caller who is not a system admin can list, set or remove a connector, or if the
/// refusal writes or records anything.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_non_admin_cannot_read_or_write_the_connector(pool: PgPool) {
    let app = common::setup_test_app(pool).await;
    let (outsider, _) = provision(&app, "auth0|oidc-outsider", false).await;
    let (admin, _) = provision(&app, "auth0|oidc-admin", true).await;
    let url = app.url("/api/admin/oidc/connectors/upstream");
    let body = connector("https://tenant.example.com/", PROVIDER, true);

    let resp = app
        .client
        .put(&url)
        .header("Authorization", format!("Bearer {outsider}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403, "a non-admin set is refused");
    let resp = app
        .client
        .get(app.url("/api/admin/oidc/connectors"))
        .header("Authorization", format!("Bearer {outsider}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403, "a non-admin list is refused");
    assert!(
        rows(&app.pool).await.is_empty(),
        "a refused set wrote a row"
    );
    assert!(
        records(&app.pool).await.is_empty(),
        "a refused set recorded"
    );

    // Bite probe: the same request from an admin is served.
    let resp = app
        .client
        .put(&url)
        .header("Authorization", format!("Bearer {admin}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        200,
        "{}",
        resp.text().await.unwrap()
    );
    assert_eq!(rows(&app.pool).await, vec![("upstream".to_string(), true)]);

    let resp = app
        .client
        .delete(&url)
        .header("Authorization", format!("Bearer {outsider}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403, "a non-admin remove is refused");
    assert_eq!(rows(&app.pool).await.len(), 1, "a refused remove deleted");
    assert_eq!(
        records(&app.pool).await.len(),
        1,
        "a refused remove recorded"
    );
}

/// FAILS IF a set or remove is not recorded exactly once with its actor and values, if a repeated
/// set records again, or if a provider tag other than the deployment's is accepted.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn an_admin_sets_and_removes_a_connector_and_each_act_is_recorded(pool: PgPool) {
    let app = common::setup_test_app(pool).await;
    let (admin, admin_id) = provision(&app, "auth0|oidc-admin", true).await;
    let url = app.url("/api/admin/oidc/connectors/upstream");
    let put = |body: Value| {
        app.client
            .put(&url)
            .header("Authorization", format!("Bearer {admin}"))
            .json(&body)
            .send()
    };

    let resp = put(connector("https://tenant.example.com/", "neon_auth", true))
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400, "a mismatched provider tag");
    assert!(resp.text().await.unwrap().contains("AUTH_PROVIDER_NAME"));
    assert!(rows(&app.pool).await.is_empty());
    assert!(records(&app.pool).await.is_empty());

    let body = connector("https://tenant.example.com/", PROVIDER, true);
    let resp = put(body.clone()).await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let out: Value = resp.json().await.unwrap();
    assert_eq!(out["changed"], true);
    assert_eq!(out["connector"]["issuer"], "https://tenant.example.com/");
    let resp = put(body).await.unwrap();
    let out: Value = resp.json().await.unwrap();
    assert_eq!(
        out["changed"], false,
        "the same values again change nothing"
    );

    let recs = records(&app.pool).await;
    assert_eq!(recs.len(), 1, "a repeated set recorded again");
    assert_eq!(
        recs[0],
        json!({
            "act": "set",
            "actor": admin_id,
            "connector_key": "upstream",
            "issuer": "https://tenant.example.com/",
            "client_id": "upstream-app",
            "provider_tag": PROVIDER,
            "verified_email_sub_prefixes": ["google-oauth2|"],
            "is_active": true,
        })
    );

    let resp = app
        .client
        .get(app.url("/api/admin/oidc/connectors"))
        .header("Authorization", format!("Bearer {admin}"))
        .send()
        .await
        .unwrap();
    let list: Value = resp.json().await.unwrap();
    assert_eq!(list["connectors"][0]["connector_key"], "upstream");

    let resp = app
        .client
        .delete(&url)
        .header("Authorization", format!("Bearer {admin}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(rows(&app.pool).await.is_empty());
    let recs = records(&app.pool).await;
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[1]["act"], "removed");
    assert_eq!(recs[1]["actor"], json!(admin_id));
    assert_eq!(recs[1]["issuer"], "https://tenant.example.com/");

    let resp = app
        .client
        .delete(&url)
        .header("Authorization", format!("Bearer {admin}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 404, "removing an absent connector");
    assert_eq!(records(&app.pool).await.len(), 2);
}

/// FAILS IF a second connector can be activated while one is active.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn two_connectors_are_never_active_at_once(pool: PgPool) {
    let app = common::setup_test_app(pool).await;
    let (admin, _) = provision(&app, "auth0|oidc-admin", true).await;
    let put = |key: &str, body: Value| {
        app.client
            .put(app.url(&format!("/api/admin/oidc/connectors/{key}")))
            .header("Authorization", format!("Bearer {admin}"))
            .json(&body)
            .send()
    };

    let first = put("first", connector("https://a.example.com/", PROVIDER, true))
        .await
        .unwrap();
    assert_eq!(first.status().as_u16(), 200);
    // A staged, inactive second connector is accepted.
    let staged = put(
        "second",
        connector("https://b.example.com/", PROVIDER, false),
    )
    .await
    .unwrap();
    assert_eq!(staged.status().as_u16(), 200);
    // Activating it while the first is active is refused, naming the active one.
    let resp = put(
        "second",
        connector("https://b.example.com/", PROVIDER, true),
    )
    .await
    .unwrap();
    assert_eq!(resp.status().as_u16(), 409);
    assert!(resp.text().await.unwrap().contains("`first`"));
    assert_eq!(
        rows(&app.pool).await,
        vec![("first".to_string(), true), ("second".to_string(), false)]
    );
    assert_eq!(
        records(&app.pool).await.len(),
        2,
        "the refused activation recorded"
    );

    // Once the first is deactivated, the second may be activated.
    put(
        "first",
        connector("https://a.example.com/", PROVIDER, false),
    )
    .await
    .unwrap();
    let resp = put(
        "second",
        connector("https://b.example.com/", PROVIDER, true),
    )
    .await
    .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        rows(&app.pool).await,
        vec![("first".to_string(), false), ("second".to_string(), true)]
    );
}
