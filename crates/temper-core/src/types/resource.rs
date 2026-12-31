//! Resource body-state enums — the two `snake_case` DB column vocabularies a read surfaces.
//!
//! These live here rather than in temper-workflow because both are fields of
//! [`ResourceView`], which temper-substrate — the layer *below* temper-workflow —
//! reads back directly. `temper_workflow::types::resource` re-exports both at their
//! incumbent paths; the row/request/response shapes around them stay there.
//!
//! [`ResourceView`]: crate::types::resource_view::ResourceView

use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use crate::types::ids::ResourceId;
use crate::types::managed_meta::ManagedMeta;
use crate::types::resource_view::ResourceView;

/// What guarantee a resource's body carries on read — a **surfaced projection** of coverage
/// (`kb_resources.body_storage`, recomputed by the block projectors), not an independently-set flag.
/// Orthogonal to [`IngestState`]: that asks *are all the bytes here?*, this asks *do the bytes I have
/// read back exactly, or only approximately?*
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BodyStorage {
    /// Every live block carries its raw source bytes; the body reads back byte-for-byte.
    ///
    /// Byte-exact on two paths: `markdown` from `GET /api/resources/{id}/content`, and `content`
    /// in `temper --format json resource show` (with or without `--fields content`), which is
    /// that `markdown` unchanged. The `toon` output of `resource show` is not: it prints the
    /// frontmatter, then `---\n`, then the body plus one extra trailing `\n`.
    Verbatim,
    /// The body is reconstructed from chunks (lossy) — a pre-PR-3 resource, or one with only partial
    /// verbatim coverage.
    Derived,
}

impl BodyStorage {
    /// The canonical wire/DB string (matches the `ck_kb_resources_body_storage` CHECK values).
    pub fn as_str(self) -> &'static str {
        match self {
            BodyStorage::Verbatim => "verbatim",
            BodyStorage::Derived => "derived",
        }
    }

    /// Parse the DB/wire string. The `ck_kb_resources_body_storage` CHECK constrains the column to
    /// these two values, so an unrecognized string is a schema/version violation, not ordinary input —
    /// returned as `None` for the caller to handle rather than silently coerced.
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "verbatim" => Some(BodyStorage::Verbatim),
            "derived" => Some(BodyStorage::Derived),
            _ => None,
        }
    }
}

/// A resource's ingest state — a **projection** of the append-only `kb_events` ledger
/// (`resource_created` → `block_created`… → `resource_finalized`), not an independently-mutated flag.
/// The ledger is the state machine; this is its materialized current-state view, kept as a column so
/// list/search can filter it with a cheap read instead of scanning events.
///
/// Two wire values. `InProgress` is "the body is not whole": it covers an ingest still arriving and
/// an ingest that ended before it finalized; [`IngestEnded`] says which, and names the reason.
/// `Complete` is the whole body.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum IngestState {
    /// The body is not whole: a segmented ingest has begun and not been finalized, or the ingest
    /// ended before it finalized (see [`IngestEnded`]). Hidden from list/search, still readable via
    /// `show`.
    InProgress,
    /// The whole body is present: every atomic create, and every finalized segmented ingest.
    Complete,
}

impl IngestState {
    /// The canonical wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            IngestState::InProgress => "in_progress",
            IngestState::Complete => "complete",
        }
    }

    /// Parse a wire string. This type parses the two wire values; the `ck_kb_resources_ingest_state`
    /// column admits four (see [`IngestState::from_db`] for the projection of all of them). An
    /// unrecognized string is a schema/version violation, not ordinary input — returned as `None`
    /// for the caller to handle rather than silently coerced.
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "in_progress" => Some(IngestState::InProgress),
            "complete" => Some(IngestState::Complete),
            _ => None,
        }
    }

    /// Project a `kb_resources.ingest_state` column value onto the wire pair: the state, and the
    /// reason when the ingest ended before its body was whole. `cancelled` and `abandoned` are
    /// terminal DB states that read `in_progress` on the wire, with the reason in [`IngestEnded`].
    /// `None` for a string the column does not admit.
    pub fn from_db(s: &str) -> Option<(Self, Option<IngestEnded>)> {
        match s {
            "in_progress" => Some((IngestState::InProgress, None)),
            "complete" => Some((IngestState::Complete, None)),
            "cancelled" => Some((IngestState::InProgress, Some(IngestEnded::Cancelled))),
            "abandoned" => Some((IngestState::InProgress, Some(IngestEnded::Abandoned))),
            _ => None,
        }
    }
}

/// The terminal reason an ingest stopped before its body was whole. Present on a resource view only
/// beside `ingest_state = in_progress`; the body is incomplete and nothing more will arrive.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum IngestEnded {
    /// An operator act ended the ingest: the block history scrub, when its `cancelled_ingest` is
    /// true.
    Cancelled,
    /// Reserved for an abandoned-ingest reaper; nothing sets it yet.
    Abandoned,
}

