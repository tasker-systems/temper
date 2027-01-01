//! [`crate::replay::last_materialize_event`] against the payload-only probe, over every act shape
//! a writer has produced and generated ones none has, and the witnesses of what it reads: the
//! anchor's own index rows, and no payload older than its answer.

use crate::events::{fire, SeedAction};
use crate::ids::{CogmapId, ContextId, EntityId, EventId, LensId};
use crate::replay::{last_materialize_event, LAST_MATERIALIZE_EVENT_SQL};
use serde_json::json;
use sqlx::{PgPool, Row};
use temper_core::types::home::HomeAnchor;
use uuid::Uuid;

/// The probe on payload keys alone: the reference answer. It reads every act on the ledger, so it
/// is the answer the anchor-scoped probe must reproduce, never a query to run against a large one.
const PAYLOAD_PROBE_SQL: &str =
    "SELECT e.id FROM kb_events e JOIN kb_event_types et ON et.id = e.event_type_id \
     WHERE et.name = 'region_materialized' \
       AND (e.payload->>'lens_id')::uuid = $2 \
       AND ( (e.payload->>'home_anchor_id')::uuid = $1 \
          OR (e.payload->>'cogmap_id')::uuid = $1 ) \
       AND ($3::uuid IS NULL OR e.id < $3) \
     ORDER BY e.id DESC LIMIT 1";

/// [`LAST_MATERIALIZE_EVENT_SQL`]'s conditions in one `WHERE`: the same answer over any rows, at the
/// cost of opening every act's payload.
const SINGLE_WHERE_PROBE_SQL: &str =
    "SELECT e.id FROM kb_events e JOIN kb_event_types et ON et.id = e.event_type_id \
     WHERE et.name = 'region_materialized' \
       AND e.producing_anchor_table = $4 AND e.producing_anchor_id = $1 \
       AND (e.payload->>'lens_id')::uuid = $2 \
       AND ( (e.payload->>'home_anchor_id')::uuid = $1 \
          OR (e.payload->>'cogmap_id')::uuid = $1 ) \
       AND ($3::uuid IS NULL OR e.id < $3) \
     ORDER BY e.id DESC LIMIT 1";

/// Acts whose payload names an anchor other than the one they are produced on — the rows the
/// anchor-scoped probe would miss. The writers must leave this at zero.
const ACTS_NAMING_ANOTHER_ANCHOR_SQL: &str =
    "SELECT count(*) FROM kb_events e JOIN kb_event_types et ON et.id = e.event_type_id \
     CROSS JOIN LATERAL jsonb_to_record(e.payload) \
           AS r(home_anchor_table text, home_anchor_id uuid, cogmap_id uuid) \
     WHERE et.name = 'region_materialized' \
       AND (e.producing_anchor_id IS NULL \
            OR (r.home_anchor_id IS NOT NULL \
                AND (e.producing_anchor_id, e.producing_anchor_table) \
                    IS DISTINCT FROM (r.home_anchor_id, r.home_anchor_table)) \
            OR (r.cogmap_id IS NOT NULL \
                AND (e.producing_anchor_id, e.producing_anchor_table) \
                    IS DISTINCT FROM (r.cogmap_id, 'kb_cogmaps')))";

async fn payload_probe(
    pool: &PgPool,
    anchor: HomeAnchor,
    lens: Uuid,
    before: Option<Uuid>,
) -> Option<Uuid> {
    sqlx::query_scalar(PAYLOAD_PROBE_SQL)
        .bind(anchor.uuid())
        .bind(lens)
        .bind(before)
        .fetch_optional(pool)
        .await
        .expect("payload probe")
}

async fn system_emitter(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM kb_entities WHERE name = 'system' ORDER BY id LIMIT 1")
        .fetch_one(pool)
        .await
        .expect("seeded system entity")
}

/// An act as the region producer writes it today: `fire(SeedAction::Materialize)`.
async fn current_act(pool: &PgPool, anchor: HomeAnchor, lens: Uuid, emitter: Uuid) -> Uuid {
    let mut conn = pool.acquire().await.expect("connection");
    fire(
        &mut conn,
        SeedAction::Materialize {
            anchor,
            lens: LensId::from(lens),
            watermark: EventId::from(Uuid::now_v7()),
            membership_fingerprint: "fp",
            region_ids: &[],
            telos: None,
            emitter: EntityId::from(emitter),
        },
    )
    .await
    .expect("fire materialize")
    .materialize_event()
    .expect("materialize event")
    .uuid()
}

