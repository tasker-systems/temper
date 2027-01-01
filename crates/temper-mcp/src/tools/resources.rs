//! Resource tools — unified CRUD with name-based resolution and optional content.
//!
//! Execution crosses the DEPLOYED API over the wire (beat G3a-prime, the network door):
//! every handler drives a per-request temper-client HTTP relay — built from the request's
//! `Parts` (the edge-verified bearer re-issued, the service credential and attribution
//! carrier set by the relay, design §D6) — and never touches the pool or a service
//! function directly. What stays MCP-local is input validation, `fields` projection, and
//! response shaping; the refusal-kind mapping below is carried over arm-for-arm from the
//! direct-service binding, with the post-edge authentication arms (deactivated /
//! machine-gate / expired-in-flight) split from the preserved 401 body by
//! `service::map_post_edge_auth`.

use rmcp::model::CallToolResult;
use schemars::JsonSchema;
use serde::Deserialize;
use uuid::Uuid;

use temper_client::error::{ClientError, SendFailure};
use temper_client::TemperClient;
use temper_core::types::authorship::ActInput;
use temper_core::types::ids::ResourceId;
use temper_core::types::provenance::ProvenanceSource;
use temper_core::types::query::id_set::MAX_ID_SET_IDS;
use temper_core::types::resource_view::{ResourceSection, ResourceView, SectionSet};
#[cfg(test)]
use temper_core::types::workflow_job::EmbeddingStatus;
use temper_workflow::shaping::{
    shape_annotate, shape_create, shape_update, AnnotateInput, CreateInput, GoalChange, Home,
    UpdateInput,
};
use temper_workflow::types::managed_meta::ManagedMeta;

use crate::service::{api_error_cause, AcrossAuth, TemperMcpService};

/// Schemars `schema_with` for every `open_meta` input field.
///
/// `open_meta` is a free-form JSON object, held as `serde_json::Value` at
/// runtime. The default `JsonSchema` impl for `Value` advertises **no type** at
/// all, and some MCP clients, seeing no `type`, serialize the object as a JSON
/// **string** (`"{}"`) instead of an object — which the server then rejects with
/// `open_meta: "{}" is not of type "object"`. Advertising `type: object` fixes
/// the encoding at the client while `additionalProperties: true` keeps the tier
/// genuinely free-form (any key is allowed and stored).
///
/// We reuse the canonical recognized-conventions schema — the same
/// `open_meta.schema.json` that `describe_open_meta` serves — so the recognized
/// keys (`tags`, `keywords`, `descriptor`, `date`, …) are advertised as hints
/// from a single source of truth, with no risk of drift. `$schema`/`$id` are
/// stripped: they identify a standalone schema document, not an inlined
/// subschema, and would only confuse a client's schema resolution. A hardcoded
/// `type: object` fallback guarantees the load-bearing part of the fix even if
/// the canonical schema ever failed to parse.
fn open_meta_input_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    fn recognized_conventions() -> Option<schemars::Schema> {
        let mut value = temper_workflow::schema::open_meta_schema_value().ok()?;
        if let Some(obj) = value.as_object_mut() {
            obj.remove("$schema");
            obj.remove("$id");
        }
        schemars::Schema::try_from(value).ok()
    }

    recognized_conventions().unwrap_or_else(|| {
        schemars::json_schema!({
            "type": "object",
            "description": "Open (caller-defined) frontmatter as a JSON object. Free-form: any key is allowed and stored.",
            "additionalProperties": true,
        })
    })
}

// ── Input structs ──────────────────────────────────────────────────

/// MCP input for create_resource.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateResourceInput {
    /// Context ref (UUID or `@owner/slug`), resolved server-side.
    /// Bare names (no `@` prefix, not a UUID) are rejected. Mutually exclusive
    /// with `cogmap`; supply exactly one home.
    #[serde(default)]
    pub context_ref: Option<String>,
    /// Cognitive-map ref (UUID or decorated `slug-<uuid>`) to home the resource
    /// in. Mutually exclusive with `context_ref`; supply exactly one home.
    #[serde(default)]
    pub cogmap: Option<String>,
    /// Human-readable doc type name (e.g. "task", "session", "research").
    pub doc_type_name: String,
    /// Resource title.
    pub title: String,
    /// Optional markdown content body. Processed through the ingest
    /// pipeline (chunk + embed) synchronously on create.
    pub content: Option<String>,
    /// Block-provenance sources this body was distilled from: resource refs (UUID or decorated) or
    /// external http/https URLs. Each becomes a provenance record on the created resource's body
    /// block (list position → accretion `seq`). Requires `content` — with no body block there is
    /// nothing to attribute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<String>>,
    /// Optional goal link: a ref (UUID or decorated `slug-<uuid>`) of the goal this resource
    /// advances. Projects a live `advances`→goal edge on create. Relationship-fated, not
    /// metadata — first-class here, never a `managed_meta` key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Optional origin URI. Absent: the resource has none (`""`). An external (http/https) origin
    /// URI with `content` but no explicit `sources` seeds a Remote block-provenance record pointing
    /// at it, so a resource distilled from a URL is citation-grade by default.
    pub origin_uri: Option<String>,
    /// Optional owner (defaults to @me). Reserved for future team scoping.
    pub owner: Option<String>,
    /// Managed workflow/provenance frontmatter — a **closed, temper-owned
    /// vocabulary** of optional `temper-*` keys: stage/mode/effort/status/seq/
    /// branch/pr/llm-model/llm-run/provenance. Identity (`title`), type
    /// (`doc_type_name`), and home (`context_ref`/`cogmap`) are first-class
    /// fields on this input, not metadata. An unknown key is rejected;
    /// caller-defined ("bring-your-own") fields belong in `open_meta`.
    #[serde(default)]
    pub managed_meta: Option<ManagedMeta>,
    /// Open (caller-defined) frontmatter as a free-form JSON **object**. Any key
    /// is allowed and stored; recognized keys (`tags`, `keywords`, `descriptor`,
    /// `date`, …) are advertised for shape/ranking but not required. A `null`
    /// value is refused on create (null deletes a key on update — omit the key here).
    #[serde(default)]
    #[schemars(schema_with = "open_meta_input_schema")]
    pub open_meta: Option<serde_json::Value>,
    /// Owner-scoped create idempotency key (issue #581). A client-minted opaque token (a UUIDv7 by
    /// convention): a retried create carrying the same key converges on the already-committed
    /// resource instead of minting a duplicate, deduped on `(owner, key)`. Absent: one is minted
    /// for this call, so the call's own transport retries converge, but a re-issued call is a new
    /// create. The server mints the resource id; the key never supplies one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<uuid::Uuid>,
    /// Per-act correlation (`invocation_id`) + discrete agent authorship
    /// (`reasoning`/`confidence`/`rationale`/`persona`/`model`). Flattened as top-level keys;
    /// all optional. `confidence` is required when any other authorship field is supplied.
    #[serde(flatten)]
    pub act: ActInput,
}

/// MCP input for get_resource.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetResourceInput {
    /// Resource ref: a UUID or the decorated `slug-<uuid>` form.
    pub id: String,
    /// If true, includes the full reconstituted markdown content, and the answer's `body_token`
    /// names exactly that markdown: pass it to `update_resource` as `expect_body` to save over
    /// those bytes only.
    pub include_content: Option<bool>,
    /// Subselect top-level response keys. Anchor key `id` is always
    /// preserved. Nested paths (containing `.`) rejected with a hint
    /// pointing at `jq` — MCP callers should perform deeper projection
    /// at their own end. When None or empty, no filtering is applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<String>>,
}

/// MCP input for get_block_provenance.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetBlockProvenanceInput {
    /// The resource whose per-block provenance to read (UUID).
    pub resource: Uuid,
}

/// MCP input for get_block — the three-state block read.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetBlockInput {
    /// The resource the block belongs to (UUID). A named successor of a folded block
    /// carries its own home as `home_resource_id` — pass THAT resource to address it.
    pub resource: Uuid,
    /// The content block to read (a block UUID). May address a folded block or a
    /// named successor.
    pub block_id: Uuid,
}

/// MCP input for resource_lineage (Ledger L2).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResourceLineageInput {
    /// Resource ref: a UUID or the decorated `slug-<uuid>` form.
    pub id: String,
    /// Max hop distance to walk from the seed (default 16, clamped to 1..=64).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<i32>,
}

/// MCP input for annotate_resource (issue #355) — attach provenance sources without a body revise.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AnnotateResourceInput {
    /// The resource to annotate (UUID).
    pub id: Uuid,
    /// Sources to attach to the addressed block: resource refs (UUID or decorated) or external
    /// http/https URLs. A URL may carry a span-locator fragment (e.g. `…/doc.md#L120-L180`), which is
    /// preserved verbatim and surfaced by `get_block_provenance`. Position → accretion `seq`. Required
    /// and non-empty — an annotate with nothing to attribute is an error.
    pub sources: Vec<String>,
    /// Which content block to annotate (a block UUID). Omit to address the resource's sole non-folded
    /// body block (the default); required for a resource with more than one block. The block must
    /// belong to the resource and be non-folded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_block: Option<Uuid>,
    /// Per-act correlation (`invocation_id`) + discrete agent authorship. Flattened top-level keys;
    /// all optional. `confidence` required when any other authorship field is supplied.
    #[serde(flatten)]
    pub act: ActInput,
}

