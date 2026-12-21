//! R5 element event-trail: a time-ordered history of events for a single graph
//! element (a node/resource, or an edge). Carries the canonical event-type
//! **string** (`kb_event_types.name`) on the wire, not the substrate `EventKind`
//! (Copy-only/no-serde, and lives in the wrong crate for this boundary).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Which element a trail belongs to.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "element_trail.ts"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "mcp", schemars(inline))]
#[serde(rename_all = "snake_case")]
pub enum ElementKind {
    Node,
    Edge,
}

/// A single event on an element's timeline.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "element_trail.ts"))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ElementEvent {
    pub event_id: Uuid,
    /// Canonical event-type name (kb_event_types.name), e.g. "relationship_asserted".
    pub kind: String,
    /// The authoring agent entity (kb_events.emitter_entity_id).
    pub actor_entity_id: Uuid,
    /// Humanized actor name (kb_entities.name for the emitter entity).
    pub actor_name: String,
    /// ISO-8601 emission time (kb_events.occurred_at).
    pub occurred_at: String,
    /// ConfidenceBand from event metadata, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
    /// The batch/act correlation id the event ran under (`kb_events.correlation_id`) — the
    /// key that pairs a receipt with the trail events it named. A batch act carries the
    /// batch's id; an act that threaded no correlation self-roots and carries its OWN event
    /// id. NULL only on rows predating correlation threading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<Uuid>,
    /// The event's replay-sufficient payload (kb_events.payload). Schemaless per
    /// event-type; the UI renders it as an expandable key/value block. `resource_created`
    /// has its heavy inline `blocks` array stripped server-side.
    pub payload: serde_json::Value,
}

/// A time-ordered event trail for one node or edge.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "element_trail.ts"))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct EventTrail {
    pub element_kind: ElementKind,
    pub element_id: Uuid,
    pub events: Vec<ElementEvent>,
}

/// The most elements one [`ElementPositionsRequest`] may name, duplicates counted. A request over
/// it is refused whole (`400`), never truncated.
pub const MAX_ELEMENT_POSITIONS: usize = 200;

/// One graph element, by kind and id.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "element_trail.ts"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ElementRef {
    /// `node` (a resource) or `edge` (a relationship).
    pub kind: ElementKind,
    /// The resource id (node) or edge id.
    pub id: Uuid,
}

/// A batch read of the newest event position of each named element.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "element_trail.ts"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
pub struct ElementPositionsRequest {
    /// The elements to read: at most 200, duplicates counted. Each occurrence is answered, in this
    /// order; an empty list is answered with no entries.
    #[cfg_attr(feature = "web-api", schema(max_items = 200))]
    pub elements: Vec<ElementRef>,
}

/// An element's newest event by event id: the last event its trail
/// (`GET /api/graph/elements/{kind}/{id}/trail`) shows the caller, which orders by id too.
///
/// An event id is assigned when the event is appended, not when its transaction commits. A write
/// that commits after this position was read can carry an older id and leave the position where
/// it was, so an unchanged position does not prove an unchanged element.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "element_trail.ts"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ElementPosition {
    pub event_id: Uuid,
    /// Canonical event-type name (kb_event_types.name), e.g. "relationship_asserted".
    pub kind: String,
    /// ISO-8601 emission time (kb_events.occurred_at).
    pub occurred_at: String,
}

/// One requested element and its newest position.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "element_trail.ts"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ElementPositionEntry {
    pub element_kind: ElementKind,
    pub element_id: Uuid,
    /// The newest event by event id, or `null` where the element's trail is empty: the element
    /// does not exist, the caller cannot read it, or it has no event the caller may see. These
    /// are one answer, as they are on the trail read.
    pub newest: Option<ElementPosition>,
}

/// The newest position of each requested element, one entry per requested element in request
/// order.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "element_trail.ts"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ElementPositionsResponse {
    pub positions: Vec<ElementPositionEntry>,
}
