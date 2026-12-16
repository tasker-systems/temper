//! Neutral structural edge taxonomy — the `edge_kind` / `edge_polarity`
//! primitives shared by the relationship wire types (`relationship_requests`,
//! `relationship_events`).
//!
//! The `DocType`-dependent half of the graph (edge declarations, traversal
//! rows, subgraph responses) lives in `temper_workflow::types::graph`.

use chrono::SubsecRound;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::types::blob::BlobRelationEdgeDirection;
use crate::types::ids::{EdgeId, ResourceId};

// ─── Structural Edge Typing (SSTorytime four-type taxonomy) ─────────────────

/// Structural edge type — the four Semantic-Spacetime primitives. Each kind
/// carries a distinct traversal algebra:
/// - `Contains`  — transitive (composition / part-of participation)
/// - `LeadsTo`   — antisymmetric, causal/temporal order
/// - `Near`      — symmetric (proximity / similarity)
/// - `Express`   — leaf attribute (has-property)
///
/// Mirrors the Postgres `edge_kind` enum.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "graph.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
// Inline the variants into every MCP input schema rather than emitting a
// `$ref` into `$defs`. The Anthropic tool-use layer does not resolve
// `$ref`/`$defs`, so a referenced scalar enum reaches the model with no type
// signal and is sent back as `null`. Inlining surfaces the `enum` values
// directly on the field. See tasks/review-mcp-assert-relationship-edge-issues.
//
// Deliberately still `mcp`-only: inlining answers an Anthropic tool-use constraint, and the
// `scenario-schema` trees emit `$ref`s by convention.
#[cfg_attr(feature = "mcp", schemars(inline))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "edge_kind", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Express,
    Contains,
    LeadsTo,
    Near,
}

/// Edge direction sign. `source → target` as asserted may run *with* the
/// structural arrow (`Forward`) or *against* it (`Inverse`) — e.g. a
/// `depends_on` edge is asserted source=dependant/target=dependency, but the
/// causal arrow runs dependency→dependant, so it is `Inverse` `LeadsTo`.
/// `Near` is symmetric: always `Forward`.
///
/// Mirrors the Postgres `edge_polarity` enum.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "graph.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
// Inline into MCP input schemas — see the note on `EdgeKind` above.
#[cfg_attr(feature = "mcp", schemars(inline))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "edge_polarity", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Polarity {
    Forward,
    Inverse,
}

// ─── Edge Type ──────────────────────────────────────────────────────────────

/// Legacy edge-type enum — kept as a pure-Rust mapping table for the
/// frontmatter rewire. After the schema cutover (`20260522100002`) the
/// Postgres `edge_type` enum no longer exists; this Rust enum is a
/// name-keyed mapping that converts a frontmatter relation field (e.g.
/// `extends`, `depends_on`) into a structural `(EdgeKind, Polarity, label)`
/// triple via [`EdgeType::legacy_mapping`].
///
/// All edges are directed: `source_resource_id → target_resource_id`.
/// Symmetric queries (e.g., `relates_to`) union forward + reverse scans.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "graph.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeType {
    RelatesTo,
    Extends,
    DependsOn,
    References,
    ParentOf,
    PrecededBy,
    DerivedFrom,
}

impl std::fmt::Display for EdgeType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RelatesTo => write!(f, "relates_to"),
            Self::Extends => write!(f, "extends"),
            Self::DependsOn => write!(f, "depends_on"),
            Self::References => write!(f, "references"),
            Self::ParentOf => write!(f, "parent_of"),
            Self::PrecededBy => write!(f, "preceded_by"),
            Self::DerivedFrom => write!(f, "derived_from"),
        }
    }
}

impl EdgeType {
    /// Map a legacy flat `EdgeType` to its structural `(EdgeKind, Polarity,
    /// label)` triple. The label is the legacy enum's snake_case name —
    /// preserving the human relation vocabulary as free-text. Used by the
    /// schema-cutover migration and the frontmatter edge-extraction rewire.
    pub fn legacy_mapping(self) -> (EdgeKind, Polarity, &'static str) {
        match self {
            Self::ParentOf => (EdgeKind::Contains, Polarity::Forward, "parent_of"),
            Self::DependsOn => (EdgeKind::LeadsTo, Polarity::Inverse, "depends_on"),
            Self::PrecededBy => (EdgeKind::LeadsTo, Polarity::Inverse, "preceded_by"),
            Self::DerivedFrom => (EdgeKind::LeadsTo, Polarity::Inverse, "derived_from"),
            Self::Extends => (EdgeKind::LeadsTo, Polarity::Inverse, "extends"),
            Self::RelatesTo => (EdgeKind::Near, Polarity::Forward, "relates_to"),
            Self::References => (EdgeKind::Near, Polarity::Forward, "references"),
        }
    }
}