// `ResourceRow` and `ResourceDetail` are GONE, and with them the two `From<ResourceView>`
// narrowings that kept them reachable. Every read and write surface — `/api/resources`,
// `/api/ingest`, `GET /meta`, both search arms, the MCP tools and the CLI — answers in
// [`ResourceView`]. What held the pair up last was temper-mcp's `ResourceRow`-shaped
// `EnrichedResource`; that shape is the view now, so nothing narrows and nothing widens.
//
// The four hoisted workflow columns (`stage`/`seq`/`mode`/`effort`) did not go away with the row:
// they live in [`ManagedMeta`] under their canonical `temper-*` names, which is what made dropping
// them lossless (`ResourceView::no_workflow_field_is_hoisted`).

/// Sort field for resource listing.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ResourceSortField {
    #[default]
    Updated,
    Created,
    Title,
    Stage,
    Seq,
    ContextName,
    DocTypeName,
    /// The caller's own latest change to each resource. Valid only with `changed_by = "@me"`,
    /// which is what gives every row that time; without it the door refuses the sort rather than
    /// order rows by a time they do not have.
    ChangedByMe,
}

/// Sort direction.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
// `list_data_artifacts` takes it as `order`; a scalar enum behind `$ref` reaches a model as null.
#[cfg_attr(feature = "mcp", schemars(inline))]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    #[default]
    Desc,
    Asc,
}

