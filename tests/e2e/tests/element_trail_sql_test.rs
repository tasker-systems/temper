//! SQL-level semantics for the R5 element-trail functions
//! (`element_trail_edge`, `element_trail_node`). Proves the keying is grounded
//! in the emitter code — NOT `correlation_id` for edges, and gated via
//! `anchor_readable_by_profile` (not `edges_visible_to`, which would hide a
//! folded edge's own trail) — before the HTTP endpoint is exercised (that is
//! `element_trail_e2e.rs`).
#![cfg(feature = "test-db")]

mod common;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use temper_core::types::element_trail::ElementKind;
use temper_core::types::ids::ProfileId;
use temper_services::services::event_service::element_trail;
use uuid::Uuid;

type TrailRow = (Uuid, String, Uuid, DateTime<Utc>, Value);

/// Insert a profile with the given handle, return its id.
async fn mk_profile(pool: &sqlx::PgPool, handle: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO kb_profiles (handle, display_name) VALUES ($1, $1) RETURNING id",
    )
    .bind(handle)
    .fetch_one(pool)
    .await
    .expect("insert profile")
}

/// Insert an authoring entity for the given profile.
async fn mk_entity(pool: &sqlx::PgPool, profile: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO kb_entities (profile_id, name) VALUES ($1, $2) RETURNING id")
        .bind(profile)
        .bind(name)
        .fetch_one(pool)
        .await
        .expect("insert entity")
}

/// A `kb_contexts` row owned directly by `profile` — readable via
/// `anchor_readable_by_profile`'s personal-context clause.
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

async fn create_resource(pool: &sqlx::PgPool, title: &str, origin: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO kb_resources (title, origin_uri) VALUES ($1, $2) RETURNING id")
        .bind(title)
        .bind(origin)
        .fetch_one(pool)
        .await
        .expect("insert resource")
}

/// Home a resource to a `kb_contexts` anchor, owned/originated by `profile` —
/// the branch `resources_visible_to` reads for direct ownership.
async fn home_resource(pool: &sqlx::PgPool, resource: Uuid, anchor_context: Uuid, profile: Uuid) {
    sqlx::query(
        "INSERT INTO kb_resource_homes \
             (resource_id, anchor_table, anchor_id, originator_profile_id, owner_profile_id) \
         VALUES ($1, 'kb_contexts', $2, $3, $3)",
    )
    .bind(resource)
    .bind(anchor_context)
    .bind(profile)
    .execute(pool)
    .await
    .expect("home resource");
}

/// Insert a raw `kb_events` row of the given canonical type, keyed by whatever
/// the caller puts in `payload`. Bypasses the `_event_append`/projector SQL
/// entry points on purpose — this test proves what `element_trail_*` reads out
/// of the ledger, independent of which write path produced it.
///
/// `anchor_context` is the event's `producing_anchor` — its cognition home — and is REQUIRED,
/// not optional. This fixture used to leave it NULL, which no production cognition writer does
/// (verified against the full prod corpus 2026-07-18: the only both-NULL-anchored types are
/// `lens_created` and `admin_ledger_opened`, neither a trail entry). Migration `20260718000020`
/// made anchor nullity the trail's exclusion signal — "no cognition home" means "not a trail
/// entry" — so an unanchored fixture event is now correctly invisible, and these tests were
/// asserting on a shape nothing writes. Bypassing the projectors is deliberate; bypassing the
/// anchor was not.
async fn insert_event(
    pool: &sqlx::PgPool,
    type_name: &str,
    emitter: Uuid,
    anchor_context: Uuid,
    payload: Value,
    metadata: Value,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO kb_events \
             (event_type_id, emitter_entity_id, producing_anchor_table, producing_anchor_id, \
              payload, metadata) \
         VALUES ((SELECT id FROM kb_event_types WHERE name = $1), $2, 'kb_contexts', $3, $4, $5) \
         RETURNING id",
    )
    .bind(type_name)
    .bind(emitter)
    .bind(anchor_context)
    .bind(payload)
    .bind(metadata)
    .fetch_one(pool)
    .await
    .expect("insert event")
}