/// MCP input for list_resources.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListResourcesInput {
    /// Filter by context ref (UUID or @owner/slug). Bare context names are rejected.
    pub context_ref: Option<String>,
    /// Filter by doc type name (e.g. "task", "research").
    pub doc_type_name: Option<String>,
    /// Filter tasks by workflow stage: `backlog`, `in-progress`, `done`, `cancelled`.
    /// Meaningful only for `doc_type_name = "task"` — no other doc type carries a stage,
    /// so combining them matches nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// Filter goals by lifecycle status: `active`, `completed`, `paused`, `cancelled`.
    /// Meaningful only for `doc_type_name = "goal"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Filter by tag. Returns resources carrying **every** tag listed (AND — each added tag
    /// narrows). Matching is exact per tag and case-insensitive. Unlike `stage` and `status`,
    /// tags are NOT doc-type-scoped — 14 doc types carry them — so this composes with any
    /// `doc_type_name`, or with none, to enumerate a whole axis in one call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// Filter by goal: a ref (UUID or decorated `slug-<uuid>`) of a goal resource. Returns only
    /// resources linked to it via a live `advances`→goal edge (task-only in practice).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Scope to resources homed in one or more cognitive maps (UUID or decorated refs). The result
    /// is the union across the maps. Mutually exclusive with `context_ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cogmap: Option<Vec<String>>,
    /// List these resources by id (UUID or decorated refs), at most 256. Returns the ones you can
    /// see and nothing else: an id that does not exist, is deleted, is not visible to you, or is
    /// an unfinished upload is simply absent from the rows. Composes with every other filter.
    /// With `ids`, the page holds at least as many rows as ids, past the usual 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ids: Option<Vec<String>>,
    /// Max results (default 50, max 200).
    pub limit: Option<i64>,
    /// Pagination offset.
    pub offset: Option<i64>,
    /// Subselect top-level response keys for each row. Anchor key `id`
    /// is always preserved per row. Nested paths (containing `.`) are
    /// rejected with a hint pointing at `jq` — MCP callers should
    /// perform deeper projection at their own end. When None or empty,
    /// no filtering is applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<String>>,
}

/// MCP input for update_resource.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateResourceInput {
    /// UUID of the resource to update.
    pub id: Uuid,
    /// New title.
    pub title: Option<String>,
    /// Set (or replace) the resource's goal: a ref (UUID or decorated `slug-<uuid>`) of the goal
    /// this resource advances. Folds any existing `advances`→goal edge and asserts the new one.
    /// Mutually exclusive with `clear_goal`. Omit to leave the goal edge untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Clear the resource's goal: when `true`, folds the current `advances`→goal edge, leaving it
    /// goal-less. The tri-state complement to `goal` (absent = untouched, `goal` = set/replace,
    /// `clear_goal` = retract). Mutually exclusive with `goal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_goal: Option<bool>,
    /// Move the resource to another context: a context ref, `@owner/slug`, `+team/slug` or a
    /// UUID. A bare name is refused by name. The id, body, both meta tiers and edges are kept;
    /// only the home changes. You must be able to modify the resource and to write into the
    /// destination: a destination you can read but not write is refused, as is a resource you
    /// cannot modify, and one refusal speaks for both. The CLI's `--context-to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_to: Option<String>,
    /// Convert the resource to another doc type, by name (`task`, `research`, `concept`, …; see
    /// `describe_schema` with `view: doc_types`). A name no schema knows is accepted, as a create
    /// of that type is: the resource becomes that unschematized type. The resource keeps its id,
    /// body and home. A `managed_meta` or `title` sent in the same call
    /// is validated against the new type, so a value the new type does not take is refused. The
    /// CLI's `--type-to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_to: Option<String>,
    /// New markdown content. Replaces existing content and triggers
    /// re-processing.
    pub content: Option<String>,
    /// Markdown to add at the end of the body, without reading or resending the body. It is added
    /// to the body the resource holds when the write lands, so two callers appending at once both
    /// land. A line break goes in between when the body does not end in one; start the text with
    /// a blank line if it should be a new paragraph. Not with `content` or `content_block`, and
    /// not headings alone when the body has no other text. Refused while the body is still
    /// uploading, and on a body saved before its exact text was kept, until `content` saves it once. The
    /// `body_token` answered is of the whole body, which may hold text you have not read: read the
    /// resource before replacing its `content` on that token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_append: Option<String>,
    /// Makes a retried `body_append` safe: mint one UUID per append and send it on every attempt.
    /// The same call sent again with its key writes nothing; a different call under a used key is
    /// refused, and so is any repeat after the resource's block history or a field of it was
    /// scrubbed. Keys are never
    /// removed while the resource exists. Only with `body_append`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<Uuid>,
    /// Block-provenance sources this body was distilled from: resource refs (UUID or decorated) or
    /// external http/https URLs. Each becomes a provenance record on the resource's body block (list
    /// position → accretion `seq`). Requires `content` or `body_append` — with no body update there
    /// is nothing to attribute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<String>>,
    /// Which content block the body revise + `sources` target (a block UUID). Omit to address the
    /// resource's sole body block (the default); required to revise a resource that has more than one
    /// block. The block must belong to the resource and be non-folded. Requires `content`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_block: Option<Uuid>,
    /// Managed workflow/provenance frontmatter — a **closed, temper-owned
    /// vocabulary** of optional `temper-*` keys: stage/mode/effort/status/seq/
    /// branch/pr/llm-model/llm-run/provenance. Identity (`title`), type
    /// (`doc_type_name`), and home (`context_ref`/`cogmap`) are first-class
    /// fields on this input, not metadata. An unknown key is rejected;
    /// caller-defined ("bring-your-own") fields belong in `open_meta`.
    #[serde(default)]
    pub managed_meta: Option<ManagedMeta>,
    /// Open (caller-defined) frontmatter as a free-form JSON **object**. Any key
    /// is allowed and stored; recognized keys (`tags`, `keywords`, `descriptor`,
    /// `date`, …) are advertised for shape/ranking but not required. An explicit
    /// **`null` value deletes the key** (in-band verb; unnamed keys are never
    /// touched — there is no whole-object replace).
    #[serde(default)]
    #[schemars(schema_with = "open_meta_input_schema")]
    pub open_meta: Option<serde_json::Value>,
    /// Additive open_meta patch: a JSON object whose values are **arrays**, each unioned
    /// with the list already stored rather than replacing it. Repeating an add is a no-op,
    /// so this expresses "make sure these are present".
    ///
    /// Use this to add a tag; use `open_meta` to replace or clear a list (`{"tags":[]}`).
    /// Sending `{"tags":["x"]}` in `open_meta` replaces every existing tag — correct when
    /// you mean to state the list in full, silent data loss when you meant to add one.
    #[serde(default)]
    pub open_meta_add: Option<serde_json::Value>,
    /// Optional per-key **expected meta values**: the write lands only if every one holds now,
    /// judged under the resource's writer lock in the write's own transaction. Shape:
    /// `{"open": {"<key>": <value>}, "managed": {"temper-<key>": <value>}}`; a top-level `null`
    /// means "absent". A key need not be one this call writes. If any does not hold, nothing is
    /// written and the tool answers an error result (`isError: true`) whose `structuredContent`
    /// has `code` `PRECONDITION_FAILED` and `precondition.failed` listing each key with what is
    /// there now. Make guarded values
    /// unique to you (a claim id): a refusal whose `current` is your own value means an earlier
    /// attempt of yours landed. Not on `facet`, `doc_type`, or identity keys; a key may not be
    /// both guarded here and added to in `open_meta_add`. Only the named keys are guarded. A
    /// misspelled key reads as absent, so an
    /// absence guard on it always holds. This tool's answer is a read taken after the write, so it
    /// can already show a later writer's value.
    #[serde(default)]
    pub expect: Option<temper_core::types::precondition::MetaExpect>,
    /// Optional **expected body**: the `body_token` you read (from `get_resource` with
    /// `include_content`, or from an earlier `update_resource` that wrote `content`). The write
    /// lands only if the resource's readable body is still exactly those bytes, judged under the
    /// resource's writer lock. If it is not, nothing is written and the tool answers an error
    /// result whose `precondition.failed` has a `body` entry whose `current` is the body's token
    /// now: read the resource again with `include_content` and rebase onto that body. A save that
    /// sends only `content` and finds its own bytes already in place (a retry of a save that
    /// landed) is answered as a success, writing nothing. Guards the body only, never the title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_body: Option<String>,
    /// Per-act correlation (`invocation_id`) + discrete agent authorship. Flattened top-level
    /// keys; all optional. `confidence` required when any other authorship field is supplied.
    #[serde(flatten)]
    pub act: ActInput,
}

/// MCP input for update_resource_meta.
///
/// Use when the caller wants to change only a resource's frontmatter
/// (managed_meta / open_meta) without re-chunking or re-embedding the
/// body. This is the MCP peer of `PUT /api/resources/{id}/meta`.
///
/// `managed_meta` is a **closed, temper-owned vocabulary** — exactly the
/// optional `temper-*` Property keys (stage/mode/effort/status/seq/branch/pr/
/// llm-model/llm-run/provenance). Unknown keys are rejected; this path is
/// Property-only — identity (`title`/`slug`), type, and home are NOT accepted
/// here (change them via `update_resource`). `open_meta` stays a free-form JSON
/// object by design — the open tier accepts any key, and is advertised to
/// clients as `type: object` with `additionalProperties: true` (via the
/// `open_meta_input_schema` helper).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateResourceMetaInput {
    /// UUID of the resource to update.
    pub id: Uuid,
    /// New managed (temper-*) frontmatter — a **closed, temper-owned
    /// vocabulary**. Only the typed temper-* keys are accepted; an unknown key
    /// is rejected. Caller-defined fields belong in `open_meta`.
    pub managed_meta: ManagedMeta,
    /// New open (caller-defined) frontmatter as a free-form JSON **object**. Any
    /// key is allowed and stored; recognized keys (`tags`, `keywords`,
    /// `descriptor`, `date`, …) are advertised for shape/ranking but not required.
    #[schemars(schema_with = "open_meta_input_schema")]
    pub open_meta: serde_json::Value,
    /// Optional per-key **expected meta values**: the write lands only if every one holds now,
    /// judged under the resource's writer lock in the write's own transaction. Shape:
    /// `{"open": {"<key>": <value>}, "managed": {"temper-<key>": <value>}}`; a top-level `null`
    /// means "absent". A key need not be one this call writes. If any does not hold, nothing is
    /// written and the tool answers an error result (`isError: true`) whose `structuredContent`
    /// has `code` `PRECONDITION_FAILED` and `precondition.failed` listing each key with what is
    /// there now. Make guarded values
    /// unique to you (a claim id): a refusal whose `current` is your own value means an earlier
    /// attempt of yours landed. Not on `facet`, `doc_type`, or identity keys. Only the named keys
    /// are guarded. A misspelled key reads as absent, so an absence guard on it always holds.
    #[serde(default)]
    pub expect: Option<temper_core::types::precondition::MetaExpect>,
    /// Per-act correlation (`invocation_id`) + discrete agent authorship. Flattened top-level
    /// keys; all optional. `confidence` required when any other authorship field is supplied.
    #[serde(flatten)]
    pub act: ActInput,
}