/// Query parameters for listing visible resources.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "web-api", derive(utoipa::IntoParams))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ResourceListParams {
    pub kb_doc_type_id: Option<Uuid>,
    /// Context filter: UUID string or `@owner/slug` decorated ref.
    /// Bare context names are rejected server-side (spec Decision 1).
    pub context_ref: Option<String>,
    /// Doc-type filter: one name, or a comma-separated list of them, in which case the filter is
    /// the UNION (a row matching any listed name is kept). Multi-select is the odd one out among
    /// the filters here — `tags` narrows with each addition because a resource has many tags,
    /// while a resource has exactly one doc type, so ANDing two names could only ever match
    /// nothing. A single name behaves exactly as it always has.
    ///
    /// A CSV string rather than a `Vec` for the same reason as `tags` and `cogmap_ids`: the list
    /// endpoint is a GET whose params ride the query string, and serde_urlencoded does not encode
    /// sequences. Each piece is trimmed and empties are dropped; a CSV that trims away entirely is
    /// no filter at all rather than a filter matching nothing.
    ///
    /// Unknown names are **not** rejected — an unrecognized doc type matches no row, as it always
    /// has. See `ResourceFacets::doc_type` for the histogram that makes the reachable set visible.
    pub doc_type_name: Option<String>,
    pub owner: Option<String>,
    /// `"@me"`: only resources the caller changed — themselves, or an agent writing under their
    /// profile, on any surface. A change counts when it reaches the resource through its element
    /// trail's arms (names it, owns a property of it, names one of its blocks) and is an AUTHORED
    /// event the caller's profile emitted: events the system computes, such as a region
    /// materialization stamped with a writer's emitter, never count. A machine client is its own
    /// profile, and its changes are not the caller's.
    ///
    /// **Only `"@me"`.** Any other non-empty value is a `400`: naming someone else would make this a read of
    /// another principal's activity, which no door offers. Composes with every other filter as one
    /// more AND, under the same visibility join, so a resource the caller changed and can no longer
    /// read is absent from the rows and from every count. An empty value is no filter, as for
    /// `tags` and `ids`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_by: Option<String>,
    pub q: Option<String>,
    pub stage: Option<String>,
    /// Goal-status filter (goal only): matches `temper-status` via the
    /// `kb_resource_workflow_props` pivot, exactly as `stage` does. Validated against the
    /// goal schema's enum surface-side, so an unknown value is an error rather than a
    /// silent full scan — which is what this field's absence used to produce.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Goal filter (task only): the resolved goal `ResourceId` (as UUID). Returns
    /// only resources joined to this goal via a live `advances`→goal edge. The CLI/MCP
    /// resolve the caller's `--goal <ref>` to this UUID (trailing-UUID-only) before the
    /// query. `None` = no goal filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<Uuid>,
    /// Tag filter: a comma-separated list of tags. Returns only resources whose `open_meta.tags`
    /// contains **every** tag listed (AND, so each added tag narrows — the same direction every
    /// other filter here composes in). Matching is exact per tag and **case-insensitive**: the
    /// fold happens receive-side in `filtered_visible_page`, so the CLI, MCP and raw HTTP cannot
    /// disagree about it.
    ///
    /// A CSV string rather than a `Vec` for the same reason as `cogmap_ids`: the list endpoint is a
    /// GET whose params ride the query string (serde_urlencoded, which does not encode sequences).
    /// No tag in the corpus contains a comma (verified against production, 580 distinct tags), and
    /// a tag containing one cannot be expressed through this transport — which is a constraint on
    /// the tag vocabulary, not a silent truncation: the split is on `,` and each piece is trimmed.
    ///
    /// Unlike `stage` (task-only) and `status` (goal-only), tags are **not** doc-type-scoped — 14
    /// doc types carry them in production. So there is deliberately no mismatched-filter refusal
    /// for this field; pairing it with any `doc_type_name`, or with none, is meaningful.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<String>,
    /// Cognitive-map scope: a comma-separated list of cogmap UUIDs. Returns only resources homed in
    /// one of these maps (`anchor_table = 'kb_cogmaps'`), intersected with the caller's visible set.
    /// A CSV string rather than a `Vec` because the list endpoint is a GET whose params ride the
    /// query string (serde_urlencoded, which does not encode sequences); the CLI/MCP resolve each
    /// `--cogmap <ref>` (trailing-UUID-only) and join here. `None`/empty = no cogmap filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cogmap_ids: Option<String>,
    /// Resource scope: a comma-separated list of resource UUIDs, at most 256 of them (the id-set
    /// bound, `MAX_ID_SET_IDS`).
    /// Returns the caller's visible resources among them and nothing else — an id that does not
    /// exist, was deleted, is not visible, or names an unfinished upload is simply absent from the
    /// rows, with no other trace in the response. Rows are the list's own, with no body. A CSV for the same transport reason as `cogmap_ids`; `None`/empty = no
    /// filter. Composes with every other filter as one more AND.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ids: Option<String>,
    /// Artifact-ownership filter: `true` → only resources owning at least one data artifact;
    /// `false` → only resources owning none. **Ownership, not liveness** — a folded artifact
    /// still means "owns", because the clause this serves says "own at least one artifact and
    /// which own none", with no liveness qualifier. Absent = no narrowing.
    ///
    /// Evaluated inside the caller's visible set (the predicate sits under the same
    /// `resources_visible_to` join as every other filter here), so the answer can never widen
    /// what the caller can read — and a caller who cannot read a resource gets no existence
    /// signal about its artifacts either way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_artifacts: Option<bool>,
    pub sort: Option<ResourceSortField>,
    pub order: Option<SortOrder>,
    #[cfg_attr(feature = "typescript", ts(type = "number | null"))]
    pub limit: Option<i64>,
    #[cfg_attr(feature = "typescript", ts(type = "number | null"))]
    pub offset: Option<i64>,
    /// Optional sections to fill on each returned [`ResourceView`]. **On this door the vocabulary
    /// is `open-meta` and nothing else** — a comma-separated list, though there is currently one
    /// name in it. `None`/empty asks for none, which is the default list row.
    ///
    /// `body` and `edges` are [`temper_core::types::resource_view::ResourceSection`] names but are
    /// **not** list sections, and asking for either is a `400`. A page of reconstructed bodies is
    /// unbounded — this endpoint sends no limit when the caller asks for everything, and the body
    /// read has no batched form — so `list` orients and `GET /api/resources/{id}` reads. Nothing
    /// fills `edges` on a list row at all. Both are accepted on the single-resource door.
    ///
    /// Replaces `meta_only`, which named a *response type* rather than a part: it selected a
    /// second envelope (`ResourceMetaListResponse`) whose rows were a different shape. There is
    /// one response shape now, so what the caller varies is which parts of it are filled.
    ///
    /// A CSV string rather than a `Vec` for the same reason as `tags` and `cogmap_ids` above —
    /// the list endpoint is a GET whose params ride the query string, and serde_urlencoded does
    /// not encode sequences. Parsed by `SectionSet::parse_csv_accepting` against
    /// `ResourceSection::LIST`, which refuses an unknown name naming this door's valid set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // The doc's link names a type rustdoc cannot resolve as written; the text is published.
    #[allow(rustdoc::broken_intra_doc_links)]
    pub sections: Option<String>,
}

/// Aggregated facet histograms for a list page: one per filterable dimension that publishes
/// counts (`doc_type`, `stage`, `status`).
///
/// **Each histogram EXCLUDES its own filter predicate and is scoped by the others.** A histogram
/// computed after its own predicate has been applied can only ever have one key — the key the
/// caller already selected — which tells a browse UI nothing it did not already know and leaves
/// every alternative unreachable, because the count that would justify offering it was filtered
/// away. So `facets.doc_type` answers "what would each doc-type yield under the *rest* of this
/// filter set", not "what is in this page". `total` is the fully-filtered count and is the number
/// that describes the page; these three describe its neighbourhood.
///
/// Consequence for callers: filtering by doc-type and then reading `facets.doc_type` returns the
/// whole distribution, including kinds no row on the page has. That is the point, not a leak — the
/// counts are computed over the caller's already-visible set.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ResourceFacets {
    /// Doc-type histogram over the visible set filtered by `stage` and `status` but **not** by
    /// `doc_type_name` — so every reachable kind keeps a count and a browse UI can offer it.
    pub doc_type: std::collections::HashMap<String, i64>,
    /// Stage histogram over the visible set filtered by `doc_type_name` and `status` but **not**
    /// by `stage`. Rows carrying no `temper-stage` are absent rather than counted under a
    /// synthetic key: "has no stage" is not a stage a caller can select.
    pub stage: std::collections::HashMap<String, i64>,
    /// Status histogram over the visible set filtered by `doc_type_name` and `stage` but **not**
    /// by `status`. Rows carrying no `temper-status` are absent, for the same reason as `stage`.
    pub status: std::collections::HashMap<String, i64>,
}

