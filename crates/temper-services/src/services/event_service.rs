use sqlx::PgPool;
use uuid::Uuid;

use std::collections::HashMap;

use crate::error::{ApiError, ApiResult};
use temper_core::types::element_trail::{
    ElementEvent, ElementKind, ElementPosition, ElementPositionEntry, ElementRef, EventTrail,
    MAX_ELEMENT_POSITIONS,
};
use temper_core::types::ids::{ContextId, ProfileId};

/// The most recent event id produced against a context the profile can read. Returns `None` when the
/// context has no events the profile may see. Post-collapse events anchor via `producing_anchor` (no
/// `kb_context_id`/`profile_id`/`resource_id` columns); the cursor is the context's own event stream,
/// gated by the canonical context read predicate.
///
/// This gate used to be an inline `EXISTS` over `kb_team_members` — the narrowest of the six copies of
/// the context-read rule that `20260712000010` collapsed. It ignored context shares and explicit
/// read-grants entirely, so a profile who could read a context by either route still got `None` here.
///
/// It moves only on what the change feed would serve the reader (owner ruling 2026-11-06,
/// migration 20261117000040, `context_cursor`): never on an admin act's events, a connection's
/// traffic, the region producer's bookkeeping, a withheld deletion record, or an edge whose
/// endpoints the reader cannot both read. Otherwise its uuidv7 would date what the feed withholds,
/// an erasure first among them. It reads newest-first by `occurred_at` over at most
/// `_feed_scan_budget()` events, and answers `None` when none of them would be served.
pub async fn latest_event_id_for_context(
    pool: &PgPool,
    profile_id: ProfileId,
    kb_context_id: ContextId,
) -> ApiResult<Option<Uuid>> {
    let id = sqlx::query_scalar!(
        r#"SELECT context_cursor($1, $2) AS "id: Uuid""#,
        *profile_id,
        *kb_context_id,
    )
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// One row from an element-trail SQL function (`element_trail_edge`/`_node`).
/// Both functions share this exact column set.
struct ElementEventRow {
    event_id: Uuid,
    kind: String,
    actor_entity_id: Uuid,
    actor_name: String,
    occurred_at: chrono::DateTime<chrono::Utc>,
    metadata: serde_json::Value,
    payload: serde_json::Value,
    correlation_id: Option<Uuid>,
}

/// Strip heavy inline fields from a payload before it rides in the trail response.
/// `resource_created` embeds the full `blocks[]` (content) — useless in a trail and
/// potentially large — so drop it; the summary still shows title/doc_type.
fn trim_payload(kind: &str, mut payload: serde_json::Value) -> serde_json::Value {
    if kind == "resource_created" {
        if let Some(obj) = payload.as_object_mut() {
            obj.remove("blocks");
        }
    }
    payload
}

/// R5 element event-trail: the time-ordered history of events for a single node
/// (resource) or edge. Visibility is gated inside the SQL functions — edges enforce
/// `anchor_readable_by_profile(home)` AND `endpoint_readable_by_profile(source/target)`
/// (the full `edges_visible_to` predicate minus the folded filter, so a folded edge
/// still shows its trail); nodes gate via `resources_visible_to`. An
/// unreadable/nonexistent element yields an empty trail rather than an error.
///
/// The two element kinds dispatch to two SEPARATE static `query_as!` calls (not one
/// query with an interpolated function name): each query is compile-time-checked
/// against the schema and its visibility gate is greppable at the call site.
pub async fn element_trail(
    pool: &PgPool,
    profile_id: ProfileId,
    kind: ElementKind,
    element_id: Uuid,
) -> ApiResult<EventTrail> {
    let rows = match kind {
        ElementKind::Edge => {
            sqlx::query_as!(
                ElementEventRow,
                r#"SELECT event_id AS "event_id!", kind AS "kind!",
                          actor_entity_id AS "actor_entity_id!", actor_name AS "actor_name!",
                          occurred_at AS "occurred_at!", metadata AS "metadata!",
                          payload AS "payload!", correlation_id
                     FROM element_trail_edge($1, $2)"#,
                *profile_id,
                element_id,
            )
            .fetch_all(pool)
            .await?
        }
        ElementKind::Node => {
            sqlx::query_as!(
                ElementEventRow,
                r#"SELECT event_id AS "event_id!", kind AS "kind!",
                          actor_entity_id AS "actor_entity_id!", actor_name AS "actor_name!",
                          occurred_at AS "occurred_at!", metadata AS "metadata!",
                          payload AS "payload!", correlation_id
                     FROM element_trail_node($1, $2)"#,
                *profile_id,
                element_id,
            )
            .fetch_all(pool)
            .await?
        }
    };

    let events = rows
        .into_iter()
        .map(|row| {
            // metadata is AgentAuthorship-shaped for agent acts, {} for system acts.
            // The band is the bare lowercase string under `confidence` (NOT `confidence_band`).
            let confidence = row
                .metadata
                .get("confidence")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            ElementEvent {
                event_id: row.event_id,
                actor_entity_id: row.actor_entity_id,
                actor_name: row.actor_name,
                occurred_at: row.occurred_at.to_rfc3339(),
                confidence,
                correlation_id: row.correlation_id,
                payload: trim_payload(&row.kind, row.payload),
                kind: row.kind,
            }
        })
        .collect();

    Ok(EventTrail {
        element_kind: kind,
        element_id,
        events,
    })
}

/// The newest event position of each requested element: one entry per requested element, in
/// request order, each the last event [`element_trail`] would show this profile for it, or `None`
/// where that trail is empty (absent, unreadable, or no event the reader may see — one answer, as
/// on the single read). A duplicate is answered at each occurrence.
///
/// One statement for the whole batch (`element_trail_heads`, migration
/// 20261221000010): the reader's visible set is computed once, not once per element, under the
/// same gates as `element_trail_node` / `element_trail_edge`.
///
/// More than [`MAX_ELEMENT_POSITIONS`] elements is a bad request, refused before any read.
pub async fn element_positions(
    pool: &PgPool,
    profile_id: ProfileId,
    elements: &[ElementRef],
) -> ApiResult<Vec<ElementPositionEntry>> {
    if elements.len() > MAX_ELEMENT_POSITIONS {
        return Err(ApiError::BadRequest(format!(
            "elements may name at most {MAX_ELEMENT_POSITIONS} elements; this names {}",
            elements.len()
        )));
    }
    if elements.is_empty() {
        return Ok(Vec::new());
    }
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for e in elements {
        match e.kind {
            ElementKind::Node => nodes.push(e.id),
            ElementKind::Edge => edges.push(e.id),
        }
    }

    let rows = sqlx::query!(
        r#"SELECT element_kind AS "element_kind!", element_id AS "element_id!",
                  event_id AS "event_id!", kind AS "kind!", occurred_at AS "occurred_at!"
             FROM element_trail_heads($1, $2, $3)"#,
        *profile_id,
        &nodes,
        &edges,
    )
    .fetch_all(pool)
    .await?;

    let mut heads: HashMap<ElementRef, ElementPosition> = HashMap::with_capacity(rows.len());
    for row in rows {
        let kind = match row.element_kind.as_str() {
            "node" => ElementKind::Node,
            "edge" => ElementKind::Edge,
            other => {
                return Err(ApiError::Internal(format!(
                    "element_trail_heads answered an unknown element kind {other:?}"
                )))
            }
        };
        heads.insert(
            ElementRef {
                kind,
                id: row.element_id,
            },
            ElementPosition {
                event_id: row.event_id,
                kind: row.kind,
                occurred_at: row.occurred_at.to_rfc3339(),
            },
        );
    }

    Ok(elements
        .iter()
        .map(|e| ElementPositionEntry {
            element_kind: e.kind,
            element_id: e.id,
            newest: heads.get(e).cloned(),
        })
        .collect())
}