#[allow(clippy::too_many_arguments)]
async fn insert_edge(
    pool: &sqlx::PgPool,
    id: Uuid,
    source: Uuid,
    target: Uuid,
    home_anchor_table: &str,
    home_anchor_id: Uuid,
    asserted_by_event_id: Uuid,
    is_folded: bool,
) {
    sqlx::query(
        "INSERT INTO kb_edges \
             (id, source_table, source_id, target_table, target_id, edge_kind, polarity, weight, \
              home_anchor_table, home_anchor_id, asserted_by_event_id, last_event_id, is_folded) \
         VALUES ($1, 'kb_resources', $2, 'kb_resources', $3, 'contains', 'forward', 1.0, \
                 $4, $5, $6, $6, $7)",
    )
    .bind(id)
    .bind(source)
    .bind(target)
    .bind(home_anchor_table)
    .bind(home_anchor_id)
    .bind(asserted_by_event_id)
    .bind(is_folded)
    .execute(pool)
    .await
    .expect("insert edge");
}

async fn insert_content_block(
    pool: &sqlx::PgPool,
    resource: Uuid,
    seq: i32,
    genesis_event: Uuid,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO kb_content_blocks (resource_id, seq, genesis_event_id, last_event_id) \
         VALUES ($1, $2, $3, $3) RETURNING id",
    )
    .bind(resource)
    .bind(seq)
    .bind(genesis_event)
    .fetch_one(pool)
    .await
    .expect("insert content block")
}

async fn element_trail_edge(pool: &sqlx::PgPool, profile: Uuid, edge: Uuid) -> Vec<TrailRow> {
    sqlx::query_as::<_, TrailRow>(
        "SELECT event_id, kind, actor_entity_id, occurred_at, metadata \
         FROM element_trail_edge($1, $2)",
    )
    .bind(profile)
    .bind(edge)
    .fetch_all(pool)
    .await
    .expect("element_trail_edge")
}

async fn element_trail_node(pool: &sqlx::PgPool, profile: Uuid, resource: Uuid) -> Vec<TrailRow> {
    sqlx::query_as::<_, TrailRow>(
        "SELECT event_id, kind, actor_entity_id, occurred_at, metadata \
         FROM element_trail_node($1, $2)",
    )
    .bind(profile)
    .bind(resource)
    .fetch_all(pool)
    .await
    .expect("element_trail_node")
}

type HeadRow = (String, Uuid, Uuid, String, DateTime<Utc>);

/// **Batch parity witness** (`element_trail_heads`, migration 20261221000010). For every profile
/// in the database, over every resource and edge in it plus an id naming nothing (asked as both
/// kinds), the batch answers exactly the last row of the single trail
/// (`element_trail_node` / `element_trail_edge`) for each element with a non-empty trail, and no
/// row for any other: same event id, kind and time. Called at the end of every test in this file,
/// so each visibility and keying shape it builds is held for the batch too. Fails if the batch
/// widens or narrows a gate, misses or adds a key shape, or picks any event but the newest.
async fn assert_heads_match_trails(pool: &sqlx::PgPool) -> usize {
    let all = |sql: &'static str| async move {
        sqlx::query_scalar::<_, Uuid>(sql)
            .fetch_all(pool)
            .await
            .expect("ids")
    };
    let profiles = all("SELECT id FROM kb_profiles").await;
    let absent = Uuid::now_v7();
    let mut nodes = all("SELECT id FROM kb_resources").await;
    nodes.push(absent);
    let mut edges = all("SELECT id FROM kb_edges").await;
    edges.push(absent);

    let (mut seen, mut empty) = (0, 0);
    for profile in profiles {
        let mut expected: Vec<HeadRow> = Vec::new();
        for (kind, ids) in [("node", &nodes), ("edge", &edges)] {
            for id in ids {
                let trail = if kind == "node" {
                    element_trail_node(pool, profile, *id).await
                } else {
                    element_trail_edge(pool, profile, *id).await
                };
                match trail.iter().max_by_key(|r| r.0) {
                    Some(last) => {
                        seen += 1;
                        expected.push((kind.to_string(), *id, last.0, last.1.clone(), last.3));
                    }
                    None => empty += 1,
                }
            }
        }
        let mut heads = sqlx::query_as::<_, HeadRow>(
            "SELECT element_kind, element_id, event_id, kind, occurred_at \
               FROM element_trail_heads($1, $2, $3)",
        )
        .bind(profile)
        .bind(&nodes)
        .bind(&edges)
        .fetch_all(pool)
        .await
        .expect("element_trail_heads");
        heads.sort();
        expected.sort();
        assert_eq!(
            heads, expected,
            "profile {profile}: the batch answers each element's newest trail event, and nothing else"
        );
    }
    // A denial-only fixture has no non-empty trail, and its parity is the point (the batch denies
    // too); the readable shapes are the other tests'. Every fixture has empty trails (`absent`).
    assert!(empty > 0, "parity over no empty trail is vacuous");
    seen
}