/// Paginated response for resource list endpoints, with doc-type facets.
///
/// The envelope carries its own paging state, so a caller can tell a whole set from a
/// page of one without knowing what it asked for. `returned` and `truncated` used to be
/// injected render-time by the CLI alone (`temper-cli/src/commands/resource.rs`), so MCP
/// and raw-HTTP callers never received them — while the shipped agent skill instructs
/// every agent that "every list response carries `total`, `returned`, and `truncated`".
/// Same defect class as the `ref` the CLI was likewise the only surface to emit.
///
/// Build through [`ResourceListResponse::new`], which derives `returned` and `truncated`
/// from the page rather than trusting a caller to keep them consistent with `rows`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ResourceListResponse {
    /// One [`ResourceView`] per row — **the same shape `show` answers in**, so a single-row
    /// list and a `show` of that resource serialize identically when neither asks for the body.
    /// There is no second list envelope: `?sections=` varies which parts of this shape are
    /// filled, never which type comes back.
    pub rows: Vec<ResourceView>,
    /// The FILTERED match count — every row the filters admit, before `limit`/`offset`.
    pub total: i64,
    pub facets: ResourceFacets,
    /// This page's row count. Always `rows.len()`; carried explicitly so the count
    /// survives a projection that drops or summarizes the rows.
    pub returned: i64,
    /// Are there matching rows beyond this page? `offset + returned < total`.
    ///
    /// Deliberately not `total > returned`, which is true on the last page of a walk
    /// (total 25, offset 20, returned 5) where nothing is in fact hidden. `true` here is
    /// what tells a caller it may not conclude a resource is absent from what it sees.
    pub truncated: bool,
    /// The effective page size the server applied, or `None` for an uncapped page
    /// (`--all`). An echo of what the caller asked for, not a clamp — no server-side
    /// clamp exists.
    pub limit: Option<i64>,
    /// The offset this page starts at; `0` when the caller sent none.
    pub offset: i64,
}

impl ResourceListResponse {
    /// Assemble a page and derive its paging state from it.
    ///
    /// The one place `returned` and `truncated` are computed. `returned` comes from the
    /// page itself rather than from a parameter, so it cannot disagree with `rows`.
    #[must_use]
    pub fn new(
        rows: Vec<ResourceView>,
        total: i64,
        facets: ResourceFacets,
        limit: Option<i64>,
        offset: i64,
    ) -> Self {
        let returned = rows.len() as i64;
        Self {
            rows,
            total,
            facets,
            returned,
            truncated: offset + returned < total,
            limit,
            offset,
        }
    }
}

/// Request body for creating a resource.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ResourceCreateRequest {
    /// Context addressed by UUID. The API wraps this as `ContextRef::Id` and resolves it through
    /// `resolve_context_ref` (visibility-gated). Stays UUID-keyed intentionally (spec §7 decision):
    /// the create path is server-to-server / MCP and always has the UUID at hand; a `context_ref`
    /// string here would add blast-radius with no practical benefit (deferred).
    pub kb_context_id: Uuid,
    /// Doc-type name (the substrate stores doc-type as a property name; the
    /// backend create path passes it straight through to `CreateResource`).
    pub doc_type: String,
    pub origin_uri: String,
    pub title: String,
    /// Owner-scoped create idempotency key (issue #581). A client-minted opaque token (a UUIDv7 by
    /// convention): a retried create carrying the same key converges on the already-committed
    /// resource instead of minting a duplicate, deduped on `(owner, key)`. `None` = an ordinary,
    /// non-idempotent create. The server mints the resource id; the key never supplies one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<uuid::Uuid>,
    /// Open (caller-defined) frontmatter as a JSON object, stored with the resource in this one
    /// request: tags go here, as `{"tags": [...]}`. It meets the open-tier gates every create
    /// meets — a recognized key with the wrong shape is a 400, and so is a `null` value (null
    /// deletes a key on update; on create there is nothing to delete). `None` stores no open keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_meta: Option<serde_json::Value>,
    /// Per-act correlation (`invocation_id`) + discrete agent authorship for the create act.
    /// Flattened as top-level keys; all optional (empty when nothing is supplied).
    #[serde(default, flatten)]
    pub act: crate::types::authorship::ActInput,
}