// ─── Target Reference ───────────────────────────────────────────────────────

/// A reference target in frontmatter — either a resolved UUID or a slug string.
/// Used during edge extraction before resolution against the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetRef {
    Id(ResourceId),
    Slug(String),
}

impl TargetRef {
    /// Parse a frontmatter reference value into a TargetRef.
    ///
    /// - Valid UUID string → `TargetRef::Id`
    /// - Non-empty, non-URL string → `TargetRef::Slug`
    /// - Empty or URL strings → `None` (external URIs aren't graph edges)
    pub fn parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(uuid) = Uuid::parse_str(trimmed) {
            return Some(Self::Id(ResourceId::from(uuid)));
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return None;
        }
        Some(Self::Slug(trimmed.to_string()))
    }
}

// ─── Relationship Declarations ──────────────────────────────────────────────

/// Parsed relationship declarations from YAML frontmatter.
///
/// Each field maps to an edge type. Values are raw strings — either UUIDs
/// or slugs — that get resolved to `kb_resources.id` at ingest time.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "graph.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceRelationships {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relates_to: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extends: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preceded_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived_from: Vec<String>,
}

impl ResourceRelationships {
    /// Returns true if no relationships are declared.
    pub fn is_empty(&self) -> bool {
        self.relates_to.is_empty()
            && self.extends.is_empty()
            && self.depends_on.is_empty()
            && self.references.is_empty()
            && self.parent.is_none()
            && self.preceded_by.is_empty()
            && self.derived_from.is_empty()
    }

    /// Extract (EdgeType, TargetRef) pairs from all declared relationships.
    ///
    /// Skips values that don't parse as UUID or slug (e.g., external URLs).
    /// The `parent` field produces a reversed edge: the parent resource gets
    /// a `ParentOf` edge pointing to this resource (handled by the caller).
    pub fn to_edge_declarations(&self) -> Vec<(EdgeType, TargetRef)> {
        let mut edges = Vec::new();
        let field_mappings: &[(&[String], EdgeType)] = &[
            (&self.relates_to, EdgeType::RelatesTo),
            (&self.extends, EdgeType::Extends),
            (&self.depends_on, EdgeType::DependsOn),
            (&self.references, EdgeType::References),
            (&self.preceded_by, EdgeType::PrecededBy),
            (&self.derived_from, EdgeType::DerivedFrom),
        ];
        for (values, edge_type) in field_mappings {
            for value in *values {
                if let Some(target) = TargetRef::parse(value) {
                    edges.push((*edge_type, target));
                }
            }
        }
        // Parent is a single value producing a reversed ParentOf edge
        if let Some(ref parent_val) = self.parent {
            if let Some(target) = TargetRef::parse(parent_val) {
                edges.push((EdgeType::ParentOf, target));
            }
        }
        edges
    }
}

// ─── Database Result Types ──────────────────────────────────────────────────

/// Graph traversal result row — mirrors the `graph_traverse()` SQL function.
///
/// **Single path per resource**: `graph_traverse()` uses `DISTINCT ON (resource_id)`
/// ordered by `depth ASC, path_weight DESC`, so only the shallowest/strongest
/// path to each resource survives. Callers that need all paths should query the
/// raw recursive CTE directly.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "graph.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct GraphTraversalRow {
    pub resource_id: ResourceId,
    pub depth: i32,
    // `path` stays `Vec<Uuid>` — bare path arrays are deferred (CQ-3 sub-item).
    pub path: Vec<Uuid>,
    pub edge_kind: Option<EdgeKind>,
    pub polarity: Option<Polarity>,
    pub label: Option<String>,
    pub from_resource_id: Option<ResourceId>,
    pub path_weight: f64,
}

/// Graph neighbor row — mirrors the `graph_neighbors()` SQL function.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "graph.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct GraphNeighborRow {
    pub resource_id: ResourceId,
    pub edge_kind: EdgeKind,
    pub polarity: Polarity,
    pub label: String,
    pub direction: String,
    pub weight: f64,
}