/// Edge trail: an assert + a later reweight event share the same
/// `payload->>'edge_id'` (NOT a shared `correlation_id` — that's the bug this
/// test guards against). Both come back ordered by `e.id`. Folding the edge
/// does NOT hide its trail — proves the gate is `anchor_readable_by_profile`
/// on the edge's home anchor, not `edges_visible_to` (which filters `NOT
/// is_folded`).
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn edge_trail_keys_on_edge_id_and_survives_fold(pool: sqlx::PgPool) {
    let profile = mk_profile(&pool, "ett-tester").await;
    let entity = mk_entity(&pool, profile, "ett-entity").await;
    let context = mk_owned_context(&pool, profile, "ett-context").await;

    // Real, visible endpoints homed in the profile-owned context — the edge trail
    // now enforces endpoint_readable_by_profile(source/target) in addition to the home.
    let src = create_resource(&pool, "edge-src", "temper://ett/src").await;
    let tgt = create_resource(&pool, "edge-tgt", "temper://ett/tgt").await;
    home_resource(&pool, src, context, profile).await;
    home_resource(&pool, tgt, context, profile).await;

    let edge_id = Uuid::now_v7();

    let assert_event = insert_event(
        &pool,
        "relationship_asserted",
        entity,
        context,
        json!({"edge_id": edge_id, "weight": 1.0}),
        json!({}),
    )
    .await;
    insert_edge(
        &pool,
        edge_id,
        src,
        tgt,
        "kb_contexts",
        context,
        assert_event,
        false,
    )
    .await;

    let reweight_event = insert_event(
        &pool,
        "relationship_reweighted",
        entity,
        context,
        json!({"edge_id": edge_id, "weight": 2.0}),
        json!({}),
    )
    .await;

    let rows = element_trail_edge(&pool, profile, edge_id).await;
    assert_eq!(
        rows.len(),
        2,
        "both events keyed by the shared edge_id surface: {rows:?}"
    );
    assert_eq!(
        rows.iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![assert_event, reweight_event],
        "ordered by e.id (emission order): {rows:?}"
    );
    assert_eq!(rows[0].1, "relationship_asserted");
    assert_eq!(rows[1].1, "relationship_reweighted");
    assert!(rows.iter().all(|r| r.2 == entity));

    // Fold the edge — the trail must STILL be returned (proves the gate is the
    // home-anchor read check, not edges_visible_to's NOT is_folded filter).
    sqlx::query("UPDATE kb_edges SET is_folded = true WHERE id = $1")
        .bind(edge_id)
        .execute(&pool)
        .await
        .expect("fold edge");

    let rows_after_fold = element_trail_edge(&pool, profile, edge_id).await;
    assert_eq!(
        rows_after_fold.len(),
        2,
        "a folded edge's trail is still visible: {rows_after_fold:?}"
    );
    assert!(
        assert_heads_match_trails(&pool).await > 0,
        "the batch parity covers a readable trail"
    );
}