/// MCP input for delete_resource.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteResourceInput {
    /// UUID of the resource to delete.
    pub id: Uuid,
    /// Per-act correlation (`invocation_id`) + discrete agent authorship. Flattened top-level
    /// keys; all optional. `confidence` required when any other authorship field is supplied.
    #[serde(flatten)]
    pub act: ActInput,
}

// ── Response types ─────────────────────────────────────────────────

/// Status of a create_resource operation.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateStatus {
    Created,
    Existing,
}

/// Typed response for create_resource.
#[derive(Debug, serde::Serialize)]
pub struct CreateResourceResponse {
    pub resource: ResourceView,
    pub status: CreateStatus,
}

// ── Response shaping ───────────────────────────────────────────────

/// Typed response for delete_resource.
#[derive(Debug, serde::Serialize)]
pub struct DeleteResourceResponse {
    pub deleted: bool,
    pub id: Uuid,
}

/// Typed response for update_resource_meta.
#[derive(Debug, serde::Serialize)]
pub struct UpdateResourceMetaResponse {
    pub updated: bool,
    pub id: Uuid,
    /// The resource as the write left it, both meta tiers filled: the `PUT /meta` answer itself,
    /// in the shape `GET /api/resources/{id}/meta` answers.
    pub view: ResourceView,
}

/// MCP's `list_resources` envelope — the paging state a caller needs to know whether it is looking
/// at the whole set or a page of it.
///
/// **The three quantities the shipped agent skill instructs every agent to read — `total`,
/// `returned`, `truncated` — were emitted by the CLI alone.** MCP answered with a bare JSON array,
/// so an agent on this surface could not tell a complete answer from a truncated one and had no
/// signal that it must not conclude a resource is absent. Same defect class as the `ref` this task
/// also closes.
///
/// Every field but `rows` is carried through verbatim from
/// [`temper_workflow::types::resource::ResourceListResponse`] — `returned` and `truncated` are
/// derived once, in that type's `new`, so this surface cannot disagree with the HTTP one about what
/// `truncated` means (`offset + returned < total`, which is `false` on the last page of a walk).
///
/// `rows` is `Vec<serde_json::Value>` because the optional `fields` projection is dynamic by
/// construction — it returns whichever top-level keys the caller named. With no `fields` the values
/// are whole [`ResourceView`]s with the `open-meta` and `embedding-status` sections filled
/// (B1: the view itself carries the field, so the old flattened `EnrichedResource` envelope
/// dissolved into it — the wire keys are the same, at the same depth).
#[derive(Debug, serde::Serialize)]
pub struct ListResourcesResponse {
    pub rows: Vec<serde_json::Value>,
    /// The FILTERED match count — every row the filters admit, before `limit`/`offset`.
    pub total: i64,
    /// This page's row count.
    pub returned: i64,
    /// Are there matching rows beyond this page?
    pub truncated: bool,
    /// The effective page size applied, or `None` for an uncapped page.
    pub limit: Option<i64>,
    /// The offset this page starts at.
    pub offset: i64,
    /// Doc-type histogram over the filtered set.
    pub facets: temper_workflow::types::resource::ResourceFacets,
}

/// The sections every MCP single-resource read asks the door for.
///
/// `open-meta` is the incumbent ask (the view's open tier rode every response before the
/// one-seam migration); `embedding-status` is B1's — the view itself carries the field now, so
/// the response needs no second read and no wrapper shape. One constant, so `get`/`create`/
/// `update` cannot drift on which sections a response carries.
fn enriched_sections() -> SectionSet {
    [ResourceSection::OpenMeta, ResourceSection::EmbeddingStatus]
        .into_iter()
        .collect()
}

/// Read one resource back as the MCP surface answers it — the view with the sections the
/// tool asked for, through the door.
///
/// The single-resource read for `create`/`update`/`get`, so those three cannot drift on
/// which sections a response carries: the door's `GET /api/resources/{id}?sections=` fills
/// both tiers plus the derived embedding readiness on the row the gate already admitted,
/// and the body — when asked — rides the same read as the `body` section and is returned as its
/// own markdown part.
async fn enriched_view(
    client: &TemperClient,
    id: Uuid,
    include_content: bool,
) -> Result<(ResourceView, Option<String>), rmcp::ErrorData> {
    // The body rides the SAME view read as a section, never a second `/content` request: the
    // view's `bytes_merkle` and `body_token` are then computed from the read that returned the
    // body, so the two parts of the answer always describe the same bytes. A token from any other
    // request could name bytes this answer did not emit.
    let sections = if include_content {
        [
            ResourceSection::OpenMeta,
            ResourceSection::EmbeddingStatus,
            ResourceSection::Body,
        ]
        .into_iter()
        .collect()
    } else {
        enriched_sections()
    };
    let mut view = client
        .resources()
        .get(id, Some(&sections))
        .await
        .across_auth(map_read_err)?;
    let body_markdown = if include_content {
        Some(view.content.take().unwrap_or_default())
    } else {
        None
    };
    Ok((view, body_markdown))
}

/// The resource read's refusals. A not-found is the caller's (an unknown, unreadable, or
/// soft-deleted id — the server does not say which, and neither does this) and an erasure is
/// named by its own arm; only what is left is a fault. Before this, every one of them — a
/// typo'd id included — reported `internal_error`. Shared with the MCP resources protocol
/// (`crate::resources`), whose `temper://resources/{id}` reads hit the same doors.
pub(crate) fn map_read_err(e: ClientError) -> rmcp::ErrorData {
    match e {
        ClientError::NotFound { message } => rmcp::ErrorData::invalid_params(message, None),
        ClientError::ResourceErased { id } => erased_error(id),
        other => rmcp::ErrorData::internal_error(format!("Failed to get resource: {other}"), None),
    }
}

/// An erased resource, on every resource tool. `invalid_params` is the kind the two other
/// "this address will not answer" states already take in this file — the not-found and the
/// folded block (`Gone`) — a caller-addressable state, never a server fault. The sentence is
/// core's own, so the tool says "erased" in the words every other surface uses, and an agent
/// can tell it from a not-found: the one answer that means the resource is gone for good.
pub(crate) fn erased_error(id: ResourceId) -> rmcp::ErrorData {
    rmcp::ErrorData::invalid_params(
        temper_core::error::TemperError::ResourceErased(id).to_string(),
        None,
    )
}

// ── Helpers ────────────────────────────────────────────────────────

fn to_text<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
}

/// Classify each wire source (http/https URL → Remote, else ref → Resource) with the
/// shared resolver the CLI uses; an unparseable value is a hard error, never a silent
/// drop. The door's flat-form classifier — the direct binding's `provenance_body`
/// died with the beat G4 swap (its caller, `build_create_command`, crossed whole).
fn resolve_sources(sources: Option<Vec<String>>) -> Result<Vec<ProvenanceSource>, rmcp::ErrorData> {
    sources
        .unwrap_or_default()
        .iter()
        .map(|s| temper_workflow::operations::resolve_provenance_source(s))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| rmcp::ErrorData::invalid_params(format!("invalid sources value: {e}"), None))
}

// ── Tool handlers ──────────────────────────────────────────────────

pub async fn create_resource(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: CreateResourceInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;

    // Validate owner format if provided (stub for R11) — input shaping stays MCP-local.
    if let Some(ref owner) = input.owner {
        if !owner.starts_with('@') && !owner.starts_with('+') {
            return Err(rmcp::ErrorData::invalid_params(
                "owner must start with @ (profile) or + (team)".to_string(),
                None,
            ));
        }
    }

    // Exactly one home: a parse error, so the door's. Everything else the create needs is
    // shaped by `temper_workflow::shaping`, the same function the CLI shapes through, and judged by
    // the server.
    let home = match (input.cogmap.as_deref(), input.context_ref) {
        (Some(_), Some(_)) => {
            return Err(rmcp::ErrorData::invalid_params(
                "context_ref and cogmap are mutually exclusive; supply exactly one home"
                    .to_string(),
                None,
            ));
        }
        (Some(cogmap_ref), None) => Home::Cogmap(
            temper_workflow::operations::parse_ref(cogmap_ref)
                .map_err(|e| {
                    rmcp::ErrorData::invalid_params(format!("invalid cogmap ref: {e}"), None)
                })?
                .0,
        ),
        (None, Some(context_ref)) => Home::Context(context_ref),
        (None, None) => {
            return Err(rmcp::ErrorData::invalid_params(
                "no home specified — supply exactly one of context_ref or cogmap".to_string(),
                None,
            ));
        }
    };

    let payload = shape_create(CreateInput {
        title: input.title,
        doc_type: input.doc_type_name,
        home,
        content: input.content,
        sources: resolve_sources(input.sources)?,
        managed_meta: input.managed_meta,
        open_meta: input.open_meta,
        goal: input
            .goal
            .as_deref()
            .map(|r| {
                temper_workflow::operations::parse_ref(r)
                    .map(|parsed| parsed.0)
                    .map_err(|e| rmcp::ErrorData::invalid_params(e.to_string(), None))
            })
            .transpose()?,
        origin_uri: input.origin_uri,
        idempotency_key: input.idempotency_key,
        act: input.act,
    });

    let mut unconfirmed = None;
    let answer = match client.ingest().create_reporting(&payload).await {
        Ok(view) => Ok(view),
        Err(failure) => {
            unconfirmed = unconfirmed_create_note(&failure, payload.idempotency_key);
            Err(failure.error)
        }
    };
    let view = answer
        .across_auth(map_create_err)
        .map_err(|e| with_note(e, unconfirmed))?;

    // Read back through the same door `get_resource` uses so the response carries both
    // tiers plus derived embedding status, exactly as the shape it replaced did.
    let id = Uuid::from(view.id);
    let (enriched, _) = enriched_view(&client, id, false).await.map_err(|mut e| {
        // The resource exists by now: a bare read error would have the caller create it again. The
        // bare id is named, not the decorated ref, which would put the title in an error.
        e.message = format!(
            "The resource was created as {id}, but it could not be read back: {}. Do not create it \
             again; read it with get_resource.",
            e.message
        )
        .into();
        e
    })?;
    let response = CreateResourceResponse {
        resource: enriched,
        status: CreateStatus::Created,
    };
    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(to_text(&response)),
    ]))
}