/// Request body for annotating a resource's block with provenance sources (issue #355) —
/// `POST /api/resources/{id}/provenance`. The annotate-only write: attach sources WITHOUT a body
/// revise (no re-chunk/re-embed). Carries no content — that is the whole point.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ResourceAnnotateRequest {
    /// Sources to attach to the addressed block — resource refs, external URLs, or event ids
    /// (`{kind,value}`-tagged). Position → accretion `seq`. Must be non-empty.
    ///
    /// `ts(skip)`-ped for the same reason as `ResourceUpdateRequest.sources`: `ProvenanceSource` is a
    /// tagged enum the SvelteKit UI never sends (this is a CLI/agent write path).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    pub sources: Vec<crate::types::provenance::ProvenanceSource>,
    /// Which content block to annotate. `None` → the resource's sole non-folded body block; `Some(id)`
    /// addresses that block explicitly (must belong to the resource and be non-folded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    pub content_block: Option<uuid::Uuid>,
    /// Per-act correlation (`invocation_id`) + discrete agent authorship for the annotate act.
    /// Flattened as top-level keys; all optional.
    ///
    /// `ts(skip)`-ped: ts-rs cannot codegen a `#[serde(flatten)]` field, and the UI never sends
    /// authorship (precedent: `ResourceUpdateRequest.act`).
    #[serde(default, flatten)]
    #[cfg_attr(feature = "typescript", ts(skip))]
    pub act: crate::types::authorship::ActInput,
}

/// Request body for updating a resource.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ResourceUpdateRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Partial managed_meta — only fields with `Some` apply.
    /// Untouched fields preserve their stored value. There is no in-band
    /// signal for "clear this field"; field-clearing is reserved for a
    /// future PUT endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_meta: Option<ManagedMeta>,
    /// Partial open_meta — incoming keys win; absent keys preserved. An explicit **`null`
    /// value deletes the key** (the in-band verb: the same in-band shape `{"tags": []}` has
    /// for clearing a list, and the RFC 7386 merge-patch convention). There is no whole-object
    /// replace: unnamed keys are never touched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_meta: Option<serde_json::Value>,
    /// Additive open_meta patch: each key's list is UNIONED with the value already
    /// stored, preserving existing order and appending only what is new.
    ///
    /// Exists because `open_meta` merges at the KEY level, so sending `{"tags":["x"]}`
    /// replaces the whole list — which made `--tags`, a flag whose help said *"Add tag"*,
    /// silently destroy every tag it did not name. Both semantics are legitimate, so they
    /// get separate channels rather than one channel with a mode: `open_meta` still
    /// replaces (and `{"tags":[]}` still clears), `open_meta_add` accumulates.
    ///
    /// Values must be arrays — a scalar here is a 400, not a silent overwrite. When a key
    /// appears in BOTH, the replace lands first and the union applies on top of it, so
    /// `open_meta {"tags":[]}` + `open_meta_add {"tags":["x"]}` reads as "clear, then add".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_meta_add: Option<serde_json::Value>,
    /// New body markdown. Required iff `content_hash` and `chunks_packed`
    /// are also `Some` (all-or-nothing trio).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// SHA-256 hash of `content`. Required iff `content` is `Some`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    /// Pre-computed chunks (base64-encoded MessagePack). Required iff
    /// `content` is `Some`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunks_packed: Option<String>,
    /// Markdown to add at the end of the body, without sending the body. The server adds it to
    /// the body the resource holds when the write lands, so two callers appending at once both
    /// land, in one order or the other. A line break goes in between when the body does not end
    /// in one; nothing else is added. `sources` attribute the sections that hold the added text,
    /// and what a section already cited stays. The `body_token` answered is of the whole body, which
    /// may hold text you have not read: read it before replacing `content` on that token. Refused
    /// with 400 beside `content`, `content_hash`, `chunks_packed` or `content_block`, when blank, or
    /// when it would leave a body of headings alone; with 409 while the body is still uploading, and
    /// on a body saved before its exact text was kept, until `content` saves it once.
    ///
    /// `ts(skip)`-ped like `sources`: the SvelteKit UI does not send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    pub body_append: Option<String>,
    /// Makes a retried `body_append` safe: mint one UUID per append, before the first attempt, and
    /// send it on every retry. The same request sent again with its key writes nothing and answers
    /// the resource as it stands, with the first write's `body_token`; a different request under a
    /// used key is refused with 409. A key is yours alone, belongs to the one resource, and is never
    /// removed while the resource exists. Once the resource's block history or a field of it is
    /// scrubbed, any repeat is refused with 409, because what the key was sent with is no longer
    /// known. What the update expects (`expect`, `If-Match`) is not compared, and is not judged on a
    /// repeat. Refused with 400 without `body_append`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    pub idempotency_key: Option<Uuid>,
    /// Context move ref: a bare UUID or `@owner/slug` decorated form.
    /// Bare names (no `@`/`+` prefix, not a UUID) are rejected 400 by the
    /// server (Decision 1). When present the server resolves the ref to a
    /// `ContextId` (visibility-gated to the principal) and re-homes the
    /// resource. Forwarded verbatim from the CLI `--context-to` flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_to: Option<String>,
    /// Type-move: convert the resource to a new doc-type. Forwarded from the CLI
    /// `--type-to` flag; the server rewrites the authoritative `doc_type` via
    /// `MoveSpec.type_to`. First-class since Phase 2 (type is no longer carried
    /// as a `temper-type` key inside `managed_meta`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_to: Option<String>,
    /// Goal-set: the resolved goal `ResourceId` (as UUID) to link this resource to.
    /// When present the server folds any existing `advances`→goal edge and asserts a
    /// new one. Mutually exclusive with `clear_goal` (the CLI rejects both together).
    /// Forwarded from the CLI `--goal <ref>` flag (resolved client-side).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<Uuid>,
    /// Goal-clear: when `Some(true)`, the server folds the resource's current
    /// `advances`→goal edge, leaving it goal-less. The tri-state complement to `goal`
    /// (absent = untouched, `goal` = set/replace, `clear_goal` = retract). Forwarded
    /// from the CLI `--clear-goal` flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_goal: Option<bool>,
    /// Block-provenance sources this body was distilled from — recorded against the
    /// resource's body block, position → accretion `seq`. Sent with neither `content` nor
    /// `body_append`, they are refused with 400: there is no body write to attribute.
    ///
    /// `ts(skip)`-ped: `ProvenanceSource` is a `{kind,value}`-tagged enum with no ts-rs
    /// `export_to`, and the SvelteKit UI never sends provenance (this is a CLI/agent
    /// write path, exactly like `act` below). Skipping keeps the generated TS honest —
    /// the UI cannot set provenance — and avoids emitting a dangling `ProvenanceSource`
    /// import. (Precedent: the `act` field below, likewise `ts(skip)`-ped.)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    pub sources: Vec<crate::types::provenance::ProvenanceSource>,
    /// Which content block the body revise + `sources` target. `None` → the resource's sole
    /// non-folded body block (today's default); `Some(id)` addresses that block explicitly (must
    /// belong to the resource and be non-folded). Also the escape hatch for a multi-block resource.
    /// Sent without `content`, it is refused with 400, as `sources` is: there is no body revise to
    /// address.
    ///
    /// `ts(skip)`-ped for the same reason as `sources`/`act`: per-block addressing is a CLI/agent
    /// write path the SvelteKit UI never exercises, so the generated TS omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    pub content_block: Option<uuid::Uuid>,
    /// What this update expects the resource to hold now: meta values per key (`null`: absent),
    /// and the body's token. If any expectation does not hold, nothing is written and the answer
    /// is `412 PRECONDITION_FAILED` with each failed expectation and what is there now. Judged
    /// under the resource's writer lock, in the update's own transaction. Absent: the update is
    /// unconditional, exactly as before. See
    /// [`ResourceExpect`](crate::types::precondition::ResourceExpect) for the rules.
    ///
    /// `ts(skip)`-ped like `sources` and `content_block`: a conditional write is a CLI/agent path
    /// the SvelteKit UI does not send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    pub expect: Option<crate::types::precondition::ResourceExpect>,
    /// Per-act correlation (`invocation_id`) + discrete agent authorship for the update act.
    /// Flattened as top-level keys; all optional (empty when nothing is supplied).
    ///
    /// `ts(skip)`-ped: ts-rs cannot codegen a `#[serde(flatten)]` field, and the SvelteKit UI
    /// never sends authorship — so the generated TypeScript type omits it (precedent: the
    /// `sources`/`act` fields on `ResourceCreateRequest`, likewise `ts(skip)`-ped).
    #[serde(default, flatten)]
    #[cfg_attr(feature = "typescript", ts(skip))]
    pub act: crate::types::authorship::ActInput,
}