/// An act in the payload shape written before the anchor pair existed: `cogmap_id`, no pair,
/// through `region_materialize`, which anchors it at `('kb_cogmaps', cogmap_id)` as the first
/// writer did.
async fn cogmap_only_act(pool: &PgPool, cogmap: Uuid, lens: Uuid, emitter: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT region_materialize($1, $2)")
        .bind(json!({
            "cogmap_id": cogmap,
            "lens_id": lens,
            "watermark_event_id": Uuid::now_v7(),
            "membership_fingerprint": "fp",
            "region_ids": [],
        }))
        .bind(emitter)
        .fetch_one(pool)
        .await
        .expect("region_materialize (cogmap_id only)")
}

/// A non-act event on the anchor, so "newest" and "before" fall between unrelated rows.
async fn other_event(pool: &PgPool, anchor: HomeAnchor, emitter: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT _event_append('resource_created', $1, $2, $3, '{}'::jsonb)")
        .bind(emitter)
        .bind(anchor.table())
        .bind(anchor.uuid())
        .fetch_one(pool)
        .await
        .expect("_event_append")
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn the_anchor_scoped_probe_answers_as_the_payload_probe(pool: PgPool) {
    let emitter = system_emitter(&pool).await;
    let map_a = HomeAnchor::Cogmap(CogmapId::from(Uuid::now_v7()));
    let map_b = HomeAnchor::Cogmap(CogmapId::from(Uuid::now_v7()));
    let ctx_a = HomeAnchor::Context(ContextId::from(Uuid::now_v7()));
    let ctx_b = HomeAnchor::Context(ContextId::from(Uuid::now_v7()));
    let (l1, l2, l3) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());

    // Interleaved across anchors and lenses, cogmap_id-only acts first as on the ledger.
    let mut ids = Vec::new();
    let old_a1 = cogmap_only_act(&pool, map_a.uuid(), l1, emitter).await;
    ids.push(old_a1);
    ids.push(other_event(&pool, map_a, emitter).await);
    ids.push(cogmap_only_act(&pool, map_a.uuid(), l2, emitter).await);
    let old_b1 = cogmap_only_act(&pool, map_b.uuid(), l1, emitter).await;
    ids.push(old_b1);
    let ctx_a1_first = current_act(&pool, ctx_a, l1, emitter).await;
    ids.push(ctx_a1_first);
    let old_a1_last = cogmap_only_act(&pool, map_a.uuid(), l1, emitter).await;
    ids.push(old_a1_last);
    let new_a1 = current_act(&pool, map_a, l1, emitter).await;
    ids.push(new_a1);
    ids.push(other_event(&pool, ctx_a, emitter).await);
    ids.push(current_act(&pool, ctx_a, l2, emitter).await);
    ids.push(current_act(&pool, map_b, l2, emitter).await);
    ids.push(current_act(&pool, ctx_b, l1, emitter).await);
    ids.push(current_act(&pool, map_a, l2, emitter).await);
    let ctx_a1_last = current_act(&pool, ctx_a, l1, emitter).await;
    ids.push(ctx_a1_last);
    ids.push(other_event(&pool, map_b, emitter).await);

    let unseen_map = HomeAnchor::Cogmap(CogmapId::from(Uuid::now_v7()));
    let unseen_ctx = HomeAnchor::Context(ContextId::from(Uuid::now_v7()));
    let anchors = [map_a, map_b, ctx_a, ctx_b, unseen_map, unseen_ctx];
    let befores: Vec<Option<Uuid>> = std::iter::once(None)
        .chain(std::iter::once(Some(Uuid::nil())))
        .chain(ids.iter().copied().map(Some))
        .collect();

    let mut answered = 0;
    for anchor in anchors {
        for lens in [l1, l2, l3] {
            for &before in &befores {
                let expected = payload_probe(&pool, anchor, lens, before).await;
                let got = last_materialize_event(&pool, anchor, lens, before)
                    .await
                    .expect("last_materialize_event");
                assert_eq!(
                    got, expected,
                    "anchor {anchor:?}, lens {lens}, before {before:?}"
                );
                answered += usize::from(got.is_some());
            }
        }
    }
    assert!(answered > 0, "the grid must include answered lookups");

    // The premise the grid cannot reach: a payload key naming another anchor would match the
    // payload probe for that anchor and not the scoped one. Neither writer produces one.
    let elsewhere: i64 = sqlx::query_scalar(ACTS_NAMING_ANOTHER_ANCHOR_SQL)
        .fetch_one(&pool)
        .await
        .expect("acts naming another anchor");
    assert_eq!(elsewhere, 0, "an act names an anchor it is not produced on");

    // The grid crosses both payload shapes on one anchor and lens.
    let probe = |anchor, lens, before| last_materialize_event(&pool, anchor, lens, before);
    assert_eq!(probe(map_a, l1, None).await.unwrap(), Some(new_a1));
    assert_eq!(
        probe(map_a, l1, Some(new_a1)).await.unwrap(),
        Some(old_a1_last)
    );
    assert_eq!(
        probe(map_a, l1, Some(old_a1_last)).await.unwrap(),
        Some(old_a1)
    );
    assert_eq!(probe(map_b, l1, None).await.unwrap(), Some(old_b1));
    assert_eq!(probe(ctx_a, l1, None).await.unwrap(), Some(ctx_a1_last));
    assert_eq!(
        probe(ctx_a, l1, Some(ctx_a1_last)).await.unwrap(),
        Some(ctx_a1_first)
    );
    assert_eq!(probe(map_a, l3, None).await.unwrap(), None);
}

