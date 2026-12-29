//! General API types — health, events, search, profile updates.

use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use crate::types::resource_view::ResourceView;
use crate::types::vault_config::VaultConfig;

/// Response body for the health endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    /// The git commit this binary was built from, when the build knew it.
    ///
    /// `None` means *this build did not record one* — a local `cargo build`, a
    /// `cargo install`, any build outside a Vercel deploy. It never means "unknown
    /// commit": absence is reported as absence rather than as a placeholder, so a
    /// reader can never mistake "we cannot tell" for "we checked".
    pub commit: Option<String>,
}

/// Response body for the event-cursor endpoint: the most recent event id
/// recorded for a context, or `None` if the context has no events.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
pub struct EventCursorResponse {
    /// The newest `kb_events.id` on the context, by `occurred_at`, among the events the context's
    /// change feed would serve the reader. Never an admin act's, a connection's traffic, region
    /// bookkeeping or an edge the reader cannot see. `None` when none of the newest events
    /// qualifies.
    ///
    /// A hint that can miss a change: `occurred_at` is when the acting transaction began, so a
    /// long transaction that commits after a shorter, later-starting one never moves the cursor.
    /// The change feed is commit-ordered and does not have this race.
    pub latest_event_id: Option<Uuid>,
}

/// One change in a context's change feed: a pointer to what changed, never the change itself.
///
/// It names the kind of change, the thing it changed, who acted and when. It carries no title,
/// prose, meta value or key name: the new state is reached only by reading the subject through its
/// own door, under the reader's standing. A subject the reader can no longer read is still pointed
/// at, and its own read is what refuses it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
pub struct ContextChange {
    /// The ledger's event-type name, verbatim (for example `property_set`, `resource_departed`).
    pub kind: String,
    /// The thing the change was made to. A change to one of a resource's content blocks names the
    /// resource here, and the block in [`block`](Self::block).
    pub subject: ContextChangeSubject,
    /// The content block the change was made to, when it was made to one (`kb_content_blocks.id`).
    /// The subject is then the block's resource, which is the door a reader re-reads it through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<Uuid>,
    /// The acting entity (`kb_entities.id`).
    pub actor: Uuid,
    /// When the acting transaction began. Not the feed's order: entries are in commit order.
    pub occurred_at: chrono::DateTime<chrono::Utc>,
    /// The act the change belongs to (its correlation id). Changes made by one act share it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act: Option<Uuid>,
}

/// What a [`ContextChange`] points at: a table and a row id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
pub struct ContextChangeSubject {
    /// `kb_resources`, `kb_edges`, `kb_blobs` or `kb_contexts`.
    pub table: String,
    pub id: Uuid,
}

/// A page of a context's change feed.
///
/// **A change hint, not a cache-invalidation guarantee.** The feed never announces an admin act
/// (an erasure or a scrub), so a consumer that mirrors content must periodically re-read the
/// subjects it holds and drop whatever its read now refuses. That re-read is how erased or
/// scrubbed content leaves a mirror.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
pub struct ContextChangesResponse {
    /// The changes after the position given, in commit order, up to the page bound.
    pub entries: Vec<ContextChange>,
    /// The position this answer read through. Hand it back as `after` to resume. It is opaque,
    /// issued for this context only, and never moves back from the position given. An empty page
    /// still says how far it looked.
    pub through: String,
    /// Whether more changes exist past `through` right now.
    pub has_more: bool,
}

/// Default search config for full-text search.
fn default_search_config() -> String {
    "english".to_string()
}