/// The create door's refusals (`POST /api/ingest`, one-shot). An idempotent replay onto a
/// resource that has since been erased answers `410 RESOURCE_ERASED` to a caller who held it;
/// that arm names the erasure (`erased_error`) instead of falling to the internal-error catch-all.
fn map_create_err(e: ClientError) -> rmcp::ErrorData {
    match e {
        // F-2: placing a resource into a context requires WRITE on that context, and the
        // door's own gate enforces it for both home kinds. The sentences are the gate's,
        // carried arm-for-arm from the direct binding's error mapping.
        ClientError::ForbiddenDetail { message } => rmcp::ErrorData::invalid_params(message, None),
        ClientError::Forbidden => rmcp::ErrorData::invalid_params(
            "Not authorized to create in this context: placing a resource requires write access, \
             and read access alone (watcher role, a read-only grant, a shared context, or \
             membership in an enclosing team) is not enough."
                .to_string(),
            None,
        ),
        // The service's own sentence, un-prefixed: the direct binding's tool wrapped the
        // resolver's failure with "context not found: ", a prefix the door does not
        // re-apply — the kind (invalid_params) and the gate are identical.
        ClientError::NotFound { message } => rmcp::ErrorData::invalid_params(message, None),
        ClientError::ResourceErased { id } => erased_error(id),
        // The 400 arm speaks the server's own sentence bare: `api_error_cause` strips the
        // API Display's `Bad request: ` status label the relayed body carries — the strip
        // the G3c families introduced, adopted here as this family's declared parity delta.
        // The direct binding destructured the variant and rendered bare; the label was a
        // door-introduced artifact. Kind (invalid_params) and gate identical.
        ClientError::Server {
            status: 400,
            message,
        }
        | ClientError::BadRequest { message } => {
            rmcp::ErrorData::invalid_params(api_error_cause(&message).to_string(), None)
        }
        other => {
            rmcp::ErrorData::internal_error(format!("Failed to create resource: {other}"), None)
        }
    }
}

/// Map a `ProjectionError` to an `rmcp::ErrorData` invalid-params response.
///
/// Centralises the error-boundary translation so both `get_resource` and
/// `list_resources` can call `.map_err(map_projection_err)?` without
/// duplicating the match arms.
fn map_projection_err(e: temper_core::projection::ProjectionError) -> rmcp::ErrorData {
    use temper_core::projection::ProjectionError;
    match e {
        ProjectionError::DottedPath { hint } => rmcp::ErrorData::invalid_params(
            format!("fields supports top-level keys only; use jq for nested projection: {hint}"),
            None,
        ),
        ProjectionError::EmptyField => {
            rmcp::ErrorData::invalid_params("fields contained an empty entry".to_string(), None)
        }
    }
}

// `get_resource` reads through the door's `GET /api/resources/{id}` — identity, the
// managed tier and the open tier come from one router answer, which is what makes this
// door and the HTTP one the same answer. `include_content` fetches the body from the
// door's `/content` read; it leaves the JSON and becomes its own markdown content part —
// an MCP client renders that, and inlining prose into the metadata object would make
// both harder to read.
pub async fn get_resource(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: GetResourceInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;

    let id = temper_workflow::operations::parse_ref(&input.id)
        .map_err(|e| rmcp::ErrorData::invalid_params(e.to_string(), None))?
        .0;

    let include_content = input.include_content.unwrap_or(false);
    let (mut enriched, body_markdown) = enriched_view(&client, id, include_content).await?;
    // `take` rather than a clone: `content: None` omits the key, which is the shape the
    // caller expects when it did not ask for a body.
    let body_markdown = body_markdown.or_else(|| enriched.content.take());

    let enriched_value = serde_json::to_value(&enriched)
        .map_err(|e| rmcp::ErrorData::internal_error(format!("Failed to serialize: {e}"), None))?;

    let filtered = if let Some(fields) = input.fields.as_deref() {
        temper_core::projection::apply_top_level_filter(enriched_value, fields, "id")
            .map_err(map_projection_err)?
    } else {
        enriched_value
    };

    let mut parts = vec![rmcp::model::ContentBlock::text(
        serde_json::to_string_pretty(&filtered).unwrap_or_else(|_| "{}".to_string()),
    )];
    if let Some(markdown) = body_markdown {
        parts.push(rmcp::model::ContentBlock::text(markdown));
    }
    Ok(CallToolResult::success(parts))
}

/// Itemized per-block provenance for a resource, through the door. The access gate lives
/// in the SQL function behind the route — an unreadable resource yields an empty list.
pub async fn get_block_provenance(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: GetBlockProvenanceInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;

    let rows = client
        .resources()
        .provenance(input.resource)
        .await
        .across_auth(|e| {
            rmcp::ErrorData::internal_error(format!("Failed to read provenance: {e}"), None)
        })?;

    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(to_text(&rows)),
    ]))
}

/// Read one content block by address — the three-state resolution (D-D1), through the
/// door. The two denial shapes stay DIFFERENT here, exactly as the tool description
/// promises: an absent address arrives as `Ok(BlockRead::Absent)` — the client
/// synthesizes it from the route's own block-naming 404, never from a foreign one — and
/// renders as data (`state: "absent"`), while a not-visible home arrives as
/// `ClientError::NotFound` and maps to `invalid_params` — denying existence, never 403.
/// A home resource erased under a caller who held it arrives as
/// `ClientError::ResourceErased` (the server's `410 RESOURCE_ERASED`) and maps to the named
/// erased error. A folded successor is addressed by calling this again with its own block id.
pub async fn get_block(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: GetBlockInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;

    let read = client
        .resources()
        .read_block(input.resource, input.block_id)
        .await
        .across_auth(|e| match e {
            ClientError::NotFound { message } => rmcp::ErrorData::invalid_params(message, None),
            // The block's HOME resource was erased and the caller held it: the server answers
            // 410 `RESOURCE_ERASED`, which the client reads before the `BlockRead` parse, so it
            // arrives typed, not as a JSON fault.
            ClientError::ResourceErased { id } => erased_error(id),
            other => rmcp::ErrorData::internal_error(format!("block read failed: {other}"), None),
        })?;

    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(to_text(&read)),
    ]))
}

/// Ledger L2 — a resource's bidirectional `derived_from` lineage: what it derives
/// from (ancestors) and what derives from it (descendants), access-gated, through the
/// door. An unreadable/absent seed is a not-found error (not an empty leak).
pub async fn resource_lineage(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: ResourceLineageInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;

    let id = temper_workflow::operations::parse_ref(&input.id)
        .map_err(|e| rmcp::ErrorData::invalid_params(e.to_string(), None))?
        .0;
    let depth = input.depth.unwrap_or(16).clamp(1, 64);

    let lineage = client
        .resources()
        .lineage(id, Some(depth))
        .await
        .across_auth(|e| match e {
            ClientError::NotFound { message } => rmcp::ErrorData::invalid_params(message, None),
            other => rmcp::ErrorData::internal_error(format!("lineage read failed: {other}"), None),
        })?;

    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(to_text(&lineage)),
    ]))
}

/// Resolve the `ids` refs (trailing-UUID-only) into the CSV the list params carry. A malformed
/// ref, or more than the id-set bound the server enforces, is refused before the round-trip.
fn ids_csv(refs: Option<&[String]>) -> Result<Option<String>, rmcp::ErrorData> {
    let Some(refs) = refs.filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    if refs.len() > MAX_ID_SET_IDS {
        return Err(rmcp::ErrorData::invalid_params(
            format!(
                "`ids` may carry at most {MAX_ID_SET_IDS} ids; this carries {}",
                refs.len()
            ),
            None,
        ));
    }
    let mut ids = Vec::with_capacity(refs.len());
    for r in refs {
        let id = temper_workflow::operations::parse_ref(r).map_err(|e| {
            rmcp::ErrorData::invalid_params(format!("bad resource ref {r:?}: {e}"), None)
        })?;
        ids.push(id.0.to_string());
    }
    Ok(Some(ids.join(",")))
}

/// The page limit a list call sends: 50 by default, clamped at 200 — and never fewer than the
/// number of ids asked for, so a by-id read is not truncated by the page.
fn list_limit(limit: Option<i64>, ids: usize) -> Option<i64> {
    let paged = limit.unwrap_or(50).min(200);
    Some(paged.max(ids as i64))
}