/// Walks an `EXPLAIN (FORMAT JSON)` plan for a node whose index condition names the producing
/// anchor — the probe reading this anchor's index rows rather than every act's payload.
fn reads_anchor_index_rows(node: &serde_json::Value) -> bool {
    let cond = node
        .get("Index Cond")
        .and_then(|c| c.as_str())
        .unwrap_or("");
    cond.contains("producing_anchor_id")
        || node
            .get("Plans")
            .and_then(|p| p.as_array())
            .is_some_and(|plans| plans.iter().any(reads_anchor_index_rows))
}

/// The probe's predicate admits an index condition on the producing anchor, in the generic plan a
/// prepared statement would settle on (`EXPLAIN (GENERIC_PLAN)`) and in the custom plans its bound
/// values give. `enable_seqscan = off` makes a test-sized ledger show which indexes the predicate
/// can use; which plan a large ledger picks is measured separately, not here.
#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn the_probe_is_answered_from_the_anchors_index_rows(pool: PgPool) {
    let emitter = system_emitter(&pool).await;
    let ctx = HomeAnchor::Context(ContextId::from(Uuid::now_v7()));
    let lens = Uuid::now_v7();
    current_act(&pool, ctx, lens, emitter).await;
    sqlx::query("ANALYZE kb_events")
        .execute(&pool)
        .await
        .expect("analyze");

    let mut conn = pool.acquire().await.expect("connection");
    sqlx::query("SET enable_seqscan = off")
        .execute(&mut *conn)
        .await
        .expect("enable_seqscan");

    // Over the simple protocol: an unbound statement is the point of a generic plan.
    let generic: serde_json::Value = sqlx::raw_sql(&format!(
        "EXPLAIN (FORMAT JSON, GENERIC_PLAN) {LAST_MATERIALIZE_EVENT_SQL}"
    ))
    .fetch_one(&mut *conn)
    .await
    .expect("explain generic")
    .get(0);
    assert!(
        generic.to_string().contains("$1"),
        "a generic plan keeps its parameters: {generic:#}"
    );
    assert!(
        reads_anchor_index_rows(&generic[0]["Plan"]),
        "generic plan: no index condition on the producing anchor in {generic:#}"
    );

    for before in [None, Some(Uuid::now_v7())] {
        let custom: serde_json::Value = sqlx::query_scalar(&format!(
            "EXPLAIN (FORMAT JSON) {LAST_MATERIALIZE_EVENT_SQL}"
        ))
        .bind(ctx.uuid())
        .bind(lens)
        .bind(before)
        .bind(ctx.table())
        .fetch_one(&mut *conn)
        .await
        .expect("explain custom");
        assert!(
            custom.to_string().contains(&ctx.uuid().to_string()),
            "a custom plan is planned with its bound anchor: {custom:#}"
        );
        assert!(
            reads_anchor_index_rows(&custom[0]["Plan"]),
            "custom plan, before {before:?}: no index condition on the producing anchor in {custom:#}"
        );
    }
}