/// Request body for POST /api/search.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct SearchParams {
    /// Pre-computed 768-dim embedding vector. At most 768 components.
    #[serde(default)]
    #[cfg_attr(feature = "web-api", schema(max_items = 768))]
    #[cfg_attr(feature = "mcp", schemars(length(max = 768)))]
    pub embedding: Option<Vec<f32>>,
    /// Plain-text query for full-text search. At most 4096 bytes. The exact arm finds and ranks by
    /// the first 64 distinct words, in the order given and counting those inside quoted phrases;
    /// the phrases themselves, a leading minus and `OR` hold at any length.
    #[serde(default)]
    #[cfg_attr(feature = "web-api", schema(max_length = 4096))]
    #[cfg_attr(feature = "mcp", schemars(length(max = 4096)))]
    pub query: Option<String>,
    /// Postgres text-search configuration (default "english").
    ///
    /// NOTE: reserved/inert — FTS is hardcoded `'english'` in the `search_exact` SQL function
    /// (Beat 1 kept multilingual storage-only); this param does not affect results yet.
    #[serde(default = "default_search_config")]
    #[cfg_attr(feature = "web-api", schema(max_length = 256))]
    #[cfg_attr(feature = "mcp", schemars(length(max = 256)))]
    pub search_config: String,
    /// Filter by context **ref** (UUID or decorated @owner/slug), resolved server-side.
    #[cfg_attr(feature = "web-api", schema(max_length = 256))]
    #[cfg_attr(feature = "mcp", schemars(length(max = 256)))]
    pub context_ref: Option<String>,
    /// Filter by document type.
    #[cfg_attr(feature = "web-api", schema(max_length = 256))]
    #[cfg_attr(feature = "mcp", schemars(length(max = 256)))]
    pub doc_type: Option<String>,
    /// Maximum results (default 10, max 50).
    pub limit: Option<i64>,
    /// Offset for pagination.
    #[serde(default)]
    pub offset: Option<i64>,
    /// Single-map scope (Surface B). Resolved client-side (cogmap refs are trailing-UUID-only).
    /// Mutually exclusive with `context_ref`. When set, the corpus is the map's homed
    /// participants the principal can see.
    ///
    /// Retained for back-compat beside the plural `cogmap_ids`: an older client (temper-rb, a
    /// pre-multi-map CLI) still sends this scalar. When `cogmap_ids` is non-empty it wins; otherwise
    /// a set `cogmap_id` is treated as a one-element set.
    #[serde(default)]
    pub cogmap_id: Option<Uuid>,
    /// Multi-map scope. Additive beside `cogmap_id` — an older server ignores it and falls back to
    /// `cogmap_id`. Mutually exclusive with `context_ref`.
    ///
    /// **A set larger than one is now a `400`.** Search scopes to a single anchor; asking several
    /// maps at once is a composition, which is `/api/query`'s job. The plural is kept because
    /// clients send it and a one-element set is still honoured.
    #[serde(default)]
    #[cfg_attr(feature = "web-api", schema(max_items = 256))]
    #[cfg_attr(feature = "mcp", schemars(length(max = 256)))]
    pub cogmap_ids: Option<Vec<Uuid>>,
    /// Narrow to a set of resource ids. Composes with `context_ref` / `cogmap_id` rather than
    /// replacing them — the fragments apply bound and anchor conjunctively.
    ///
    /// Reachable from every door: the MCP `search` tool takes this whole struct as its
    /// `Parameters`, so the field arrives there without a tool change. At most 256 ids.
    #[serde(default)]
    #[cfg_attr(feature = "web-api", schema(max_items = 256))]
    #[cfg_attr(feature = "mcp", schemars(length(max = 256)))]
    pub bound_ids: Option<Vec<Uuid>>,
}

impl Default for SearchParams {
    fn default() -> Self {
        Self {
            embedding: None,
            query: None,
            search_config: default_search_config(),
            context_ref: None,
            doc_type: None,
            limit: None,
            offset: None,
            cogmap_id: None,
            cogmap_ids: None,
            bound_ids: None,
        }
    }
}

/// A single search result.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "search.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct SearchResultRow {
    pub resource_id: Uuid,
    pub title: String,
    /// Canonical kb:// URI: kb://context/doc_type/uuid (from kb_resource_uri SQL function)
    pub kb_uri: String,
    /// Original source URL or file reference
    pub origin_uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub doc_type: String,
    pub score: f32,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header_path: Option<String>,
}

/// Which scope selector produced the search corpus — the `{context_ref, cogmap_id}` pair in
/// [`SearchParams`], plus `Global` for the unrestricted default. Lets an agent branch on *why* a
/// result set is shaped as it is.
///
/// The `Wayfind` variant is gone with the concept. Note for anyone adding one: the temper-rb gem
/// **`raise`s on an enum value it does not know** (`search_scope.rb:39`), so a new variant is a
/// hard-fail break for an older client.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "search.ts"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SearchScope {
    /// No scope selector — the whole corpus visible to the principal.
    Global,
    /// `context_ref` was set.
    Context,
    /// `cogmap_id` was set (single-map scope).
    Cogmap,
}

/// Why a search result set is shaped as it is — the load-bearing signal for agents, which
/// otherwise cannot tell "rephrase the query" from "this tool can never see that content"
/// (issue #360). `Ok` ⇒ at least one hit. `NoMatch` ⇒ a non-empty scope with zero hits
/// (rephrase / broaden). `OutOfScope` ⇒ the scope selector resolved to zero candidates —
/// structurally unreachable content (e.g. `wayfind` over content that is context-homed in no
/// cogmap); a different query phrasing will never help.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "search.ts"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SearchReason {
    /// At least one result was returned.
    Ok,
    /// Scope was non-empty (or global) but nothing matched the query.
    NoMatch,
    /// The scope selector resolved to zero candidate resources.
    OutOfScope,
}

