//! `POST /api/resources` carrying `open_meta`: the keys land in the one create, under the
//! same open-tier gates a create through any other door meets, and a top-level `tags` key is
//! accepted as shorthand for `open_meta.tags` rather than dropped.
#![cfg(feature = "test-db")]

mod common;

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

/// A JWT-authenticated profile with a context: `(token, context_id)`.
async fn caller(pool: &PgPool) -> (String, Uuid) {
    let email = format!("create-open-meta-{}@example.com", Uuid::new_v4());
    let (profile_id, context_id) =
        common::fixtures::create_test_profile_with_context(pool, &email).await;
    let token = common::generate_test_jwt(&format!("test|{profile_id}"), &email);
    (token, context_id)
}

/// The create body every test starts from; `extra` keys are merged in at the top level.
fn create_body(context_id: Uuid, extra: Value) -> Value {
    let mut body = json!({
        "kb_context_id": context_id.to_string(),
        "doc_type": "research",
        "origin_uri": format!("test://create-open-meta-{}", Uuid::new_v4()),
        "title": "Create Open Meta",
    });
    let target = body.as_object_mut().expect("object");
    for (k, v) in extra.as_object().expect("extra is an object") {
        target.insert(k.clone(), v.clone());
    }
    body
}

async fn post_create(app: &common::TestApp, token: &str, body: &Value) -> (u16, Value) {
    let resp = app
        .client
        .post(app.url("/api/resources"))
        .header("Authorization", format!("Bearer {token}"))
        .json(body)
        .send()
        .await
        .expect("create request failed");
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

async fn fetch_open_meta(app: &common::TestApp, token: &str, resource_id: &str) -> Value {
    let meta: Value = app
        .client
        .get(app.url(&format!("/api/resources/{resource_id}/meta")))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("get meta failed")
        .json()
        .await
        .expect("meta JSON");
    meta["open_meta"].clone()
}

/// How many resources the caller can list: a refused create must have written nothing.
async fn listed_count(app: &common::TestApp, token: &str) -> usize {
    let list: Value = app
        .client
        .get(app.url("/api/resources"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("list failed")
        .json()
        .await
        .expect("list JSON");
    list["rows"].as_array().expect("rows").len()
}

#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn create_with_open_meta_stores_every_key_in_one_request(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = caller(&pool).await;

    let (status, created) = post_create(
        &app,
        &token,
        &create_body(
            context_id,
            json!({ "open_meta": { "tags": ["alpha", "beta"], "sync-source": "drive" } }),
        ),
    )
    .await;
    assert_eq!(status, 200, "create must succeed; body: {created}");

    let id = created["id"].as_str().expect("id");
    let open = fetch_open_meta(&app, &token, id).await;
    assert_eq!(open["tags"], json!(["alpha", "beta"]), "open_meta: {open}");
    assert_eq!(open["sync-source"], json!("drive"), "open_meta: {open}");
}

#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn create_without_open_meta_stores_no_open_keys(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = caller(&pool).await;

    let (status, created) = post_create(&app, &token, &create_body(context_id, json!({}))).await;
    assert_eq!(status, 200, "create must succeed; body: {created}");

    let open = fetch_open_meta(&app, &token, created["id"].as_str().expect("id")).await;
    let empty = open.is_null() || open.as_object().is_some_and(serde_json::Map::is_empty);
    assert!(empty, "no open_meta sent, none stored; got {open}");
}

// FAILS IF: a top-level `tags` is dropped (the pre-fix behaviour) or refused.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn top_level_tags_is_stored_as_open_meta_tags(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = caller(&pool).await;

    let (status, created) = post_create(
        &app,
        &token,
        &create_body(
            context_id,
            json!({ "tags": ["alpha"], "open_meta": { "sync-source": "drive" } }),
        ),
    )
    .await;
    assert_eq!(
        status, 200,
        "top-level tags is a shorthand; body: {created}"
    );

    let open = fetch_open_meta(&app, &token, created["id"].as_str().expect("id")).await;
    assert_eq!(open["tags"], json!(["alpha"]), "open_meta: {open}");
    assert_eq!(open["sync-source"], json!("drive"), "open_meta: {open}");
}

#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn top_level_tags_alone_is_stored_as_open_meta_tags(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = caller(&pool).await;

    let (status, created) = post_create(
        &app,
        &token,
        &create_body(context_id, json!({ "tags": ["alpha", "beta"] })),
    )
    .await;
    assert_eq!(
        status, 200,
        "top-level tags is a shorthand; body: {created}"
    );

    let open = fetch_open_meta(&app, &token, created["id"].as_str().expect("id")).await;
    assert_eq!(open["tags"], json!(["alpha", "beta"]), "open_meta: {open}");
}

#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn tags_in_both_channels_is_refused(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = caller(&pool).await;
    let before = listed_count(&app, &token).await;

    let (status, body) = post_create(
        &app,
        &token,
        &create_body(
            context_id,
            json!({ "tags": ["alpha"], "open_meta": { "tags": ["beta"] } }),
        ),
    )
    .await;
    assert_eq!(
        status, 400,
        "two tag channels at once must be refused; body: {body}"
    );
    assert_eq!(
        listed_count(&app, &token).await,
        before,
        "nothing was created"
    );
}

#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_misshapen_top_level_tags_is_refused(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = caller(&pool).await;

    let (status, body) = post_create(
        &app,
        &token,
        &create_body(context_id, json!({ "tags": 42 })),
    )
    .await;
    assert_eq!(
        status, 400,
        "a misshapen shorthand meets the same gate as open_meta.tags; body: {body}"
    );
}

#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_misshapen_recognized_key_is_refused(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = caller(&pool).await;
    let before = listed_count(&app, &token).await;

    let (status, body) = post_create(
        &app,
        &token,
        &create_body(context_id, json!({ "open_meta": { "descriptor": 42 } })),
    )
    .await;
    assert_eq!(
        status, 400,
        "a numeric descriptor must be refused; body: {body}"
    );
    assert_eq!(
        listed_count(&app, &token).await,
        before,
        "nothing was created"
    );
}

#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_null_open_meta_key_is_refused_on_create(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = caller(&pool).await;

    let (status, body) = post_create(
        &app,
        &token,
        &create_body(context_id, json!({ "open_meta": { "tags": null } })),
    )
    .await;
    assert_eq!(
        status, 400,
        "null deletes on update and has nothing to delete here; body: {body}"
    );
}

#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_non_object_open_meta_is_refused(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = caller(&pool).await;

    let (status, body) = post_create(
        &app,
        &token,
        &create_body(context_id, json!({ "open_meta": ["alpha"] })),
    )
    .await;
    assert_eq!(status, 400, "open_meta must be an object; body: {body}");
}