pub async fn list_resources(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: ListResourcesInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;

    // Resolve the optional goal filter ref client-side (trailing-UUID-only, like the write path).
    let goal = input
        .goal
        .as_deref()
        .map(|r| {
            temper_workflow::operations::parse_ref(r)
                .map(|parsed| parsed.0)
                .map_err(|e| rmcp::ErrorData::invalid_params(e.to_string(), None))
        })
        .transpose()?;

    // Resolve the optional cogmap scope (each ref → UUID, trailing-UUID-only) into the CSV the list
    // params carry. Mutually exclusive with context_ref (a resource has one home).
    let cogmap_ids: Option<String> = match input.cogmap.as_deref() {
        Some(refs) if !refs.is_empty() => {
            if input.context_ref.is_some() {
                return Err(rmcp::ErrorData::invalid_params(
                    "context_ref and cogmap are mutually exclusive".to_string(),
                    None,
                ));
            }
            let mut ids = Vec::with_capacity(refs.len());
            for r in refs {
                let id = temper_workflow::operations::parse_ref(r).map_err(|e| {
                    rmcp::ErrorData::invalid_params(format!("bad cogmap ref {r:?}: {e}"), None)
                })?;
                ids.push(id.0.to_string());
            }
            Some(ids.join(","))
        }
        _ => None,
    };

    let ids = ids_csv(input.ids.as_deref())?;
    let id_count = input.ids.as_deref().map_or(0, <[String]>::len);

    // Join the tag list into the CSV the list params carry (same transport constraint as
    // `cogmap_ids`). A tag containing a comma is refused rather than split: over this wire it
    // would silently become two tags and return a narrower set than asked for. Case folding and
    // trimming are the server's job (`filtered_visible_page`), so this door cannot disagree with
    // the CLI about what matches.
    let tags: Option<String> = match input.tags.as_deref() {
        Some(list) if !list.is_empty() => {
            for t in list {
                if t.contains(',') {
                    return Err(rmcp::ErrorData::invalid_params(
                        format!("bad tag {t:?}: a tag may not contain a comma"),
                        None,
                    ));
                }
            }
            Some(list.join(","))
        }
        _ => None,
    };

    // Build list params — context_ref is resolved server-side by filtered_visible_page;
    // bare context names are rejected there (spec Decision 1).
    let params =
        temper_workflow::types::resource::ResourceListParams {
            context_ref: input.context_ref.clone(),
            doc_type_name: input.doc_type_name.clone(),
            stage: input.stage.clone(),
            status: input.status.clone(),
            tags,
            goal,
            cogmap_ids,
            ids,
            limit: list_limit(input.limit, id_count),
            offset: input.offset,
            // Ask for the open tier and the derived embedding readiness on every row. The incumbent
            // response carried both on the list surface (the open tier fetched per id, which is what
            // made that path an N+1; the readiness in a second read after the page) — asking for them
            // as SECTIONS gets the same answer in one statement per section for the whole page, via
            // `readback::meta_batch` and `embed_service::embedding_status_batch`. The managed tier is
            // not a section — it is always present.
            sections: Some(enriched_sections().to_csv().expect(
                "the enriched vocabulary is never empty, so it renders as a `sections` param",
            )),
            ..Default::default()
        };
    let list_result = client
        .resources()
        .list(&params)
        .await
        .across_auth(|e| match e {
            // A bare context name or invalid ref is rejected with BadRequest (spec Decision 1).
            // An unresolvable ref (not visible / not found) yields NotFound.
            // Both are caller errors → invalid_params (400-class).
            ClientError::Server {
                status: 400,
                message,
            }
            | ClientError::BadRequest { message } => {
                rmcp::ErrorData::invalid_params(api_error_cause(&message).to_string(), None)
            }
            ClientError::NotFound { message } => {
                rmcp::ErrorData::invalid_params(format!("unknown filter: {message}"), None)
            }
            other => {
                rmcp::ErrorData::internal_error(format!("Failed to list resources: {other}"), None)
            }
        })?;

    // The rows arrive as `ResourceView`s carrying every section the response owes — the managed
    // tier from `hit_identities`, the open tier and the derived embedding readiness from the
    // `sections` asked for above — so there is no second read and no wrapper shape: the view
    // itself is the wire answer (B1).
    let temper_workflow::types::resource::ResourceListResponse {
        rows,
        total,
        facets,
        returned,
        truncated,
        limit,
        offset,
    } = list_result;

    // Project each ROW, never the envelope: `apply_top_level_filter` keeps the named top-level keys
    // of whatever object it is given, so handing it the envelope would strip `total`/`truncated`
    // and leave the caller with a page it cannot size.
    let mut projected = Vec::with_capacity(rows.len());
    for row in &rows {
        let value = serde_json::to_value(row).map_err(|e| {
            rmcp::ErrorData::internal_error(format!("Failed to serialize: {e}"), None)
        })?;
        projected.push(match input.fields.as_deref() {
            Some(fields) => temper_core::projection::apply_top_level_filter(value, fields, "id")
                .map_err(map_projection_err)?,
            None => value,
        });
    }

    let response = ListResourcesResponse {
        rows: projected,
        total,
        returned,
        truncated,
        limit,
        offset,
        facets,
    };
    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(to_text(&response)),
    ]))
}

pub async fn update_resource(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: UpdateResourceInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;
    // Goal patch is tri-state: `goal` (set/replace, ref resolved client-side) wins over
    // `clear_goal` (retract); absent leaves the goal edge untouched.
    let goal = match (input.goal.as_deref(), input.clear_goal) {
        (Some(r), _) => Some(GoalChange::Set(
            temper_workflow::operations::parse_ref(r)
                .map(|parsed| parsed.0)
                .map_err(|e| rmcp::ErrorData::invalid_params(e.to_string(), None))?,
        )),
        (None, Some(true)) => Some(GoalChange::Clear),
        _ => None,
    };
    // A move adds a second thing `Forbidden` can be about: the destination. The server's refusal
    // is the same bare 403 for both, so the sentence names both rather than send the agent to
    // re-check the wrong one.
    let forbidden = match input.context_to.as_deref() {
        None => "Resource not found or not modifiable".to_string(),
        Some(dest) => format!(
            "Resource not found or not modifiable, or you cannot write into the destination \
             context {dest:?} (a context you can read but not write is refused as a move \
             destination)"
        ),
    };

    // The meta guard and the body guard travel as one expectation, as on HTTP.
    let expect = match (input.expect, input.expect_body) {
        (None, None) => None,
        (meta, body) => Some(temper_core::types::precondition::ResourceExpect {
            body,
            ..meta.map(Into::into).unwrap_or_default()
        }),
    };
    let appends = input.body_append.is_some();
    // The relay retries a failed write itself, so an append always goes out with a key. One minted
    // here covers that retry; a caller learns it only from an answer that could not confirm the
    // append, and otherwise needs its own.
    let idempotency_key = input.idempotency_key.or_else(|| appends.then(Uuid::now_v7));
    let request = shape_update(UpdateInput {
        title: input.title.clone(),
        managed_meta: input.managed_meta,
        open_meta: input.open_meta,
        open_meta_add: input.open_meta_add,
        content: input.content,
        body_append: input.body_append,
        idempotency_key,
        sources: resolve_sources(input.sources)?,
        content_block: input.content_block,
        // Sent as written: the server parses and resolves the ref (a bare name is a 400 naming
        // it) and gates the destination for write.
        context_to: input.context_to.clone(),
        type_to: input.type_to.clone(),
        goal,
        expect,
        act: input.act,
    });

    // The relay re-sends a keyed append itself, and the error it ends on describes only the last
    // send. Once any send got no clear answer the append may be in the body, so every failure below
    // carries this.
    let mut unconfirmed = None;
    let answer = match client
        .resources()
        .update_reporting(input.id, &request)
        .await
    {
        Ok(view) => Ok(view),
        Err(failure) => {
            if appends && failure.may_have_applied {
                unconfirmed = idempotency_key.map(unconfirmed_append_hint);
            }
            match failure.error {
                // A failed guard is answered as a tool result, never through `across_auth`'s
                // JSON-RPC errors (see `refusals::precondition_failed`).
                ClientError::PreconditionFailed { failure } => {
                    let mut refused =
                        super::refusals::precondition_failed("update_resource", failure);
                    refused
                        .content
                        .extend(unconfirmed.map(rmcp::model::ContentBlock::text));
                    return Ok(refused);
                }
                error => Err(error),
            }
        }
    };
    let written = answer.across_auth(|e| match e {
        // Arm-for-arm from the direct binding: the gate's sentence names the withheld
        // capability; missing, not-modifiable and (on a move) an unwritable destination share
        // the Forbidden face on this path, and its sentence names each that can apply.
        ClientError::ForbiddenDetail { message } => rmcp::ErrorData::invalid_params(message, None),
        ClientError::Forbidden => rmcp::ErrorData::invalid_params(forbidden, None),
        ClientError::NotFound { message } => {
            rmcp::ErrorData::invalid_params(format!("Resource not found: {message}"), None)
        }
        // A folded content block under write addressing: the defined gone state, not a
        // server fault — the row persists as history, the address is not writable.
        ClientError::Gone { message } => rmcp::ErrorData::invalid_params(message, None),
        ClientError::ResourceErased { id } => erased_error(id),
        ClientError::Server {
            status: 400,
            message,
        }
        | ClientError::BadRequest { message } => {
            rmcp::ErrorData::invalid_params(api_error_cause(&message).to_string(), None)
        }
        // Every `409` this route answers is the caller's to correct: an append key already used, or
        // a body that cannot be appended to yet.
        ClientError::Conflict { message } => {
            rmcp::ErrorData::invalid_params(api_error_cause(&message).to_string(), None)
        }
        other => {
            rmcp::ErrorData::internal_error(format!("Failed to update resource: {other}"), None)
        }
    });
    let written = written.map_err(|e| with_note(e, unconfirmed))?;

    // A server that predates `body_append` ignores it and answers 200 with no body token.
    if appends && written.body_token.is_none() {
        return Err(rmcp::ErrorData::internal_error(
            "the server did not append: it answered without a body token, so it predates \
             body_append. Any other field sent with it was applied.",
            None,
        ));
    }

    // Return the enriched current state, read back through the same door `get_resource` uses.
    // The body token is the write's own, from the PATCH answer, never this re-read's: it was
    // computed inside the write's transaction and describes exactly the body the write left. A
    // write that sent no `content` and no `body_append` answers none.
    let (mut enriched, _) = match enriched_view(&client, input.id, false).await {
        // The append is in the body by now: a bare read error would have the caller send it again.
        Err(mut e) if appends => {
            e.message = format!(
                "The append landed, but the resource could not be read back: {}. Do not send it again.",
                e.message
            )
            .into();
            return Err(e);
        }
        read => read?,
    };
    enriched.body_token = written.body_token;
    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(to_text(&enriched)),
    ]))
}