/// Over generated acts of every payload shape, including shapes no writer produces (no lens, no
/// anchor key, another anchor's key, one id used by a context and a cogmap), the probe answers as
/// its conditions do in one `WHERE`, for every anchor, lens and bound, in both plan modes.
#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn the_probe_answers_as_its_conditions_do_in_one_where(pool: PgPool) {
    let emitter = system_emitter(&pool).await;
    let ids: Vec<Uuid> = (0..3).map(|_| Uuid::now_v7()).collect();
    let lenses: Vec<Uuid> = (0..3).map(|_| Uuid::now_v7()).collect();
    let mut conn = pool.acquire().await.expect("connection");

    // Each dimension cycles at its own period, so the shapes cross. The third lens is never used.
    sqlx::query(
        "SELECT _event_append( \
             CASE WHEN i % 5 = 0 THEN 'resource_created' ELSE 'region_materialized' END, \
             $1, \
             CASE WHEN i % 2 = 0 THEN 'kb_contexts' ELSE 'kb_cogmaps' END, \
             $2[1 + i % 3], \
             CASE i % 7 WHEN 0 THEN '{}'::jsonb \
                        WHEN 1 THEN '{\"lens_id\": null}'::jsonb \
                        ELSE jsonb_build_object('lens_id', $3[1 + (i / 3) % 2]) END \
             || CASE i % 11 WHEN 0 THEN '{}'::jsonb \
                            WHEN 1 THEN jsonb_build_object('home_anchor_id', $2[1 + (i + 1) % 3]) \
                            WHEN 2 THEN jsonb_build_object('home_anchor_id', $2[1 + (i + 1) % 3], \
                                                           'cogmap_id', $2[1 + i % 3]) \
                            WHEN 3 THEN jsonb_build_object('cogmap_id', $2[1 + i % 3]) \
                            ELSE jsonb_build_object('home_anchor_id', $2[1 + i % 3]) END) \
           FROM generate_series(1, 300) i",
    )
    .bind(emitter)
    .bind(&ids)
    .bind(&lenses)
    .execute(&mut *conn)
    .await
    .expect("generated acts");

    for mode in ["force_custom_plan", "force_generic_plan"] {
        sqlx::raw_sql(&format!("SET plan_cache_mode = {mode}"))
            .execute(&mut *conn)
            .await
            .expect("plan_cache_mode");
        // Every event is a bound, and none is one too; each row is one lookup by both probes.
        let (asked, answered, differing): (i64, i64, i64) = sqlx::query_as(&format!(
            "SELECT count(*), count(probe.id), \
                    count(*) FILTER (WHERE probe.id IS DISTINCT FROM reference.id) \
               FROM unnest($1::uuid[]) a(id) \
              CROSS JOIN unnest(ARRAY['kb_contexts', 'kb_cogmaps']) t(name) \
              CROSS JOIN unnest($2::uuid[]) l(id) \
              CROSS JOIN (SELECT id FROM kb_events UNION ALL SELECT NULL) b(id) \
               LEFT JOIN LATERAL ({}) probe ON true \
               LEFT JOIN LATERAL ({}) reference ON true",
            correlated(LAST_MATERIALIZE_EVENT_SQL),
            correlated(SINGLE_WHERE_PROBE_SQL),
        ))
        .bind(&ids)
        .bind(&lenses)
        .fetch_one(&mut *conn)
        .await
        .expect("compare probes");
        assert_eq!(
            differing, 0,
            "{mode}: {differing} of {asked} lookups differ"
        );
        assert!(
            0 < answered && answered < asked,
            "{mode}: the grid must hold answered and unanswered lookups: {answered} of {asked}"
        );
    }
}

/// A probe's text with its parameters named as the comparison's columns.
fn correlated(probe: &str) -> String {
    probe
        .replace("$1", "a.id")
        .replace("$2", "l.id")
        .replace("$3", "b.id")
        .replace("$4", "t.name")
}