/// Edge trail: an edge's PROPERTY events (`facet_set target=edge`, the keyed `anchored-at`
/// row, `facet_retract`) name their subject as `payload.owner` = `{table: kb_edges, id}` and
/// carry no `edge_id` — they surfaced in no trail until the owner arm
/// (`20260930000010`). FAILS IF: the edge's own property events are missing, or a property
/// event owned by a resource with the same id, or by another edge, bleeds in.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn edge_trail_carries_the_edges_own_property_events(pool: sqlx::PgPool) {
    let profile = mk_profile(&pool, "etp-tester").await;
    let entity = mk_entity(&pool, profile, "etp-entity").await;
    let context = mk_owned_context(&pool, profile, "etp-context").await;

    let src = create_resource(&pool, "edge-src", "temper://etp/src").await;
    let tgt = create_resource(&pool, "edge-tgt", "temper://etp/tgt").await;
    home_resource(&pool, src, context, profile).await;
    home_resource(&pool, tgt, context, profile).await;

    let edge_id = Uuid::now_v7();
    let assert_event = insert_event(
        &pool,
        "relationship_asserted",
        entity,
        context,
        json!({"edge_id": edge_id, "weight": 1.0}),
        json!({}),
    )
    .await;
    insert_edge(
        &pool,
        edge_id,
        src,
        tgt,
        "kb_contexts",
        context,
        assert_event,
        false,
    )
    .await;

    let property_id = Uuid::now_v7();
    let facet_event = insert_event(
        &pool,
        "property_asserted",
        entity,
        context,
        json!({
            "owner": {"table": "kb_edges", "id": edge_id},
            "property_id": property_id,
            "property_key": "anchored-at",
            "value": {"endpoint": "target", "address": format!("{tgt}#{}", Uuid::now_v7())},
            "weight": 1.0
        }),
        json!({}),
    )
    .await;
    let retract_event = insert_event(
        &pool,
        "property_retracted",
        entity,
        context,
        json!({"owner": {"table": "kb_edges", "id": edge_id}, "property_id": property_id}),
        json!({}),
    )
    .await;

    // Negatives: the same id under the resource owner table, and another edge's property.
    insert_event(
        &pool,
        "property_asserted",
        entity,
        context,
        json!({
            "owner": {"table": "kb_resources", "id": edge_id},
            "property_id": Uuid::now_v7(),
            "property_key": "facet",
            "value": {"k": "v"},
            "weight": 1.0
        }),
        json!({}),
    )
    .await;
    insert_event(
        &pool,
        "property_asserted",
        entity,
        context,
        json!({
            "owner": {"table": "kb_edges", "id": Uuid::now_v7()},
            "property_id": Uuid::now_v7(),
            "property_key": "facet",
            "value": {"k": "v"},
            "weight": 1.0
        }),
        json!({}),
    )
    .await;

    let rows = element_trail_edge(&pool, profile, edge_id).await;
    assert_eq!(
        rows.iter().map(|r| (r.0, r.1.as_str())).collect::<Vec<_>>(),
        vec![
            (assert_event, "relationship_asserted"),
            (facet_event, "property_asserted"),
            (retract_event, "property_retracted"),
        ],
        "the edge trail is its lifecycle events plus its own property events, in emission \
         order, and nothing owned by anything else: {rows:?}"
    );
    assert!(
        assert_heads_match_trails(&pool).await > 0,
        "the batch parity covers a readable trail"
    );
}

/// Node trail: a `resource_created` event (keyed by `resource_id`), a
/// `property_set` event (keyed by `owner.id` + `owner.table = 'kb_resources'`),
/// and a `block_mutated` event (keyed only by `block_id`, attributed via
/// `kb_content_blocks.resource_id`) all surface through the union — gated once
/// via `resources_visible_to`. A resource not visible to the caller returns no
/// trail at all, even though it has its own `resource_created` event.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn node_trail_unions_three_key_shapes_and_gates_by_visibility(pool: sqlx::PgPool) {
    let profile = mk_profile(&pool, "ntt-tester").await;
    let entity = mk_entity(&pool, profile, "ntt-entity").await;
    let context = mk_owned_context(&pool, profile, "ntt-context").await;

    let visible = create_resource(&pool, "ntt visible", "temper://ntt/visible").await;
    home_resource(&pool, visible, context, profile).await;

    let resource_created = insert_event(
        &pool,
        "resource_created",
        entity,
        context,
        json!({"resource_id": visible}),
        json!({}),
    )
    .await;

    let property_set = insert_event(
        &pool,
        "property_set",
        entity,
        context,
        json!({"owner": {"table": "kb_resources", "id": visible}, "property_key": "doc_type"}),
        json!({}),
    )
    .await;

    let block = insert_content_block(&pool, visible, 0, resource_created).await;
    let block_mutated = insert_event(
        &pool,
        "block_mutated",
        entity,
        context,
        json!({"block_id": block}),
        json!({}),
    )
    .await;

    let rows = element_trail_node(&pool, profile, visible).await;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
    assert_eq!(
        rows.len(),
        3,
        "all three key-shapes surface via the union: {rows:?}"
    );
    assert!(ids.contains(&resource_created), "resource_id key: {rows:?}");
    assert!(
        ids.contains(&property_set),
        "owner.id + owner.table key: {rows:?}"
    );
    assert!(
        ids.contains(&block_mutated),
        "block_id -> kb_content_blocks key: {rows:?}"
    );
    // ordered by e.id
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted, "ordered by e.id: {rows:?}");

    // A resource NOT visible to `profile` (no home tying it to them) — even
    // though it has its own resource_created event, the trail comes back
    // empty because the visibility gate checks p_resource itself.
    let not_visible = create_resource(&pool, "ntt not visible", "temper://ntt/nv").await;
    insert_event(
        &pool,
        "resource_created",
        entity,
        context,
        json!({"resource_id": not_visible}),
        json!({}),
    )
    .await;

    let rows_not_visible = element_trail_node(&pool, profile, not_visible).await;
    assert!(
        rows_not_visible.is_empty(),
        "a resource not visible to the caller yields no trail: {rows_not_visible:?}"
    );
    assert!(
        assert_heads_match_trails(&pool).await > 0,
        "the batch parity covers a readable trail"
    );
}