/// Chunk used to reconstitute markdown content.
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct ContentChunk {
    pub chunk_index: i32,
    pub header_path: String,
    pub heading_depth: i16,
    pub content: String,
}

/// Response body for `GET /api/resources/{id}/content`: the readable body, and its token.
///
/// **Every field is determined by `markdown` and the URL**, so the `ETag` this read answers (the
/// quoted `body_token`) validates the whole representation. Nothing else may be added here: a
/// field that varies independently of the bytes (meta, an ingest state, a timestamp) would make
/// that strong tag wrong. The meta tiers are `GET /api/resources/{id}/meta`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "resource.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ContentResponse {
    pub resource_id: ResourceId,
    /// The body. For a `verbatim` resource ([`BodyStorage::Verbatim`]) these are the stored bytes
    /// unchanged; for a `derived` one, a reconstruction from chunks.
    pub markdown: String,
    /// The body token of exactly `markdown` ([`crate::body_token`]): send it as `expect.body` (or
    /// `If-Match`) on `PATCH /api/resources/{id}` to save over these bytes only. Absent from a
    /// server that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_token: Option<String>,
    /// **Never set by the server**, which answers this read with the body alone (see above). Kept
    /// for clients that build a `ContentResponse` locally to carry frontmatter beside a body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_meta: Option<ManagedMeta>,
    /// **Never set by the server**, for the same reason as `managed_meta`. Intentionally untyped
    /// where a client sets it: open_meta is the free-form tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_meta: Option<serde_json::Value>,
}

