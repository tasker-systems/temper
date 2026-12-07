//! The ingest door's managed tier is typed: `IngestPayload.managed_meta` is `ManagedMeta`, the
//! closed, temper-owned vocabulary (`deny_unknown_fields`). A key the struct does not name fails
//! the request body's deserialization, so `POST /api/ingest` and `PUT /api/ingest/{id}` answer
//! 422 and write nothing; a caller-defined key belongs in `open_meta`. A key the struct does name
//! still writes.
#![cfg(feature = "test-db")]

mod common;

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

/// A profile with a context and a bearer for it: `(token, context_id)`.
async fn auth(app: &common::TestApp, label: &str) -> (String, Uuid) {
    let email = format!("{label}-{}@example.com", Uuid::new_v4());
    let (profile_id, context_id) =
        common::fixtures::create_test_profile_with_context(&app.pool, &email).await;
    let token = common::generate_test_jwt(&format!("test|{profile_id}"), &email);
    (token, context_id)
}

/// A one-shot task ingest body homed in `context_id`, carrying `managed_meta` when given.
fn task_body(context_id: Uuid, title: &str, managed_meta: Option<Value>) -> Value {
    let mut body = json!({
        "title": title,
        "origin_uri": format!("test://managed-meta-{}", Uuid::new_v4()),
        "context_ref": context_id.to_string(),
        "doc_type_name": "task",
        "content": "",
    });
    if let Some(mm) = managed_meta {
        body["managed_meta"] = mm;
    }
    body
}

/// Live resources homed in a context.
async fn homed_count(pool: &PgPool, context: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM kb_resource_homes h \
           JOIN kb_resources r ON r.id = h.resource_id \
          WHERE h.anchor_table = 'kb_contexts' AND h.anchor_id = $1 AND r.is_active",
    )
    .bind(context)
    .fetch_one(pool)
    .await
    .expect("count homed resources")
}

async fn post_ingest(app: &common::TestApp, token: &str, body: &Value) -> (u16, String) {
    let resp = app
        .client
        .post(app.url("/api/ingest"))
        .header("Authorization", format!("Bearer {token}"))
        .json(body)
        .send()
        .await
        .expect("ingest request failed");
    let status = resp.status().as_u16();
    (status, resp.text().await.expect("response body"))
}

async fn put_ingest(app: &common::TestApp, token: &str, id: &str, body: &Value) -> (u16, String) {
    let resp = app
        .client
        .put(app.url(&format!("/api/ingest/{id}")))
        .header("Authorization", format!("Bearer {token}"))
        .json(body)
        .send()
        .await
        .expect("ingest update request failed");
    let status = resp.status().as_u16();
    (status, resp.text().await.expect("response body"))
}

async fn get_meta(app: &common::TestApp, token: &str, id: &str) -> Value {
    app.client
        .get(app.url(&format!("/api/resources/{id}/meta")))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("GET meta failed")
        .json()
        .await
        .expect("meta JSON")
}

/// Create a task through the door and return its id.
async fn seed_task(app: &common::TestApp, token: &str, context_id: Uuid) -> String {
    let (status, text) = post_ingest(app, token, &task_body(context_id, "seed", None)).await;
    assert_eq!(status, 200, "seed create must succeed; body: {text}");
    let created: Value = serde_json::from_str(&text).expect("ingest response JSON");
    created["id"]
        .as_str()
        .expect("id in ingest response")
        .to_owned()
}

/// An unknown managed key on create is refused with 422, and no resource is created. The former
/// identity key `temper-title` and the former system keys `temper-updated` and `temper-source`
/// are all outside the vocabulary.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn ingest_create_refuses_an_unknown_managed_key_with_422_and_writes_nothing(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = auth(&app, "mm-create-reject").await;

    for key in [
        "temper-title",
        "temper-updated",
        "temper-source",
        "not-a-managed-key",
    ] {
        let body = task_body(context_id, "reject me", Some(json!({ key: "x" })));
        let (status, text) = post_ingest(&app, &token, &body).await;
        assert_eq!(
            status, 422,
            "an unknown managed key ({key}) must be refused with 422; body: {text}"
        );
        assert!(
            text.contains(key),
            "the refusal names the unknown key {key}; body: {text}"
        );
    }
    // A mistyped value for a known key is refused the same way.
    let body = task_body(
        context_id,
        "reject me",
        Some(json!({ "temper-seq": "one" })),
    );
    let (status, text) = post_ingest(&app, &token, &body).await;
    assert_eq!(
        status, 422,
        "a mistyped managed value must be refused with 422; body: {text}"
    );

    assert_eq!(
        homed_count(&pool, context_id).await,
        0,
        "a refused create writes nothing"
    );
}