/// Security regression: the edge trail is denied when an ENDPOINT is not visible,
/// even if the edge's home anchor IS readable. `element_trail_edge` must enforce
/// `endpoint_readable_by_profile(source)` AND `(target)`, not just the home anchor —
/// otherwise it leaks the existence + provenance of a relationship touching a
/// private resource.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn edge_trail_denied_when_an_endpoint_is_private(pool: sqlx::PgPool) {
    let profile = mk_profile(&pool, "ett-deny").await;
    let entity = mk_entity(&pool, profile, "ett-deny-entity").await;
    let context = mk_owned_context(&pool, profile, "ett-deny-ctx").await;

    // Source is visible (homed in the profile-owned context); target is NOT
    // (no home/grant tying it to the profile).
    let visible = create_resource(&pool, "visible endpoint", "temper://ett/vis").await;
    home_resource(&pool, visible, context, profile).await;
    let private = create_resource(&pool, "private endpoint", "temper://ett/priv").await;

    let edge_id = Uuid::now_v7();
    let assert_event = insert_event(
        &pool,
        "relationship_asserted",
        entity,
        context,
        json!({"edge_id": edge_id, "weight": 1.0}),
        json!({}),
    )
    .await;
    // Home readable, source visible, target private.
    insert_edge(
        &pool,
        edge_id,
        visible,
        private,
        "kb_contexts",
        context,
        assert_event,
        false,
    )
    .await;

    // The edge's own property event rides the owner arm; the denial must cover it too.
    insert_event(
        &pool,
        "property_asserted",
        entity,
        context,
        json!({
            "owner": {"table": "kb_edges", "id": edge_id},
            "property_id": Uuid::now_v7(),
            "property_key": "facet",
            "value": {"k": "v"},
            "weight": 1.0
        }),
        json!({}),
    )
    .await;

    let rows = element_trail_edge(&pool, profile, edge_id).await;
    assert!(
        rows.is_empty(),
        "edge trail denied when an endpoint is private, despite a readable home — its \
         relationship and property events alike: {rows:?}"
    );
    assert_heads_match_trails(&pool).await;
}

/// Each conjunct of the edge gate denies on its own: a private SOURCE (target readable, home
/// readable) and an unreadable HOME (both endpoints readable) each empty the trail, while an edge
/// with all three readable shows it. Held for the batch by [`assert_heads_match_trails`], one
/// witness per conjunct (the private-target witness is the test above).
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn edge_trail_denied_by_a_private_source_or_an_unreadable_home(pool: sqlx::PgPool) {
    let reader = mk_profile(&pool, "ett-conj-reader").await;
    let other = mk_profile(&pool, "ett-conj-other").await;
    let entity = mk_entity(&pool, reader, "ett-conj-entity").await;
    let ctx = mk_owned_context(&pool, reader, "ett-conj-ctx").await;
    let other_ctx = mk_owned_context(&pool, other, "ett-conj-other-ctx").await;

    let a1 = create_resource(&pool, "conj a1", "temper://ett/conj/a1").await;
    let a2 = create_resource(&pool, "conj a2", "temper://ett/conj/a2").await;
    home_resource(&pool, a1, ctx, reader).await;
    home_resource(&pool, a2, ctx, reader).await;
    let private = create_resource(&pool, "conj private", "temper://ett/conj/p").await;
    home_resource(&pool, private, other_ctx, other).await;

    let edge = |source: Uuid, target: Uuid, home: Uuid| {
        let pool = pool.clone();
        async move {
            let id = Uuid::now_v7();
            let asserted = insert_event(
                &pool,
                "relationship_asserted",
                entity,
                home,
                json!({"edge_id": id, "weight": 1.0}),
                json!({}),
            )
            .await;
            insert_edge(
                &pool,
                id,
                source,
                target,
                "kb_contexts",
                home,
                asserted,
                false,
            )
            .await;
            id
        }
    };
    let private_source = edge(private, a1, ctx).await;
    let unreadable_home = edge(a1, a2, other_ctx).await;
    let readable = edge(a1, a2, ctx).await;

    assert!(element_trail_edge(&pool, reader, private_source)
        .await
        .is_empty());
    assert!(element_trail_edge(&pool, reader, unreadable_home)
        .await
        .is_empty());
    assert!(!element_trail_edge(&pool, reader, readable).await.is_empty());
    assert!(
        assert_heads_match_trails(&pool).await > 0,
        "the batch parity covers a readable trail"
    );
}