/// Response body for resource deletion.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
pub struct DeleteResponse {
    pub deleted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_db_in_progress_is_in_progress_with_no_reason() {
        assert_eq!(
            IngestState::from_db("in_progress"),
            Some((IngestState::InProgress, None))
        );
    }

    #[test]
    fn from_db_complete_is_complete_with_no_reason() {
        assert_eq!(
            IngestState::from_db("complete"),
            Some((IngestState::Complete, None))
        );
    }

    #[test]
    fn from_db_cancelled_reads_in_progress_with_cancelled_reason() {
        assert_eq!(
            IngestState::from_db("cancelled"),
            Some((IngestState::InProgress, Some(IngestEnded::Cancelled)))
        );
    }

    #[test]
    fn from_db_abandoned_reads_in_progress_with_abandoned_reason() {
        assert_eq!(
            IngestState::from_db("abandoned"),
            Some((IngestState::InProgress, Some(IngestEnded::Abandoned)))
        );
    }

    #[test]
    fn from_db_rejects_a_string_the_column_does_not_admit() {
        assert_eq!(IngestState::from_db("finished"), None);
        assert_eq!(IngestState::from_db(""), None);
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    /// `ContentResponse` with both managed_meta and open_meta populated
    /// must roundtrip through serde cleanly, preserving both tiers.
    #[test]
    fn content_response_roundtrips_with_both_meta_tiers() {
        let resource_id = ResourceId::from(Uuid::nil());
        let managed_meta = ManagedMeta {
            stage: Some("draft".to_string()),
            ..Default::default()
        };
        let open_meta = serde_json::json!({
            "tags": ["one", "two"],
            "related": ["res_999"],
        });
        let original = ContentResponse {
            body_token: None,
            resource_id,
            markdown: "# Hello".to_string(),
            managed_meta: Some(managed_meta.clone()),
            open_meta: Some(open_meta.clone()),
        };

        let json = serde_json::to_value(&original).expect("serialize");
        let roundtrip: ContentResponse = serde_json::from_value(json.clone()).expect("deserialize");

        assert_eq!(roundtrip.markdown, "# Hello");
        assert_eq!(roundtrip.managed_meta, Some(managed_meta));
        assert_eq!(roundtrip.open_meta, Some(open_meta));
    }

    /// `ContentResponse` with `open_meta: None` must omit the field
    /// entirely from the serialized JSON (not emit `"open_meta": null`),
    /// matching the `skip_serializing_if = "Option::is_none"` contract
    /// used by `managed_meta`. This preserves wire compatibility with
    /// older clients that don't know about `open_meta`.
    #[test]
    fn content_response_omits_open_meta_when_none() {
        let resource_id = ResourceId::from(Uuid::nil());
        let original = ContentResponse {
            body_token: None,
            resource_id,
            markdown: "body".to_string(),
            managed_meta: None,
            open_meta: None,
        };

        let json = serde_json::to_value(&original).expect("serialize");
        let obj = json.as_object().expect("object");

        assert!(
            !obj.contains_key("open_meta"),
            "open_meta should be omitted when None, got: {json}"
        );
        assert!(
            !obj.contains_key("managed_meta"),
            "managed_meta should be omitted when None, got: {json}"
        );
    }

    /// Old clients (no `open_meta` field in their request) must still
    /// deserialize a `ContentResponse` from servers that omit it.
    /// This is the `#[serde(default)]` contract.
    #[test]
    fn content_response_deserializes_without_open_meta() {
        let json = serde_json::json!({
            "resource_id": Uuid::nil(),
            "markdown": "hi",
        });

        let parsed: ContentResponse = serde_json::from_value(json).expect("deserialize");
        assert_eq!(parsed.markdown, "hi");
        assert!(parsed.managed_meta.is_none());
        assert!(parsed.open_meta.is_none());
    }

    #[test]
    fn resource_update_request_serde_round_trips_with_all_fields() {
        use serde_json::json;
        let req = ResourceUpdateRequest {
            expect: None,
            open_meta_add: None,
            title: Some("New Title".to_string()),
            managed_meta: Some(ManagedMeta {
                stage: Some("done".to_string()),
                ..Default::default()
            }),
            open_meta: Some(json!({"tags": ["rust"]})),
            content: Some("# Body\n".to_string()),
            content_hash: Some("sha256:abc".to_string()),
            chunks_packed: Some("base64-blob".to_string()),
            context_to: Some("@me/knowledge".to_string()),
            type_to: Some("goal".to_string()),
            goal: None,
            clear_goal: None,
            act: Default::default(),
            body_append: None,
            idempotency_key: None,
            sources: Vec::new(),
            content_block: Some(uuid::Uuid::nil()),
        };
        let serialized = serde_json::to_string(&req).unwrap();
        let parsed: ResourceUpdateRequest = serde_json::from_str(&serialized).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("New Title"));
        assert_eq!(parsed.type_to.as_deref(), Some("goal"));
        assert_eq!(parsed.content_block, Some(uuid::Uuid::nil()));
        assert_eq!(
            parsed
                .managed_meta
                .as_ref()
                .and_then(|m| m.stage.as_deref()),
            Some("done")
        );
        assert_eq!(parsed.open_meta, Some(json!({"tags": ["rust"]})));
        assert_eq!(parsed.content.as_deref(), Some("# Body\n"));
        assert_eq!(parsed.content_hash.as_deref(), Some("sha256:abc"));
        assert_eq!(parsed.chunks_packed.as_deref(), Some("base64-blob"));
        assert_eq!(parsed.context_to.as_deref(), Some("@me/knowledge"));
    }