/// The probe opens no payload older than its answer, whichever way it is planned. Every act here
/// stores its payload out of line, where opening one reads at least one page of its own, so a probe
/// that tests them all reads more pages than there are acts.
#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn the_probe_opens_no_payload_older_than_its_answer(pool: PgPool) {
    const ACTS: i64 = 100;
    let emitter = system_emitter(&pool).await;
    let ctx = HomeAnchor::Context(ContextId::from(Uuid::now_v7()));
    let lens = Uuid::now_v7();
    sqlx::query(
        "SELECT _event_append('region_materialized', $1, $2, $3, jsonb_build_object( \
             'home_anchor_table', $2, 'home_anchor_id', $3, 'lens_id', $4::uuid, \
             'region_ids', (SELECT jsonb_agg(gen_random_uuid()) \
                              FROM generate_series(1, 400) WHERE i > 0))) \
           FROM generate_series(1, $5) i",
    )
    .bind(emitter)
    .bind(ctx.table())
    .bind(ctx.uuid())
    .bind(lens)
    .bind(ACTS)
    .execute(&pool)
    .await
    .expect("acts with long region lists");
    let newest = last_materialize_event(&pool, ctx, lens, None)
        .await
        .expect("last_materialize_event")
        .expect("an act");

    let mut conn = pool.acquire().await.expect("connection");
    for analyzed in [false, true] {
        if analyzed {
            sqlx::raw_sql("ANALYZE kb_events")
                .execute(&mut *conn)
                .await
                .expect("analyze");
        }
        for mode in ["force_custom_plan", "force_generic_plan"] {
            for before in [None, Some(newest)] {
                let case = format!("{mode}, analyzed {analyzed}, before {before:?}");
                let probe = pages_read(
                    &mut conn,
                    LAST_MATERIALIZE_EVENT_SQL,
                    mode,
                    ctx,
                    lens,
                    before,
                )
                .await;
                assert!(probe < ACTS, "{case}: {probe} pages for {ACTS} acts");
                // The bound means something only while opening every payload would break it.
                let every_payload =
                    pages_read(&mut conn, SINGLE_WHERE_PROBE_SQL, mode, ctx, lens, before).await;
                assert!(
                    every_payload > ACTS,
                    "{case}: opening every payload read only {every_payload} pages"
                );
            }
        }
    }
}

/// The pages `probe` touches, in memory or not, when executed as a prepared statement under `mode`.
/// Lookups of the event type are left out: how often a plan repeats them says nothing about payloads.
async fn pages_read(
    conn: &mut sqlx::PgConnection,
    probe: &str,
    mode: &str,
    anchor: HomeAnchor,
    lens: Uuid,
    before: Option<Uuid>,
) -> i64 {
    let before = before.map_or("NULL".to_owned(), |id| format!("'{id}'"));
    sqlx::raw_sql(&format!(
        "SET plan_cache_mode = {mode}; PREPARE probe (uuid, uuid, uuid, text) AS {probe}"
    ))
    .execute(&mut *conn)
    .await
    .expect("prepare");
    let plan: serde_json::Value = sqlx::raw_sql(&format!(
        "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) EXECUTE probe ('{}', '{lens}', {before}, '{}')",
        anchor.uuid(),
        anchor.table(),
    ))
    .fetch_one(&mut *conn)
    .await
    .expect("explain analyze")
    .get(0);
    sqlx::raw_sql("DEALLOCATE probe")
        .execute(&mut *conn)
        .await
        .expect("deallocate");
    node_pages(&plan[0]["Plan"]) - event_type_pages(&plan[0]["Plan"])
}

/// A plan node's pages, which include its children's.
fn node_pages(node: &serde_json::Value) -> i64 {
    ["Shared Hit Blocks", "Shared Read Blocks"]
        .iter()
        .map(|key| {
            node[key]
                .as_i64()
                .unwrap_or_else(|| panic!("no {key} in {node:#}"))
        })
        .sum()
}

/// The pages a plan spends scanning `kb_event_types`.
fn event_type_pages(node: &serde_json::Value) -> i64 {
    if node["Relation Name"] == "kb_event_types" {
        return node_pages(node);
    }
    node["Plans"]
        .as_array()
        .map_or(0, |plans| plans.iter().map(event_type_pages).sum())
}