/// Edge listing row — the `/edges` handler's response body. The peer is
/// polymorphic (the 2026-09-02 S6 deferral, landed): a resource (title + slug
/// present) or a blob (addressed by bare id alone — a blob has no title, and
/// no slug, so no decorated form). This is the edge LISTING's face only; the
/// walk surfaces stay node-typed and never materialize a blob.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "graph.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct GraphEdgeRow {
    pub edge_id: EdgeId,
    /// `kb_resources` | `kb_blobs` — spelled exactly as the DDL.
    /// Cogmap-ended edges are not rendered by this view (declared scope).
    pub peer_table: String,
    /// The peer's id — a `kb_resources.id` or a `kb_blobs.id` per `peer_table`.
    pub peer_id: Uuid,
    /// The peer resource's title; `None` for a blob peer.
    pub peer_title: Option<String>,
    /// Slug derived from the peer title; `None` for a blob peer.
    pub peer_slug: Option<String>,
    pub edge_kind: EdgeKind,
    pub polarity: Polarity,
    pub label: String,
    /// The edge listing's own vocabulary (`outgoing` = the queried resource is
    /// the source), typed — never a bare string (C-C3, 2026-09-04 review).
    pub direction: BlobRelationEdgeDirection,
    pub weight: f64,
    pub created: chrono::DateTime<chrono::Utc>,
}

/// The bounded connections envelope — the `/connections` read's response body, the additive
/// sibling of the `/edges` listing (spec D-F4: the bound lives at the read, with declared
/// disclosure; the incumbent array endpoint is untouched).
///
/// The read pages by keyset over its order, `created DESC, id`: `next` names the last row of this
/// page, and passing it back as `after` reads the rows that follow it in that order. Rows that tie
/// on `created` are ordered by `id`, so a walk from the first page to the one whose `next` is
/// `null` returns every row exactly once, for a set of edges that does not change during the
/// walk. Each page re-runs the visibility gate for the caller.
///
/// The envelope carries its own paging state, so a caller can tell a whole set from a bounded
/// page without knowing what it asked for, built through [`ResourceConnections::new`], which
/// derives `returned`, `truncated` and `next` from the page rather than trusting a caller to keep
/// them consistent with `rows`.
///
/// `total` is the FILTERED count — every incident edge the visibility gate admits, before
/// `limit` and regardless of `after`. It rides the same `edges_visible_to` join the rows do; the
/// service constructs the count from the listing's own predicate (see
/// `edge_service::list_resource_connections`), so a row hidden from the listing is hidden from the
/// denominator too.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "graph.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceConnections {
    /// The incident edges this page returns, in the same row shape the `/edges` listing
    /// answers in. A single shape for the row, two shapes for the read.
    pub rows: Vec<GraphEdgeRow>,
    /// Every incident edge the caller can see — the filtered match count, before `limit` and
    /// regardless of `after`. The same number on every page of one walk, unless edges change.
    pub total: i64,
    /// The effective limit the server applied after clamping. An echo of what ran, not
    /// of what was asked.
    pub limit: i64,
    /// This page's row count. Always `rows.len()`; carried explicitly so the count
    /// survives a projection that drops or summarizes the rows.
    pub returned: i64,
    /// Are there visible edges after this page, in the read's order? `true` exactly when
    /// `next` is present. The read fetches one row past `limit` to answer it, so it holds on
    /// every page of a walk, including a page read with `after`; it is not derived from
    /// `total`, which counts the rows before this page as well as after it.
    pub truncated: bool,
    /// The position to continue from: pass it back unchanged as `after` to read the next page.
    /// `null` on the last page. It names a position (the last row's `created` and edge id) and
    /// grants nothing; the next page is gated for whoever reads it.
    pub next: Option<String>,
}

impl ResourceConnections {
    /// Assemble the page and derive its paging state from it — the one place `returned`,
    /// `truncated` and `next` are computed.
    ///
    /// `rows` is the read fetched with one row of lookahead: up to `limit + 1` rows in the read's
    /// order. A row past `limit` is dropped here and is the evidence that more remain; `next` is
    /// then the position of the last row kept. `limit` is at least 1 (the handler clamps it).
    #[must_use]
    pub fn new(mut rows: Vec<GraphEdgeRow>, total: i64, limit: i64) -> Self {
        let keep = usize::try_from(limit.max(1)).unwrap_or(usize::MAX);
        let truncated = rows.len() > keep;
        rows.truncate(keep);
        let next = if truncated {
            rows.last().map(|row| ConnectionsCursor::of(row).encode())
        } else {
            None
        };
        let returned = rows.len() as i64;
        Self {
            rows,
            total,
            limit,
            returned,
            truncated,
            next,
        }
    }
}

