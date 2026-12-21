#![cfg(feature = "test-db")]
//! Which acts move a resource's event trail: an edge is its own element, so asserting,
//! faceting and retracting an edge that touches a resource leave that resource's trail where it
//! was, and move the edge's.
//!
//! `element_trail_node` gathers a resource's events by payload key (`resource_id`, an `owner`
//! naming the resource, or a `block_id` of one of its blocks). An edge's events carry `edge_id`,
//! `source` and `target`, and an edge facet's `owner` names `kb_edges`, so none of them is on an
//! endpoint's trail. A caller that records a resource's trail position (its last event id and
//! event count) as "the version I read" relies on this: the docs of the trail read and the
//! coordinating-through-records skill say so. The read here is `event_service::element_trail`,
//! the one the API route, the CLI and MCP share.

mod edge_erasure;

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use temper_core::types::element_trail::{ElementKind, EventTrail};
use temper_core::types::ids::ProfileId;
use temper_services::services::event_service;

use edge_erasure::{authored, edge, facet, fold, resource, world, World};

async fn trail(pool: &PgPool, w: &World, kind: ElementKind, id: Uuid) -> EventTrail {
    event_service::element_trail(pool, ProfileId::from(w.profile), kind, id)
        .await
        .expect("the trail read")
}

/// The position a caller records: the last event id and the event count.
fn position(t: &EventTrail) -> (Option<Uuid>, usize) {
    (t.events.last().map(|e| e.event_id), t.events.len())
}

fn kinds(t: &EventTrail) -> Vec<&str> {
    t.events.iter().map(|e| e.kind.as_str()).collect()
}

/// FAILS IF an edge's assert, facet or retract lands on either endpoint's trail, or if the edge's
/// own trail does not move with each of them.
#[sqlx::test(migrator = "temper_substrate::MIGRATOR")]
async fn an_edge_act_moves_the_edge_trail_and_leaves_its_endpoints_trails(pool: PgPool) {
    let w = world(&pool).await;
    let a = resource(&pool, &w, "a").await;
    let b = resource(&pool, &w, "b").await;

    let a_before = trail(&pool, &w, ElementKind::Node, a.uuid()).await;
    let b_before = trail(&pool, &w, ElementKind::Node, b.uuid()).await;
    assert!(
        !a_before.events.is_empty() && !b_before.events.is_empty(),
        "each resource's trail holds its creation, so a position exists to compare"
    );

    let e = edge(&pool, &w, a, b, "a leads to b", authored("fixture")).await;
    facet(&pool, &w, e, json!({ "status": "checked" })).await;
    fold(&pool, &w, e).await;

    let a_after = trail(&pool, &w, ElementKind::Node, a.uuid()).await;
    let b_after = trail(&pool, &w, ElementKind::Node, b.uuid()).await;
    assert_eq!(
        position(&a_after),
        position(&a_before),
        "the source's trail does not move: {:?}",
        kinds(&a_after)
    );
    assert_eq!(
        position(&b_after),
        position(&b_before),
        "the target's trail does not move: {:?}",
        kinds(&b_after)
    );

    let edge_trail = trail(&pool, &w, ElementKind::Edge, e.uuid()).await;
    assert_eq!(
        kinds(&edge_trail),
        [
            "relationship_asserted",
            "property_asserted",
            "relationship_folded"
        ],
        "the edge's own trail moves with its assert, its facet and its retract"
    );
}