/// A soft-deleted endpoint denies the edge's trail — its property events too. This is what keeps
/// an erased resource's edge-owned facets out of every trail while resource erasure cut 1 leaves
/// the ledger untouched (`20260929040730`, D12): the husk is `is_active = false`, which
/// `resources_visible_to` never returns. FAILS IF: the owner arm reaches past the endpoint gate,
/// or the gate stops honouring the soft-delete floor.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn edge_trail_denied_when_an_endpoint_is_soft_deleted(pool: sqlx::PgPool) {
    let profile = mk_profile(&pool, "ett-husk").await;
    let entity = mk_entity(&pool, profile, "ett-husk-entity").await;
    let context = mk_owned_context(&pool, profile, "ett-husk-ctx").await;

    let src = create_resource(&pool, "live endpoint", "temper://ett/live").await;
    let tgt = create_resource(&pool, "deleted endpoint", "temper://ett/gone").await;
    home_resource(&pool, src, context, profile).await;
    home_resource(&pool, tgt, context, profile).await;

    let edge_id = Uuid::now_v7();
    let assert_event = insert_event(
        &pool,
        "relationship_asserted",
        entity,
        context,
        json!({"edge_id": edge_id, "weight": 1.0}),
        json!({}),
    )
    .await;
    insert_edge(
        &pool,
        edge_id,
        src,
        tgt,
        "kb_contexts",
        context,
        assert_event,
        false,
    )
    .await;
    insert_event(
        &pool,
        "property_asserted",
        entity,
        context,
        json!({
            "owner": {"table": "kb_edges", "id": edge_id},
            "property_id": Uuid::now_v7(),
            "property_key": "facet",
            "value": {"k": "the facet text"},
            "weight": 1.0
        }),
        json!({}),
    )
    .await;

    assert_eq!(
        element_trail_edge(&pool, profile, edge_id).await.len(),
        2,
        "control: both events are in the trail while the endpoint is live"
    );

    sqlx::query("UPDATE kb_resources SET is_active = false WHERE id = $1")
        .bind(tgt)
        .execute(&pool)
        .await
        .expect("soft delete");

    let rows = element_trail_edge(&pool, profile, edge_id).await;
    assert!(
        rows.is_empty(),
        "an edge touching a soft-deleted resource shows no trail, property events included: \
         {rows:?}"
    );
    assert_heads_match_trails(&pool).await;
}