/// A known managed key on create writes: the same door, the same body shape, a key the vocabulary
/// names.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn ingest_create_writes_a_known_managed_key(pool: PgPool) {
    let app = common::setup_test_app(pool.clone()).await;
    let (token, context_id) = auth(&app, "mm-create-accept").await;

    let body = task_body(
        context_id,
        "accept me",
        Some(json!({ "temper-stage": "in-progress" })),
    );
    let (status, text) = post_ingest(&app, &token, &body).await;
    assert_eq!(
        status, 200,
        "a known managed key must be accepted; body: {text}"
    );
    let created: Value = serde_json::from_str(&text).expect("ingest response JSON");
    let id = created["id"].as_str().expect("id in ingest response");

    let meta = get_meta(&app, &token, id).await;
    assert_eq!(
        meta["managed_meta"]["temper-stage"], "in-progress",
        "the caller's stage is written; meta: {meta}"
    );
    assert_eq!(homed_count(&pool, context_id).await, 1);
}

/// An unknown managed key on update is refused with 422, and the resource is left as it was.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn ingest_update_refuses_an_unknown_managed_key_with_422_and_writes_nothing(pool: PgPool) {
    let app = common::setup_test_app(pool).await;
    let (token, context_id) = auth(&app, "mm-update-reject").await;
    let id = seed_task(&app, &token, context_id).await;
    let before = get_meta(&app, &token, &id).await;

    let body = task_body(
        context_id,
        "renamed",
        Some(json!({ "temper-stage": "done", "temper-title": "x" })),
    );
    let (status, text) = put_ingest(&app, &token, &id, &body).await;
    assert_eq!(
        status, 422,
        "an unknown managed key must be refused with 422; body: {text}"
    );

    let after = get_meta(&app, &token, &id).await;
    assert_eq!(
        after, before,
        "a refused update writes nothing, not even the valid key beside the unknown one"
    );
}

/// A known managed key on update writes.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn ingest_update_writes_a_known_managed_key(pool: PgPool) {
    let app = common::setup_test_app(pool).await;
    let (token, context_id) = auth(&app, "mm-update-accept").await;
    let id = seed_task(&app, &token, context_id).await;
    assert_eq!(
        get_meta(&app, &token, &id).await["managed_meta"]["temper-stage"],
        "backlog",
        "the seed starts at the default stage"
    );

    let body = task_body(context_id, "seed", Some(json!({ "temper-stage": "done" })));
    let (status, text) = put_ingest(&app, &token, &id, &body).await;
    assert_eq!(
        status, 200,
        "a known managed key must be accepted; body: {text}"
    );

    let meta = get_meta(&app, &token, &id).await;
    assert_eq!(
        meta["managed_meta"]["temper-stage"], "done",
        "the caller's stage is written; meta: {meta}"
    );
}

/// A create with NO `managed_meta` key at all must succeed: the Property
/// vocabulary is entirely optional and smart-defaulted server-side. The
/// doc-type default (`temper-stage` → `backlog` for a task) is applied before
/// schema validation, so `managed_meta` is never caller-required (spec P2.3).
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn ingest_with_no_managed_meta_succeeds_with_defaults(pool: PgPool) {
    let app = common::setup_test_app(pool).await;
    let (token, context_id) = auth(&app, "nomm").await;

    // Note the absence of any `managed_meta` key.
    let id = seed_task(&app, &token, context_id).await;

    // The server-side default `temper-stage: backlog` is visible via GET meta.
    let meta = get_meta(&app, &token, &id).await;
    assert_eq!(
        meta["managed_meta"]["temper-stage"], "backlog",
        "default stage must be applied server-side; meta: {meta}"
    );
}