/// A position in the connections read's `created DESC, id` order: the `created` and edge id of
/// the last row of a page. It travels as the string in [`ResourceConnections::next`] and comes
/// back as the `after` query parameter.
///
/// It carries position and no authority: each page re-runs the read gate for its caller, so a
/// cursor handed to another principal, or replayed after access is revoked, reveals nothing the
/// read would not. That is why the string is legible rather than sealed. `created` is written at
/// microsecond precision, Postgres's own, so the position compares equal to the row it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionsCursor {
    /// The `created` of the last row on the previous page.
    pub created: chrono::DateTime<chrono::Utc>,
    /// The edge id of the last row on the previous page; breaks ties on `created`.
    pub edge_id: EdgeId,
}

impl ConnectionsCursor {
    /// The separator between the timestamp and the edge id. RFC 3339 never contains it.
    const SEPARATOR: char = '_';

    /// The position of `row`, with `created` truncated to microseconds: the precision the wire
    /// form writes and Postgres stores. A row built in process can carry a finer clock reading;
    /// truncating here means `parse(&of(row).encode()) == Some(of(row))` for every row.
    #[must_use]
    pub fn of(row: &GraphEdgeRow) -> Self {
        Self {
            created: row.created.trunc_subsecs(6),
            edge_id: row.edge_id,
        }
    }

    /// The wire form: `<created as RFC 3339, UTC, microseconds>_<edge id>`.
    #[must_use]
    pub fn encode(&self) -> String {
        format!(
            "{}{}{}",
            self.created
                .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            Self::SEPARATOR,
            self.edge_id.as_uuid()
        )
    }

    /// Read the wire form back, or `None` when `raw` is not one.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let (created, id) = raw.split_once(Self::SEPARATOR)?;
        let created = chrono::DateTime::parse_from_rfc3339(created)
            .ok()?
            .with_timezone(&chrono::Utc);
        let edge_id = EdgeId::from(Uuid::parse_str(id).ok()?);
        Some(Self { created, edge_id })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── EdgeKind / Polarity ─────────────────────────────────────────────

    #[test]
    fn edge_kind_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&EdgeKind::LeadsTo).unwrap(),
            "\"leads_to\""
        );
        assert_eq!(serde_json::to_string(&EdgeKind::Near).unwrap(), "\"near\"");
    }

    #[test]
    fn polarity_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&Polarity::Inverse).unwrap(),
            "\"inverse\""
        );
    }
}

#[cfg(test)]
mod resource_graph_tests {
    use super::*;

    // ── ResourceConnections::new ────────────────────────────────────────

    /// `returned` comes from the page, not from a parameter — the constructor's whole point
    /// is that it cannot disagree with `rows`.
    #[test]
    fn returned_is_the_page_row_count() {
        let page = ResourceConnections::new(vec![edge_row("e1"), edge_row("e2")], 5, 50);
        assert_eq!(page.returned, 2);
        assert_eq!(page.rows.len(), 2);
    }

    /// A lookahead row past `limit` is dropped, and it is what makes the page truncated: more
    /// visible edges follow, and `next` names the last row kept.
    #[test]
    fn a_lookahead_row_truncates_and_names_the_last_kept_row() {
        let rows = vec![edge_row("e1"), edge_row("e2"), edge_row("e3")];
        let kept = rows[1].clone();
        let page = ResourceConnections::new(rows, 5, 2);
        assert!(page.truncated);
        assert_eq!(page.returned, 2);
        assert_eq!(page.rows.len(), 2);
        let next = ConnectionsCursor::parse(page.next.as_deref().expect("more remain"))
            .expect("next is a position");
        assert_eq!(next, ConnectionsCursor::of(&kept));
    }

    /// The last page of a walk is not truncated even though `total` exceeds `returned`: the
    /// rows before it count toward `total`, not toward "more remain".
    #[test]
    fn the_last_page_of_a_walk_is_not_truncated() {
        let page = ResourceConnections::new(vec![edge_row("e3")], 3, 2);
        assert!(!page.truncated);
        assert_eq!(page.next, None);
        assert!(page.returned < page.total);
    }

    /// The exact boundary is NOT truncated: a full page with no lookahead row means nothing
    /// follows it.
    #[test]
    fn truncated_is_false_at_the_exact_boundary() {
        let page = ResourceConnections::new(vec![edge_row("e1"), edge_row("e2")], 2, 2);
        assert!(!page.truncated);
        assert_eq!(page.next, None);
        assert_eq!(page.returned, page.total);
    }