// A hit is a WRAPPER: the resource it names in [`ResourceView`], the arm's own quantity beside it.
// Nothing about a resource's identity is restated here, so a hit and a list row cannot disagree
// about the same resource — which is what the six earlier projections all found ways to do.
//
// **The quantity lives on the hit and never on the view.** `fts_norm` and `vec_norm` measure
// different things and are never summed; a quantity on the shape both arms share is precisely what
// would make that sum mechanically easy to write. The wrapper is what keeps the two arms
// incommensurable in the type system rather than only in a comment.
//
// The wrapping is by a NAMED field, not `#[serde(flatten)]`: ts-rs cannot codegen a flattened field
// (see `ResourceDetail` in temper-workflow, which drops its `TS` derive for exactly this) and these
// types are ts-rs-exported. So the nesting is on the wire too — `hit.resource.title`, not
// `hit.title`.

/// One hit from the **exact** arm. It carries nothing under a leading minus, and every quoted phrase.
/// When no phrase is quoted it carries at least one plain word, if the query has any. With `OR`, that
/// holds for at least one side.
///
/// Ordered by `fts_norm` and carrying no other quantity. A second number here would be something to
/// rank it against, which is the category error this whole shape exists to make unrepresentable.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "search.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ExactHit {
    /// The resource this hit names — the same shape `list`, `show`, `create`, `update` and
    /// `annotate` all answer in.
    pub resource: ResourceView,
    /// How well the resource matches the words, in `[0,1)`: each word's `ts_rank`, weighted by how
    /// few of the resources this search matched carry that word. Comparable only within one answer,
    /// because the weights change with the caller, the scope and the other words asked for.
    pub fts_norm: f32,
}

/// One hit from the **wide** arm: you had the idea, not the words.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "search.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct WideHit {
    /// The resource this hit names — identical in shape to [`ExactHit::resource`] and to a list
    /// row. Only the quantity beside it differs, because only the quantity is arm-specific.
    pub resource: ResourceView,
    /// The pgvector cosine DISTANCE (span `[0,2]`) of the resource's nearest chunk, rescaled as
    /// `1 - d/2` less what the best of its many chunks gains by chance, landing in `[0,1]`. A
    /// resource of one chunk scores exactly `1 - d/2`.
    ///
    /// **Not the same quantity as `wayfind_region_scores.query_cos`**, which rescales the identical
    /// operator as `1 - d` and therefore spans `[-1,1]`. Two rescales of one distance; neither
    /// column name discloses which it is.
    pub vec_norm: f32,
}

/// The **exact** arm and its own disposition.
///
/// The `reason` is per-arm because one shared reason has to describe both arms at once, and would
/// report `NoMatch` for a response whose other arm returned hits — a rollup that reads as an answer
/// about the question asked when it is not.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "search.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ExactArm {
    pub hits: Vec<ExactHit>,
    pub reason: SearchReason,
    /// One-liner explaining a non-`Ok` reason and suggesting a next step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Are there matching hits beyond this page? The arm's own word, from the probe row it read
    /// past the page — never inferred from `hits.len()` reaching the limit, which a page that ends
    /// exactly on the last match would mistake for more.
    // Optional in the published contract on purpose: a required response field is a shape
    // break for a generated client reading an older server. The server always writes it.
    #[serde(default)]
    pub truncated: bool,
}

/// The **wide** arm, its disposition, and whether its signal was available at all.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "search.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct WideArm {
    pub hits: Vec<WideHit>,
    pub reason: SearchReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// True when the server had to embed the query and could not — error, panic, or budget timeout.
    ///
    /// **This belongs to this arm and not to the response.** A failed embed leaves the exact arm
    /// entirely unaffected and makes the wide arm *impossible*; reporting it at response level
    /// described a blend that no longer exists. An arm that could not run says so here rather than
    /// returning an empty list that reads like an answer.
    pub degraded: bool,
    /// Are there hits beyond this page among what the arm draws? Read from the probe row past the
    /// page, as on the exact arm. What `false` means depends on [`Self::draw`]: nothing more in
    /// scope after an exhaustive read, nothing more within the draw after a nearest-chunk one.
    // Optional in the published contract on purpose: a required response field is a shape
    // break for a generated client reading an older server. The server always writes it.
    #[serde(default)]
    pub truncated: bool,
    /// What the arm read its answer from. `None` when the arm had no vector to rank by (a
    /// `degraded` embed, or neither a query nor an embedding) or the server predates the field —
    /// a reader must not take absence for [`WideDraw::Exhaustive`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draw: Option<WideDraw>,
}