/// What to do about an append nobody confirmed. The key is named because the relay may have minted it.
fn unconfirmed_append_hint(key: Uuid) -> String {
    format!(
        "The append may have landed all the same: a send of it got no clear answer, and this error \
         speaks only for the last one. Read the end of the body first. If the text is not there, \
         send the same call again with idempotency_key {key}, which adds it only if it has not \
         landed. Sent without that key, it could be added twice."
    )
}

/// What to do about a create nobody confirmed, `None` when every send of it was refused. The key is
/// named because the tool may have minted it.
pub(crate) fn unconfirmed_create_note(failure: &SendFailure, key: Option<Uuid>) -> Option<String> {
    let key = key.filter(|_| failure.may_have_applied)?;
    Some(format!(
        "The resource may have been created all the same: a send of this create got no clear answer, \
         and this error speaks only for the last one. Send the same call again with idempotency_key \
         {key}: it returns the resource if it exists, and creates it only if not. Sent without that \
         key, it could be created twice."
    ))
}

/// `e`, with `note` on its own line after the message.
pub(crate) fn with_note(mut e: rmcp::ErrorData, note: Option<String>) -> rmcp::ErrorData {
    if let Some(note) = note {
        e.message = format!("{}\n{note}", e.message).into();
    }
    e
}

pub async fn annotate_resource(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: AnnotateResourceInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;

    // Classify each source (http/https URL → Remote, else ref → Resource) with the shared resolver;
    // an unparseable value is a hard error, never a silent drop.
    let sources = resolve_sources(Some(input.sources))?;
    let request = shape_annotate(AnnotateInput {
        sources,
        content_block: input.content_block,
        act: input.act,
    });

    client
        .resources()
        .annotate(input.id, &request)
        .await
        .across_auth(|e| match e {
            ClientError::ForbiddenDetail { message } => {
                rmcp::ErrorData::invalid_params(message, None)
            }
            ClientError::Forbidden => rmcp::ErrorData::invalid_params(
                "Resource not found or not modifiable".to_string(),
                None,
            ),
            ClientError::NotFound { message } => {
                rmcp::ErrorData::invalid_params(format!("Resource not found: {message}"), None)
            }
            // A folded content block under write addressing: the defined gone state, not a
            // server fault — the row persists as history, the address is not writable.
            ClientError::Gone { message } => rmcp::ErrorData::invalid_params(message, None),
            ClientError::ResourceErased { id } => erased_error(id),
            ClientError::Server {
                status: 400,
                message,
            }
            | ClientError::BadRequest { message } => {
                rmcp::ErrorData::invalid_params(api_error_cause(&message).to_string(), None)
            }
            other => rmcp::ErrorData::internal_error(
                format!("Failed to annotate resource: {other}"),
                None,
            ),
        })?;

    // Return the itemized provenance so the caller sees the rows it just recorded (the read that
    // proves the annotate landed), rather than re-fetching the unchanged resource body — through
    // the same door.
    let rows = client
        .resources()
        .provenance(input.id)
        .await
        .across_auth(|e| {
            rmcp::ErrorData::internal_error(format!("Failed to read provenance: {e}"), None)
        })?;
    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(to_text(&rows)),
    ]))
}

pub async fn update_resource_meta(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: UpdateResourceMetaInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;

    // Meta only, by decision (task 01a1ec86-0d90-767a-b7a6-6d97c916bfc4): this door never moves
    // or converts. Its route's payload has no move field, and a move is a placement act with its
    // own destination gate, which belongs on the one door that carries it, `update_resource`.
    // The tool description says so, so the absence is a stated choice.
    //
    // The door's meta-only PUT runs the same translator's meta-only branch (body=None,
    // both meta tiers stated in full, update_meta audit, edge reconciliation). The
    // payload's resource_id/hash fields are vestigial wire baggage — the handler takes
    // the id from the path and the backend dropped caller-supplied hashes (recomputed
    // server-side, Phase 5) — so they carry named placeholders, not claims.
    let payload = temper_core::types::managed_meta::MetaUpdatePayload {
        expect: input.expect,
        resource_id: ResourceId::from(input.id),
        managed_meta: input.managed_meta,
        open_meta: input.open_meta,
        managed_hash: String::new(),
        open_hash: String::new(),
        act: input.act,
    };

    // A failed guard is answered as a tool result, never through `across_auth`'s JSON-RPC
    // errors (see `refusals::precondition_failed`).
    let answer = match client.resources().update_meta(input.id, &payload).await {
        Err(ClientError::PreconditionFailed { failure }) => {
            return Ok(super::refusals::precondition_failed(
                "update_resource_meta",
                failure,
            ))
        }
        other => other,
    };
    let view = answer.across_auth(|e| match e {
        ClientError::ForbiddenDetail { message } => rmcp::ErrorData::invalid_params(message, None),
        ClientError::Forbidden => rmcp::ErrorData::invalid_params(
            "Resource not found or not modifiable".to_string(),
            None,
        ),
        ClientError::NotFound { message } => {
            rmcp::ErrorData::invalid_params(format!("Resource not found: {message}"), None)
        }
        ClientError::ResourceErased { id } => erased_error(id),
        ClientError::Server {
            status: 400,
            message,
        }
        | ClientError::BadRequest { message } => {
            rmcp::ErrorData::invalid_params(api_error_cause(&message).to_string(), None)
        }
        other => rmcp::ErrorData::internal_error(
            format!("Failed to update resource meta: {other}"),
            None,
        ),
    })?;

    // The write's own answer, never a second read: a re-read could show a later writer's
    // value, and a claimant reads this view to see what its write left.
    let response = UpdateResourceMetaResponse {
        updated: true,
        id: input.id,
        view,
    };
    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(to_text(&response)),
    ]))
}