    /// Zero visible edges is complete, not unknown — an empty envelope is an answer.
    #[test]
    fn an_empty_page_is_complete_not_truncated() {
        let page = ResourceConnections::new(vec![], 0, 50);
        assert!(!page.truncated);
        assert_eq!(page.next, None);
        assert_eq!(page.total, 0);
    }

    // ── ConnectionsCursor ───────────────────────────────────────────────

    /// The wire form reads back to the same position, at the microsecond precision Postgres
    /// stores `created` at.
    #[test]
    fn a_cursor_round_trips_through_its_wire_form() {
        let cursor = ConnectionsCursor {
            created: chrono::DateTime::parse_from_rfc3339("2026-12-01T12:00:00.000001Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            edge_id: EdgeId::from(Uuid::now_v7()),
        };
        let wire = cursor.encode();
        assert!(wire.starts_with("2026-12-01T12:00:00.000001Z_"));
        assert_eq!(ConnectionsCursor::parse(&wire), Some(cursor));
    }

    /// A row whose `created` is finer than a microsecond still names a position its own wire
    /// form reads back to: `of` drops the nanoseconds the wire form and Postgres cannot hold.
    #[test]
    fn a_nanosecond_row_round_trips_through_its_cursor() {
        let mut row = edge_row("e1");
        row.created = chrono::DateTime::parse_from_rfc3339("2026-12-01T12:00:00.000001999Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let cursor = ConnectionsCursor::of(&row);
        assert_eq!(ConnectionsCursor::parse(&cursor.encode()), Some(cursor));
        assert_eq!(
            cursor.created,
            chrono::DateTime::parse_from_rfc3339("2026-12-01T12:00:00.000001Z")
                .unwrap()
                .with_timezone(&chrono::Utc)
        );
    }

    /// Anything the server did not issue in this form is not a position.
    #[test]
    fn a_malformed_cursor_does_not_parse() {
        for bad in [
            "",
            "_",
            "not-a-cursor",
            "2026-12-01T12:00:00Z",
            "2026-12-01T12:00:00Z_not-a-uuid",
            "yesterday_019d1d24-2000-7379-8f26-ae4ae87bc5c6",
        ] {
            assert_eq!(ConnectionsCursor::parse(bad), None, "{bad:?}");
        }
    }

    /// The wire type the panel consumes; constructed here so the constructor, not a test
    /// double, is what the assertions above exercise.
    fn edge_row(label: &str) -> GraphEdgeRow {
        GraphEdgeRow {
            edge_id: EdgeId::from(Uuid::now_v7()),
            peer_table: "kb_resources".to_string(),
            peer_id: Uuid::now_v7(),
            peer_title: Some(label.to_string()),
            peer_slug: Some(label.to_string()),
            edge_kind: EdgeKind::Near,
            polarity: Polarity::Forward,
            label: label.to_string(),
            direction: BlobRelationEdgeDirection::Outgoing,
            weight: 0.5,
            created: chrono::Utc::now(),
        }
    }

    // ── TargetRef::parse ────────────────────────────────────────────────

    #[test]
    fn parse_valid_uuid() {
        let input = "019d1d24-2000-7379-8f26-ae4ae87bc5c6";
        let result = TargetRef::parse(input);
        assert_eq!(
            result,
            Some(TargetRef::Id(ResourceId::from(
                Uuid::parse_str("019d1d24-2000-7379-8f26-ae4ae87bc5c6").unwrap()
            )))
        );
    }

    #[test]
    fn parse_slug() {
        assert_eq!(
            TargetRef::parse("r2-data-model"),
            Some(TargetRef::Slug("r2-data-model".to_string()))
        );
    }

    #[test]
    fn parse_slug_with_whitespace_trimming() {
        assert_eq!(
            TargetRef::parse("  some-slug  "),
            Some(TargetRef::Slug("some-slug".to_string()))
        );
    }

    #[test]
    fn parse_empty_returns_none() {
        assert_eq!(TargetRef::parse(""), None);
        assert_eq!(TargetRef::parse("   "), None);
    }

    #[test]
    fn parse_http_url_returns_none() {
        assert_eq!(TargetRef::parse("https://neon.tech/docs"), None);
        assert_eq!(TargetRef::parse("http://example.com"), None);
    }

    // ── ResourceRelationships ───────────────────────────────────────────

    #[test]
    fn empty_relationships() {
        let rels = ResourceRelationships::default();
        assert!(rels.is_empty());
        assert!(rels.to_edge_declarations().is_empty());
    }

    #[test]
    fn to_edge_declarations_extracts_all_types() {
        let rels = ResourceRelationships {
            extends: vec!["r2-data-model".to_string()],
            depends_on: vec![
                "019d1d24-2000-7379-8f26-ae4ae87bc5c6".to_string(),
                "r3-platform-eval".to_string(),
            ],
            references: vec![
                "r1-workflow-vision".to_string(),
                "https://external.com/doc".to_string(), // should be skipped
            ],
            parent: Some("milestone-q2".to_string()),
            ..Default::default()
        };

        assert!(!rels.is_empty());

        let declarations = rels.to_edge_declarations();
        // extends: 1, depends_on: 2, references: 1 (URL skipped), parent: 1 = 5
        assert_eq!(declarations.len(), 5);

        // Verify edge types
        assert!(declarations.iter().any(|(t, _)| *t == EdgeType::Extends));
        assert_eq!(
            declarations
                .iter()
                .filter(|(t, _)| *t == EdgeType::DependsOn)
                .count(),
            2
        );
        // URL reference should be filtered out
        assert_eq!(
            declarations
                .iter()
                .filter(|(t, _)| *t == EdgeType::References)
                .count(),
            1
        );
        // Parent produces ParentOf
        assert!(declarations.iter().any(|(t, _)| *t == EdgeType::ParentOf));
    }

    // ── EdgeType serde ──────────────────────────────────────────────────

    #[test]
    fn edge_type_serializes_to_snake_case() {
        assert_eq!(
            serde_json::to_string(&EdgeType::DependsOn).unwrap(),
            "\"depends_on\""
        );
        assert_eq!(
            serde_json::to_string(&EdgeType::RelatesTo).unwrap(),
            "\"relates_to\""
        );
    }

    #[test]
    fn edge_type_deserializes_from_snake_case() {
        let result: EdgeType = serde_json::from_str("\"derived_from\"").unwrap();
        assert_eq!(result, EdgeType::DerivedFrom);
    }

    #[test]
    fn edge_type_display() {
        assert_eq!(EdgeType::ParentOf.to_string(), "parent_of");
        assert_eq!(EdgeType::RelatesTo.to_string(), "relates_to");
    }

    #[test]
    fn legacy_mapping_covers_all_seven_edge_types() {
        // Every legacy EdgeType maps to a (kind, polarity, label).
        for et in [
            EdgeType::RelatesTo,
            EdgeType::Extends,
            EdgeType::DependsOn,
            EdgeType::References,
            EdgeType::ParentOf,
            EdgeType::PrecededBy,
            EdgeType::DerivedFrom,
        ] {
            let (kind, polarity, label) = et.legacy_mapping();
            assert!(!label.is_empty());
            // depends_on / extends / preceded_by / derived_from are inverse leads_to
            if matches!(
                et,
                EdgeType::DependsOn
                    | EdgeType::Extends
                    | EdgeType::PrecededBy
                    | EdgeType::DerivedFrom
            ) {
                assert_eq!(kind, EdgeKind::LeadsTo);
                assert_eq!(polarity, Polarity::Inverse);
            }
        }
        assert_eq!(EdgeType::ParentOf.legacy_mapping().0, EdgeKind::Contains);
        assert_eq!(EdgeType::RelatesTo.legacy_mapping().0, EdgeKind::Near);
        assert_eq!(EdgeType::References.legacy_mapping().0, EdgeKind::Near);
    }

    // ── ResourceRelationships serde round-trip ──────────────────────────

    #[test]
    fn relationships_serde_round_trip() {
        let rels = ResourceRelationships {
            extends: vec!["r2-data-model".to_string()],
            depends_on: vec!["r3-platform".to_string()],
            ..Default::default()
        };
        let json = serde_json::to_string(&rels).unwrap();
        let parsed: ResourceRelationships = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.extends, rels.extends);
        assert_eq!(parsed.depends_on, rels.depends_on);
        assert!(parsed.relates_to.is_empty());
    }

    #[test]
    fn relationships_deserialize_skips_missing_fields() {
        let json = r#"{"extends": ["foo"]}"#;
        let parsed: ResourceRelationships = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.extends, vec!["foo"]);
        assert!(parsed.depends_on.is_empty());
        assert!(parsed.parent.is_none());
    }
}