/// What the wide arm ranked its answer from.
///
/// A scoped read (a context, a cogmap, or a resource bound) scores every resource the scope admits,
/// so an answer with nothing after it is the whole answer. An unscoped read ranks the resources that
/// own the chunks nearest the query among those the caller can see, and more of them when that is
/// cheap or the page needs it. The response does not say how far it went, so do not read an unscoped
/// answer as the whole one.
///
/// Deep pages of an unscoped read may repeat or skip results. A later page that the first draw cannot
/// fill is ranked from a wider one, and a resource the wider draw adds can rank above ones already
/// returned. A scoped read pages without either.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "search.ts"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WideDraw {
    /// Every resource in scope was scored.
    Exhaustive,
    /// About the `chunks` nearest chunks the caller can see were ranked, or all of them when there
    /// are fewer. The read may have ranked more.
    Nearest { chunks: u32 },
}

/// What bounded the corpus — shared by both arms, because both were asked the same question of the
/// same scope.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "search.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct SearchScopeInfo {
    /// Which selector produced the corpus.
    pub kind: SearchScope,
    /// Candidate resources the scope admitted, when cheaply knowable. `None` for `global` and
    /// `context`, whose corpus is not a bounded id-set at scope-resolution time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
}

/// The `POST /api/search` wire body: **two arms that are never combined**, plus the scope they
/// share.
///
/// There is no field anywhere in this shape that ranks one arm against the other, and no single
/// ordered list into which they could be merged. That is the point — see decision
/// `019fd25a-ef4c-7473-b72e-265a7d36dd65`.
///
/// Diagnostics live here in the body. They previously rode an additive
/// `x-temper-search-diagnostics` response header, whose stated reason was keeping the `200` contract
/// a bare `Vec<UnifiedSearchResultRow>`; this shape is an object, so that reason is gone, and the
/// per-arm dispositions belong beside the arms they describe rather than somewhere a reader of the
/// body cannot see.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "search.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct SearchResponse {
    pub exact: ExactArm,
    pub wide: WideArm,
    pub scope: SearchScopeInfo,
}

/// Request body for updating a profile.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
pub struct ProfileUpdateRequest {
    pub display_name: Option<String>,
    pub preferences: Option<serde_json::Value>,
    pub vault_config: Option<VaultConfig>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_params_deserializes_query_only() {
        let json = r#"{"query": "hello world"}"#;
        let params: SearchParams = serde_json::from_str(json).unwrap();
        assert_eq!(params.query.as_deref(), Some("hello world"));
        assert!(params.embedding.is_none());
        assert_eq!(params.search_config, "english");
        assert!(params.context_ref.is_none());
        assert!(params.doc_type.is_none());
        assert!(params.limit.is_none());
        assert!(params.offset.is_none());
    }

    #[test]
    fn search_params_deserializes_embedding_only() {
        let json = r#"{"embedding": [0.1, 0.2, 0.3]}"#;
        let params: SearchParams = serde_json::from_str(json).unwrap();
        assert!(params.query.is_none());
        assert_eq!(params.embedding.unwrap(), vec![0.1, 0.2, 0.3]);
        assert_eq!(params.search_config, "english");
    }

    #[test]
    fn search_params_carries_no_graph_or_wayfind_knob() {
        // The graph arm and wayfind are gone, so their parameters are too. A field that deserializes
        // and then reaches nothing is the "flag that silently does nothing" this phase set out to
        // remove; `deny_unknown_fields` is deliberately NOT set, so an older client still sending
        // `graph_expand` is ignored rather than rejected.
        let json = r#"{"query": "hello", "graph_expand": false, "wayfind": true, "regions": 5}"#;
        let params: SearchParams = serde_json::from_str(json).expect("stale knobs are ignored");
        assert_eq!(params.query.as_deref(), Some("hello"));
    }

    #[test]
    fn search_params_deserializes_both() {
        let json = r#"{
            "query": "test query",
            "embedding": [1.0, 2.0],
            "search_config": "simple"
        }"#;
        let params: SearchParams = serde_json::from_str(json).unwrap();
        assert_eq!(params.query.as_deref(), Some("test query"));
        assert_eq!(params.embedding.unwrap(), vec![1.0, 2.0]);
        assert_eq!(params.search_config, "simple");
    }
}

#[cfg(test)]
mod cursor_tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn event_cursor_response_round_trips_some_and_none() {
        let some = EventCursorResponse {
            latest_event_id: Some(Uuid::nil()),
        };
        let none = EventCursorResponse {
            latest_event_id: None,
        };
        for value in [some, none] {
            let json = serde_json::to_string(&value).unwrap();
            let back: EventCursorResponse = serde_json::from_str(&json).unwrap();
            assert_eq!(back.latest_event_id, value.latest_event_id);
        }
    }
}