pub async fn delete_resource(
    svc: &TemperMcpService,
    parts: &http::request::Parts,
    input: DeleteResourceInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let client = svc.relay_client(parts)?;

    // DELETE has no body — per-act authorship rides the query string at the door. The
    // CLI-side `force` concern stays false: the backend ignores it, as the direct
    // binding's command did.
    let response = client
        .resources()
        .delete(input.id, &input.act)
        .await
        .map(|_| ())
        // A post-edge 401 speaks its own arm FIRST (deactivated / machine gate /
        // expired-in-flight) — the family's discipline, never an internal fault with
        // a CLI login hint spoken to an MCP caller.
        .across_auth(|e| match e {
            ClientError::ForbiddenDetail { message } => {
                rmcp::ErrorData::invalid_params(message, None)
            }
            ClientError::Forbidden => rmcp::ErrorData::invalid_params(
                "Resource not found or not modifiable".to_string(),
                None,
            ),
            ClientError::NotFound { message } => {
                rmcp::ErrorData::invalid_params(format!("Resource not found: {message}"), None)
            }
            ClientError::ResourceErased { id } => erased_error(id),
            // The door runs the act-authorship validation the direct binding ran
            // client-side (e.g. reasoning without a confidence band) and answers 400 —
            // a caller error, never a server fault.
            ClientError::Server {
                status: 400,
                message,
            }
            | ClientError::BadRequest { message } => {
                rmcp::ErrorData::invalid_params(api_error_cause(&message).to_string(), None)
            }
            other => {
                rmcp::ErrorData::internal_error(format!("Failed to delete resource: {other}"), None)
            }
        })
        .map(|_| DeleteResourceResponse {
            deleted: true,
            id: input.id,
        })?;

    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(to_text(&response)),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An erased resource is a named caller-addressable state, not a fault: `invalid_params`,
    /// speaking "erased". FAILS IF the erased arm in `map_read_err` is removed (it falls to the
    /// catch-all `INTERNAL_ERROR`).
    #[test]
    fn the_read_maps_an_erasure_to_a_named_invalid_params() {
        let id = ResourceId::from(Uuid::now_v7());
        let err = map_read_err(ClientError::ResourceErased { id });
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(err.message, format!("resource {id} was erased"));
    }

    /// A not-found stays distinct from the erasure — a soft delete, a move and an unreadable id
    /// all answer it (spec §8) — and is the caller's, not a fault. FAILS IF the not-found arm is
    /// removed (`INTERNAL_ERROR`) or merged into the erased one (the message would say "erased").
    #[test]
    fn the_read_maps_a_not_found_to_invalid_params_without_saying_erased() {
        let err = map_read_err(ClientError::NotFound {
            message: "resource not found".to_owned(),
        });
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(!err.message.contains("erased"), "{}", err.message);
    }

    /// An idempotent create replayed onto an erased resource answers `410 RESOURCE_ERASED`; the
    /// tool names it. FAILS IF the erased arm is removed from `map_create_err` (the catch-all
    /// answers `INTERNAL_ERROR`).
    #[test]
    fn the_create_maps_an_erasure_to_a_named_invalid_params() {
        let id = ResourceId::from(Uuid::now_v7());
        let err = map_create_err(ClientError::ResourceErased { id });
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(err.message, format!("resource {id} was erased"));
    }

    /// Everything else is still a fault, as before.
    #[test]
    fn the_read_maps_anything_else_to_internal_error() {
        let err = map_read_err(ClientError::Server {
            status: 500,
            message: "boom".to_owned(),
        });
        assert_eq!(err.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    }

    /// Gap 1 regression: `managed_meta` is a typed `ManagedMeta`, so an MCP
    /// client passing a real JSON object (not a string-encoded one)
    /// deserializes straight into the typed shape.
    #[test]
    fn create_resource_input_accepts_object_valued_managed_meta() {
        let raw = serde_json::json!({
            "context_ref": "@me/demo",
            "doc_type_name": "task",
            "title": "Demo Task",
            "managed_meta": { "temper-stage": "backlog", "temper-mode": "build" },
        });
        let input: CreateResourceInput =
            serde_json::from_value(raw).expect("object-valued managed_meta must deserialize");
        let managed = input.managed_meta.expect("managed_meta present");
        assert_eq!(managed.stage.as_deref(), Some("backlog"));
        assert_eq!(managed.mode.as_deref(), Some("build"));
    }

    /// `managed_meta` is a closed vocabulary: an unknown key under it must be
    /// rejected at input parse, not silently absorbed. Proves the closed
    /// `ManagedMeta` type reaches the MCP tool boundary.
    #[test]
    fn create_input_rejects_unknown_managed_key() {
        let raw = serde_json::json!({
            "context_ref": "@me/temper",
            "doc_type_name": "task",
            "title": "T",
            "managed_meta": { "my-tag": "x" },
        });
        let err = serde_json::from_value::<CreateResourceInput>(raw).unwrap_err();
        assert!(
            err.to_string().contains("my-tag"),
            "unknown managed key must be rejected at input parse, got: {err}"
        );
    }

    #[test]
    fn update_resource_input_accepts_object_valued_managed_meta() {
        let raw = serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000000",
            "managed_meta": { "temper-stage": "done" },
        });
        let input: UpdateResourceInput =
            serde_json::from_value(raw).expect("object-valued managed_meta must deserialize");
        assert_eq!(
            input
                .managed_meta
                .expect("managed_meta present")
                .stage
                .as_deref(),
            Some("done"),
        );
    }

    /// The non-authored MCP write inputs (update / delete) accept the same flattened act fields, so
    /// an agent can correlate + author an update/delete the same way it does a create.
    #[test]
    fn update_resource_input_accepts_act_authorship_fields() {
        let raw = serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000000",
            "open_meta": { "reviewed_by": "qa" },
            "invocation_id": "019f0e28-1750-7490-919f-5e51c92c8391",
            "reasoning": "applying review outcome",
            "confidence": "confident",
        });
        let input: UpdateResourceInput =
            serde_json::from_value(raw).expect("flattened act fields must deserialize");
        assert!(input.act.invocation_id.is_some());
        assert_eq!(
            input.act.confidence,
            Some(temper_core::types::ConfidenceBand::Confident)
        );
        assert!(!input.act.into_act_context().expect("assembles").is_empty());
    }

    #[test]
    fn delete_resource_input_accepts_act_authorship_fields() {
        let raw = serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000000",
            "reasoning": "tombstoning the duplicate",
            "confidence": "tentative",
        });
        let input: DeleteResourceInput =
            serde_json::from_value(raw).expect("flattened act fields must deserialize");
        assert_eq!(
            input.act.reasoning.as_deref(),
            Some("tombstoning the duplicate")
        );
        assert!(!input.act.into_act_context().expect("assembles").is_empty());
    }

    /// Chunk B: the flattened [`ActInput`] discrete fields deserialize as top-level keys on the
    /// MCP input (invocation_id + the authorship fields), and assemble into an `ActContext`.
    #[test]
    fn create_resource_input_accepts_act_authorship_fields() {
        let raw = serde_json::json!({
            "context_ref": "@me/demo",
            "doc_type_name": "task",
            "title": "Demo Task",
            "invocation_id": "019f0e28-1750-7490-919f-5e51c92c8391",
            "reasoning": "seeding the demo corpus",
            "confidence": "probable",
            "persona": "steward",
        });
        let input: CreateResourceInput =
            serde_json::from_value(raw).expect("flattened act fields must deserialize");
        assert_eq!(
            input.act.confidence,
            Some(temper_core::types::ConfidenceBand::Probable)
        );
        assert_eq!(
            input.act.reasoning.as_deref(),
            Some("seeding the demo corpus")
        );
        assert_eq!(input.act.persona.as_deref(), Some("steward"));
        assert!(input.act.invocation_id.is_some(), "invocation_id present");
        // And it assembles into a non-empty ActContext.
        let ctx = input.act.into_act_context().expect("assembles");
        assert!(!ctx.is_empty());
    }

    /// Chunk B: the flattened authorship/correlation fields must inline as a string enum
    /// (`confidence`) and a string-uuid (`invocation_id`) in the generated schema — a `$ref` into
    /// `$defs` reaches the Anthropic tool-use layer with no type signal and comes back as `null`
    /// (the same bug fixed for EdgeKind/Polarity). Generated via the exact rmcp runtime path.
    #[test]
    fn create_resource_input_schema_inlines_act_fields() {
        let generator = schemars::generate::SchemaSettings::draft2020_12().into_generator();
        let schema = serde_json::to_value(generator.into_root_schema_for::<CreateResourceInput>())
            .expect("schema serializes");

        // confidence: inline string enum (the trailing `null` is the field's Option-ness).
        let confidence = &schema["properties"]["confidence"];
        assert!(
            confidence.get("$ref").is_none(),
            "confidence must inline, not $ref: {confidence}"
        );
        let variants: Vec<&str> = confidence
            .get("enum")
            .and_then(|e| e.as_array())
            .expect("confidence carries inline enum variants")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(variants, ["tentative", "probable", "confident"]);

        // invocation_id: inline string-uuid, not a $ref into $defs.
        let invocation = &schema["properties"]["invocation_id"];
        assert!(
            invocation.get("$ref").is_none(),
            "invocation_id must inline, not $ref: {invocation}"
        );
        assert_eq!(
            invocation.get("format").and_then(|f| f.as_str()),
            Some("uuid"),
            "invocation_id inlines as a uuid-format string: {invocation}"
        );

        // correlation_id: same contract. A caller-minted act-grain thread is useless if the tool
        // layer sees `null` where a uuid should be.
        let correlation = &schema["properties"]["correlation_id"];
        assert!(
            correlation.get("$ref").is_none(),
            "correlation_id must inline, not $ref: {correlation}"
        );
        assert_eq!(
            correlation.get("format").and_then(|f| f.as_str()),
            Some("uuid"),
            "correlation_id inlines as a uuid-format string: {correlation}"
        );
        assert!(
            !schema.to_string().contains("CorrelationId"),
            "CorrelationId must not survive as a named $defs entry: {schema}"
        );
    }

    /// Gap 1: the generated JsonSchema must describe `managed_meta` as the
    /// concrete `ManagedMeta` object rather than free-form JSON — that
    /// concreteness is what stops MCP clients from string-encoding the field.
    /// Under the self-contained-declarations rule the concreteness is INLINE:
    /// the property advertises `type: object` with named properties and no
    /// `$ref`. Before the rule the property `$ref`'d a `$defs` entry and this
    /// test keyed on the type name appearing in the schema string.
    #[test]
    fn create_resource_input_managed_meta_schema_is_concrete() {
        let schema = serde_json::to_value(schemars::schema_for!(CreateResourceInput))
            .expect("schema serializes");
        let managed = &schema["properties"]["managed_meta"];
        assert!(
            managed.get("$ref").is_none(),
            "managed_meta must be inlined, not a $ref: {managed}"
        );
        let is_object = match &managed["type"] {
            serde_json::Value::String(s) => s == "object",
            serde_json::Value::Array(items) => items.iter().any(|v| v.as_str() == Some("object")),
            _ => false,
        };
        assert!(
            is_object,
            "managed_meta must advertise type object: {managed}"
        );
        assert!(
            managed["properties"].is_object(),
            "managed_meta must carry its named properties inline, not free-form: {managed}"
        );
    }
}

#[cfg(test)]
mod enriched_resource_tests {
    use super::*;
    use temper_core::types::ids::ProfileId;

    /// A view as the read paths hand one over: `with_derived_refs` has run, so `ref` and
    /// `context_ref` are filled from the columns beside them rather than by this fixture.
    pub(super) fn sample_view() -> ResourceView {
        use temper_core::types::ids::ContextId;
        let nil = uuid::Uuid::nil();
        ResourceView {
            body_token: None,
            id: ResourceId::from(uuid::Uuid::now_v7()),
            r#ref: String::new(),
            title: "Wire the widget".to_string(),
            origin_uri: "temper://fixture/task-doc".to_string(),
            kb_context_id: Some(ContextId::from(nil)),
            context_name: Some("temper".to_string()),
            context_slug: Some("temper".to_string()),
            context_owner_ref: Some("@me".to_string()),
            context_ref: None,
            cogmap_id: None,
            cogmap_name: None,
            doc_type_name: "task".to_string(),
            owner_handle: "me".to_string(),
            owner_profile_id: ProfileId::from(nil),
            originator_profile_id: ProfileId::from(nil),
            is_active: true,
            created: chrono::Utc::now(),
            updated: chrono::Utc::now(),
            changed_by_me_at: None,
            body_hash: None,
            ingest_state: Some(temper_core::types::resource::IngestState::Complete),
            ingest_ended: None,
            body_storage: Some(temper_core::types::resource::BodyStorage::Derived),
            bytes_merkle: None,
            byte_blocks: None,
            managed_meta: ManagedMeta {
                stage: Some("in-progress".to_string()),
                ..ManagedMeta::default()
            },
            open_meta: None,
            content: None,
            embedding_status: None,
            reach: None,
        }
        .with_derived_refs()
    }

