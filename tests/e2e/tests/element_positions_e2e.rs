//! HTTP e2e for `POST /api/graph/elements/positions`, the batch read of each element's newest
//! event position. Every answer is compared with the single trail read
//! (`GET /api/graph/elements/{kind}/{id}/trail`) for the same element and caller: the position is
//! that trail's last event, and an element whose trail is empty answers `null`, whether it is
//! absent, unreadable or eventless. The SQL-level parity over the trail fixtures is in
//! `element_trail_sql_test.rs`; the one-budget-unit witness is temper-api's
//! `principal_budgets_test.rs`.
#![cfg(feature = "test-db")]

mod common;

use reqwest::StatusCode;
use serde_json::{json, Value};
use uuid::Uuid;

use temper_core::types::element_trail::{ElementKind, ElementRef, MAX_ELEMENT_POSITIONS};

async fn provision_profile(app: &common::E2eTestApp, token: &str) -> Uuid {
    let resp = app
        .reqwest_client
        .get(app.url("/api/profile"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("profile request failed");
    resp.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

async fn mk_entity(pool: &sqlx::PgPool, profile: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO kb_entities (profile_id, name) VALUES ($1, $2) RETURNING id")
        .bind(profile)
        .bind(name)
        .fetch_one(pool)
        .await
        .expect("insert entity")
}

async fn mk_owned_context(pool: &sqlx::PgPool, profile: Uuid, slug: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO kb_contexts (owner_table, owner_id, slug, name) \
         VALUES ('kb_profiles', $1, $2, $2) RETURNING id",
    )
    .bind(profile)
    .bind(slug)
    .fetch_one(pool)
    .await
    .expect("insert context")
}

/// A domain event anchored on `context` (the trail excludes unanchored events).
async fn insert_event(
    pool: &sqlx::PgPool,
    type_name: &str,
    emitter: Uuid,
    context: Uuid,
    payload: Value,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO kb_events \
             (event_type_id, emitter_entity_id, producing_anchor_table, producing_anchor_id, \
              payload, metadata) \
         VALUES ((SELECT id FROM kb_event_types WHERE name = $1), $2, 'kb_contexts', $3, $4, '{}') \
         RETURNING id",
    )
    .bind(type_name)
    .bind(emitter)
    .bind(context)
    .bind(payload)
    .fetch_one(pool)
    .await
    .expect("insert event")
}

async fn create_resource(pool: &sqlx::PgPool, title: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO kb_resources (title, origin_uri) VALUES ($1, $2) RETURNING id")
        .bind(title)
        .bind(format!("temper://positions/{}", Uuid::now_v7()))
        .fetch_one(pool)
        .await
        .expect("insert resource")
}

async fn home_resource(pool: &sqlx::PgPool, resource: Uuid, context: Uuid, profile: Uuid) {
    sqlx::query(
        "INSERT INTO kb_resource_homes \
             (resource_id, anchor_table, anchor_id, originator_profile_id, owner_profile_id) \
         VALUES ($1, 'kb_contexts', $2, $3, $3)",
    )
    .bind(resource)
    .bind(context)
    .bind(profile)
    .execute(pool)
    .await
    .expect("home resource");
}

async fn insert_edge(
    pool: &sqlx::PgPool,
    id: Uuid,
    source: Uuid,
    target: Uuid,
    home: Uuid,
    asserted_by: Uuid,
) {
    sqlx::query(
        "INSERT INTO kb_edges \
             (id, source_table, source_id, target_table, target_id, edge_kind, polarity, weight, \
              home_anchor_table, home_anchor_id, asserted_by_event_id, last_event_id) \
         VALUES ($1, 'kb_resources', $2, 'kb_resources', $3, 'contains', 'forward', 1.0, \
                 'kb_contexts', $4, $5, $5)",
    )
    .bind(id)
    .bind(source)
    .bind(target)
    .bind(home)
    .bind(asserted_by)
    .execute(pool)
    .await
    .expect("insert edge");
}

async fn positions(app: &common::E2eTestApp, token: &str, body: &Value) -> (StatusCode, Value) {
    let resp = app
        .reqwest_client
        .post(app.url("/api/graph/elements/positions"))
        .header("Authorization", format!("Bearer {token}"))
        .json(body)
        .send()
        .await
        .expect("positions request failed");
    let status = resp.status();
    let body = resp.json::<Value>().await.unwrap_or(Value::Null);
    (status, body)
}

async fn trail(app: &common::E2eTestApp, token: &str, kind: &str, id: Uuid) -> Value {
    let resp = app
        .reqwest_client
        .get(app.url(&format!("/api/graph/elements/{kind}/{id}/trail")))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("trail request failed");
    assert_eq!(resp.status(), StatusCode::OK);
    resp.json().await.expect("trail json")
}

/// The newest position the single trail read reports: its last event's `event_id`, `kind` and
/// `occurred_at`, or `null` for an empty trail.
fn newest_of(trail: &Value) -> Value {
    match trail["events"].as_array().and_then(|e| e.last()) {
        Some(last) => json!({
            "event_id": last["event_id"],
            "kind": last["kind"],
            "occurred_at": last["occurred_at"],
        }),
        None => Value::Null,
    }
}

/// The world: the caller (`app.token`) owns `ctx` holding two resources with trails and an edge
/// between them, and an eventless resource; a second user owns `ctx_other` holding a resource the
/// caller cannot read. `absent` names nothing.
struct World {
    a: Uuid,
    b: Uuid,
    edge: Uuid,
    eventless: Uuid,
    unreadable: Uuid,
    absent: Uuid,
    a_newest: Uuid,
    edge_newest: Uuid,
}

async fn world(app: &common::E2eTestApp) -> World {
    let pool = &app.pool;
    let member = provision_profile(app, &app.token).await;
    let entity = mk_entity(pool, member, "pos-entity").await;
    let ctx = mk_owned_context(pool, member, "pos-ctx").await;
    let other = common::provision_and_approve_second(app).await;
    let other_entity = mk_entity(pool, other, "pos-other-entity").await;
    let ctx_other = mk_owned_context(pool, other, "pos-other-ctx").await;

    let a = create_resource(pool, "a").await;
    let b = create_resource(pool, "b").await;
    let eventless = create_resource(pool, "eventless").await;
    for r in [a, b, eventless] {
        home_resource(pool, r, ctx, member).await;
    }
    let unreadable = create_resource(pool, "unreadable").await;
    home_resource(pool, unreadable, ctx_other, other).await;

    insert_event(
        pool,
        "resource_created",
        entity,
        ctx,
        json!({"resource_id": a}),
    )
    .await;
    insert_event(
        pool,
        "resource_created",
        entity,
        ctx,
        json!({"resource_id": b}),
    )
    .await;
    insert_event(
        pool,
        "resource_created",
        other_entity,
        ctx_other,
        json!({"resource_id": unreadable}),
    )
    .await;

    let edge = Uuid::now_v7();
    let asserted = insert_event(
        pool,
        "relationship_asserted",
        entity,
        ctx,
        json!({"edge_id": edge, "weight": 1.0}),
    )
    .await;
    insert_edge(pool, edge, a, b, ctx, asserted).await;
    let edge_newest = insert_event(
        pool,
        "relationship_reweighted",
        entity,
        ctx,
        json!({"edge_id": edge, "weight": 2.0}),
    )
    .await;
    // A's newest event arrives through the owner key shape, after the edge's.
    let a_newest = insert_event(
        pool,
        "property_set",
        entity,
        ctx,
        json!({"owner": {"table": "kb_resources", "id": a}, "property_key": "status"}),
    )
    .await;

    World {
        a,
        b,
        edge,
        eventless,
        unreadable,
        absent: Uuid::now_v7(),
        a_newest,
        edge_newest,
    }
}

/// **Order and parity.** Each requested element is answered once per occurrence, in request
/// order, with its own kind and id, and its position is exactly the last event the single trail
/// read shows the same caller. Fails if entries are reordered or deduplicated, if a position is
/// any event but the trail's newest, or if any element answers differently from its trail read.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn positions_answer_each_element_in_order_as_its_trail_does(pool: sqlx::PgPool) {
    let app = common::setup(pool).await;
    let w = world(&app).await;

    let requested: Vec<(&str, Uuid)> = vec![
        ("edge", w.edge),
        ("node", w.b),
        ("node", w.absent),
        ("node", w.a),
        ("node", w.unreadable),
        ("node", w.eventless),
        ("node", w.a),
        ("edge", w.a),
    ];
    let body = json!({
        "elements": requested
            .iter()
            .map(|(kind, id)| json!({"kind": kind, "id": id}))
            .collect::<Vec<_>>(),
    });
    let (status, answer) = positions(&app, &app.token, &body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let entries = answer["positions"].as_array().expect("positions array");
    assert_eq!(
        entries.len(),
        requested.len(),
        "one entry per request: {answer}"
    );

    for (i, ((kind, id), entry)) in requested.iter().zip(entries).enumerate() {
        assert_eq!(entry["element_kind"], *kind, "entry {i}: {entry}");
        assert_eq!(entry["element_id"], id.to_string(), "entry {i}: {entry}");
        let single = trail(&app, &app.token, kind, *id).await;
        assert_eq!(
            entry["newest"],
            newest_of(&single),
            "entry {i} ({kind} {id}) answers as its trail read does: {entry} vs {single}"
        );
    }

    // The fixture's own facts, so the parity above is not vacuous.
    assert_eq!(entries[0]["newest"]["event_id"], w.edge_newest.to_string());
    assert_eq!(entries[0]["newest"]["kind"], "relationship_reweighted");
    assert_eq!(entries[3]["newest"]["event_id"], w.a_newest.to_string());
    assert_eq!(entries[3]["newest"]["kind"], "property_set");
    assert_eq!(entries[3], entries[6], "a duplicate is answered alike");
    assert!(!entries[1]["newest"].is_null(), "B has a position");
}

/// **Unreadable is absent.** An element the caller cannot read answers exactly as one that does
/// not exist, and as the single read answers both (an empty trail): the entries differ only in the
/// id the caller sent. The unreadable resource has a trail its owner sees, so the gate is what
/// empties it. Fails if the batch discloses anything about the unreadable element.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn an_unreadable_element_answers_as_an_absent_one(pool: sqlx::PgPool) {
    let app = common::setup(pool).await;
    let w = world(&app).await;

    let body = json!({"elements": [
        {"kind": "node", "id": w.unreadable},
        {"kind": "node", "id": w.absent},
    ]});
    let (status, answer) = positions(&app, &app.token, &body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let mut unreadable = answer["positions"][0].clone();
    let absent = answer["positions"][1].clone();
    assert!(unreadable["newest"].is_null(), "{answer}");
    unreadable["element_id"] = absent["element_id"].clone();
    assert_eq!(unreadable, absent, "nothing but the id differs: {answer}");
    assert_eq!(
        trail(&app, &app.token, "node", w.unreadable).await["events"],
        json!([]),
        "the single read answers the unreadable element empty too"
    );

    let owner_token = common::generate_second_user_jwt();
    let (_, owners) = positions(&app, &owner_token, &body).await;
    assert!(
        !owners["positions"][0]["newest"].is_null(),
        "the owner reads a position, so the caller's null is the gate: {owners}"
    );
}

/// **The cap.** 200 elements are answered; 201 are refused `400` whole, naming the cap; an empty
/// list is answered with no entries. Fails if the cap moves or a refusal truncates.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn two_hundred_are_answered_and_one_more_is_refused(pool: sqlx::PgPool) {
    let app = common::setup(pool).await;
    let w = world(&app).await;
    let element = json!({"kind": "node", "id": w.a});

    let (status, answer) = positions(
        &app,
        &app.token,
        &json!({"elements": vec![element.clone(); MAX_ELEMENT_POSITIONS]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer["positions"].as_array().map(Vec::len),
        Some(MAX_ELEMENT_POSITIONS)
    );

    let (status, answer) = positions(
        &app,
        &app.token,
        &json!({"elements": vec![element; MAX_ELEMENT_POSITIONS + 1]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert!(
        answer.to_string().contains("at most 200"),
        "the refusal names the cap: {answer}"
    );

    let (status, answer) = positions(&app, &app.token, &json!({"elements": []})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, json!({"positions": []}));

    let (status, _) = positions(
        &app,
        &app.token,
        &json!({"elements": [{"kind": "bogus", "id": w.a}]}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "an unknown kind is a shape refusal"
    );
}

/// **The client method** sends the request the door answers, and returns its entries in order.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn the_client_reads_positions_through_the_door(pool: sqlx::PgPool) {
    let app = common::setup(pool).await;
    let w = world(&app).await;
    let client = app.client_for(&app.token);
    let answer = client
        .events()
        .element_positions(&[
            ElementRef {
                kind: ElementKind::Node,
                id: w.a,
            },
            ElementRef {
                kind: ElementKind::Edge,
                id: w.edge,
            },
        ])
        .await
        .expect("positions");
    let newest: Vec<Option<Uuid>> = answer
        .positions
        .iter()
        .map(|e| e.newest.as_ref().map(|p| p.event_id))
        .collect();
    assert_eq!(newest, vec![Some(w.a_newest), Some(w.edge_newest)]);
}