    #[test]
    fn resource_update_request_omits_none_fields_on_serialize() {
        let req = ResourceUpdateRequest {
            expect: None,
            open_meta_add: None,
            title: None,
            managed_meta: Some(ManagedMeta {
                stage: Some("done".to_string()),
                ..Default::default()
            }),
            open_meta: None,
            content: None,
            content_hash: None,
            chunks_packed: None,
            context_to: None,
            type_to: None,
            goal: None,
            clear_goal: None,
            act: Default::default(),
            body_append: None,
            idempotency_key: None,
            sources: Vec::new(),
            content_block: None,
        };
        let serialized = serde_json::to_string(&req).unwrap();
        assert!(!serialized.contains("\"title\""));
        assert!(!serialized.contains("\"content\""));
        assert!(!serialized.contains("\"context_to\""));
        assert!(!serialized.contains("\"content_block\""));
        assert!(serialized.contains("\"managed_meta\""));
    }
}

/// The list envelope's paging state — the three quantities an agent is instructed to
/// read (`total`, `returned`, `truncated`) and the two that say what page it is
/// looking at (`limit`, `offset`).
#[cfg(test)]
mod list_paging_tests {
    use super::*;
    use crate::types::ids::ProfileId;
    use chrono::{DateTime, Utc};

    /// A page of `n` rows. Only the count matters here — `returned` is `rows.len()`
    /// and nothing in the derivation reads a row's fields.
    fn page_of(n: usize) -> Vec<ResourceView> {
        let view = ResourceView {
            body_token: None,
            id: ResourceId::from(Uuid::nil()),
            r#ref: String::new(),
            title: "A Node".to_string(),
            origin_uri: String::new(),
            kb_context_id: None,
            context_name: None,
            context_slug: None,
            context_owner_ref: None,
            context_ref: None,
            cogmap_id: None,
            cogmap_name: None,
            doc_type_name: "concept".to_string(),
            owner_handle: "someone".to_string(),
            owner_profile_id: ProfileId::from(Uuid::nil()),
            originator_profile_id: ProfileId::from(Uuid::nil()),
            is_active: true,
            created: DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"),
            updated: DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"),
            changed_by_me_at: None,
            body_hash: None,
            ingest_state: Some(IngestState::Complete),
            ingest_ended: None,
            body_storage: Some(BodyStorage::Derived),
            bytes_merkle: None,
            byte_blocks: None,
            managed_meta: ManagedMeta::default(),
            open_meta: None,
            content: None,
            embedding_status: None,
            reach: None,
        };
        vec![view; n]
    }

    /// The default page of a large set hides rows, and says so.
    #[test]
    fn truncated_is_true_when_a_page_hides_rows() {
        let page =
            ResourceListResponse::new(page_of(20), 100, ResourceFacets::default(), Some(20), 0);

        assert_eq!(page.returned, 20, "`returned` is this page's row count");
        assert!(
            page.truncated,
            "80 of 100 matching rows are beyond this page"
        );
    }

    /// The off-by-one case: the last page of a walk shows the tail of the set, so
    /// nothing is hidden even though `total` still exceeds `returned`. This is what
    /// makes the derivation `offset + returned < total` rather than `total > returned`.
    #[test]
    fn truncated_is_false_on_the_last_page() {
        let page =
            ResourceListResponse::new(page_of(5), 25, ResourceFacets::default(), Some(20), 20);

        assert_eq!(page.offset, 20, "the page starts where the caller asked");
        assert!(
            !page.truncated,
            "rows 21-25 of 25 are the tail of the set — nothing is beyond this page"
        );
    }

    /// `--all` sends no limit and receives the whole filtered set, so there is nothing
    /// to warn about.
    #[test]
    fn all_returns_untruncated() {
        let page = ResourceListResponse::new(page_of(7), 7, ResourceFacets::default(), None, 0);

        assert_eq!(
            page.limit, None,
            "`--all` is an absent limit, not a large one"
        );
        assert_eq!(page.returned, page.total, "the whole set came back");
        assert!(!page.truncated);
    }
}