/// N3: the trail carries the replay-sufficient `payload` and a humanized
/// `actor_name` through `event_service::element_trail` (not just the raw SQL
/// functions) — and `resource_created`'s heavy inline `blocks[]` is stripped
/// server-side before it rides in the response, while the rest of that
/// payload (e.g. `resource_id`) survives.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn node_trail_carries_payload_and_actor(pool: sqlx::PgPool) {
    let profile = mk_profile(&pool, "npt-tester").await;
    let entity = mk_entity(&pool, profile, "npt-actor").await;
    let context = mk_owned_context(&pool, profile, "npt-context").await;

    let resource = create_resource(&pool, "npt resource", "temper://npt/resource").await;
    home_resource(&pool, resource, context, profile).await;

    insert_event(
        &pool,
        "resource_created",
        entity,
        context,
        json!({
            "resource_id": resource,
            "doc_type": "note",
            "blocks": [{"seq": 0, "content": "heavy inline content that should not ride the trail"}],
        }),
        json!({}),
    )
    .await;

    insert_event(
        &pool,
        "property_set",
        entity,
        context,
        json!({
            "owner": {"table": "kb_resources", "id": resource},
            "property_key": "temper-stage",
            "value": "done",
        }),
        json!({}),
    )
    .await;

    let trail = element_trail(&pool, ProfileId::from(profile), ElementKind::Node, resource)
        .await
        .expect("element_trail");

    let prop = trail
        .events
        .iter()
        .find(|e| e.kind == "property_set")
        .expect("property_set event present");
    assert_eq!(prop.payload["property_key"], json!("temper-stage"));
    assert!(
        !prop.actor_name.is_empty(),
        "actor_name is the humanized emitter name: {prop:?}"
    );
    assert_eq!(prop.actor_name, "npt-actor");

    let created = trail
        .events
        .iter()
        .find(|e| e.kind == "resource_created")
        .expect("resource_created event present");
    assert!(
        created.payload.get("blocks").is_none(),
        "blocks must be trimmed from resource_created payload: {created:?}"
    );
    assert_eq!(
        created.payload["resource_id"],
        json!(resource),
        "non-blocks fields survive trimming: {created:?}"
    );
    assert!(
        assert_heads_match_trails(&pool).await > 0,
        "the batch parity covers a readable trail"
    );
}

/// **Webhook deliveries are on no trail.** A `webhook_received` event is `domain`-category and
/// anchored, and its payload can carry a `resource_id` or an `edge_id` (a delivery quoting the
/// element it concerns), so only the type exclusion keeps it out. Each webhook event here is the
/// newest by id on its element. FAILS IF the single node or edge trail reports it, or the batch
/// position read ends on it rather than on the element's own newest event.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn webhook_received_is_on_no_trail_and_no_batch_position(pool: sqlx::PgPool) {
    let profile = mk_profile(&pool, "wh-tester").await;
    let entity = mk_entity(&pool, profile, "wh-entity").await;
    let context = mk_owned_context(&pool, profile, "wh-context").await;
    let src = create_resource(&pool, "wh-src", "temper://wh/src").await;
    let tgt = create_resource(&pool, "wh-tgt", "temper://wh/tgt").await;
    home_resource(&pool, src, context, profile).await;
    home_resource(&pool, tgt, context, profile).await;

    let node_event = insert_event(
        &pool,
        "property_set",
        entity,
        context,
        json!({"owner": {"table": "kb_resources", "id": src}, "property_key": "status"}),
        json!({}),
    )
    .await;
    let edge_id = Uuid::now_v7();
    let edge_event = insert_event(
        &pool,
        "relationship_asserted",
        entity,
        context,
        json!({"edge_id": edge_id, "weight": 1.0}),
        json!({}),
    )
    .await;
    insert_edge(
        &pool,
        edge_id,
        src,
        tgt,
        "kb_contexts",
        context,
        edge_event,
        false,
    )
    .await;
    let node_webhook = insert_event(
        &pool,
        "webhook_received",
        entity,
        context,
        json!({"resource_id": src}),
        json!({}),
    )
    .await;
    let edge_webhook = insert_event(
        &pool,
        "webhook_received",
        entity,
        context,
        json!({"edge_id": edge_id}),
        json!({}),
    )
    .await;
    assert!(node_webhook > node_event && edge_webhook > edge_event);

    let node_trail: Vec<Uuid> = element_trail_node(&pool, profile, src)
        .await
        .iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(
        node_trail,
        vec![node_event],
        "the node trail omits the webhook"
    );
    let edge_trail: Vec<Uuid> = element_trail_edge(&pool, profile, edge_id)
        .await
        .iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(
        edge_trail,
        vec![edge_event],
        "the edge trail omits the webhook"
    );

    let mut heads = sqlx::query_as::<_, (String, Uuid, Uuid)>(
        "SELECT element_kind, element_id, event_id \
           FROM element_trail_heads($1, ARRAY[$2]::uuid[], ARRAY[$3]::uuid[])",
    )
    .bind(profile)
    .bind(src)
    .bind(edge_id)
    .fetch_all(&pool)
    .await
    .expect("element_trail_heads");
    heads.sort();
    assert_eq!(
        heads,
        vec![
            ("edge".to_string(), edge_id, edge_event),
            ("node".to_string(), src, node_event),
        ],
        "the batch ends on each element's own newest event, never on a webhook"
    );
    assert!(
        assert_heads_match_trails(&pool).await > 0,
        "the batch parity covers a readable trail"
    );
}