    /// The MCP response is the view itself, the `embedding-status` section asked for.
    ///
    /// B1 dissolved the flattened `EnrichedResource` wrapper into the view that carries the
    /// field, so the wire answer is the door's own `ResourceView` with `embedding_status`
    /// filled — the same keys at the same depth the wrapper used to emit, which is what keeps
    /// `fields` projection (TOP-LEVEL keys anchored on `id`) working unchanged.
    #[test]
    fn the_mcp_response_is_the_view_with_the_section_asked_for() {
        let mut view = sample_view();
        let expected_ref = view.r#ref.clone();

        // Not requested: the key is absent — never a null, never a fourth state.
        let not_asked = serde_json::to_value(&view).expect("serialize view");
        assert!(
            !not_asked
                .as_object()
                .expect("object")
                .contains_key("embedding_status"),
            "an unasked section omits the key: {not_asked}"
        );

        // Requested (what `enriched_view` always asks): the key rides at the top level,
        // beside the view's own keys.
        view.embedding_status = Some(EmbeddingStatus::Ready);
        let answered = serde_json::to_value(&view).expect("serialize view");
        assert_eq!(answered["embedding_status"], "ready");

        // `ref` is the affordance this task exists to deliver to MCP callers. It is the decorated
        // form, derived once by `with_derived_refs`, never re-derived at render time.
        assert_eq!(
            answered["ref"].as_str(),
            Some(expected_ref.as_str()),
            "every MCP resource response carries a decorated ref: {answered}"
        );
        assert_eq!(
            expected_ref,
            temper_core::refs::decorated_ref(&view.title, view.id)
        );
    }

    /// The four workflow values a caller used to read as flat columns are still reachable — one
    /// level down, under their canonical `temper-*` names. Dropping the hoist was lossless on this
    /// surface too, not only on the HTTP one.
    #[test]
    fn workflow_metadata_reaches_the_mcp_caller_under_managed_meta() {
        let view = ResourceView {
            embedding_status: Some(EmbeddingStatus::Ready),
            ..sample_view()
        };
        let v = serde_json::to_value(&view).expect("serialize");

        assert_eq!(v["managed_meta"]["temper-stage"], "in-progress");
        assert!(
            v.as_object().expect("object").get("stage").is_none(),
            "`stage` is not hoisted onto the MCP response either: {v}"
        );
    }

    /// The list envelope carries the paging state the shipped agent skill tells agents to read.
    ///
    /// `returned` and `truncated` are not recomputed here — they are carried through from
    /// `ResourceListResponse::new`, which is the one place the `offset + returned < total`
    /// derivation lives. This asserts the carry, not a second derivation.
    #[test]
    fn list_envelope_carries_returned_and_truncated() {
        use temper_workflow::types::resource::{ResourceFacets, ResourceListResponse};

        let page = ResourceListResponse::new(
            vec![sample_view()],
            25,
            ResourceFacets::default(),
            Some(1),
            0,
        );
        let response = ListResourcesResponse {
            rows: vec![serde_json::json!({})],
            total: page.total,
            returned: page.returned,
            truncated: page.truncated,
            limit: page.limit,
            offset: page.offset,
            facets: page.facets,
        };

        let v = serde_json::to_value(&response).expect("serialize");
        assert_eq!(v["total"], 25);
        assert_eq!(v["returned"], 1);
        assert_eq!(
            v["truncated"], true,
            "24 of 25 matching rows are beyond this page: {v}"
        );
        assert_eq!(v["limit"], 1);
        assert_eq!(v["offset"], 0);
    }
}

#[cfg(test)]
mod fields_projection_tests {
    use super::*;

    #[test]
    fn get_resource_input_is_ref_only() {
        let raw = serde_json::json!({ "id": "my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2" });
        let input: GetResourceInput = serde_json::from_value(raw).unwrap();
        assert_eq!(input.id, "my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2");
    }

    #[test]
    fn get_resource_input_accepts_fields() {
        // Compile-time check that GetResourceInput carries the field.
        let _input = GetResourceInput {
            id: "x".to_string(),
            include_content: Some(false),
            fields: Some(vec!["managed_meta".to_string()]),
        };
    }

    /// Projection over a REAL serialized response, not a hand-written stub.
    ///
    /// The stub this replaced still listed `slug` and `owner`, keys the shape has not carried for
    /// some time — a projection test written against an invented object cannot notice that the
    /// object it projects has stopped existing. Serializing the actual type is what ties this
    /// assertion to the wire.
    #[test]
    fn enriched_resource_filtered_by_fields_preserves_id_and_managed_meta() {
        let view = ResourceView {
            embedding_status: Some(EmbeddingStatus::Ready),
            ..super::enriched_resource_tests::sample_view()
        };
        let value = serde_json::to_value(&view).expect("serialize");
        let filtered = temper_core::projection::apply_top_level_filter(
            value,
            &["managed_meta".to_string()],
            "id",
        )
        .expect("filter");

        assert!(filtered.get("id").is_some(), "anchor id missing");
        assert_eq!(filtered["managed_meta"]["temper-stage"], "in-progress");
        assert!(filtered.get("title").is_none(), "title should be dropped");
        assert!(
            filtered.get("ref").is_none(),
            "an unnamed field is dropped even when it is the one this task added"
        );
    }

    #[test]
    fn list_resources_input_accepts_fields() {
        // Compile-time check that ListResourcesInput grows the fields field.
        let _input = ListResourcesInput {
            context_ref: None,
            doc_type_name: None,
            stage: None,
            status: None,
            tags: None,
            goal: None,
            cogmap: None,
            ids: None,
            limit: None,
            offset: None,
            fields: Some(vec!["managed_meta".to_string()]),
        };
    }

    /// MCP can filter by `stage` and `status`, not only by goal and cogmap.
    ///
    /// Until 2026-07-28 `ListResourcesInput` carried neither, so the door agents come
    /// through could not narrow a task list by stage at all while the CLI and API could —
    /// a parity gap discoverable only by an agent attempting it and getting everything
    /// back. Constructed via the deserializer rather than a struct literal so this also
    /// pins the wire names an MCP caller actually sends.
    #[test]
    fn list_resources_input_accepts_stage_and_status() {
        let input: ListResourcesInput = serde_json::from_value(serde_json::json!({
            "doc_type_name": "goal",
            "stage": "in-progress",
            "status": "active",
        }))
        .expect("stage and status must deserialize from the MCP wire shape");
        assert_eq!(input.stage.as_deref(), Some("in-progress"));
        assert_eq!(input.status.as_deref(), Some("active"));
    }

    /// MCP takes `tags` as a LIST, not the CSV the HTTP layer carries.
    ///
    /// The wire shapes diverge on purpose: the list endpoint is a GET whose params ride the
    /// query string (serde_urlencoded encodes no sequences), so the CSV is a transport
    /// constraint of *that* door — not a shape to propagate to a JSON-RPC caller that can send
    /// an array natively. The join to CSV happens inside the tool. Constructed via the
    /// deserializer so this pins the wire name an MCP caller actually sends.
    #[test]
    fn list_resources_input_accepts_a_tag_list() {
        let input: ListResourcesInput = serde_json::from_value(serde_json::json!({
            "tags": ["ci", "security"],
        }))
        .expect("tags must deserialize as a list from the MCP wire shape");
        assert_eq!(
            input.tags.as_deref(),
            Some(["ci".to_string(), "security".to_string()].as_slice())
        );
        // And no doc_type_name is required alongside it — tags are not doc-type-scoped, which
        // is what lets one call enumerate an axis that spans 14 doc types.
        assert_eq!(input.doc_type_name, None);
    }

    /// `ids` resolves each ref to its trailing UUID, refuses a malformed ref and a set over the
    /// id-set bound, and is `None` when absent or empty.
    #[test]
    fn ids_csv_resolves_refs_and_refuses_over_the_bound() {
        assert_eq!(ids_csv(None).unwrap(), None);
        assert_eq!(ids_csv(Some(&[])).unwrap(), None);
        let (u1, u2) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let refs = vec![format!("a-note-{u1}"), u2.to_string()];
        assert_eq!(
            ids_csv(Some(&refs)).unwrap().as_deref(),
            Some(format!("{u1},{u2}").as_str())
        );
        assert!(ids_csv(Some(&["junk".to_string()])).is_err());
        let over = vec![uuid::Uuid::nil().to_string(); MAX_ID_SET_IDS + 1];
        assert!(ids_csv(Some(&over)).is_err());
    }

    /// The page limit: 50 by default and clamped at 200 — but a by-id read holds at least as
    /// many rows as ids, past the clamp, so 256 ids are never truncated.
    #[test]
    fn list_limit_holds_every_asked_id() {
        assert_eq!(list_limit(None, 0), Some(50));
        assert_eq!(list_limit(Some(500), 0), Some(200));
        assert_eq!(
            list_limit(None, MAX_ID_SET_IDS),
            Some(MAX_ID_SET_IDS as i64)
        );
        assert_eq!(list_limit(Some(10), 30), Some(30));
        assert_eq!(list_limit(Some(100), 30), Some(100));
    }

    #[test]
    fn enriched_resource_carries_decorated_ref() {
        let id = uuid::Uuid::parse_str("019e84ab-26ba-7560-9d34-c60d74a9fbe2").unwrap();
        let got = temper_workflow::operations::decorated_ref(
            "My Task",
            temper_core::types::ids::ResourceId(id),
        );
        assert_eq!(got, "my-task-019e84ab-26ba-7560-9d34-c60d74a9fbe2");
    }

    #[test]
    fn enriched_resource_array_filtered_by_fields() {
        let value = serde_json::json!([
            {
                "id": "11111111-1111-1111-1111-111111111111",
                "title": "A",
                "managed_meta": {"stage": "done"}
            },
            {
                "id": "22222222-2222-2222-2222-222222222222",
                "title": "B",
                "managed_meta": {"stage": "in-progress"}
            }
        ]);
        let filtered = temper_core::projection::apply_top_level_filter(
            value,
            &["managed_meta".to_string()],
            "id",
        )
        .expect("filter");
        let arr = filtered.as_array().expect("array");
        assert_eq!(arr.len(), 2);
        for row in arr {
            assert!(row.get("id").is_some());
            assert!(row.get("managed_meta").is_some());
            assert!(row.get("title").is_none());
        }
    }
}
