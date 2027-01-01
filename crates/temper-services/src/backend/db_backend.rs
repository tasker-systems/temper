//! `DbBackend` — the server's write commands over the substrate, as its own methods.
//!
//! Reads delegate to `temper_substrate::readback`; writes compose `temper_substrate::writes`. The SQL is
//! unqualified against the one schema (`public`); the connection's search_path resolves all references.
//!
//! Every read and write command answers in `ResourceView` — real timestamps (event-sourced from
//! `kb_events.occurred_at`), name-only doc type, no fabricated fields. The §7-dissolved fields
//! (`kb_doc_type_id`, `slug`, `managed_hash`, `open_hash`) are gone. See `native_resource_view` and
//! the historical §9 parity floor.

use crate::authz::{
    authorize, citation_subject, require_machine_principal, AuditAuthority, AuditorJobAuthority,
    Principal,
};
use crate::backend::body_append::AppendKey;
use crate::backend::precondition;
use crate::backend::region_clocks;
use crate::backend::write_floor::{self, TargetLock};
use chrono::Utc;
use sqlx::PgPool;
use temper_macros::act_span;

use crate::commands::{
    AdvanceStewardWatermark, AnnotateResource, AssertRelationship, AuditorDispatchTick, BodyUpdate,
    CloseInvocation, CommandOutput, CommitDataArtifact, CompleteAuditorJob, CreateCognitiveMap,
    CreateResource, DeleteResource, FoldRelationship, GoalPatch, MaterializeOnThreshold,
    OpenInvocation, ReblockResources, ReconcileCognitiveMap, RecordCitationAudit, RetractFacet,
    RetypeRelationship, ReweightRelationship, SetFacet, ShowResource, StewardDispatchTick,
    UpdateResource,
};
use temper_core::error::TemperError;
use temper_core::types::authorship::ActContext;
use temper_core::types::data_artifact::{
    overlong_kind, unstorable_nul, ArtifactCommitResponse, KindOwnerInput,
};
use temper_core::types::graph;
use temper_core::types::home::HomeAnchor;
use temper_core::types::ids::{
    BlobId, CogmapId, ContextId, EdgeId, EntityId, InvocationId, ProfileId, PropertyId, ResourceId,
};
use temper_core::types::ingest::{
    AppendBlockPayload, BlocksResponse, FinalizePayload, SegmentInfo, SegmentedBegin,
    SegmentedBeginResponse,
};
use temper_core::types::materialize::{
    default_lens_for, MaterializeAck, DEFAULT_MATERIALIZE_THRESHOLD,
};
use temper_core::types::property_owner::PropertyOwner;
use temper_core::types::reblock::{
    ReblockCandidate, ReblockOutcome, ReblockReceipt, ReblockScope, ReblockSummary,
};
use temper_core::types::reconcile::{
    CharterDisposition, CreateCogmapOutcome, ReconcileCogmapRequest, ReconcileOutcome,
    ReconcileTelos,
};
use temper_core::types::relationship_requests::RelationshipTarget;
use temper_core::types::resource_view::{ResourceSection, ResourceView, SectionSet};
use temper_core::types::steward::AdvanceWatermarkAck;
use temper_core::types::workflow_job::{AnchorJobPayload, DispatchType, Persona};
use temper_substrate::payloads::AnchorRef;
use temper_workflow::operations::Surface;

use temper_substrate::content::PreparedBlock;
use temper_substrate::events::{fire_with, EventContext, SeedAction};
use temper_substrate::keys::{key_fate, KeyFate};
use temper_substrate::readback;
use temper_substrate::writes;

/// Bridge a temper-substrate (`anyhow`) or database error into `TemperError` without naming
/// `anyhow` (temper-api does not depend on it): the `500` class, carrying the message. Two
/// exceptions, each rolled back with nothing applied: a lock wait past the write-side bound
/// (`55P03`, `write_floor::hit_lock_bound`) answers [`TemperError::ResourceBusy`] (`503`), and a
/// value past a storage limit (`54000`, `crate::error::exceeded_program_limit`) answers
/// [`TemperError::BadRequest`] (`400`). Classified HERE, at the bridge every door uses, so no
/// door's mapping can flatten either to a `500`.
pub(super) fn api_err<E: Into<anyhow::Error>>(e: E) -> TemperError {
    let e = e.into();
    if write_floor::hit_lock_bound(&e) {
        return TemperError::ResourceBusy;
    }
    // A value past a storage limit (`54000`, an over-size index row) rolled back with nothing
    // applied: the caller's input, so a `400` it can act on rather than a `500` (issue #1258).
    if crate::error::exceeded_program_limit(&e) {
        return TemperError::BadRequest(crate::error::VALUE_TOO_LARGE_MESSAGE.to_string());
    }
    // A write of an edge erased while the write waited on the edge's row lock: the SQL guard's
    // refusal (`_resource_write_guard_owner`, `_project_relationship_folded`). The erased edge is
    // folded, so the answer is the one `check_edge_mutable` gives the same write sent after the
    // erasure, word for word, and never a `500`.
    if let Some(edge) = crate::error::erased_edge_refused(&e) {
        return TemperError::NotFound(format!("edge {edge} not found"));
    }
    // A re-assertion of a live edge with the other polarity, refused before anything was recorded
    // (migration 20261204000010): the caller's conflict, naming the live edge to retype or fold.
    if let Some(conflict) = crate::error::edge_polarity_conflict(&e) {
        return TemperError::Conflict(conflict);
    }
    TemperError::Api(e.to_string())
}

/// Bridge an error raised inside a floored write transaction, or by a substrate write mapper's
/// fallback ([`write_err`], [`conflict_if_unique_violation`], [`finalize_err`], [`append_err`]):
/// [`api_err`]'s `500`. A statement that lost a race (a deadlock or a serialization failure) is a
/// fault like any other database error (ruled 2026-10-01; no shipped client auto-retries it on an
/// unkeyed write, see `write_floor`'s module note).
///
/// A lock wait past the write-side bound is [`TemperError::ResourceBusy`], as [`api_err`] says.
fn tx_err<E: Into<anyhow::Error>>(e: E) -> TemperError {
    api_err(e)
}

/// Map a substrate write error, TYPING the addressable refusals before the generic
/// Display bridge: a data-artifact refusal carries its own words (400 under
/// `DATA_ARTIFACT_REFUSAL_CODE` — the wrapper's vocabulary, not the 500 class), a folded
/// target is `Gone` (410 — the row persists as history), an absent block or a refused
/// facet retraction `NotFound` (404). Every other substrate error is unchanged.
fn write_err(e: anyhow::Error) -> TemperError {
    if let Some(r) = e.downcast_ref::<writes::DataArtifactRefusal>() {
        return TemperError::DataArtifactRefusal(r.message.clone());
    }
    match e.downcast_ref::<writes::BlockAddressError>() {
        Some(writes::BlockAddressError::Folded { .. }) => TemperError::Gone(e.to_string()),
        Some(writes::BlockAddressError::NotInResource { .. }) => {
            TemperError::NotFound(e.to_string())
        }
        None => match e.downcast_ref::<writes::PropertyRetractError>() {
            Some(_) => TemperError::NotFound(e.to_string()),
            None => tx_err(e),
        },
    }
}

/// An append to a body whose exact bytes were never stored.
const APPEND_TO_DERIVED_BODY: &str =
    "this body was saved before its exact text was kept, so nothing was appended. Read it, save it \
     once with content, then append";

/// An append to a body whose upload has not finished.
const APPEND_TO_UNFINISHED_BODY: &str =
    "this body has not finished uploading, so nothing was appended. Finish the upload, then append";

/// An append that would leave a body of headings or white space alone.
const APPEND_WITHOUT_PROSE: &str =
    "body_append would leave a body of headings alone; add some text under them";

/// The one wording of the cogmap-authorship refusal that **names the capability it withheld**.
///
/// Three call sites establish "this caller cannot author this map" by two different routes, and they
/// must not answer it in three voices. `DbBackend::check_cogmap_authorable` establishes it with a
/// standalone predicate and so has to probe read separately before calling this; the two combined
/// auth+data lookups (`advance_steward_watermark`, `materialize_on_threshold`) establish it from a
/// row that came back **only because `anchor_readable_by_profile` held in their `WHERE`** — so those
/// two have already proven the caller reads the map, and call this unconditionally.
///
/// **That precondition is the whole safety argument, and it belongs to the caller.** This function
/// cannot check it; a site that calls it without having established read turns the refusal into an
/// existence oracle over maps the caller has no standing to see. See
/// [`TemperError::ForbiddenDetail`].
///
/// The sentence names the capability and the subject, and stops there. It does **not** name the
/// mechanism by which the caller holds read (team reach vs. an explicit read grant): no site has
/// asked, and a refusal stating an unmeasured mechanism is worse than one stating none.
fn cogmap_authorship_refusal(cogmap_id: uuid::Uuid, admin_only: bool) -> TemperError {
    if admin_only {
        return TemperError::ForbiddenDetail(format!(
            "cannot author cognitive map {cogmap_id}: it is bound to an instance team (or is the \
             reserved kernel), so only a system admin authors it, and a write grant on it confers \
             nothing. You can read this map; reading confers no authorship."
        ));
    }
    TemperError::ForbiddenDetail(format!(
        "cannot author cognitive map {cogmap_id}: authorship requires an explicit write grant on \
         the map, which you do not hold. You can read this map; reading confers no authorship."
    ))
}

/// Map a typed [`readback::ReadbackError`] to the surface status, splitting the two deny modes the
/// single-resource reads can return: not-visible is the leak-safe deny → **404** (`NotFound`), never 403
/// (403 confirms existence) and never 500 (it is not a system failure); a genuine fault stays **500**
/// (`Api`). Collapsing both into NotFound — the pre-typing behavior on every substrate single-read
/// surface — masked real faults as 404. Shared by `native_resource_row` and the substrate read's
/// `get_content`/`get_meta` arms so the mapping lives in exactly one place.
pub(crate) fn map_readback_err(e: readback::ReadbackError) -> TemperError {
    match e {
        readback::ReadbackError::NotVisible { resource_id, .. } => {
            TemperError::NotFound(format!("resource {resource_id} not found"))
        }
        readback::ReadbackError::Fault(inner) => TemperError::Api(inner.to_string()),
    }
}

/// graph::EdgeKind → temper-substrate's affinity::EdgeKind (identical 4-variant taxonomy — 1:1, no §4 remap).
fn map_edge_kind(k: graph::EdgeKind) -> temper_substrate::affinity::EdgeKind {
    use temper_substrate::affinity::EdgeKind as N;
    match k {
        graph::EdgeKind::Express => N::Express,
        graph::EdgeKind::Contains => N::Contains,
        graph::EdgeKind::LeadsTo => N::LeadsTo,
        graph::EdgeKind::Near => N::Near,
    }
}

/// The relationship label for a resource→goal edge — "this resource *advances* that goal",
/// mirroring the session→task `advances` link (see `link_session_to_task`) one level up.
/// Load-bearing: it is part of the edge idempotency key AND the `list --goal` filter
/// predicate, so the create/update projection, the fold-lookup, and the list SQL must all
/// agree on this exact string. `pub(crate)` so the `list --goal` filter
/// (`substrate_read::filtered_visible_page`) binds the same label.
pub(crate) const GOAL_EDGE_LABEL: &str = "advances";

/// The endpoints + shape of an edge to assert from a source resource's home anchor
/// (see `DbBackend::assert_edge_from_source_home_in_tx`). A params struct so the helper stays
/// within the argument-count budget (preferred over `#[expect(too_many_arguments)]`).
struct SourceHomedEdge<'a> {
    src: uuid::Uuid,
    tgt: uuid::Uuid,
    /// Which table `tgt` addresses — resource (incumbent) or blob (01a06ee1).
    tgt_table: RelationshipTarget,
    tgt_lock: TargetLock,
    edge_kind: graph::EdgeKind,
    polarity: graph::Polarity,
    label: &'a str,
    weight: f64,
    emitter: EntityId,
}

/// graph::Polarity → temper-substrate's payloads::EdgePolarity.
fn map_polarity(p: graph::Polarity) -> temper_substrate::payloads::EdgePolarity {
    use temper_substrate::payloads::EdgePolarity as N;
    match p {
        graph::Polarity::Forward => N::Forward,
        graph::Polarity::Inverse => N::Inverse,
    }
}

/// temper-core's wire `Disposition` → temper-substrate's `payloads::Disposition` (identical 3-variant
/// terminal taxonomy). Exhaustive match (the `map_edge_kind` pattern), NOT a stringly conversion:
/// temper-core does not depend on temper-substrate, so the two mirror enums are bridged here.
fn map_disposition(
    d: temper_core::types::invocation::Disposition,
) -> temper_substrate::payloads::Disposition {
    use temper_core::types::invocation::Disposition as Core;
    use temper_substrate::payloads::Disposition as Sub;
    match d {
        Core::Completed => Sub::Completed,
        Core::Failed => Sub::Failed,
        Core::Abandoned => Sub::Abandoned,
    }
}

/// temper-substrate's `ReblockDecline` → temper-core's wire `ReblockOutcome`. Exhaustive match
/// (the `map_disposition` pattern), NOT a stringly conversion; the human detail rides along.
/// `InProgress`, `Byteless` and `Drift` translate one-to-one. `IngestEnded` has no wire class of
/// its own: it rides `Byteless`, whose judgment it shares — there is no whole stored body to
/// re-block, and none will arrive — while its `detail` names the actual terminal ingest state.
/// The wire `Denied` arm is never produced here — a gate refusal is authorization failing, not
/// the op declining.
fn map_decline(r: writes::ReblockDecline) -> ReblockOutcome {
    use temper_substrate::writes::ReblockDeclineKind as K;
    let writes::ReblockDecline { kind, detail } = r;
    match kind {
        K::InProgress => ReblockOutcome::InProgress { detail },
        K::Byteless | K::IngestEnded => ReblockOutcome::Byteless { detail },
        K::Drift => ReblockOutcome::Drift { detail },
    }
}

/// The one bounded sentence a receipt row carries when the op itself errors on a candidate.
/// A segmented create's source provenance, written on the create's own transaction
/// (`DbBackend::record_ingestion_source_in_tx`).
#[derive(Clone, Copy)]
struct IngestionSource<'a> {
    source_uri: &'a str,
    source_hash: Option<&'a str>,
}

/// Client-facing receipt text — the house disclosure invariant (`TemperError::internal_scrubbed`
/// holds the same posture for the 500 path): a 200 body never carries raw internal error text
/// (SQL/PG messages, upstream detail). The real diagnostic is log-only, joinable by the batch
/// correlation id the receipt already echoes.
const ROW_ERROR_MESSAGE: &str = "internal error while processing this candidate; retry it alone";

/// Receipt text for a candidate whose write waited on a lock past the write-side bound (`55P03`):
/// its transaction rolled back with nothing applied, as a `RESOURCE_BUSY` door answer does.
const ROW_BUSY_MESSAGE: &str = "the resource was busy and nothing was applied to it; retry it";

/// One candidate's op error → a bounded receipt row, with the real error logged at warn under
/// the batch correlation id and the resource id. Deliberately NOT a decline classification —
/// data-state errors are not typed here (a future pass may); the batch declines-and-continues
/// either way. Both receipt arms (survey and act) route through this one helper so the two
/// cannot drift.
fn row_error<E: Into<anyhow::Error>>(
    correlation: temper_core::types::ids::CorrelationId,
    resource: uuid::Uuid,
    e: E,
) -> ReblockOutcome {
    let e = e.into();
    // A raw `55P03` from the op, or the floor's own answer, which has already typed it.
    let busy = write_floor::hit_lock_bound(&e)
        || matches!(
            e.downcast_ref::<TemperError>(),
            Some(TemperError::ResourceBusy)
        );
    if busy {
        return ReblockOutcome::Error {
            message: ROW_BUSY_MESSAGE.to_owned(),
        };
    }
    tracing::warn!(
        correlation = %correlation,
        resource = %resource,
        error = %e,
        "reblock row errored; the receipt carries a bounded sentence — join this log by the correlation id"
    );
    ReblockOutcome::Error {
        message: ROW_ERROR_MESSAGE.to_owned(),
    }
}

/// Map a wire [`PackedChunk`](temper_core::types::ingest::PackedChunk) — the client's
/// extract→chunk→embed output — to the substrate-native `IncomingChunk` the no-embed block constructor
/// consumes. Field-for-field; the only widening is `u32`/`u8` → `i32`/`i16` (the substrate column types).
fn packed_to_incoming(
    c: &temper_core::types::ingest::PackedChunk,
) -> temper_substrate::content::IncomingChunk {
    temper_substrate::content::IncomingChunk {
        chunk_index: c.chunk_index as i32,
        content_hash: c.content_hash.clone(),
        content: c.content.clone(),
        embedding: c.embedding.clone(),
        // Carried through as the client declared it — deliberately NOT defaulted to this server's own
        // model. The server never ran the model that produced this vector, so it is in no position to
        // vouch for it. A client that declares nothing lands as None ⇒ stale ⇒ the drain re-embeds it.
        // Defaulting here would let an older CLI's fp32 vectors pass as current and would quietly
        // recreate the very split this field exists to close.
        //
        // Shape-validated, because this is unvalidated client text headed for a btree index: anything
        // that is not a 64-char hex sha256 is discarded to None. Discarding fails SAFE — an unknown
        // provenance is stale, so the vector is simply re-embedded server-side. (A hostile multi-KB
        // value would otherwise overflow the index tuple and 500 the write.)
        embedded_with: c
            .embedded_with
            .as_deref()
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_owned),
        header_path: c.header_path.clone(),
        heading_depth: c.heading_depth as i16,
    }
}

/// Everything an append must satisfy before any write.
///
/// The declared segment-text hash must match the segment text — the one integrity check a caller
/// that does not chunk locally can honor, so it is the check every caller honors. The CLI already
/// sends exactly these two fields and, before this, had them read by nothing.
///
/// And a server-chunked append needs prose to chunk: empty content would otherwise reach
/// `block_append`, which raises a raw `empty chunk set` database exception rather than anything a
/// caller can act on.
fn validate_append(payload: &AppendBlockPayload) -> Result<(), TemperError> {
    let actual = temper_core::hash::sha256_hex(payload.content.as_bytes());
    if actual != payload.content_hash {
        return Err(TemperError::BadRequest(format!(
            "content_hash mismatch for seq {}: declared {}, computed {}",
            payload.seq, payload.content_hash, actual
        )));
    }
    // BOTH arms require non-empty content. The empty-content + chunks_packed shape would land a
    // byteless block; segmented uploads are byte-provenance-bearing by design (concatenated
    // segments must reproduce the source), and a byteless block makes the finalize-time blocking
    // policy application decline — a caller-crafted shape that would silently commit an
    // unpoliced partition. (The chunker needs the prose anyway; the chunks arm carries the text
    // alongside the packed chunks.)
    if payload.content.is_empty() {
        return Err(TemperError::BadRequest(
            "append requires non-empty content (a segment is source bytes, not just chunks)"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Unpack a caller-supplied `chunks_packed` blob into substrate-native `IncomingChunk`s, ordered by
/// `chunk_index` so the body-hash merkle matches the substrate's stored `body_hash`. A malformed blob is
/// the caller's fault → `BadRequest`.
fn unpack_incoming_chunks(
    packed: &str,
) -> Result<Vec<temper_substrate::content::IncomingChunk>, TemperError> {
    let mut chunks = temper_core::types::ingest::unpack_chunks(packed)
        .map_err(|e| TemperError::BadRequest(format!("invalid chunks_packed: {e}")))?;
    chunks.sort_by_key(|c| c.chunk_index);
    Ok(chunks.iter().map(packed_to_incoming).collect())
}

/// Declared provenance sources → substrate `Incorporation`s, with each source's position in the
/// list becoming its accretion `seq`. An empty slice yields no incorporations — the projector then
/// writes no `kb_block_provenance` rows. The single seq-assignment rule, shared by every write path
/// (create body, update body, and segmented append) so they derive `seq` identically.
fn incorporations_from_sources(
    sources: &[temper_core::types::provenance::ProvenanceSource],
) -> Vec<temper_substrate::payloads::Incorporation> {
    sources
        .iter()
        .enumerate()
        .map(|(i, source)| temper_substrate::payloads::Incorporation {
            source: source.clone(),
            seq: i as i32,
        })
        .collect()
}

/// A body update's declared provenance sources → substrate `Incorporation`s. `None` (metadata-only
/// update, or no body) and an empty `sources` both yield no incorporations. Thin adapter over
/// [`incorporations_from_sources`] for the create and update paths.
fn body_sources(body: Option<&BodyUpdate>) -> Vec<temper_substrate::payloads::Incorporation> {
    body.map(|b| incorporations_from_sources(&b.sources))
        .unwrap_or_default()
}

/// Block-provenance for a *create*: the body's declared sources, or — when the body declares none
/// and the resource carries an external (http/https) `origin_uri` — a single synthesized `Remote`
/// incorporation pointing at that origin (issue #352).
///
/// This is the one canonical default that makes `resource create --from <url>` (CLI) and any
/// MCP/API create carrying an external origin URI citation-grade with no explicit `--sources`: a
/// resource distilled from a URL gets a Remote block-provenance row by default, so downstream
/// "cite the block that supports this claim" retrieval works over bulk imports. Explicit sources
/// always win (a non-empty declared list short-circuits). The synthesis is gated on there being a
/// body block to attribute and on the origin being an external URL — an internal
/// `mcp://`/`kb://`/`temper://` origin is never a citable external source, so it is not synthesized.
/// The projector normalizes + resolves the URL to a `kb_remote_sources` id (`_upsert_remote_source`).
fn create_sources(
    body: Option<&BodyUpdate>,
    origin_uri: &str,
) -> Vec<temper_substrate::payloads::Incorporation> {
    let declared = body_sources(body);
    if !declared.is_empty() {
        return declared;
    }
    let has_body = body.is_some_and(|b| !b.content.is_empty());
    if has_body && temper_workflow::operations::is_remote_url(origin_uri) {
        vec![temper_substrate::payloads::Incorporation {
            source: temper_substrate::payloads::ProvenanceSource::Remote(origin_uri.to_owned()),
            seq: 0,
        }]
    } else {
        declared
    }
}

/// Build the substrate-native charter [`PreparedBlock`]s from a wire [`ReconcileTelos`] (client-embedded
/// chunks, carried verbatim — NO server-side ONNX). One block per role-tagged entry, seq-ordered by
/// position. Shared by `apply_telos_phase` (reconcile) and `create_cognitive_map` (genesis) so the two
/// build charter blocks identically.
fn prepare_telos_blocks(telos: &ReconcileTelos) -> Result<Vec<PreparedBlock>, TemperError> {
    let mut blocks = Vec::with_capacity(telos.blocks.len());
    for (seq, b) in telos.blocks.iter().enumerate() {
        let chunks = unpack_incoming_chunks(&b.chunks_packed)?;
        blocks.push(temper_substrate::content::prepare_block_from_chunks(
            seq as i32,
            Some(&b.role),
            chunks,
        ));
    }
    Ok(blocks)
}

/// Strip a stray top-level `provenance` key from a clustering-facet object (Decision #6): `provenance`
/// is a per-key property the reconciler STAMPS on create, never a clustering facet. Returns the object
/// minus that key (cloned); a non-object value passes through unchanged.
fn strip_provenance_facet(facets: &serde_json::Value) -> serde_json::Value {
    match facets.as_object() {
        Some(obj) => {
            let mut out = obj.clone();
            out.remove("provenance");
            serde_json::Value::Object(out)
        }
        None => facets.clone(),
    }
}

/// Does a facet object carry at least one clustering key? An empty object ⇒ skip `set_facet` (nothing
/// to cluster), preserving idempotency.
fn facet_is_nonempty(facets: &serde_json::Value) -> bool {
    facets.as_object().is_some_and(|o| !o.is_empty())
}

/// Split a command's `managed_meta` + `open_meta` into the `(key, value)` property pairs the live write
/// path asserts: Property-fated managed keys (§7) + every open key, dropping nulls. `doc_type` rides the
/// `ResourceCreate` separately, and Die/Edge/ReconcileToDocType managed keys are excluded by fate.
fn properties_from_meta(
    managed_meta: &serde_json::Value,
    open_meta: Option<&serde_json::Value>,
) -> Vec<(String, serde_json::Value)> {
    let mut out: Vec<(String, serde_json::Value)> = Vec::new();
    if let Some(obj) = managed_meta.as_object() {
        for (k, v) in obj {
            if !v.is_null() && key_fate(k) == KeyFate::Property {
                out.push((k.clone(), v.clone()));
            }
        }
    }
    if let Some(obj) = open_meta.and_then(|o| o.as_object()) {
        for (k, v) in obj {
            if !v.is_null() {
                out.push((k.clone(), v.clone()));
            }
        }
    }
    out
}

/// Split an update's `open_meta` into the keys to SET and the keys to UNSET.
///
/// An explicit `null` value is key deletion — the in-band verb, the RFC 7386 merge-patch
/// convention and the same in-band shape `{"tags": []}` already has for clearing a list.
/// `open_meta` has never STORED a null — both create and update silently dropped null-valued
/// entries, which is exactly the defect this verb replaces: the same payload now deletes the
/// key instead of reporting success while changing nothing. The SET half carries the non-null
/// entries in stored order; the UNSET half lists the null-valued keys. A non-object value
/// passes through untouched — shape validation still refuses it at the root path.
fn split_open_meta_nulls(
    open_meta: Option<&serde_json::Value>,
) -> (Option<serde_json::Value>, Vec<String>) {
    let Some(obj) = open_meta.and_then(|o| o.as_object()) else {
        return (open_meta.cloned(), Vec::new());
    };
    let mut sets = serde_json::Map::new();
    let mut unsets = Vec::new();
    for (k, v) in obj {
        if v.is_null() {
            unsets.push(k.clone());
        } else {
            sets.insert(k.clone(), v.clone());
        }
    }
    (Some(serde_json::Value::Object(sets)), unsets)
}

/// An unset arriving through the `open_meta` channel may target only keys that channel
/// could have SET — plain open-tier keys. A managed vocabulary key (`temper-*`), the
/// edge-family `facet` key, and the authoritative `doc_type` property are not open-tier
/// state: folding them through this verb would bypass the managed pipeline's gating and
/// mass-fold facet rows in one stroke, so the refusal names the key and the rule.
fn refuse_cross_tier_unsets(unset_keys: &[String]) -> Result<(), TemperError> {
    for key in unset_keys {
        let system_key = key.starts_with("temper-") || key == "facet" || key == "doc_type";
        if system_key || temper_substrate::keys::is_managed_property_key(key) {
            return Err(TemperError::BadRequest(format!(
                "open_meta key '{key}' is not open-tier state and cannot be unset through the \
                 open_meta channel"
            )));
        }
    }
    Ok(())
}

/// Union one additive open_meta list onto the value it is accumulating over.
///
/// Existing order is preserved and only genuinely new members are appended, so repeating
/// an add is a no-op rather than a duplicate — the flag reads as "make sure these are
/// present", which is what a caller typing `--tags docs` twice means.
///
/// `base` is the value this key will hold *before* the add: a same-key `open_meta`
/// replace if the caller sent one, else what is stored. That ordering is what lets
/// `--open-meta '{"tags":[]}'` plus `--tags x` read as "clear, then add x".
fn union_list(
    base: Option<&serde_json::Value>,
    incoming: &[serde_json::Value],
) -> serde_json::Value {
    let base = base
        .and_then(|v| v.as_array())
        .map_or(&[][..], Vec::as_slice);
    serde_json::Value::Array(union_in_order(base, incoming))
}

/// All of `base`, then each member of `incoming` not yet present, in order. A repeat inside `base` is
/// kept. Members are looked up in a set, so the work grows with the lists' length and not its square:
/// the caller's list may be as long as a request allows, and this runs under a resource's writer lock.
fn union_in_order<T: Clone + Eq + std::hash::Hash>(base: &[T], incoming: &[T]) -> Vec<T> {
    let mut seen: std::collections::HashSet<&T> = base.iter().collect();
    let new = incoming.iter().filter(|item| seen.insert(*item));
    base.iter().chain(new).cloned().collect()
}

/// Turn an `open_meta_add` patch into the replace-shaped `(key, value)` property pairs the
/// write path already asserts, as far as the request alone decides them: each list without repeats,
/// and on top of the same key's `open_meta` replace when the caller sent one. A key with no such
/// replace still has to be added to what is stored ([`DbBackend::open_meta_union`]).
///
/// `pending_replace` is the caller's ORIGINAL `open_meta`, nulls included, so a key deleted and added
/// on the same PATCH reads "delete, then add fresh": the null base resolves to an empty list.
///
/// A non-array value is a 400 rather than a silent overwrite. The whole point of this
/// channel is that it cannot destroy; letting a scalar through would reintroduce exactly
/// the replace-shaped write it exists to prevent, on the channel documented as safe.
fn open_meta_add_properties(
    add: &serde_json::Value,
    pending_replace: Option<&serde_json::Value>,
) -> Result<Vec<(String, serde_json::Value)>, TemperError> {
    let Some(obj) = add.as_object() else {
        return Err(TemperError::BadRequest(
            "open_meta_add must be a JSON object of list-valued keys".into(),
        ));
    };
    let mut out = Vec::with_capacity(obj.len());
    for (key, value) in obj {
        let Some(items) = value.as_array() else {
            return Err(TemperError::BadRequest(format!(
                "open_meta_add.{key} must be an array; a scalar would replace the stored \
                 list, which is what this field exists to prevent. Use open_meta to replace."
            )));
        };
        let base = pending_replace.and_then(|r| r.get(key));
        out.push((key.clone(), union_list(base, items)));
    }
    validate_added_shape(&out)?;
    Ok(out)
}

/// Shape-gate an add's lists on the same terms as a replace: a recognized open key must still land
/// with the right shape, however it was assembled.
fn validate_added_shape(added: &[(String, serde_json::Value)]) -> Result<(), TemperError> {
    validate_open_meta_shape(Some(&serde_json::Value::Object(
        added.iter().cloned().collect(),
    )))
}

/// Refuse an empty doc-type name by name. Any non-empty name is accepted: an unrecognized one is
/// an open-tail type with no schema.
fn require_doc_type(doc_type: &str) -> Result<(), TemperError> {
    temper_workflow::operations::validate_doctype(doc_type)
        .map_err(|e| TemperError::BadRequest(e.to_string()))
}

/// Parameters for [`validate_managed_meta_pipeline`] — the shared create/update validation gate.
struct ManagedValidationParams<'a> {
    /// The caller-supplied managed_meta as a JSON value (pre-strip).
    raw_managed: serde_json::Value,
    doc_type: &'a str,
    title: &'a str,
    /// Slug seeded into the schema validator (create: the raw command slug; update: the effective slug).
    /// Identity keys (`temper-title`/`temper-slug`/…) are injected into the validation document by
    /// `assemble_frontmatter_document` from these typed params — the pipeline no longer pre-injects them.
    validator_slug: &'a str,
    /// Value injected as `temper-context` for schema validation only — never persisted. Must
    /// satisfy the doc-type schema's slug pattern. See
    /// [`temper_workflow::operations::ValidateManagedMetaParams::context_token`]: this is a slug
    /// or a raw home UUID, **never** a context display name.
    context_token: &'a str,
    /// Validation-document id + created stamp — NOT persisted from here (the substrate mints the
    /// real resource id); they only seed the validation document.
    id: uuid::Uuid,
    created: chrono::DateTime<Utc>,
    /// The managed tier already stored on this resource — see
    /// [`temper_workflow::operations::ValidateManagedMetaParams::stored_managed`]. Create passes
    /// `None` (nothing is stored yet); update passes the current tier, except when the act also
    /// changes the doc type.
    stored_managed: Option<serde_json::Value>,
}

/// The shared managed-meta validation pipeline used by BOTH `create_resource` and `update_resource`:
/// strip caller-echoed system keys → apply doc-type defaults → validate against the doc-type schema
/// (PROPAGATING the typed `BadRequest`, never swallowing it). Identity keys are injected into the
/// validation document by `validate_managed_meta` → `assemble_frontmatter_document` from the typed
/// title/slug params, so the pipeline no longer pre-injects them (managed_meta is Property-only).
///
/// Returns the assembled (defaulted) managed-meta value: create writes it as properties (identity keys
/// are Die-fated and dropped by `properties_from_meta` regardless); update validates with it but
/// persists only the raw caller keys (a partial PATCH), so it discards the return.
fn validate_managed_meta_pipeline(
    params: ManagedValidationParams<'_>,
) -> Result<serde_json::Value, TemperError> {
    let mut managed = temper_workflow::operations::strip_system_managed_fields(params.raw_managed);
    temper_workflow::operations::apply_defaults_value(params.doc_type, &mut managed);
    let validate_params = temper_workflow::operations::ValidateManagedMetaParams {
        id: ResourceId::from(params.id),
        created: params.created,
        doc_type: params.doc_type,
        managed_meta: Some(&managed),
        slug: params.validator_slug,
        title: params.title,
        context_token: params.context_token,
        stored_managed: params.stored_managed.as_ref(),
    };
    temper_workflow::operations::validate_managed_meta(&validate_params)?;
    Ok(managed)
}

/// Receive-side shape gate for the open (caller-defined) frontmatter tier, shared by BOTH
/// `create_resource` and `update_resource`, and the only enforcing copy: no door checks open-tier
/// shape before sending (ruling R8). A *recognized* open_meta key carrying a wrong shape (e.g. `descriptor: 42`,
/// a malformed `date`) is a genuine bug: for the FTS-indexed keys it silently stores-but-does-not-index
/// (a search miss), which is exactly what this catches. Unrecognized keys always pass — the tier is
/// `additionalProperties: true`, so a newer convention key reaching an older server never hard-fails
/// and version skew stays additive-safe. Discouraged keys (bare slug/title) are deliberately NOT gated
/// here: they are a soft CLI warning, not a wire rejection. Shape issues surface as a typed
/// `BadRequest` (→ 400); a schema-compile failure is a programming error and stays `Config` (→ 500).
fn validate_open_meta_shape(open_meta: Option<&serde_json::Value>) -> Result<(), TemperError> {
    let Some(value) = open_meta else {
        return Ok(());
    };
    let issues = temper_workflow::schema::validate_open_meta(value)?;
    if issues.is_empty() {
        return Ok(());
    }
    let detail = issues
        .iter()
        .map(|i| {
            let where_ = if i.path.is_empty() {
                "open_meta"
            } else {
                &i.path
            };
            format!("{where_}: {}", i.message)
        })
        .collect::<Vec<_>>()
        .join("; ");
    Err(TemperError::BadRequest(format!(
        "invalid open_meta shape: {detail}. A recognized open_meta key carries the wrong shape; \
         run `temper resource describe-open-meta` for the recognized conventions"
    )))
}

/// The write path's readback — the resource it just wrote, in the one shape the write commands
/// return.
///
/// Reads through `substrate_read::show_view_select`, the same door `show` uses, so a resource's
/// identity does not depend on whether it was just written or merely looked at. Visibility is gated
/// inside that readback (WS2 — `resources_visible_to`).
///
/// Asks for **`open-meta`, and only that** — the same section set `show_resource` asks for, so a
/// write and a read of one resource answer with the same filled shape.
///
/// It asked for **nothing** until this change, on a reason that had outlived its subject: the row
/// type it replaced on `create`/`update`/`annotate` carried neither meta tier, and that type is
/// gone. The managed tier survived the omission because it is not a section — it is always present
/// on a view — so a managed-tier write came back verified from storage. The open tier **is** a
/// section, so a write that changed a caller's own descriptions came back with `open_meta: None`:
/// the tier it had just written, absent from its own answer, and indistinguishable from a resource
/// that has no open tier at all.
///
/// That was not the section vocabulary working as designed. `None` means *not requested*
/// (`section_open_meta_absent_omits_open_meta` pins that on `show_view_select`, which this does not
/// touch), and the write door did not ask.
///
/// **It is NOT the only door that still does not ask, and an earlier version of this comment
/// claimed it was.** `temper-mcp`'s resource-browse URI (`temper-mcp/src/resources.rs`) serializes
/// a whole [`ResourceView`] built with `SectionSet::default()`, and unlike a list caller it has no
/// parameter with which to ask — so the same hardcoded no-ask survives on that read door.
/// `temper-mcp`'s write tools separately discard this readback and re-read, so they do not benefit
/// from the fix either. Both are outside this change and neither is fixed by it; the sentence is
/// here because the claim was made and was false.
///
/// **The body stays unasked.** It has its own door (`GET /api/resources/{id}/content`), its
/// reconstruction is 2-3 statements, and a write that echoed the whole document back would make
/// every write pay for a read nobody asked for. The open tier costs one batched statement
/// (`readback::meta_batch`) per call — which is what a write owes the caller for the tier it just
/// changed, and is why the update path's PRE-write read uses
/// [`native_resource_identity`] instead: that call reads its own current row to resolve the
/// effective doc type, never looks at `open_meta`, and would otherwise pay the batch twice.
async fn native_resource_view(
    pool: &PgPool,
    principal: ProfileId,
    new_id: ResourceId,
) -> Result<ResourceView, TemperError> {
    let sections: SectionSet = [ResourceSection::OpenMeta].into_iter().collect();
    crate::backend::substrate_read::show_view_select(pool, principal, new_id, &sections)
        .await
        .map_err(TemperError::from)
}

/// The update path's read of its **own current row**, before it writes — not a readback.
///
/// Split from [`native_resource_view`] rather than sharing it, because the two want different
/// things and only look alike. A readback answers the caller and therefore owes them the tier the
/// write touched; this one exists to resolve the effective doc type and the identity fields the
/// validation pipeline needs, reads `open_meta` nowhere, and is followed by a readback that fetches
/// it properly. Sharing the helper made every update pay `readback::meta_batch` twice and discard
/// the first result — a cost the readback's own doc comment then described as "one batched
/// statement", which was true per call and wrong per update.
///
/// `SectionSet::default()` asks for no sections. The managed tier is not a section — it is always
/// present on a view — so everything this caller reads is still here.
async fn native_resource_identity(
    pool: &PgPool,
    principal: ProfileId,
    new_id: ResourceId,
) -> Result<ResourceView, TemperError> {
    crate::backend::substrate_read::show_view_select(
        pool,
        principal,
        new_id,
        &SectionSet::default(),
    )
    .await
    .map_err(TemperError::from)
}

// `native_resource_row` is GONE with `ResourceRow` itself. It mapped `readback::resource_row` onto
// the retired row shape; every caller — `show_select`, and the update path's read of its own current
// row — reads `native_resource_view` / `show_view_select` now. Both select `r.created`/`r.updated`
// from `kb_resources` (populated from `kb_events.occurred_at` at write time), so the "real
// timestamps, no fabrication" property this function carried is a property of the columns, not of
// the projection, and survives its removal.

/// The Postgres-backed backend. Holds a pool + the caller principal. The caller's profile id is the
/// substrate principal directly (synthesis preserves profile ids verbatim, WS2); reads/writes are
/// visibility-scoped through `resources_visible_to` / `can_modify_resource`.
pub struct DbBackend {
    pool: PgPool,
    /// The caller profile — the substrate principal directly (a preserved profile id). Reads scope
    /// through `resources_visible_to`; writes gate through `can_modify_resource` (WS2).
    profile_id: ProfileId,
    /// Who the caller is, as its surface classified it. The gated callsites dispatch through
    /// [`Self::principal`], which renders this arm-for-arm.
    caller: BackendCaller,
}

/// The caller a [`DbBackend`] holds. In a production build there is one arm: the classified
/// [`crate::auth::Caller`] its surface minted. The `Bare` arm exists only under the test harness,
/// for suites that drive the backend with a seeded id (`DbBackend::new`).
#[derive(Debug)]
#[cfg_attr(
    any(test, feature = "test-harness"),
    expect(
        clippy::large_enum_variant,
        reason = "the unit `Bare` arm exists only under the test harness; production has one arm"
    )
)]
enum BackendCaller {
    Classified(crate::auth::Caller),
    #[cfg(any(test, feature = "test-harness"))]
    Bare,
}

/// The invariant attribution carried through every reconcile phase: which cognitive map, on whose
/// behalf (`owner`), under which event `emitter`, and the run's authored-act context (`act` —
/// `invocation: Some(inv)` for the reconcile's own minted envelope + the caller's `authorship`). Every
/// mutation a phase fires stamps `act`, so the whole reconcile is queryable by its `invocation_id`.
/// Bundled so each phase helper takes one context argument instead of threading the ids — and to stay
/// under the params-struct threshold. `Clone` (not `Copy`): `act` carries owned authorship.
#[derive(Clone, Debug)]
struct ReconcileCtx {
    cogmap: CogmapId,
    owner: ProfileId,
    emitter: EntityId,
    act: EventContext,
}

impl DbBackend {
    /// Reconcile's authority, decided once: a map in the admin-only regime (the reserved L0 kernel,
    /// or a map bound to temper-system or the gating team — `cogmap_write_requires_admin`, which
    /// only a system admin authors, by design) requires a system admin (the bare-id spelling of `require_system_admin`, as the
    /// reblock seam's deployment-wide arm asks it — no middleware sits above this seam); every
    /// other map requires authorship (`check_cogmap_authorable`), a system admin included (ruled
    /// 2026-10-01). Fail-CLOSED on L0: with gating unconfigured `is_system_admin` is false for
    /// everyone, so the kernel is immutable until an operator configures gating.
    ///
    /// The one definition `audit-elevation-claims.sh` fingerprints as the `reconcile_regime` gate.
    /// `pub` so the regime's own witnesses (`cogmap_authz_test`) reach it without a manifest.
    pub async fn authorize_reconcile(&self, cogmap: CogmapId) -> Result<(), TemperError> {
        if crate::services::access_service::cogmap_write_requires_admin(&self.pool, cogmap)
            .await
            .map_err(TemperError::from)?
        {
            self.require_system_admin().await?;
            Ok(())
        } else {
            self.check_cogmap_authorable(uuid::Uuid::from(cogmap)).await
        }
    }

    /// **Test-only.** A backend acting as a seeded `profile_id` with no proof behind it: every gate
    /// it dispatches runs under `Principal::Bare`. No production path builds one — the surfaces
    /// construct through [`Self::with_proof`] — so a deployed binary cannot name this constructor.
    /// (`capture_atlas_fixtures`, an operator example, runs it against a live database by design.)
    #[cfg(any(test, feature = "test-harness"))]
    pub fn new(pool: PgPool, profile_id: ProfileId) -> Self {
        Self {
            pool,
            profile_id,
            caller: BackendCaller::Bare,
        }
    }

    /// Construct a backend for a classified caller — the HTTP handlers, which receive a
    /// [`crate::auth::Caller`] from their middleware. The seam's gates dispatch the arm the
    /// classification minted, so a machine runs every gate as a machine and never reaches an admin
    /// decision. Takes the caller by reference and stores a clone, so a handler can keep using it.
    pub fn with_proof(pool: PgPool, caller: &crate::auth::Caller) -> Self {
        Self {
            pool,
            profile_id: caller.profile_id(),
            caller: BackendCaller::Classified(caller.clone()),
        }
    }

    /// The caller principal the seam's scoped-authority gates dispatch under: the classified arm
    /// the surface minted, or — under the test harness only — `Principal::Bare`.
    fn principal(&self) -> Principal<'_> {
        match &self.caller {
            BackendCaller::Classified(caller) => Principal::from(caller),
            #[cfg(any(test, feature = "test-harness"))]
            BackendCaller::Bare => Principal::Bare(self.profile_id),
        }
    }

    /// Mint the caller's `SystemAdmin`, or refuse `Forbidden`. A machine is refused without a query;
    /// a person is asked through `require_system_admin`. For the seam's two admin-only arms:
    /// reconcile on an admin-only map, and reblock `All`.
    async fn require_system_admin(&self) -> Result<crate::auth::SystemAdmin, TemperError> {
        self.principal()
            .system_admin(&self.pool)
            .await?
            .ok_or_else(|| crate::error::ApiError::Forbidden.into())
    }

    /// Auth-before-writes gate (WS2): the caller (`self.profile_id`, the substrate principal directly)
    /// must be able to modify the target resource. Returns `Forbidden` otherwise. CONFORMs to
    /// production's `check_can_modify`. `can_modify_resource` and its nested
    /// `profile_reachable_teams` → `profile_effective_teams`/`team_ancestors_of` resolve their
    /// unqualified references against the connection search_path (the one schema post-collapse), so
    /// no per-txn `SET LOCAL`.
    async fn check_can_modify_next(&self, new_id: uuid::Uuid) -> Result<(), TemperError> {
        let can: Option<bool> = sqlx::query_scalar!(
            "SELECT can_modify_resource($1, $2)",
            *self.profile_id,
            new_id,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(api_err)?;
        if can.unwrap_or(false) {
            Ok(())
        } else {
            Err(TemperError::Forbidden)
        }
    }

    /// The write floor ([`write_floor::modify_floor_in_tx`]) run on a bare pool connection: the
    /// fast-fail for a door that does work before its write transaction opens whose own answer on
    /// an erased id would otherwise pre-empt the floor's (a visibility-gated read renders a husk
    /// `NotFound`). It IS the floor — same lock, same admission, same classification — so the door
    /// gives one answer, never two. On a bare connection its lock is released at once, so it binds
    /// nothing: the door re-floors inside its transaction, and that call is the one that holds.
    ///
    /// It runs in a transaction it then rolls back, only so the floor's `SET LOCAL lock_timeout`
    /// applies: on a bare connection the wait behind an erasure act would be unbounded.
    async fn modify_floor_fast_fail(&self, resource: ResourceId) -> Result<(), TemperError> {
        let mut tx = self.pool.begin().await.map_err(tx_err)?;
        let answer = write_floor::modify_floor_in_tx(&mut tx, self.profile_id, resource).await;
        write_floor::rollback_with(tx, answer).await
    }

    /// Open a write transaction with the modify floor ([`write_floor::modify_floor_in_tx`]) at its
    /// head — the shape every floored resource door opens with. A refusal rolls the transaction
    /// back explicitly ([`write_floor::rollback_with`]) before it is returned, so the floor's row
    /// lock is released before the door answers. Admitted, the transaction is the caller's, with
    /// the floor's `FOR KEY SHARE` held until it commits.
    ///
    /// **Nothing in the transaction may use `self.pool`.** The transaction holds one pool
    /// connection; a statement on the pool while it is open waits for a second, and a pool of
    /// `max_connections` concurrent writers each holding one and waiting for another stalls
    /// until the acquire times out. Every lookup a door makes after its floor runs on `&mut *tx`.
    async fn begin_floored(
        &self,
        resource: ResourceId,
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, TemperError> {
        let mut tx = self.pool.begin().await.map_err(tx_err)?;
        match write_floor::modify_floor_in_tx(&mut tx, self.profile_id, resource).await {
            Ok(()) => Ok(tx),
            Err(refusal) => Err(write_floor::rollback_with(tx, refusal).await),
        }
    }

    /// Take R's writer lock on an update's transaction, then ask GET's read predicate again: what
    /// every check made inside that transaction starts with.
    async fn lock_and_ensure_visible(
        &self,
        conn: &mut sqlx::PgConnection,
        resource: ResourceId,
    ) -> Result<(), TemperError> {
        writes::lock_resource_for_write(&mut *conn, resource)
            .await
            .map_err(api_err)?;
        readback::ensure_visible(conn, self.profile_id, resource)
            .await
            .map_err(map_readback_err)
    }

    /// The body an append adds to, exactly as stored. One still arriving is refused before it is
    /// read. One whose bytes were never stored reads back as a reconstruction that can lose headings
    /// and spacing; adding to that would save the loss unseen, so it is refused until a caller has
    /// saved the body whole.
    async fn body_to_append_to(
        &self,
        conn: &mut sqlx::PgConnection,
        resource: ResourceId,
    ) -> Result<String, TemperError> {
        if !writes::ingest_is_complete(&mut *conn, resource)
            .await
            .map_err(write_err)?
        {
            return Err(TemperError::Conflict(APPEND_TO_UNFINISHED_BODY.to_owned()));
        }
        let read = readback::body_on(conn, resource)
            .await
            .map_err(map_readback_err)?;
        if read.bytes_merkle.is_none() && !read.content.is_empty() {
            return Err(TemperError::Conflict(APPEND_TO_DERIVED_BODY.to_owned()));
        }
        Ok(read.content)
    }

    /// The body an append leaves and where the added text starts in it, composed under R's writer
    /// lock.
    async fn compose_append(
        &self,
        conn: &mut sqlx::PgConnection,
        resource: ResourceId,
        added: &str,
    ) -> Result<(String, usize), TemperError> {
        self.lock_and_ensure_visible(&mut *conn, resource).await?;
        let now = self.body_to_append_to(conn, resource).await?;
        let composed = writes::append_to_body(&now, added);
        if !writes::has_prose(&composed.0) {
            return Err(TemperError::BadRequest(APPEND_WITHOUT_PROSE.to_owned()));
        }
        Ok(composed)
    }

    /// Answer an update that had already landed: write nothing, run nothing that follows a write
    /// (clocks, reconcile, standing, embed), and answer the resource as it stands with the token
    /// the caller is owed.
    async fn answer_without_writing(
        &self,
        resource: uuid::Uuid,
        token: String,
    ) -> Result<CommandOutput<ResourceView>, TemperError> {
        let mut view =
            native_resource_view(&self.pool, self.profile_id, ResourceId::from(resource)).await?;
        view.body_token = Some(token);
        Ok(CommandOutput::new(view))
    }

    /// Embed R's chunks that have no vector now, and say whether all of them got one. For a
    /// deployment that embeds inline, where nothing may be draining the queue.
    async fn embed_now(&self, resource: uuid::Uuid) -> bool {
        match temper_substrate::embed::embed_resource_chunks(
            &self.pool,
            resource,
            temper_substrate::embed::resolve_chunk_budget(),
        )
        .await
        {
            Ok(progress) => progress.is_complete(),
            Err(e) => {
                tracing::warn!(resource_id = %resource, error = %e, "inline embed after an append failed");
                false
            }
        }
    }

    /// Judge an update's expectations on its own transaction, under R's writer lock: take the
    /// lock, ask GET's read predicate again, then judge the meta tiers in their one comparison
    /// statement and the body against the token of [`readback::body_on`] read on this same
    /// transaction. `Err` is the refusal to roll back with: GET's `404` for a caller who cannot
    /// read R; a `400` for a weak `If-Match` tag that names the current body (a `412` there would
    /// loop a client that re-reads and retries); or [`TemperError::PreconditionFailed`] listing
    /// every expectation that did not hold, meta and body together.
    ///
    /// `Ok(Some(token))` is the one answer that is neither: a body-only whole-body save
    /// (`retried_save`, its bytes) whose only failed expectation is the body, and whose bytes
    /// already ARE the current body, read back verbatim. That is a retried save that landed; the caller rolls back,
    /// writes nothing, and answers `200` with the current body's token. The ingest-state refusal
    /// a whole-body write meets still comes first.
    ///
    /// **The lock comes first, and it must be this one.** The floor's `FOR KEY SHARE`, taken by
    /// `begin_floored`, does not serialize writers of R: two claimants both hold it at once. A
    /// check placed after `begin_floored` alone therefore looks atomic and is not; both claimants
    /// read "absent" and both write. `lock_resource_for_write` (`FOR NO KEY UPDATE`) is the lock
    /// every writer of R takes, so the second claimant waits here until the first commits, and
    /// then, under READ COMMITTED, the next statement sees what it wrote. The substrate takes the
    /// same lock again at the head of the update; it is re-entrant, and the lock order (goal rows,
    /// then R) is unchanged.
    async fn judge_precondition(
        &self,
        conn: &mut sqlx::PgConnection,
        resource: ResourceId,
        meta: Option<&temper_core::types::precondition::MetaExpect>,
        body: Option<&temper_core::types::precondition::BodyCondition>,
        retried_save: Option<&str>,
    ) -> Result<Option<String>, TemperError> {
        use temper_core::types::precondition::{BodyJudgment, FailedExpectation, PreconditionTier};
        let not_visible = || {
            map_readback_err(readback::ReadbackError::NotVisible {
                resource_id: resource,
                principal: self.profile_id,
            })
        };
        self.lock_and_ensure_visible(&mut *conn, resource).await?;
        let mut failed = Vec::new();
        if let Some(meta) = meta {
            match precondition::judge(&mut *conn, self.profile_id, resource, meta)
                .await
                .map_err(api_err)?
            {
                precondition::Judgment::Holds => {}
                precondition::Judgment::Fails(failure) => failed.extend(failure.failed),
                precondition::Judgment::NotVisible => return Err(not_visible()),
            }
        }
        let mut current_body = None;
        if let Some(condition) = body {
            // The token is of the body `/content` would serve now, read on this transaction under
            // the lock: never the write path's own live-block read, which differs whenever a
            // block has no stored bytes, and never a pool read, which cannot see this transaction.
            let read = readback::body_on(&mut *conn, resource)
                .await
                .map_err(map_readback_err)?;
            let verbatim = read.bytes_merkle.is_some();
            let current = read.content;
            let token = temper_core::body_token(&current);
            match condition.judge(&token) {
                BodyJudgment::Holds => {}
                BodyJudgment::WeakMatch => {
                    // This 400 says the weak tag names the current body, so it is a disclosure
                    // like a 412: read standing is asked once more first (see below).
                    readback::ensure_visible(&mut *conn, self.profile_id, resource)
                        .await
                        .map_err(map_readback_err)?;
                    return Err(TemperError::BadRequest(
                        "If-Match holds a weak entity-tag; a body save is guarded only by a \
                         strong one. Send the body_token you read, quoted, without W/"
                            .into(),
                    ));
                }
                BodyJudgment::Fails => {
                    failed.push(FailedExpectation {
                        tier: PreconditionTier::Body,
                        key: None,
                        expected: condition.expected(),
                        current: serde_json::Value::String(token.clone()),
                    });
                }
            }
            current_body = Some((current, token, verbatim));
        }
        if failed.is_empty() {
            return Ok(None);
        }
        // Read standing once more before a refusal discloses anything. The meta statement asks it
        // in its own snapshot; the body read does not, so a revocation committing between the
        // gate above and that read is seen here, by a statement that starts after it.
        readback::ensure_visible(&mut *conn, self.profile_id, resource)
            .await
            .map_err(map_readback_err)?;
        let only_the_body = failed.len() == 1 && failed[0].tier == PreconditionTier::Body;
        // Only a verbatim body can be a landed save: a whole-body save stores its bytes, so a body
        // that reads back derived was never written by one, and a save of its reconstruction is a
        // real write (it stores bytes), refused like any other stale save.
        if let (true, Some(sent), Some((current, token, true))) =
            (only_the_body, retried_save, current_body)
        {
            if sent == current {
                writes::refuse_incomplete_ingest(&mut *conn, resource)
                    .await
                    .map_err(write_err)?;
                return Ok(Some(token));
            }
        }
        Err(TemperError::PreconditionFailed(
            temper_core::types::precondition::PreconditionFailure { failed },
        ))
    }

    /// Put an add's lists ([`open_meta_add_properties`]) on top of what is stored, on the write's own
    /// transaction and under R's writer lock, so the stored lists are the ones the write replaces,
    /// whatever this update waited for. The lock is the one `update_resource_in_tx_prepared` takes
    /// first, so taking it here changes no lock order.
    ///
    /// The stored open tier is read through [`readback::meta`], so "what is stored for this key" has
    /// one definition. It is gated on read standing: a caller who lost it while waiting gets GET's
    /// `404`. A key `pending_replace` names is left as it is: the replace, not the store, is its base.
    async fn open_meta_union(
        &self,
        conn: &mut sqlx::PgConnection,
        resource: ResourceId,
        mut added: Vec<(String, serde_json::Value)>,
        pending_replace: Option<&serde_json::Value>,
    ) -> Result<Vec<(String, serde_json::Value)>, TemperError> {
        writes::lock_resource_for_write(&mut *conn, resource)
            .await
            .map_err(api_err)?;
        let stored = readback::meta(conn, self.profile_id, resource)
            .await
            .map_err(map_readback_err)?
            .open;
        for (key, list) in &mut added {
            if pending_replace.and_then(|r| r.get(&*key)).is_none() {
                if let Some(items) = list.as_array() {
                    *list = union_list(stored.get(key), items);
                }
            }
        }
        validate_added_shape(&added)?;
        Ok(added)
    }

    /// The notice an uncompilable shape in force owes this committer
    /// ([`writes::UncompilableShapeInForce::notice_for_reader`]), asked on a pool connection with no
    /// transaction open. Any fault answers the fixed sentence, which names nothing of the shape.
    async fn uncompilable_shape_notice(&self, shape: &writes::UncompilableShapeInForce) -> String {
        let asked = match self.pool.acquire().await {
            Ok(mut conn) => shape.notice_for_reader(&mut conn, self.profile_id).await,
            Err(e) => Err(e.into()),
        };
        asked.unwrap_or_else(|fault| {
            tracing::warn!(error = %fault, "could not ask whether the committer reads the shape");
            shape.notice_for(false)
        })
    }

    /// Open an edge-mutation transaction gated at its head: [`Self::check_edge_mutable`] (the
    /// caller sees the edge — its home and both endpoints readable, else `NotFound` as for a
    /// missing edge — then the edge's source floor, container-write on its home, its target
    /// readable under its lock), then the
    /// correlation-integrity check on the act's invocation, both on the transaction — the order
    /// the retype, reweight, fold and facet-retract doors gate in. A refusal of either rolls the
    /// transaction back explicitly ([`write_floor::rollback_with`]) before it is returned.
    async fn begin_edge_mutation(
        &self,
        edge: uuid::Uuid,
        invocation: Option<InvocationId>,
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, TemperError> {
        let mut tx = self.pool.begin().await.map_err(tx_err)?;
        let gated = match self.check_edge_mutable(&mut tx, edge).await {
            Ok(()) => self.check_act_invocation_on(&mut *tx, invocation).await,
            Err(refusal) => Err(refusal),
        };
        match gated {
            Ok(()) => Ok(tx),
            Err(refusal) => Err(write_floor::rollback_with(tx, refusal).await),
        }
    }

    /// The acting profile and its `<handle>@<surface>` emitter, resolved on the door's own write
    /// transaction (never the pool — see [`Self::begin_floored`]). Every door resolves these only
    /// AFTER its floor admits: a principal the floor refuses (a read-only machine client has no
    /// emitter) must get the floor's `403`/`410`, not a `500`.
    async fn resolve_actor_in_tx(
        &self,
        conn: &mut sqlx::PgConnection,
        surface: Surface,
    ) -> Result<EntityId, TemperError> {
        let owner = writes::resolve_profile(&mut *conn, *self.profile_id)
            .await
            .map_err(api_err)?;
        writes::resolve_emitter(&mut *conn, owner, surface.marker())
            .await
            .map_err(api_err)
    }

    /// The landed (non-folded) segment set for a resource, ordered by `seq`, plus the resource's
    /// live `body_hash` — the whole [`BlocksResponse`] every segmented read returns.
    ///
    /// `SegmentInfo.content_hash` is the per-block merkle (`kb_block_revisions.block_body_hash`,
    /// latest revision per block) — see [`SegmentInfo`]'s doc for why this is NOT the same hash the
    /// client sends inbound on append. `body_hash` is the resource-level merkle a caller echoes back
    /// at finalize.
    ///
    /// Shared by `append_block`/`list_blocks` (write commands) and the ingest handler's
    /// segmented-begin branch (reading block 0 back right after `create_resource` lands it),
    /// so the "currently landed set" projection lives in exactly one place.
    async fn landed_blocks(
        pool: &PgPool,
        resource: ResourceId,
    ) -> Result<BlocksResponse, TemperError> {
        let rows = sqlx::query!(
            r#"
            SELECT b.seq AS "seq!", r.block_body_hash AS "block_body_hash!",
                   bc.content_hash AS "bytes_sha256?",
                   octet_length(bc.content)::bigint AS "bytes_len?"
              FROM kb_content_blocks b
              -- The revision the block points to (two revisions can share a `created`), so
              -- the chunk merkle and the bytes below are one revision's. A legacy block with
              -- no pointer falls back to its newest revision.
              JOIN LATERAL (
                     SELECT block_body_hash FROM kb_block_revisions
                      WHERE block_id = b.id
                      ORDER BY (id = b.current_revision_id) DESC NULLS LAST, created DESC
                      LIMIT 1
                   ) r ON true
              -- The current revision's bytes: the ones the verbatim readback serves and
              -- resource_bytes_merkle folds, so a client verifies against what it was served.
              LEFT JOIN kb_block_content bc ON bc.block_revision_id = b.current_revision_id
             WHERE b.resource_id = $1 AND NOT b.is_folded
             ORDER BY b.seq
            "#,
            resource.uuid(),
        )
        .fetch_all(pool)
        .await
        .map_err(api_err)?;

        // `kb_resources.body_hash` is nullable: a metadata-only resource has no body and therefore
        // no merkle. Such a resource has no landed blocks either, so it reports an empty hash
        // alongside an empty set. Finalizing it would fail in `resource_finalize` (NULL IS DISTINCT
        // FROM ''), which is the correct outcome — there is nothing to finalize.
        let body_hash = sqlx::query_scalar!(
            "SELECT body_hash FROM kb_resources WHERE id = $1",
            resource.uuid(),
        )
        .fetch_one(pool)
        .await
        .map_err(api_err)?
        .unwrap_or_default();

        Ok(BlocksResponse {
            blocks: rows
                .into_iter()
                .map(|r| SegmentInfo {
                    seq: r.seq as u32,
                    content_hash: r.block_body_hash,
                    bytes_sha256: r.bytes_sha256,
                    bytes_len: r.bytes_len.map(|n| n as u64),
                })
                .collect(),
            body_hash,
        })
    }

    /// Record the per-resource source-provenance row for a segmented-begin create (design §4
    /// point 4: written "at begin"). Private, and called from exactly one place —
    /// [`Self::begin_segmented_ingest`], which composes it with the create and the landed-set
    /// read so no surface has to. It was briefly `pub` because the HTTP handler did that composition
    /// itself; MCP needing the same three steps is what made the seam obvious.
    ///
    /// `conversion_tool` is fixed to `"passthrough"`: every segmented caller already holds extracted
    /// markdown (the CLI extracts and chunks client-side; MCP sends prose it composed), so there is
    /// no server-side kreuzberg conversion on this path.
    ///
    /// On the create's own transaction, floored (resource erasure spec D13): the record cannot land
    /// on a resource the caller may no longer modify, and a refusal or a lock-bound hit here rolls
    /// the create back with it, so a `RESOURCE_BUSY` never comes back over a committed resource.
    /// On a fresh create the floor admits (the caller owns the home it was just placed in, visible
    /// to this transaction); on an idempotent replay the id is a PRIOR create's, which may since
    /// have been soft-deleted, erased or reassigned, and there the floor is the door's answer.
    async fn record_ingestion_source_in_tx(
        &self,
        tx: &mut sqlx::PgConnection,
        resource: ResourceId,
        source: IngestionSource<'_>,
    ) -> Result<(), TemperError> {
        write_floor::modify_floor_in_tx(&mut *tx, self.profile_id, resource).await?;
        writes::upsert_ingestion_record_in_tx(
            &mut *tx,
            writes::IngestionRecord {
                resource,
                source_uri: source.source_uri,
                source_mimetype: None,
                conversion_tool: "passthrough",
                conversion_version: "1",
                source_hash: source.source_hash,
            },
        )
        .await
        .map_err(tx_err)
    }

    /// Auth-before-writes gate for authoring INTO a cognitive map: the acting profile must hold an
    /// explicit write grant on the map (`cogmap_authorable_by_profile` =
    /// `profile_explicit_grant(...,'write','kb_cogmaps',...)` — cogmaps have no owner, so authority is
    /// wholly explicit). Three callers: the create-into-cogmap gate (F1), `invocation_open` (every
    /// open, delegated or not — see that method's note on why F2's read gate for delegated opens was
    /// amended), and [`Self::check_container_authorable_in_tx`]'s `kb_cogmaps` arm, which is how
    /// the edge verbs reach it.
    ///
    /// F1 was written as *belt-and-suspenders behind* pre-checks on the MCP create tool and the HTTP
    /// ingest handler. **Those pre-checks are gone** — holding a bare `bool`, neither could carry the
    /// refusal below, so each invented its own message and shadowed this gate on the most-used path
    /// into a map. So this is now the only copy, and it carries the whole load the F1 reasoning
    /// describes.
    ///
    /// **The refusal has two dialects, and which one a caller gets turns on whether they can READ the
    /// same map.** A principal who reads the map already sees its charter, its ingest delta and every
    /// invocation on it; withholding *which* capability they lacked withholds no secret from them, and
    /// costs them the one fact they need in order to stop. Production measured what that costs: refused
    /// an opaque `403`, the steward agent varied its input — up to 25 attempts in one run — until it
    /// found `parent_cogmap = originating_cogmap`, which downgraded the gate. **The terse refusal
    /// withheld the reason but not the capability.**
    ///
    /// So: reads the map → [`TemperError::ForbiddenDetail`] naming the missing capability and the
    /// subject. Cannot read it → the incumbent argument-free [`TemperError::Forbidden`], because for
    /// that caller the map's existence *is* the secret and a detailed refusal is an existence oracle.
    ///
    /// This is not a new disclosure policy; it is one gate catching up with a decision the codebase
    /// already reasoned through. `ContextAdminAuthority` splits `ReadOnly → 403` from
    /// `Invisible → 404` on the identical argument (`authz/context_admin.rs`) — *"the 403 is not an
    /// existence oracle, it reaches only principals who already read the context."* That gate can
    /// spell the split as two arms of a `ScopedAuthority`; this one is a backend method, so the same
    /// split lives in the two `TemperError` variants.
    ///
    /// The read probe runs **only on the deny path**, so an admitted caller still pays exactly one
    /// query. `cogmap_readable_by_profile` is called, never restated: it is the predicate
    /// `anchor_readable_by_profile(_, 'kb_cogmaps', _)` delegates to verbatim (printed live from the
    /// dev database, 2026-08-05), so the two spellings cannot disagree about who reads a map.
    async fn check_cogmap_authorable(&self, cogmap_id: uuid::Uuid) -> Result<(), TemperError> {
        let mut conn = self.pool.acquire().await.map_err(api_err)?;
        self.check_cogmap_authorable_in_tx(&mut conn, cogmap_id)
            .await
    }

    /// [`Self::check_cogmap_authorable`] on a caller-supplied connection — the one definition; the
    /// pool form delegates here. A write that gates inside its own transaction (the update's
    /// goal-edge assert) calls this on that transaction, so it never holds a transaction open while
    /// waiting on a second pool connection.
    async fn check_cogmap_authorable_in_tx(
        &self,
        conn: &mut sqlx::PgConnection,
        cogmap_id: uuid::Uuid,
    ) -> Result<(), TemperError> {
        let can: Option<bool> = sqlx::query_scalar!(
            "SELECT cogmap_authorable_by_profile($1, $2)",
            *self.profile_id,
            cogmap_id,
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(api_err)?;
        if can.unwrap_or(false) {
            return Ok(());
        }

        let readable: Option<bool> = sqlx::query_scalar!(
            "SELECT cogmap_readable_by_profile($1, $2)",
            *self.profile_id,
            cogmap_id,
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(api_err)?;
        if !readable.unwrap_or(false) {
            return Err(TemperError::Forbidden);
        }
        // A reader is told which capability they lack, and on a map in the admin-only regime that
        // is not a grant: grants there are inert (`cogmap_authorable_by_profile`, 20261113000010).
        let admin_only = crate::services::access_service::cogmap_write_requires_admin_on(
            &mut *conn,
            CogmapId::from(cogmap_id),
        )
        .await
        .map_err(TemperError::from)?;
        Err(cogmap_authorship_refusal(cogmap_id, admin_only))
    }

    /// The refusal for a caller already proven to READ `cogmap_id` and refused authorship of it,
    /// worded for the map's regime. A fault reading the regime surfaces as that fault rather than
    /// as a refusal with the wrong reason.
    async fn cogmap_refusal_for_reader(&self, cogmap_id: uuid::Uuid) -> TemperError {
        match crate::services::access_service::cogmap_write_requires_admin(
            &self.pool,
            CogmapId::from(cogmap_id),
        )
        .await
        {
            Ok(admin_only) => cogmap_authorship_refusal(cogmap_id, admin_only),
            Err(e) => TemperError::from(e),
        }
    }

    /// Auth-before-writes gate for placing a resource INTO a context — the sibling of
    /// [`Self::check_cogmap_authorable`], and the close of audit finding **F-2**.
    ///
    /// Surfaces resolve a context ref through `context_service::resolve_context_ref`, which gates on
    /// `context_visible_to` → `context_readable_by_profile`. Read is strictly broader than
    /// `context_authorable_by_profile`: it inherits up the team-enclosure chain and admits `watcher`
    /// and read-only grants. Relying on the resolve for authority therefore let a **read-only member
    /// place content in a container they cannot write** — the same read-wider-than-write axis
    /// migration `20260712000010` closed for the *modify* path, still open on the *placement* path.
    ///
    /// Two callers, one per verb, because placement has two: `create_resource_unread` (create INTO a
    /// context) and `update_resource`'s `move_to.context_to` (re-home an existing resource into one).
    /// The re-home is the sharper of the pair — create places new content, re-home can drag existing
    /// content into a container the actor has no authority over — and the update's own modify
    /// floor authorizes the resource being moved, never the destination.
    ///
    /// Deny → `Forbidden` (403), matching the cogmap arm. 403 leaks nothing here: reaching this gate
    /// means the caller already passed the read gate, so the context's existence is not news to them.
    async fn check_context_authorable(&self, context_id: uuid::Uuid) -> Result<(), TemperError> {
        let mut conn = self.pool.acquire().await.map_err(api_err)?;
        self.check_context_authorable_in_tx(&mut conn, context_id)
            .await
    }

    /// [`Self::check_context_authorable`] on a caller-supplied connection — the one definition; the
    /// pool form delegates here (see [`Self::check_cogmap_authorable_in_tx`] for why).
    async fn check_context_authorable_in_tx(
        &self,
        conn: &mut sqlx::PgConnection,
        context_id: uuid::Uuid,
    ) -> Result<(), TemperError> {
        let can: Option<bool> = sqlx::query_scalar!(
            "SELECT context_authorable_by_profile($1, $2)",
            *self.profile_id,
            context_id,
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(api_err)?;
        if can.unwrap_or(false) {
            Ok(())
        } else {
            Err(TemperError::Forbidden)
        }
    }

    /// Auth-before-writes gate for MUTATING an existing edge — retype / reweight / fold.
    ///
    /// Replaces the former `edge_source_resource` lookup, which returned only the source id for the
    /// caller to gate on. Production gates these verbs on "can modify the SOURCE resource"
    /// (`handlers::edges` → 403 "Cannot modify source resource"); the write path only ever asserts
    /// resource→resource edges, so the source is always a `kb_resources` endpoint.
    ///
    /// Gates the source resource (the soft-delete floor + baseline authority) and container-write
    /// on the edge's home, mirroring the clauses [`Self::assert_edge_from_source_home_in_tx`] applies when the
    /// edge is created. Without this, mutating an edge would be *easier* than creating the identical
    /// one — a caller with a direct resource grant but no container authority could not assert an
    /// edge, yet could retype one that already exists, silently changing its meaning in a container
    /// they may not author. A gate set is only as strong as its weakest verb.
    ///
    /// The home comes from `kb_edges` itself, not re-derived from the source's current home: the
    /// stored anchor is where the edge actually lives, and the two can differ if the source was
    /// re-homed after the edge was asserted.
    ///
    /// **Clause 0, then the three of `assert` in the same order** (source-modify → container-write →
    /// target-read), plus the fold floor the row lookup carries.
    ///
    /// **Clause 0 — the caller sees the edge, else it is absent.** "Sees" is `edges_visible_to`'s
    /// definition: the home anchor readable and both endpoints readable. An edge the caller does
    /// not see answers `NotFound`, word for word what a missing or folded edge answers, before any
    /// authority clause runs, and from the same single statement (the row lookup carries the
    /// predicate), so a hidden edge does not cost a round trip a missing one does not. The read
    /// surfaces already answer hidden and missing alike; this makes the write doors agree. Without
    /// it the gate split — the source floor's `403` for an unreadable source or home, clause 3's
    /// `NotFound` naming the target for an unreadable target — and the context change feed hands
    /// every reader of a context the ids of the edges homed there, so the split was a reachable
    /// oracle for which part of an edge is hidden and whether it is live (security review of the
    /// change feed, task 01a1a1a5-773a-7599-a157-6128705ef71e). `Forbidden` is now rendered only to
    /// a caller who sees the edge as `edges_visible_to` defines it. Residual, accepted: the
    /// predicates run only when a live row exists, so inside that one statement a hidden edge
    /// does more work than a missing one.
    ///
    /// This gate previously had **no target-read clause**, justified in its own words as: *"these
    /// verbs do not change endpoints, so the target was already authorized at assert time.
    /// Retracting or reweighting an edge you can see, in a container you author, discloses nothing
    /// new about the target."*
    ///
    /// **That rationale was verb-specific, and it stopped holding when a fourth verb arrived.**
    /// Retype, reweight and fold carry no caller-authored content, so "discloses nothing new" was
    /// true of them. Setting a **facet** on an edge writes caller-authored JSON that other
    /// principals then read as authoritative — so without this clause, a caller with source-write
    /// and container-write but *no read on the target* could author a qualifier on a link into a
    /// resource they have no standing to see, and the target's owner would read it back as fact.
    /// Measured on a live database, 2026-07-27: the same principal got `GET` → 404 and `POST` → 200
    /// on one edge. It is an integrity hole, not a disclosure one — the gate never told the caller
    /// anything about the target — which is why it survived a read-shaped audit.
    ///
    /// A second, independent hole the same probe found: there was **no `is_folded` floor**, so a
    /// facet could be written to an already-retracted edge, landing live where no read surface can
    /// ever see it. `NOT is_folded` in the lookup is the edge's fold floor, and it is the same
    /// rule `can_modify_resource` states for resources: a soft-deleted resource is unmodifiable on
    /// every axis. Folding an already-folded edge is now `NotFound` rather than a silent second fold.
    ///
    /// **Clause ORDER is load-bearing, not cosmetic.** Clause 0 runs first because the clauses after
    /// it render refusals that name a side. It refuses only a caller who does not see the edge as
    /// `edges_visible_to` defines it, so container-write's `Forbidden` still reaches a caller who
    /// sees the edge but may not author into its home. Target-read runs last, exactly as it does in
    /// [`Self::assert_edge_from_source_home_in_tx`], under the target's row lock; its `NotFound` is
    /// re-rendered as the edge's own, since it is reachable only if the target left the caller's
    /// view after clause 0.
    ///
    /// **Runs on the edge write's own transaction** (`conn`; resource erasure spec D13). Clause 1's
    /// resource-source arm is the write floor ([`write_floor::modify_floor_in_tx`]), whose
    /// `FOR KEY SHARE` on the source row holds until the caller commits, so the gate and the edge
    /// write cannot separate. Every caller opens the transaction, calls this first, and writes
    /// through an `_in_tx` variant on the same transaction.
    ///
    /// **The erased classification is not reached in the ordinary case.** A soft-deleted or erased
    /// endpoint on either side is unreadable, so clause 0 answers `NotFound` — to the owner of a
    /// soft-deleted source too, who formerly got the source floor's `403` (owner ruling, 2026-11-03:
    /// a soft-deleted resource does not exist now, so neither does its edge to that owner). In practice an erased
    /// endpoint on either side is not reached even by clause 0:
    /// the erasure act folds every live edge touching the erased resource
    /// (`resource_erasure_execute`, latest body `20260930000070`), so such an edge answers this
    /// gate's `NOT is_folded` lookup `NotFound` before any clause runs. The source floor's erased
    /// answer is reachable here only by a write that passed clause 0, raced the act and waited on
    /// its lock.
    async fn check_edge_mutable(
        &self,
        conn: &mut sqlx::PgConnection,
        edge_id: uuid::Uuid,
    ) -> Result<(), TemperError> {
        // The row lookup IS clause 0: the edge is live AND the caller sees it, in one statement,
        // or it is absent to them — the same `NotFound`, word for word, for a missing, folded or
        // hidden edge. "Sees" is `edges_visible_to`'s definition, conjunct for conjunct: the home
        // anchor readable and BOTH endpoints readable. Every authority clause below renders a
        // refusal that names something — the source floor's `403`, container-write's `403`,
        // clause 3's `NotFound` naming the target's table and id — so none may reach a caller who
        // does not see the edge. The context change feed hands every reader of a context the ids
        // of the edges homed there, including ones they cannot see (task
        // 01a1a1a5-773a-7599-a157-6128705ef71e); without this a write door was the oracle the
        // reads are not: which part is hidden, and whether the edge is still live.
        //
        // One statement so a hidden edge costs what a missing one does, rather than a second
        // round trip only a hidden edge pays. The residual asymmetry is accepted: the predicates
        // are evaluated only when a live row exists, so a missing or folded id does less work in
        // the database than a hidden one inside that one statement.
        //
        // Unlocked: a caller this clause refuses takes no lock. It binds nothing; clause 3's
        // check under the target's lock and clause 1's floor under the source's decide.
        let home = sqlx::query!(
            r#"SELECT source_table, source_id, target_table, target_id, home_anchor_table,
                      home_anchor_id,
                      COALESCE(
                          anchor_readable_by_profile($2, home_anchor_table, home_anchor_id)
                          AND endpoint_readable_by_profile($2, source_table, source_id)
                          AND endpoint_readable_by_profile($2, target_table, target_id),
                          false
                      ) AS "visible!"
                 FROM kb_edges
                WHERE id = $1 AND NOT is_folded"#,
            edge_id,
            *self.profile_id,
        )
        .fetch_optional(&mut *conn)
        .await
        .map_err(api_err)?
        .filter(|row| row.visible)
        .ok_or_else(|| TemperError::NotFound(format!("edge {edge_id} not found")))?;

        // Clause 1 is SOURCE-TYPED. Blob-endpoint edges (D3) have no
        // `can_modify_resource` to run — a blob is immutable and homed like a resource, so
        // its floor is: live row (`NOT is_folded`, the fold floor restated for the one
        // table that keeps one) AND the caller can read the blob. The authority arm proper
        // stays clause 2 (container-write on the home), exactly as it subsumes clause 1's
        // authority arms for context-homed resources.
        //
        // N5 (2026-09-03 review): the two SOURCE kinds a blob-endpoint edge can carry —
        // `kb_resources` targeting a blob (the relate `blob_as_target` act) and
        // `kb_cogmaps` (the same act with a map peer — the MAP is the edge's source) —
        // were created through `relate_blob`'s gate train (peer readable + blob-home
        // authorable), so their fold answers to the SAME authority: clause 1 is the floor
        // only (live + readable source), never a stricter arm. `can_modify_resource` on the
        // resource source was stricter than the gate that created the edge, so its creator
        // could never retract their own creation; the `_ => Forbidden` catch-all made every
        // cogmap-sourced edge creatable but unmutable forever (the "no surface asserts one"
        // comment had gone false the day relate shipped the cogmap-peer arm).
        let mut target_lock = TargetLock::Take;
        match home.source_table.as_str() {
            "kb_resources" if home.target_table == "kb_blobs" => {
                let live_and_readable: Option<bool> = sqlx::query_scalar!(
                    r#"SELECT endpoint_readable_by_profile($1, 'kb_resources', r.id) AS "ok!"
                         FROM kb_resources r
                        WHERE r.id = $2"#,
                    *self.profile_id,
                    home.source_id,
                )
                .fetch_optional(&mut *conn)
                .await
                .map_err(api_err)?;
                if !live_and_readable.unwrap_or(false) {
                    // The edge's source is gone (soft-deleted — the predicate carries the
                    // is_active floor) or unreadable from under it: refused as absent,
                    // the same posture the blob arm renders.
                    return Err(TemperError::NotFound(format!("edge {edge_id} not found")));
                }
            }
            // The write floor on the source, under its row lock in this transaction: 403 to a
            // caller who reads the edge but may not modify its source. Clause 0 has already
            // refused a soft-deleted resource or a husk `NotFound` (the read floor hides both), so
            // the floor's 410 is reachable here only by a write that raced the erasure act past
            // clause 0 and waited on its lock.
            "kb_resources" => {
                if home.target_table == "kb_resources" {
                    target_lock = write_floor::lock_target_if_an_act_takes_it_first(
                        &mut *conn,
                        self.profile_id,
                        ResourceId::from(home.source_id),
                        ResourceId::from(home.target_id),
                    )
                    .await?;
                }
                write_floor::modify_floor_in_tx(
                    &mut *conn,
                    self.profile_id,
                    ResourceId::from(home.source_id),
                )
                .await?
            }
            "kb_blobs" => {
                let live_and_readable: Option<bool> = sqlx::query_scalar!(
                    r#"SELECT (NOT b.is_folded AND blob_readable_by_profile($1, b.id)) AS "ok!"
                         FROM kb_blobs b
                        WHERE b.id = $2"#,
                    *self.profile_id,
                    home.source_id,
                )
                .fetch_optional(&mut *conn)
                .await
                .map_err(api_err)?;
                if !live_and_readable.unwrap_or(false) {
                    // The edge row was visible, but its blob is gone from under it (a
                    // strike — 20260906000010's blob_delete — or the erasure pre-pass)
                    // or unreadable — an inconsistent probe, refused as absent. Note the
                    // ruled asymmetry: the strike never folds this edge, and nothing can
                    // fold it now (the floor reads false forever) — the relation renders
                    // absent because the blob is gone, which IS the ledger's truth.
                    return Err(TemperError::NotFound(format!("edge {edge_id} not found")));
                }
            }
            "kb_cogmaps" => {
                let live_and_readable: Option<bool> = sqlx::query_scalar!(
                    r#"SELECT cogmap_readable_by_profile($1, g.id) AS "ok!"
                         FROM kb_cogmaps g
                        WHERE g.id = $2"#,
                    *self.profile_id,
                    home.source_id,
                )
                .fetch_optional(&mut *conn)
                .await
                .map_err(api_err)?;
                if !live_and_readable.unwrap_or(false) {
                    // The map is absent or unreadable from under the edge — refused as
                    // absent (kb_cogmaps keeps no soft-delete column; the empty join IS the
                    // floor, the same shape the blob arm renders).
                    return Err(TemperError::NotFound(format!("edge {edge_id} not found")));
                }
            }
            _ => return Err(TemperError::Forbidden),
        }
        self.check_container_authorable_in_tx(
            &mut *conn,
            &home.home_anchor_table,
            home.home_anchor_id,
        )
        .await?;
        // Clause 3, under the target's lock. Its refusal names the target, so it is rendered as
        // the edge's own `NotFound` — reachable only when the target left the caller's view
        // between clause 0 and this check.
        self.check_endpoint_readable_in_tx(
            &mut *conn,
            &home.target_table,
            home.target_id,
            target_lock,
        )
        .await
        .map_err(|refusal| match refusal {
            TemperError::NotFound(_) => TemperError::NotFound(format!("edge {edge_id} not found")),
            other => other,
        })
    }

    /// Container-write gate for an **anchor of either kind** — the arm-dispatching wrapper over
    /// [`Self::check_context_authorable_in_tx`] / [`Self::check_cogmap_authorable_in_tx`]. Used where
    /// the anchor kind is data (an edge's home, read from a row) rather than a static branch in the
    /// code. On a caller-supplied connection only: every caller is an edge write gating inside its
    /// own transaction (see [`Self::check_cogmap_authorable_in_tx`] for why), so no pool form exists.
    async fn check_container_authorable_in_tx(
        &self,
        conn: &mut sqlx::PgConnection,
        anchor_table: &str,
        anchor_id: uuid::Uuid,
    ) -> Result<(), TemperError> {
        match anchor_table {
            "kb_contexts" => self.check_context_authorable_in_tx(conn, anchor_id).await,
            "kb_cogmaps" => self.check_cogmap_authorable_in_tx(conn, anchor_id).await,
            // `kb_edges`/`kb_resource_homes` both CHECK-constrain the anchor table to those two, so
            // this arm is unreachable through the schema. Deny rather than admit an unknown kind:
            // a third anchor kind must arrive with its own authorization decision, not inherit one.
            _ => Err(TemperError::Forbidden),
        }
    }

    /// Is this goal linkable by the caller — i.e. does it exist and can they read it?
    ///
    /// Same predicate as [`Self::check_endpoint_readable_in_tx`], run EARLY so a bad `--goal` fails
    /// before any write, and carrying a message that names the goal. The generic form renders
    /// `kb_resources <uuid> not found`, which tells a caller neither which of their two ids was
    /// the problem nor that the failure was about the goal at all — the observed text was a
    /// bare `unknown not found`.
    ///
    /// `NotFound` rather than `Forbidden`, matching the endpoint gate: confirming that a goal
    /// exists but is unreadable would make create an existence oracle over resources the caller
    /// has no standing to see.
    async fn check_goal_linkable(&self, goal: uuid::Uuid) -> Result<(), TemperError> {
        let can: Option<bool> = sqlx::query_scalar!(
            "SELECT endpoint_readable_by_profile($1, $2, $3)",
            *self.profile_id,
            "kb_resources",
            goal,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(api_err)?;
        if can.unwrap_or(false) {
            Ok(())
        } else {
            Err(TemperError::NotFound(format!(
                "goal {goal} not found or not readable; no resource was created"
            )))
        }
    }

    /// **F-1, target clause** — the caller must be able to READ an edge's target endpoint.
    ///
    /// `endpoint_readable_by_profile` is the incumbent predicate for exactly this question: it is
    /// what `edges_visible_to` applies to both endpoints, and what the lineage reader and the two
    /// admin firewalls use. Calling it (rather than restating "is the target visible") keeps edge
    /// *authorship* and edge *visibility* answering to one definition — otherwise a caller could
    /// author an edge that the same rules then hide from them.
    ///
    /// An erased or soft-deleted target answers `NotFound` here, never the write floor's `410`: the
    /// predicate's read floor (`resources_visible_to` joins `kb_resources.is_active`) hides it, and
    /// the caller is not writing the target, so the erased classification does not apply to it.
    ///
    /// **A resource target is locked before the deciding check**
    /// (`write_floor::lock_resource_key_share`: `FOR KEY SHARE` on its row, held to the edge
    /// write's commit), so the erasure act cannot commit between this check and the edge. An edge
    /// assert that races the act either lands before it (and the act folds the edge) or waits on
    /// the act's lock and then reads the husk as unreadable here. A caller who cannot read the
    /// target is refused by an unlocked check first and never takes the lock. Under
    /// [`TargetLock::Held`] the transaction already has the lock, and only the deciding check is left.
    /// Other endpoint kinds are read unlocked.
    ///
    /// On a caller-supplied connection only: every caller is an edge write gating inside its own
    /// transaction (see [`Self::check_cogmap_authorable_in_tx`] for why), so no pool form exists.
    async fn check_endpoint_readable_in_tx(
        &self,
        conn: &mut sqlx::PgConnection,
        endpoint_table: &str,
        endpoint_id: uuid::Uuid,
        lock: TargetLock,
    ) -> Result<(), TemperError> {
        if endpoint_table == "kb_resources" && lock == TargetLock::Take {
            // Read check unlocked first: a caller who cannot read the target never takes its
            // row lock (`write_floor`'s "a refused caller takes no lock"). The check under the
            // lock decides.
            self.endpoint_readable_on(&mut *conn, endpoint_table, endpoint_id)
                .await?;
            write_floor::lock_resource_key_share(&mut *conn, ResourceId::from(endpoint_id)).await?;
        }
        self.endpoint_readable_on(&mut *conn, endpoint_table, endpoint_id)
            .await
    }

    /// `endpoint_readable_by_profile` on `conn`, unlocked: `Ok(())` when the caller reads the
    /// endpoint, else `NotFound` — not `Forbidden`: the caller cannot read this endpoint, so
    /// confirming it exists would make the write an existence oracle over resources they have no
    /// standing to see. Mirrors the citation-audit gate's treatment of the same disclosure problem.
    async fn endpoint_readable_on(
        &self,
        conn: &mut sqlx::PgConnection,
        endpoint_table: &str,
        endpoint_id: uuid::Uuid,
    ) -> Result<(), TemperError> {
        let can: Option<bool> = sqlx::query_scalar!(
            "SELECT endpoint_readable_by_profile($1, $2, $3)",
            *self.profile_id,
            endpoint_table,
            endpoint_id,
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(api_err)?;
        if can.unwrap_or(false) {
            Ok(())
        } else {
            Err(TemperError::NotFound(format!(
                "{endpoint_table} {endpoint_id} not found"
            )))
        }
    }

    /// Assert an edge from `edge.src` to `edge.tgt`, homing it on the SOURCE resource's
    /// anchor — a context for ordinary resources, or the cognitive map itself for
    /// cogmap-homed nodes. Reads the source's home WITHOUT assuming a context (an
    /// `anchor_table='kb_contexts'` filter returns zero rows for cogmap-homed sources) —
    /// after clause 1, not before: the source-modify refusal is what keeps the gate from
    /// becoming a source-existence oracle, and the home lookup rides behind it.
    ///
    /// **This helper OWNS edge-creation authorization (F-1).** It did not gate at all until the
    /// 2026-07-18 audit's F-1 was closed; the contract was "callers hold the source check", which
    /// left the *target* unauthorized on every path and left the goal-edge projections with no
    /// endpoint check whatsoever. Three clauses, all before any write:
    ///
    /// 1. **`can_modify_resource(src)`** — retained, and load-bearing for a reason clause 2 does not
    ///    cover: it carries the soft-delete WRITE floor (`r.is_active`). Container-write alone would
    ///    happily assert an edge out of a soft-deleted resource. It also LEADS the home lookup,
    ///    and that order is load-bearing too: `can_modify_resource` answers false for an ABSENT source and an
    ///    unauthorized one alike, so bare `Forbidden` discloses neither — the refusal an absent
    ///    source and an unauthorized one render is the same status and the same body. Reading the
    ///    home first rendered an absent source as a 500 beside this 403, an existence oracle in the
    ///    status code (2026-09-05 review, task 01a06f5c).
    /// 2. **container-write on the resolved home** — an edge is an object *homed* in a context or
    ///    cogmap, so authoring one is authoring into that container. Same rule F-2 established for
    ///    placing a resource. The home lookup is `fetch_optional` and its missing row renders the
    ///    uniform not-found the target gate uses — reachable only as a data inconsistency (an
    ///    authorized, live resource with no home row), never as a 500. This subsumes clause 1's
    ///    non-soft-delete arms (container-write is
    ///    `can_modify_resource`'s arm 4), so the effective source authority is container authority.
    /// 3. **`endpoint_readable_by_profile(tgt)`** — you may point at what you can see. Closes F-1's
    ///    "a caller who can modify A can attach A→B to any B by id, including resources they cannot
    ///    read". The endpoint table is threaded (`SourceHomedEdge.tgt_table`): a resource target is
    ///    the incumbent; a blob target (task 01a06ee1, ruled 2026-09-04) is the same clause through
    ///    `endpoint_readable_by_profile`'s `kb_blobs` arm (= `blob_readable_by_profile`) — read
    ///    standing suffices, and an unreadable-or-absent blob renders the same NotFound an unknown
    ///    id gets, so the write never becomes a blob existence oracle.
    ///
    /// Gating **here** rather than at the three call sites is deliberate: the home is authorized as
    /// the same value it is then written to (no gap between the check and the write it protects),
    /// and the two goal-edge projections inherit the target clause instead of each needing their own.
    ///
    /// **A blob target is refused on the kernel arm (2026-09-04 ruling): kernel edges run
    /// resource→resource.** A cogmap-homed source's edges are part of the map's own universe, and
    /// widening that to blob endpoints would drag the kb_cogmaps-homed fold/mutability corners
    /// into scope for no current need. The refusal names the constraint, so it is a declared
    /// boundary, not a silent hole.
    ///
    /// **Clause 1 leads, and its refusal is the point of the order:** `can_modify_resource` answers
    /// false for an ABSENT source and an unauthorized one alike, so the bare `Forbidden` discloses
    /// neither, and a probe cannot read the source's existence off the status code (the 2026-09-05
    /// review's finding, task 01a06f5c). It is the write floor at the head of the edge write's own
    /// transaction (resource erasure spec D13), so the source cannot be erased or soft-deleted
    /// between the check and the edge.
    ///
    /// Clauses 2 and 3 and the edge write, after clause 1, on a caller-supplied transaction:
    /// clause 2 (container-write on the source's resolved home), clause 3 (the target is readable)
    /// and the edge write, all on `conn`.
    ///
    /// **The caller owns clause 1** and must have run it on the same source, on the same
    /// transaction, before calling this. Every caller runs it as [`write_floor::modify_floor_in_tx`]
    /// at the head of its transaction: the create door, which floors the resource it has just
    /// created in the same transaction; `Self::assert_relationship`, which
    /// opens its own transaction so the emitter resolves only after the floor admits; and
    /// `update_resource`'s goal-set, which floors the resource it updates — the same id this
    /// edge's source is. That floor's `FOR KEY SHARE` is held until the transaction ends, so the
    /// source cannot be erased under the edge; running clause 1 a second time inside it would
    /// re-ask a question the lock already pins. The home is read on `conn`, so a re-home earlier in
    /// the same transaction is the home this edge is authorized against and written to.
    async fn assert_edge_from_source_home_in_tx(
        &self,
        conn: &mut sqlx::PgConnection,
        edge: SourceHomedEdge<'_>,
        act_ctx: EventContext,
    ) -> Result<EdgeId, TemperError> {
        // Clause 2's input, resolved after clause 1 and folded behind the anchor gate's
        // parity posture: `fetch_optional`, and a missing row renders the same uniform
        // not-found the target gate uses. Reaching the None arm means an authorized, live
        // resource with no home row — a data inconsistency, refused as absent rather than
        // surfacing as a 500. The anchor predicate is the kernel (cogmap-homed) detection
        // and is unchanged: it admits both anchor kinds, never assuming a context.
        let home = sqlx::query!(
            "SELECT anchor_id, anchor_table FROM kb_resource_homes \
             WHERE resource_id=$1 AND anchor_table IN ('kb_contexts', 'kb_cogmaps') \
             LIMIT 1",
            edge.src,
        )
        .fetch_optional(&mut *conn)
        .await
        .map_err(api_err)?;
        let Some(home) = home else {
            return Err(TemperError::NotFound(format!(
                "kb_resources {} not found",
                edge.src
            )));
        };
        let (home_id, home_table) = (home.anchor_id, home.anchor_table);

        self.check_container_authorable_in_tx(&mut *conn, &home_table, home_id)
            .await?;
        // The endpoint table follows the target (resources on the incumbent paths — the
        // cogmap-as-endpoint form is not reachable from this helper, whose source is always a
        // resource). A blob target from a kernel (cogmap-homed) source is refused by ruling.
        let tgt_table = match edge.tgt_table {
            RelationshipTarget::Resource => "kb_resources",
            RelationshipTarget::Blob => {
                if home_table == "kb_cogmaps" {
                    return Err(TemperError::BadRequest(
                        "target_table=blob requires the source resource homed in a context — \
                         kernel (cogmap-homed) edges run resource to resource"
                            .to_string(),
                    ));
                }
                "kb_blobs"
            }
        };
        self.check_endpoint_readable_in_tx(&mut *conn, tgt_table, edge.tgt, edge.tgt_lock)
            .await?;

        let label = (!edge.label.is_empty()).then_some(edge.label);
        let src = ResourceId::from(edge.src);
        let tgt = ResourceId::from(edge.tgt);
        let kind = map_edge_kind(edge.edge_kind);
        let polarity = map_polarity(edge.polarity);
        let weight = edge.weight;
        let emitter = edge.emitter;
        let edge = match (home_table == "kb_cogmaps", edge.tgt_table) {
            // Kernel arm: cogmap-homed sources, resource targets only (refused above).
            (true, _) => writes::assert_kernel_edge_in_tx(
                &mut *conn,
                writes::KernelEdgeParams {
                    cogmap: CogmapId::from(home_id),
                    src,
                    tgt,
                    kind,
                    polarity,
                    label,
                    weight,
                    emitter,
                },
                act_ctx,
            )
            .await
            .map_err(tx_err)?,
            // Context-homed, resource target: the incumbent fire call, unchanged.
            (false, RelationshipTarget::Resource) => writes::assert_relationship_in_tx(
                &mut *conn,
                writes::AssertParams {
                    src,
                    tgt,
                    kind,
                    polarity,
                    label,
                    weight,
                    home: ContextId::from(home_id),
                    emitter,
                },
                act_ctx,
            )
            .await
            .map_err(tx_err)?,
            // Context-homed, blob target: the same anchored fire path `blob relate` uses
            // (one fire path for every endpoint pairing), homed on the SOURCE's home.
            (false, RelationshipTarget::Blob) => writes::assert_anchored_edge_in_tx(
                &mut *conn,
                writes::AssertAnchoredEdgeParams {
                    source: AnchorRef::resource(src),
                    target: AnchorRef::blob(BlobId::from(edge.tgt)),
                    kind,
                    polarity,
                    label,
                    weight,
                    home: temper_substrate::events::EdgeHome::Context(ContextId::from(home_id)),
                    emitter,
                },
                act_ctx,
            )
            .await
            .map_err(tx_err)?,
        };
        Ok(EdgeId::from(edge.uuid()))
    }

    /// Lock, up front, every row a goal patch on `src` depends on, before the update writes:
    ///
    /// 1. A transaction-scoped advisory lock keyed on `src` (`goal_patch:<src>`), so goal patches on
    ///    one resource SERIALIZE: two concurrent patches would otherwise each read the same current
    ///    goal edge and each assert their own goal — two live goal edges on one resource. The
    ///    update's own lock on `src`'s row (`FOR NO KEY UPDATE` at the head of
    ///    `update_resource_in_tx`) comes too late for this: the patch reads the current goal edges
    ///    in step 2, before the update runs. Only goal patches take this lock, and it conflicts
    ///    with no row lock.
    /// 2. Then, `FOR KEY SHARE` in id order, the goal rows: the targets of `src`'s current goal
    ///    edges (read now, after step 1, so no other goal patch can change them; another door can
    ///    still assert an edge meanwhile, which the fold's own lock-and-recheck covers), and, for a set,
    ///    the new goal when the caller can read it. An erasure of a current goal then waits for this
    ///    update, or this update waits for it and reads its outcome — never an act that meets an
    ///    edge folded under it. A new goal the caller cannot read is NOT locked and NOT refused
    ///    here: the edge's own clauses refuse it later, in their load-bearing order (container-write
    ///    `403` before the target's `404`), and the target clause's read check is unlocked-first.
    ///
    /// The current goals are locked without a read check: the caller was admitted to modify `src`,
    /// and these are rows `src` already links to, whose edges this update folds. Read standing on a
    /// goal can lapse after its edge was set, so this is the one lock in the update a caller may
    /// take on a row it cannot read — bounded to rows its own resource links to.
    ///
    /// `held` names goal rows this transaction already locked, which are not locked again. Returns
    /// every goal row it now holds.
    async fn lock_goal_rows(
        &self,
        conn: &mut sqlx::PgConnection,
        src: uuid::Uuid,
        patch: &GoalPatch,
        mut held: Vec<ResourceId>,
    ) -> Result<Vec<ResourceId>, TemperError> {
        sqlx::query!(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            format!("goal_patch:{src}"),
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(api_err)?;
        let mut rows = Self::current_goal_rows(&mut *conn, src).await?;
        rows.retain(|row| !held.contains(row));
        if let GoalPatch::Set(goal) = patch {
            // Readable → lock it now; unreadable (`NotFound`) → leave it to the edge's clauses;
            // anything else is a fault, never an answer.
            if !held.contains(goal) {
                match self
                    .endpoint_readable_on(&mut *conn, "kb_resources", goal.uuid())
                    .await
                {
                    Ok(()) => rows.push(*goal),
                    Err(TemperError::NotFound(_)) => {}
                    Err(fault) => return Err(fault),
                }
            }
        }
        rows.sort_unstable();
        rows.dedup();
        for row in rows {
            write_floor::lock_resource_key_share(&mut *conn, row).await?;
            held.push(row);
        }
        Ok(held)
    }

    /// The targets of `src`'s current goal edges.
    async fn current_goal_rows(
        conn: &mut sqlx::PgConnection,
        src: uuid::Uuid,
    ) -> Result<Vec<ResourceId>, TemperError> {
        let rows: Vec<uuid::Uuid> = sqlx::query_scalar!(
            "SELECT e.target_id FROM kb_edges e \
             JOIN kb_properties p \
               ON p.owner_table = 'kb_resources' AND p.owner_id = e.target_id \
              AND p.property_key = 'doc_type' AND NOT p.is_folded \
             WHERE e.source_table = 'kb_resources' AND e.source_id = $1 \
               AND e.target_table = 'kb_resources' \
               AND e.edge_kind = 'leads_to' AND e.label = $2 \
               AND p.property_value #>> '{}' = 'goal' \
               AND NOT e.is_folded",
            src,
            GOAL_EDGE_LABEL,
        )
        .fetch_all(&mut *conn)
        .await
        .map_err(api_err)?;
        Ok(rows.into_iter().map(ResourceId::from).collect())
    }

    /// [`Self::begin_floored`] for an update that may carry a goal patch: the patch's goal rows that a
    /// person erasure takes before `src` are locked ahead of the floor
    /// ([`write_floor::lock_target_if_an_act_takes_it_first`]), and returned. [`Self::lock_goal_rows`]
    /// still reads them all after it, and that read decides. A current goal the caller cannot read, or
    /// one set between the two reads, is locked only there, after `src`.
    async fn begin_floored_update(
        &self,
        src: ResourceId,
        patch: Option<&GoalPatch>,
    ) -> Result<(sqlx::Transaction<'_, sqlx::Postgres>, Vec<ResourceId>), TemperError> {
        let mut tx = self.pool.begin().await.map_err(tx_err)?;
        let floored = async {
            let mut held = Vec::new();
            if let Some(patch) = patch {
                let mut goals = Self::current_goal_rows(&mut tx, src.uuid()).await?;
                if let GoalPatch::Set(goal) = patch {
                    goals.push(*goal);
                }
                goals.sort_unstable();
                goals.dedup();
                for goal in goals {
                    let lock = write_floor::lock_target_if_an_act_takes_it_first(
                        &mut tx,
                        self.profile_id,
                        src,
                        goal,
                    )
                    .await?;
                    if lock == TargetLock::Held {
                        held.push(goal);
                    }
                }
            }
            write_floor::modify_floor_in_tx(&mut tx, self.profile_id, src).await?;
            Ok(held)
        }
        .await;
        match floored {
            Ok(held) => Ok((tx, held)),
            Err(refusal) => Err(write_floor::rollback_with(tx, refusal).await),
        }
    }

    /// Fold the source resource's outgoing `advances`→goal edges (at most one under the
    /// one-goal-per-resource model; folds all defensively). Used by the update path to
    /// retract (`GoalPatch::Clear`) or replace (`GoalPatch::Set`) a goal.
    ///
    /// The `doc_type='goal'` join is load-bearing: a single resource may hold BOTH a
    /// session→task `advances` edge and a →goal `advances` edge (same kind+label), and
    /// only the latter must be folded — so the target's doc-type property gates it.
    ///
    /// **The select locks what it folds, and re-checks it.** `FOR UPDATE OF e` with `NOT
    /// e.is_folded` in the same statement: under READ COMMITTED a row whose lock had to wait is
    /// re-evaluated against its committed version, so an edge someone else folded meanwhile (the
    /// erasure act, or a goal edge asserted and folded by a concurrent write) drops out instead of
    /// being folded a second time. `_project_relationship_folded` updates with no `is_folded`
    /// predicate, so this select is the only place a duplicate `relationship_folded` is stopped.
    /// The act's own fold loop takes the same lock the same way.
    ///
    /// Runs on the update's own transaction (`conn`), so a goal-set whose assert is refused rolls
    /// the folds back with the rest of the update.
    async fn fold_goal_edges(
        conn: &mut sqlx::PgConnection,
        src_next: uuid::Uuid,
        emitter: EntityId,
        act_ctx: &EventContext,
    ) -> Result<(), TemperError> {
        let edge_ids: Vec<uuid::Uuid> = sqlx::query_scalar!(
            "SELECT e.id FROM kb_edges e \
             JOIN kb_properties p \
               ON p.owner_table = 'kb_resources' AND p.owner_id = e.target_id \
              AND p.property_key = 'doc_type' AND NOT p.is_folded \
             WHERE e.source_table = 'kb_resources' AND e.source_id = $1 \
               AND e.target_table = 'kb_resources' \
               AND e.edge_kind = 'leads_to' AND e.label = $2 \
               AND p.property_value #>> '{}' = 'goal' \
               AND NOT e.is_folded \
             ORDER BY e.id \
             FOR UPDATE OF e",
            src_next,
            GOAL_EDGE_LABEL,
        )
        .fetch_all(&mut *conn)
        .await
        .map_err(api_err)?;

        for eid in edge_ids {
            writes::fold_relationship_in_tx(
                &mut *conn,
                EdgeId::from(eid),
                Some("goal reassigned"),
                emitter,
                act_ctx.clone(),
            )
            .await
            .map_err(tx_err)?;
        }
        Ok(())
    }

    /// The diff+apply core of `reconcile_cognitive_map`, run INSIDE the `admin_reconcile` envelope on a
    /// caller-supplied serializable transaction connection (`conn`). Returns the [`ReconcileOutcome`];
    /// any `Err` is propagated and the caller drops the transaction → Postgres rolls back EVERYTHING
    /// (every mutation AND the envelope open), so a partial reconcile is structurally impossible.
    ///
    /// The diff keys on the STABLE landmark `id` (the entry's pre-generated uuidv7), NEVER on
    /// `origin_uri` (which stays as loose, non-unique attribution). Idempotency (the headline invariant)
    /// holds because: an entry whose body merkle equals the live `body_hash` does NOTHING (zero events);
    /// an edge is asserted only when ABSENT (checked via a polarity-aware `find_edge`); the clustering
    /// facet + `provenance` stamp are written only on CREATE. Re-running the same request therefore fires
    /// zero new mutation events. (Facet-delta + edge-reweight on EXISTING entries are DEFERRED for v1 —
    /// kernel landmarks are born with their facets/edges and rarely change them; re-asserting either
    /// appends an event unconditionally, which would break idempotency.)
    ///
    /// Edge endpoints are stable ids needing no resolution (`entry.id` source, `edge.to` target);
    /// `reconcile_cognitive_map` pre-flight-validates every `edge.to` against the ids of
    /// `request.entries` ∪ the live slice BEFORE opening the transaction, so an unresolved target is a
    /// hard `BadRequest` with no writes — not a silent skip.
    async fn reconcile_apply(
        &self,
        conn: &mut sqlx::PgConnection,
        cogmap: CogmapId,
        request: &ReconcileCogmapRequest,
        owner: ProfileId,
        emitter: EntityId,
        run_ctx: EventContext,
    ) -> Result<ReconcileOutcome, TemperError> {
        let ctx = ReconcileCtx {
            cogmap,
            owner,
            emitter,
            act: run_ctx,
        };

        // The diff source: the live `provenance: kernel` slice, indexed by the STABLE resource id
        // (the diff key — `origin_uri` is loose, non-unique attribution, NEVER a key). Read on the
        // SAME transaction so the diff sees a consistent snapshot under SERIALIZABLE.
        let live_by_id = Self::read_kernel_index(&mut *conn, cogmap.uuid()).await?;

        let mut outcome = ReconcileOutcome::default();

        // Phase order is load-bearing: resources first (an edge's target must already exist), then
        // edges, then explicit tombstones. Every phase runs on the one transaction — any `Err`
        // propagates and the caller drops the tx, so Postgres rolls back the WHOLE reconcile (every
        // mutation AND the envelope open). A partial reconcile is structurally impossible.
        Self::apply_resource_phase(&mut *conn, request, &live_by_id, ctx.clone(), &mut outcome)
            .await?;
        Self::apply_edge_phase(&mut *conn, request, ctx.clone()).await?;
        Self::apply_tombstone_phase(&mut *conn, request, &live_by_id, ctx.clone(), &mut outcome)
            .await?;
        Self::apply_telos_phase(&mut *conn, request, ctx, &mut outcome).await?;

        Ok(outcome)
    }

    /// Read the live `provenance: kernel` slice and index it by the STABLE resource id — the diff
    /// key. (`origin_uri` is loose, non-unique attribution and is NEVER a key.) Owns the rows so the
    /// index outlives the read without borrowing the source vec.
    async fn read_kernel_index(
        conn: &mut sqlx::PgConnection,
        cogmap_uuid: uuid::Uuid,
    ) -> Result<std::collections::HashMap<uuid::Uuid, readback::KernelSliceRow>, TemperError> {
        let live = readback::kernel_slice(&mut *conn, CogmapId::from(cogmap_uuid))
            .await
            .map_err(api_err)?;
        // The reconcile diff keys on the bare uuid (entry ids arrive bare from the wire), so index on
        // the inner uuid of the now-typed `resource_id`.
        Ok(live
            .into_iter()
            .map(|r| (r.resource_id.uuid(), r))
            .collect())
    }

    /// PHASE 1 — resources (create / update / no-op). NO edges yet (targets may not exist). Keyed on
    /// the stable id via `live_by_id`; the merkle compare drives create/update/unchanged.
    async fn apply_resource_phase(
        conn: &mut sqlx::PgConnection,
        request: &ReconcileCogmapRequest,
        live_by_id: &std::collections::HashMap<uuid::Uuid, readback::KernelSliceRow>,
        ctx: ReconcileCtx,
        outcome: &mut ReconcileOutcome,
    ) -> Result<(), TemperError> {
        for entry in &request.entries {
            // Unpack the supplied (client-embedded) chunks once. The body merkle the substrate WILL
            // store for them is computed the SAME way the create-dedup path does
            // (`body_hash_from_chunk_hashes`), so it byte-matches the stored `body_hash`. The
            // diff keys on THIS merkle — never the wire `content_hash`, which the CLI derives
            // differently (whole-body `sha256:`-prefixed hash, not the chunk-merkle) and which the
            // server therefore does not trust. Trusting it would make every re-run re-block every entry.
            //
            // The erased-content drop that once sat here (D4 arm 3 — chunks in kb_erased_content
            // dropped before the merkle) is RETIRED (20260911000000, the offboarding ruling): it
            // silently mutilated a lawful reconcile — a chunk shared with an erased document in
            // another home was dropped from the sync without an error. The hash was the record key,
            // never the sync's reach. The wiped estate itself is custody-closed: it sits in the
            // tombstoned subject's contexts, and no live principal holds standing to reconcile
            // into them.
            let incoming_chunks = unpack_incoming_chunks(&entry.chunks_packed)?;
            let chunk_hashes: Vec<String> = incoming_chunks
                .iter()
                .map(|c| c.content_hash.clone())
                .collect();
            let incoming_body_hash =
                temper_substrate::content::body_hash_from_chunk_hashes(&chunk_hashes);

            match live_by_id.get(&entry.id) {
                None => {
                    // CREATE — the resource itself (minted under the STABLE landmark id), then STAMP
                    // provenance, then the clustering facets. `body` is empty: the reconcile wire carries
                    // no raw prose — `chunks` is always `Some` here, so the wrapper builds the block from
                    // the chunks and ignores `body` (the `body` param is only the no-chunks server-embed
                    // fallback, never taken here). `origin_uri` is still set on the resource as
                    // attribution.
                    //
                    // Erasure plays no part here: erasure keeps the resource row live with its
                    // `body_hash` untouched (D3), so a re-delivery of an erased document resolves to the
                    // EXISTING landmark id and converges in the UPDATE arm below — and a fresh landmark
                    // carrying erased hashes creates like any other (no write path consults the set,
                    // 20260911000000).
                    let chunks = Some(incoming_chunks);
                    let rid = writes::create_kernel_resource_in_tx(
                        &mut *conn,
                        writes::KernelCreateParams {
                            cogmap: ctx.cogmap,
                            resource_id: entry.id,
                            title: &entry.title,
                            origin_uri: &entry.origin_uri,
                            doc_type: &entry.doc_type,
                            body: "",
                            chunks,
                            owner: ctx.owner,
                            emitter: ctx.emitter,
                        },
                        ctx.act.clone(),
                    )
                    .await
                    .map_err(api_err)?;

                    // STAMP `provenance: kernel` — the per-key property `kernel_slice` filters on
                    // (Decision #6); every reconcile-created resource is kernel by definition.
                    writes::set_property_in_tx(
                        &mut *conn,
                        rid,
                        "provenance",
                        &serde_json::json!("kernel"),
                        ctx.emitter,
                        ctx.act.clone(),
                    )
                    .await
                    .map_err(api_err)?;

                    // Clustering facets (e.g. `layer`) — strip any stray `provenance` (stamped above,
                    // never clustered). Skip the write entirely when there's nothing to cluster.
                    let facets = strip_provenance_facet(&entry.facets);
                    if facet_is_nonempty(&facets) {
                        writes::set_facet_in_tx(
                            &mut *conn,
                            PropertyOwner::resource(rid),
                            &facets,
                            1.0,
                            ctx.emitter,
                            ctx.act.clone(),
                        )
                        .await
                        .map_err(api_err)?;
                    }

                    // `rid` equals `entry.id` (the create minted under it); the diff already keys edges
                    // on `entry.id`, so there is no id-by-uri map to maintain.
                    debug_assert_eq!(rid.uuid(), entry.id);
                    outcome.created += 1;
                }
                Some(row) if row.body_hash.as_deref() != Some(incoming_body_hash.as_str()) => {
                    // An entry delivered with NO chunks at all converges as `unchanged`:
                    // re-blocking through `block_mutate` would RAISE ("a revise must carry
                    // content"), turning a degenerate delivery into a hard error. Erasure plays
                    // no part — the pre-20260911000000 sanitize that emptied incoming sets is
                    // retired; this arm is only the empty-payload guard.
                    if incoming_chunks.is_empty() {
                        outcome.unchanged += 1;
                        continue;
                    }
                    // UPDATE — body changed (the stored merkle differs from the incoming chunks'
                    // merkle). Re-block from the supplied chunks. (Facet/edge deltas on an existing
                    // entry are DEFERRED v1 — see the method doc.)
                    writes::update_resource_in_tx(
                        &mut *conn,
                        writes::UpdateParams {
                            resource: row.resource_id,
                            // `Some("")` requests a body re-block (the re-block fires iff body is
                            // `Some`); the content comes from `chunks` (always `Some` here), so the
                            // empty string is never embedded — see the CREATE arm's note.
                            body: Some(""),
                            title: None,
                            origin_uri: None,
                            properties: &[],
                            unset_keys: &[],
                            chunks: Some(incoming_chunks),
                            // Corpus reconcile carries no provenance attribution (not a distillation).
                            sources: Vec::new(),
                            // Corpus reconcile revises the resource's sole body block (never addresses one).
                            content_block: None,
                            rehome_to: None,
                            emitter: ctx.emitter,
                        },
                        ctx.act.clone(),
                        // Corpus reconcile always carries precomputed chunks (bring-your-own vectors),
                        // so there is nothing to defer — inline.
                        false,
                    )
                    .await
                    .map_err(api_err)?;
                    outcome.updated += 1;
                }
                Some(_) => {
                    // Hashes equal → DO NOTHING (zero events). The idempotency invariant.
                    outcome.unchanged += 1;
                }
            }
        }
        Ok(())
    }

    /// PHASE 2 — edges (idempotent: assert only those not already present). Both endpoints are stable
    /// landmark ids (`entry.id` source, `edge.to` target) — NO lookup; pre-flight already proved each
    /// `edge.to` resolves to a kernel resource. Edges never touch `outcome` (no edge counter by design).
    async fn apply_edge_phase(
        conn: &mut sqlx::PgConnection,
        request: &ReconcileCogmapRequest,
        ctx: ReconcileCtx,
    ) -> Result<(), TemperError> {
        for entry in &request.entries {
            let src = entry.id;
            for e in &entry.edges {
                let tgt = e.to;
                let kind =
                    temper_substrate::affinity::EdgeKind::from_sql(&e.kind).ok_or_else(|| {
                        TemperError::BadRequest(format!("unknown edge kind: {}", e.kind))
                    })?;
                let polarity = temper_substrate::payloads::EdgePolarity::from_sql(&e.polarity)
                    .ok_or_else(|| {
                        TemperError::BadRequest(format!("unknown edge polarity: {}", e.polarity))
                    })?;
                // Per-edge existence check, polarity-aware. Re-asserting a present edge would append
                // an event (`relationship_assert` fires unconditionally) and break idempotency, so
                // skip when already present. A forward and an inverse edge of the same kind, label
                // and target are NOT two edges: polarity is outside the edge's live identity, so
                // asserting the other direction of a live edge is refused as a conflict naming it
                // (migration 20261204000010), and the reconcile rolls back. The kernel has ~15
                // edges; per-edge `find_edge` is fine.
                let present = readback::find_edge(
                    &mut *conn,
                    ResourceId::from(src),
                    ResourceId::from(tgt),
                    &kind,
                    Some(&e.polarity),
                )
                .await
                .map_err(api_err)?
                .is_some();
                if present {
                    continue; // already present — re-assert would break idempotency
                }
                writes::assert_kernel_edge_in_tx(
                    &mut *conn,
                    writes::KernelEdgeParams {
                        cogmap: ctx.cogmap,
                        src: ResourceId::from(src),
                        tgt: ResourceId::from(tgt),
                        kind,
                        polarity,
                        label: e.label.as_deref(),
                        weight: e.weight,
                        emitter: ctx.emitter,
                    },
                    ctx.act.clone(),
                )
                .await
                .map_err(api_err)?;
            }
        }
        Ok(())
    }

    /// PHASE 3 — explicit tombstones only (O3: absence alone NEVER folds). Keyed on the stable id.
    async fn apply_tombstone_phase(
        conn: &mut sqlx::PgConnection,
        request: &ReconcileCogmapRequest,
        live_by_id: &std::collections::HashMap<uuid::Uuid, readback::KernelSliceRow>,
        ctx: ReconcileCtx,
        outcome: &mut ReconcileOutcome,
    ) -> Result<(), TemperError> {
        for t in &request.fold_resources {
            if let Some(row) = live_by_id.get(&t.id) {
                writes::delete_resource_in_tx(
                    &mut *conn,
                    row.resource_id,
                    ctx.emitter,
                    ctx.act.clone(),
                )
                .await
                .map_err(api_err)?;
                outcome.folded += 1;
            }
        }
        for t in &request.fold_edges {
            let kind = temper_substrate::affinity::EdgeKind::from_sql(&t.kind)
                .ok_or_else(|| TemperError::BadRequest(format!("unknown edge kind: {}", t.kind)))?;
            // Resolve the live edge by (from, to, kind) over `kb_edges` (any polarity → `None`) —
            // substrate SQL lives in the substrate (`readback::find_edge`), run on this transaction's
            // connection.
            let edge_id = readback::find_edge(
                &mut *conn,
                ResourceId::from(t.from),
                ResourceId::from(t.to),
                &kind,
                None,
            )
            .await
            .map_err(api_err)?;
            if let Some(edge_id) = edge_id {
                writes::fold_relationship_in_tx(
                    &mut *conn,
                    edge_id,
                    Some("reconcile fold"),
                    ctx.emitter,
                    // Correlated to the reconcile run (its minted invocation + the caller's authorship),
                    // like every other act this loop fires.
                    ctx.act.clone(),
                )
                .await
                .map_err(api_err)?;
                outcome.folded += 1;
            }
        }
        Ok(())
    }

    /// PHASE 4 — the telos charter (distinct grain from the kernel slice). Diff on the telos's two-level
    /// body merkle; fire `cogmap_charter_set` only on change; record `outcome.charter`. A request with no
    /// `telos:` leaves `charter = Absent`.
    async fn apply_telos_phase(
        conn: &mut sqlx::PgConnection,
        request: &ReconcileCogmapRequest,
        ctx: ReconcileCtx,
        outcome: &mut ReconcileOutcome,
    ) -> Result<(), TemperError> {
        let Some(telos) = &request.telos else {
            return Ok(());
        }; // charter stays Absent

        // Unpack + prepare each role-tagged block (client-embedded chunks, verbatim).
        let blocks = prepare_telos_blocks(telos)?;

        // Incoming resource merkle (two-level), compared to the live telos body_hash — the diff key.
        let per_block: Vec<Vec<String>> = blocks
            .iter()
            .map(|blk| blk.chunks.iter().map(|c| c.content_hash.clone()).collect())
            .collect();
        let incoming = temper_substrate::content::body_hash_from_block_chunk_hashes(&per_block);

        let live = readback::telos_charter_state(&mut *conn, ctx.cogmap)
            .await
            .map_err(api_err)?;

        if live.body_hash.as_deref() == Some(incoming.as_str()) {
            outcome.charter = CharterDisposition::Unchanged;
            return Ok(());
        }

        writes::set_charter_in_tx(
            &mut *conn,
            ctx.cogmap,
            &blocks,
            ctx.emitter,
            ctx.act.clone(),
        )
        .await
        .map_err(api_err)?;

        let empty = temper_substrate::content::body_hash_for_body("");
        // `None` means the telos row exists but has no body yet (genesis / pre-charter state):
        // also counts as first delivery, not a revision.
        outcome.charter =
            if live.body_hash.is_none() || live.body_hash.as_deref() == Some(empty.as_str()) {
                CharterDisposition::Created
            } else {
                CharterDisposition::Updated
            };
        Ok(())
    }
}

/// The act-span field set. Declared `Empty` by every write command's `#[instrument]` and filled by
/// `act_context` once the command's `ActContext` is in hand.
///
/// Why these live on a span of their own rather than on the HTTP root span: `correlation_id` and
/// `invocation_id` arrive in the **request body** (`ActInput` → `ActContext`), so the
/// transport-level span — built by `TraceLayer` before the body is parsed — cannot know them. It
/// would also be the wrong owner: an act is a domain concept, not a transport one. Recording them
/// onto the root span happens to work today only because there are no other spans, which stops
/// being true the moment anything nests below.
///
/// Read commands legitimately have no act at all (temper has no command-action mechanics for R in
/// CRUD), so this span is *conditional by design* — its absence on a read is correct, not a gap.
/// The convention gate asserts accordingly: every request gets a root span, and an act's ids appear
/// on a span **when an act exists**.
pub const ACT_SPAN_FIELDS: [&str; 2] = ["correlation_id", "invocation_id"];

/// Map the surface-supplied [`ActContext`] to the substrate's [`EventContext`], and stamp the act's
/// correlation ids onto the enclosing act span.
///
/// This replaces ten hand-written copies of the same three-field mapping (a `From` impl is not
/// available: both types are foreign to this crate, so the orphan rule forbids it). Folding the
/// span-recording in here is deliberate — it is the one place every authored write already passes
/// through, so instrumentation cannot drift out of sync with the mapping the way ten copies would.
///
/// `authorship` is cloned rather than moved because callers keep using `cmd.act` afterwards
/// (`stamp_provenance` takes it by reference); the struct is three `Option`s and the clone is noise
/// next to the write it precedes.
///
/// The caller must carry `#[instrument(fields(correlation_id = Empty, invocation_id = Empty))]`, or
/// these records land on whatever span happens to be current — see [`ACT_SPAN_FIELDS`].
fn act_context(act: &ActContext) -> EventContext {
    let ctx = EventContext {
        invocation: act.invocation,
        correlation: act.correlation,
        authorship: act.authorship.clone(),
    };
    record_act_span(&ctx);
    ctx
}

/// Stamp an act's ids onto the enclosing act span.
///
/// Takes the [`EventContext`] that is actually about to be fired — **not** the inbound
/// [`ActContext`] — so the span can never disagree with the events it describes. That distinction
/// is load-bearing for at least one caller: `reconcile_cognitive_map` fires under an invocation it
/// opens itself (`invocation: Some(inv)`), not the one the caller supplied, and a span reporting
/// the inbound value there would attribute the run to the wrong envelope.
fn record_act_span(ctx: &EventContext) {
    let span = tracing::Span::current();
    if let Some(correlation) = ctx.correlation {
        span.record(
            "correlation_id",
            tracing::field::display(correlation.uuid()),
        );
    }
    if let Some(invocation) = ctx.invocation {
        span.record("invocation_id", tracing::field::display(invocation.uuid()));
    }
}

impl DbBackend {
    /// Queue T6's two region clocks for an anchor after a resource write (spec §3.5) — cheap salience
    /// clock on telos drift, expensive formation clock on the event-count threshold. The clocks
    /// themselves are unchanged and still live in [`region_clocks`]; what changed is *where they run*.
    ///
    /// **The write no longer waits for them** (goal 019fc46c, clause
    /// `a-write-returns-without-waiting-on-projection`). They used to be `.await`ed inline here, which
    /// made every caller wait for a settling it never asked for: the resource itself had already
    /// committed, but `incremental_materialize` opens its own transaction, takes the anchor row lock
    /// at its first statement (`fire` → `region_materialize` → `_project_region_materialized`) and
    /// holds it across the whole region loop until commit. Concurrent arrivals on one anchor therefore
    /// serialized *inside the request*, producing the observed 16–94s HTTP 200s.
    ///
    /// **Why the WHOLE tick moves and not just the expensive clock.** The cheap clock is cheap in
    /// work, not in contention: `refresh_salience` also writes through an event whose projection
    /// stamps the same anchor row, so leaving it inline would leave a contention path open while
    /// appearing to have closed one. Moving both also keeps [`region_clocks::tick`] byte-identical,
    /// so nothing about *when* a clock fires changes here — only when the tick is run.
    ///
    /// **The accepted cost, named.** Salience was previously real-time on every write and is now
    /// deferred to the drain's cadence. `region_clocks`' own module docs argue for real-time capture
    /// in a context, so this is a genuine trade and not a free win: settling becomes eventual, which
    /// is what makes the goal's `projection-lag-is-readable` clause load-bearing rather than
    /// decorative. That clause is a separate build and is NOT satisfied here.
    ///
    /// **Never fails the write**, exactly as the inline tick did not. The resource has already
    /// committed and region geometry is a projection over committed substrate: a failed enqueue
    /// leaves the regions stale until the next write re-drives them. Same posture, and the same
    /// reasoning, as the embed-backfill enqueue beside it.
    async fn queue_region_clocks(&self, anchor: HomeAnchor, emitter: EntityId) {
        let payload = AnchorJobPayload {
            emitter: emitter.uuid(),
        };
        match crate::services::workflow_job_service::enqueue_anchor(
            &self.pool,
            anchor,
            Persona::Region.as_str(),
            DispatchType::Materialize.as_str(),
            payload,
        )
        .await
        {
            // `None` is the single-flight dedup, not a failure: a settling is already queued for this
            // anchor and this arrival folds into it. That collapse IS the mechanism by which N
            // arrivals cost one materialization.
            Ok(queued) => tracing::debug!(
                anchor = %anchor.uuid(),
                job_id = ?queued,
                coalesced = queued.is_none(),
                "region clocks queued"
            ),
            Err(e) => tracing::warn!(
                anchor = %anchor.uuid(),
                error = %e,
                "failed to queue region clocks; regions are stale until the next write re-drives them"
            ),
        }
    }

    /// Enqueue a shape-reconcile job for a home anchor after a `resource_rehome`. The staleness
    /// triple (`shape_id`, `shape_version`, `content_hash`) already makes rehomed artifacts read
    /// as `DeclaredNotYetChecked` — this enqueue is what moves them to a real verdict.
    ///
    /// **Never fails the write**, exactly as [`Self::queue_region_clocks`] does not — the resource
    /// has already been rehomed. A failed enqueue is logged and swallowed; artifacts stay
    /// unchecked until the next declare or manual sweep triggers reconciliation.
    async fn queue_shape_reconcile(&self, anchor: HomeAnchor, emitter: EntityId) {
        let payload = AnchorJobPayload {
            emitter: emitter.uuid(),
        };
        match crate::services::workflow_job_service::enqueue_anchor(
            &self.pool,
            anchor,
            Persona::Shape.as_str(),
            DispatchType::ShapeReconcile.as_str(),
            payload,
        )
        .await
        {
            Ok(queued) => tracing::debug!(
                anchor = %anchor.uuid(),
                job_id = ?queued,
                coalesced = queued.is_none(),
                "shape reconcile queued after rehome"
            ),
            Err(e) => tracing::warn!(
                anchor = %anchor.uuid(),
                error = %e,
                "failed to queue shape reconcile after rehome; artifacts stay unchecked until the next declare or sweep"
            ),
        }
    }

    /// Tick the evidential-standing memo after a resource write (Set 3, Phase B) or a citation-audit
    /// write (Set 5, spec §4.3 — which CONFORMs to this policy verbatim). Recomputes the
    /// touched finding's standing components and UPSERTs its `kb_resource_standing` memo row via the
    /// shipped SQL (Task 5's [`temper_substrate::write::refresh_resource_standing`]).
    ///
    /// **Never fails the write**, exactly as [`Self::queue_region_clocks`] does not — the resource has
    /// already committed. A refresh failure is therefore logged and swallowed; the `kb_resource_standing`
    /// memo stays stale only until the next write over this finding re-drives it. Escalating would trade
    /// a self-healing staleness for a user-visible 500.
    ///
    /// **What the read actually recomputes live.** `resource_standing_shape` recomputes ALL SIX
    /// components from live rows at read — it calls one component function per column and reads
    /// `kb_resource_standing` for nothing (`20260724000120_standing_citation_components.sql:319-341`).
    /// The memo is therefore a write-cost optimization + parity anchor, never the read's authority.
    ///
    /// **The Set 3 `TODO(Set 5)` dissolved; a narrower warning replaces it, and is not deleted.**
    /// This doc used to warn that `indep_breadth` summed the `kb_independence_pairs` memo — rebuilt
    /// only here, never at read and never on edge writes — so an `independent-of` edge assert/fold
    /// would leave it stale, and Set 5's edge writer would owe an edge-incident refresh. That debt is
    /// gone rather than paid: `kb_independence_pairs`, `refresh_independence_pairs` and
    /// `resource_independence_breadth` are dropped (`…citation_components.sql:80-84`), breadth is now
    /// `citation_magnitude` / `audit_coverage` / `citation_quality` read from live citations and the
    /// append-only audit trail, and no edge write can make any of the three stale (spec §3.4).
    ///
    /// **What did NOT change.** `contradiction_balance` is untouched by Set 5 and still sums
    /// `kb_edges` (`20260721000010_evidential_standing_memo.sql:156-164`), while this clock still
    /// fires only on resource create/update and on the citation-audit write — never on
    /// `assert_relationship` / `retype` / `reweight` / `fold_relationship`. So the
    /// `kb_resource_standing.contradiction_balance` **column** is stale after an edge write until the
    /// next of those writes over the finding re-drives it. That is harmless **only** because the read
    /// recomputes it live and never trusts the column, exactly as it does for `freshness`.
    ///
    /// **The memo is not a read surface, and must not become one** (`20261119000040`). The read's
    /// `contradiction_balance` is per reader: it counts only the edges the caller can see. The
    /// memo counts edges a reader may not see; it is never a read surface, and an edge-incident
    /// refresh would not change that. A consumer that needs a
    /// finding's standing calls `resource_standing_shape` with its principal.
    async fn tick_resource_standing(&self, finding: ResourceId) {
        match temper_substrate::write::refresh_resource_standing(&self.pool, finding).await {
            Ok(()) => tracing::debug!(
                finding = %finding.uuid(),
                "resource standing memo refreshed"
            ),
            Err(e) => tracing::warn!(
                finding = %finding.uuid(),
                error = %e,
                "resource standing refresh failed; memo is stale until the next write re-drives it"
            ),
        }
    }

    /// Per-act correlation-integrity gate. When an authored act carries an `invocation_id`, the caller
    /// must be able to read the invocation's originating cogmap (absent OR unreadable → uniform 404, no
    /// existence oracle — matching the `invocation_show`/`close_invocation` deny→NotFound contract), and
    /// the run must still be `open` (a closed run is a 409 — you cannot stamp new acts onto a terminal
    /// envelope).
    ///
    /// This is ADDITIVE to the act's own write authz (`can_modify`, context-owner resolution) — it never
    /// authorizes the write, it only guards the *correlation claim*. An act with no invocation skips it
    /// entirely (a one-off attributed act, or a human at the same tools, is fully valid).
    ///
    /// **KNOWN GAP, pre-existing and now wider: readability is not ownership.** The predicate is
    /// "can the caller read the invocation's originating cogmap", not "did the caller open it", so
    /// any reader of that cogmap may stamp its own act into ANOTHER principal's open envelope. Only
    /// `kb_events.emitter_entity_id` still separates the two, and that lives on the event, not on the
    /// envelope. This has been true of every authored write since invocations existed; Set 5 makes it
    /// reach **citation audits**, where spec §5.4 leans on the envelope for the auditor's
    /// accountability — a forged audit inside the auditor's live run is not distinguishable from the
    /// auditor's own without walking each act's emitter. Closing it means keeping the opener on
    /// `kb_invocations` (there is no such column) and gating on it; that is a schema change on a
    /// shipped, cross-cutting path and is out of Set 5's scope, so it is recorded here rather than
    /// implied by the doc above.
    async fn check_act_invocation(
        &self,
        invocation: Option<InvocationId>,
    ) -> Result<(), TemperError> {
        self.check_act_invocation_on(&self.pool, invocation).await
    }

    /// [`Self::check_act_invocation`] on a caller-supplied executor: the write transaction a door
    /// already holds (`&mut *tx`), so a door whose gate order puts this check after its floor does
    /// not check out a second pool connection while its transaction holds the first.
    async fn check_act_invocation_on(
        &self,
        executor: impl sqlx::PgExecutor<'_>,
        invocation: Option<InvocationId>,
    ) -> Result<(), TemperError> {
        let Some(inv) = invocation else {
            return Ok(());
        };
        let row = sqlx::query!(
            "SELECT status \
               FROM kb_invocations \
              WHERE id = $1 \
                AND anchor_readable_by_profile($2, 'kb_cogmaps', originating_cogmap_id)",
            inv.uuid(),
            *self.profile_id,
        )
        .fetch_optional(executor)
        .await
        .map_err(api_err)?
        .ok_or_else(|| TemperError::NotFound(format!("invocation {} not found", inv.uuid())))?;
        if row.status != "open" {
            return Err(TemperError::Conflict(format!(
                "invocation {} is '{}' — cannot stamp an act onto a non-open run",
                inv.uuid(),
                row.status
            )));
        }
        Ok(())
    }

    /// [`Self::create_resource`]'s body: [`Self::create_resource_unread`], then the readback.
    #[act_span]
    async fn create_resource_inner(
        &self,
        cmd: CreateResource,
    ) -> Result<CommandOutput<ResourceView>, TemperError> {
        let new_id = self.create_resource_unread(cmd, None).await?;
        let view = native_resource_view(&self.pool, self.profile_id, new_id).await?;
        Ok(CommandOutput::new(view))
    }

    /// The create, without its readback — shared by [`Self::create_resource`] (through
    /// [`Self::create_resource_inner`], `ingestion = None`) and [`Self::begin_segmented_ingest`]
    /// (`ingestion = Some`) — the only caller that needs a resource born
    /// `ingest_state = 'in_progress'`, because its body arrives across many acts and only
    /// `resource_finalize` can say the last one landed. Returns the created id, or on an idempotent
    /// replay the prior create's id.
    ///
    /// The create, its goal edge and a segmented create's ingestion record (floored) are one
    /// transaction, committed before any read of the resource; segmented begin reads back only the
    /// landed-block set.
    ///
    /// Carries no act span of its own: both callers do (`act_context` below records onto the
    /// current span).
    async fn create_resource_unread(
        &self,
        cmd: CreateResource,
        ingestion: Option<IngestionSource<'_>>,
    ) -> Result<ResourceId, TemperError> {
        let segmented = ingestion.is_some();
        // A doc type is a free string (an unrecognized one is an open-tail type), but never an
        // empty one: refused here, before any read, on every door that creates.
        require_doc_type(&cmd.doctype)?;
        // Resolve the caller's synthesized identity (natural-key).
        // `cmd.home` is a pre-resolved HomeAnchor — surfaces parse+resolve the ref
        // before building the command, so no `writes::resolve_context` call is needed here.
        let prod_profile: uuid::Uuid = *self.profile_id;
        // Correlation-integrity gate for any claimed invocation — additive to the create authz above,
        // before any mutation (auth-before-write). No-op when the act carries no invocation.
        self.check_act_invocation(cmd.act.invocation).await?;
        // F1/F-2 — backend-side create-into-container gate (auth before writes), both home kinds. The
        // surfaces (mcp create tool, api ingest) pre-check `cogmap_authorable_by_profile` too, but the
        // shared write path must not trust them: a gate that lives only on the surfaces is one new
        // caller away from a silent bypass (the SAML `is_active` failure mode `docs/auth` exists to
        // prevent).
        //
        // The context arm was previously absent, and that was the F-2 finding: the surfaces' context
        // resolve is READ-gated (`context_visible_to`), so authority to *see* a context conferred
        // authority to *place content in* it. See `check_context_authorable` for the full argument.
        match &cmd.home {
            HomeAnchor::Cogmap(m) => self.check_cogmap_authorable(uuid::Uuid::from(*m)).await?,
            HomeAnchor::Context(c) => self.check_context_authorable(uuid::Uuid::from(*c)).await?,
        }
        // Resolved only after the gates admit: a principal they refuse (a read-only machine client
        // has no emitter to resolve) must get the gate's 403, not a 500.
        let owner = writes::resolve_profile(&self.pool, prod_profile)
            .await
            .map_err(api_err)?;
        let emitter = writes::resolve_emitter(&self.pool, owner, cmd.origin.marker())
            .await
            .map_err(api_err)?;
        // Map the command's HomeAnchor to the substrate's AnchorRef so CreateParams.home
        // accepts either a context or a cognitive map without further branching downstream.
        let home = match cmd.home {
            HomeAnchor::Context(c) => AnchorRef::context(c),
            HomeAnchor::Cogmap(m) => AnchorRef::cogmap(m),
        };

        let body = cmd
            .body
            .as_ref()
            .map(|b| b.content.clone())
            .unwrap_or_default();
        let origin_uri = cmd.origin_uri.clone().unwrap_or_default();

        // Honor caller-supplied precomputed chunks (the client did extract→chunk→embed). When present
        // the server carries the vectors verbatim — no server-side ONNX — and keys dedup on the merkle
        // of the SUPPLIED chunk hashes; when absent the server chunks + embeds `body` itself (the
        // fallback). Reverses PR#71's "server is the single source of truth" discard contract. A
        // malformed blob is a caller fault → BadRequest (propagated, never swallowed).
        let incoming_chunks: Option<Vec<temper_substrate::content::IncomingChunk>> =
            match &cmd.chunks_packed {
                Some(packed) => Some(unpack_incoming_chunks(packed)?),
                None => None,
            };

        // Fill the managed-tier provenance trio from the act envelope before validation.
        // Must precede `validate_managed_meta_pipeline`, which serializes the managed_meta.
        // Fill-missing: an explicit caller value (e.g. an MCP agent passing managed_meta)
        // always wins. Safe against the pipeline — base.schema.json declares all three keys,
        // every doc-type schema is `additionalProperties: true`, and neither strip list
        // (IDENTITY_FIELDS / TIER1_SYSTEM_FIELDS) contains them.
        let mut managed_meta = cmd.managed_meta.clone();
        temper_workflow::operations::stamp_provenance(&mut managed_meta, &cmd.act);

        // Create-time guards (WS6 collapse Task F): the shared strip → defaults → identity-keys →
        // validate pipeline (see `validate_managed_meta_pipeline`), the same one the legacy
        // `ingest_service::ingest` ran. A fresh canonical id + `now()` seed the validation document
        // (not persisted — the substrate mints the real id in `writes::create_resource`). An empty
        // slug removes `temper-slug` (mirrors ingest's `injected_slug`).
        let managed = validate_managed_meta_pipeline(ManagedValidationParams {
            raw_managed: serde_json::to_value(&managed_meta)
                .map_err(|e| TemperError::Api(e.to_string()))?,
            doc_type: &cmd.doctype,
            title: &cmd.title,
            validator_slug: &cmd.slug,
            // Validation-only. For a cogmap home there is no context slug, so the raw home UUID
            // stands in — it satisfies the schema's slug pattern and is never persisted.
            context_token: &home.id.to_string(),
            id: uuid::Uuid::now_v7(),
            created: Utc::now(),
            // Nothing is stored yet, so every inapplicable field is an introduction.
            stored_managed: None,
        })?;

        // No content-hash dedup on create. A resource's identity is its id + its position in the
        // relationship graph, NOT its body: empty/template/placeholder concepts legitimately recur
        // across contexts and cogmaps (an interstitial concept's edges are the point, the body may be
        // a generic stub), and a co-member who can read a cogmap can see its homed resources — so a
        // body-hash match against the *visible* set (the retired `find_by_body_hash`) would collapse
        // distinct resources into one (e.g. the empty-bodied L0 kernel telos). Re-creating identical
        // content yields a distinct resource by design.
        // Receive-side symmetric-defense gate: reject a recognized open_meta key carrying the wrong
        // shape before it lands as a property row (silent-search-miss prevention). Runs on every
        // surface (api + mcp) because both dispatch through this backend command. The null-verb
        // refusal runs FIRST so a recognized key deleted-via-null on create answers with the
        // verb's own vocabulary instead of a shape error about a value that is not a value.
        if let Some(obj) = cmd.open_meta.as_ref().and_then(|o| o.as_object()) {
            let null_keys: Vec<String> = obj
                .iter()
                .filter(|(_, v)| v.is_null())
                .map(|(k, _)| k.clone())
                .collect();
            if !null_keys.is_empty() {
                return Err(TemperError::BadRequest(format!(
                    "open_meta key(s) {} are null on create — omit the key (null deletes a key \
                     on update; there is nothing to delete on create)",
                    null_keys.join(", ")
                )));
            }
        }
        validate_open_meta_shape(cmd.open_meta.as_ref())?;
        let properties = properties_from_meta(&managed, cmd.open_meta.as_ref());

        // Map the surface-supplied ActContext → substrate EventContext (identical re-exported types).
        // The authored `resource_created` act carries this authorship + invocation; the property acts
        // fired at creation stay un-stamped (out of the authored-act scope).
        let act_ctx = act_context(&cmd.act);
        // Block-provenance: the body's declared sources (position → accretion `seq`), or a Remote
        // record synthesized from an external `origin_uri` when none were declared (issue #352).
        let sources = create_sources(cmd.body.as_ref(), &origin_uri);
        // Defer embedding (issue #299) only for the SERVER-COMPUTED case — no precomputed chunks and a
        // non-empty body — and only when this deployment has the drain enabled. Caller-supplied chunks
        // (CLI/API bring-your-own vectors) always persist inline; there is nothing to defer.
        let defer = incoming_chunks.is_none()
            && !body.is_empty()
            && crate::services::embed_service::async_embed_enabled();
        let mut params = writes::CreateParams {
            title: &cmd.title,
            origin_uri: &origin_uri,
            body: &body,
            doc_type: &cmd.doctype,
            home,
            owner,
            // A fresh create's originator is its owner (the caller); a distinct originator only
            // arises via synthesis carrying a production row's history.
            originator: owner,
            emitter,
            properties: &properties,
            chunks: incoming_chunks,
            sources,
            // Owner-scoped create idempotency (issue #581): the substrate claims `(owner, key)`
            // atomically with the create and converges a replay on the already-committed resource.
            idempotency_key: cmd.idempotency_key,
        };
        // Validate the goal BEFORE anything is written. The edge assert below gates the goal
        // too, but only AFTER the resource is committed — no transaction spans both — so an
        // unresolvable `--goal` returned a 404 over a resource that had in fact been created.
        // The caller reasonably reads a 404 as "nothing happened" and retries, minting a second
        // orphan. Checking here makes the failure TOTAL, and matches the auth-before-writes
        // ordering this repo already mandates everywhere else.
        if let Some(goal) = cmd.goal {
            self.check_goal_linkable(goal.into()).await?;
        }

        let mode = writes::CreateMode { defer, segmented };
        // The create and its goal edge are ONE transaction. Asserted in a second one, a refusal or
        // a lock-bound hit on the goal (`RESOURCE_BUSY`, which promises nothing was applied) came
        // back over a resource that had already committed, and a client that re-sent the request
        // minted another (found by this branch's reviews). Now the goal's refusal rolls the create
        // back with it.
        //
        // The body is prepared (chunked, embedded inline unless deferred) BEFORE the transaction,
        // so nothing it locks is held through an embed. Inside it, the GOAL comes first: its act
        // queue and `FOR KEY SHARE` (the edge's target clause) before the create writes anything.
        // Taken after, the create would hold rows an erasure of the goal needs (a remote source
        // it cites, which the act takes at its step (9e)) while waiting on the act's lock on the
        // goal: a deadlock (found by the second code review). The update door takes its goal
        // rows first for the same reason (`lock_goal_rows`). The edge's own clauses re-check it
        // below, under the lock this already holds.
        let body = writes::prepare_create_body(&mut params, mode).map_err(api_err)?;
        let mut tx = self.pool.begin().await.map_err(tx_err)?;
        if let Some(goal) = cmd.goal {
            if let Err(refusal) = self
                .check_endpoint_readable_in_tx(
                    &mut tx,
                    "kb_resources",
                    goal.into(),
                    TargetLock::Take,
                )
                .await
            {
                return Err(write_floor::rollback_with(tx, refusal).await);
            }
        }
        let (new_id, replayed) =
            match writes::create_resource_in_tx(&mut tx, params, body, act_ctx.clone(), mode).await
            {
                Ok(created) => created,
                Err(e) => return Err(write_floor::rollback_with(tx, api_err(e)).await),
            };

        // Idempotent replay (issue #581): the `(owner, idempotency_key)` slot was already claimed, so
        // the resource already exists and every post-create step below (goal edge, region clocks,
        // standing memo, embed enqueue) already ran on the original create. Return it as-is — re-running
        // any of that on a replay is at best wasted work and at worst a double-assert.
        if replayed {
            if let Some(source) = ingestion {
                if let Err(refusal) = self
                    .record_ingestion_source_in_tx(&mut tx, new_id, source)
                    .await
                {
                    return Err(write_floor::rollback_with(tx, refusal).await);
                }
            }
            tx.commit().await.map_err(tx_err)?;
            return Ok(new_id);
        }

        // Project the first-class goal link to a live `advances`→goal edge (issue 019f3d55). The
        // new resource is the source and the edge homes on its anchor. The shared helper authorizes
        // all three F-1 clauses itself — which is what gives this path a check on the GOAL: a caller
        // may only link to a goal they can read, and `--goal` takes a bare id that nothing else here
        // would have gated. Clause 1, the write floor on the source, runs on this transaction too,
        // where the new resource is visible.
        if let Some(goal) = cmd.goal {
            let floored = write_floor::modify_floor_in_tx(&mut tx, self.profile_id, new_id).await;
            let asserted = match floored {
                Ok(()) => {
                    self.assert_edge_from_source_home_in_tx(
                        &mut tx,
                        SourceHomedEdge {
                            src: new_id.uuid(),
                            tgt: goal.into(),
                            tgt_table: RelationshipTarget::Resource,
                            tgt_lock: TargetLock::Take,
                            edge_kind: graph::EdgeKind::LeadsTo,
                            polarity: graph::Polarity::Forward,
                            label: GOAL_EDGE_LABEL,
                            weight: 1.0,
                            emitter,
                        },
                        act_ctx,
                    )
                    .await
                }
                Err(refusal) => Err(refusal),
            };
            if let Err(refusal) = asserted {
                return Err(write_floor::rollback_with(tx, refusal).await);
            }
        }
        // A segmented create's ingestion record, on the same transaction for the same reason.
        if let Some(source) = ingestion {
            if let Err(refusal) = self
                .record_ingestion_source_in_tx(&mut tx, new_id, source)
                .await
            {
                return Err(write_floor::rollback_with(tx, refusal).await);
            }
        }
        tx.commit().await.map_err(tx_err)?;

        if defer {
            // Enqueue the off-request embed backfill. A failed enqueue must NOT fail the create — the
            // resource is fully formed and FTS-searchable; it just stays vector-unsearchable until a
            // re-drive (a failed-job sweep / reindex) recovers it. Log and proceed.
            if let Err(e) = crate::services::workflow_job_service::enqueue_resource(
                &self.pool,
                new_id.uuid(),
                Persona::Embed.as_str(),
                DispatchType::Embed.as_str(),
            )
            .await
            {
                tracing::warn!(
                    resource_id = %new_id.uuid(),
                    error = %e,
                    "failed to enqueue embed backfill; resource is FTS-only until re-driven"
                );
            }
        }

        // T6 — tick the two region clocks (spec §3.5). The resource has committed; region geometry is
        // a projection over it, so a clock failure is logged, never escalated (see `region_clocks`).
        self.queue_region_clocks(cmd.home, emitter).await;

        // Set 3 — refresh the new finding's evidential-standing memo. Same self-healing posture as the
        // region clocks above: the resource has committed, the memo is a write-cost optimization over
        // it, and a failure is logged not escalated.
        self.tick_resource_standing(ResourceId::from(new_id.uuid()))
            .await;

        Ok(new_id)
    }
}

impl DbBackend {
    pub async fn create_resource(
        &self,
        cmd: CreateResource,
    ) -> Result<CommandOutput<ResourceView>, TemperError> {
        // An ordinary create is ATOMIC — the whole body lands in one act, so there is no interruption
        // window and nothing to finalize. It is born `ingest_state = 'complete'`.
        self.create_resource_inner(cmd).await
    }

    /// Read one resource as the one shape every surface answers in.
    ///
    /// The open tier rides along (the `open-meta` section); `managed_meta` is not a section
    /// and is always present. The body is not part of this shape —
    /// `GET /api/resources/{id}/content` remains its door.
    pub async fn show_resource(
        &self,
        cmd: ShowResource,
    ) -> Result<CommandOutput<ResourceView>, TemperError> {
        // The inbound id IS the substrate resource id — synthesis preserves resource ids verbatim, so
        // there is no origin_uri remap (the prior bimap collapsed empty-origin_uri resources onto one id).
        let new_id = uuid::Uuid::from(cmd.resource);
        // `show_view_select` gates visibility inside `readback::hit_identities` (WS2) and renders a
        // miss as the same `NotFound` (404, the leak-safe deny — never 403, no existence-leak oracle)
        // `map_readback_err` produces, so this door and `native_resource_row`'s cannot disagree about
        // how a miss reads.
        //
        // `open-meta` is the one section asked for: the managed tier is not a section (it is always
        // present on a view), and the body has its own door in
        // `GET /api/resources/{id}/content`.
        let sections: SectionSet = [ResourceSection::OpenMeta].into_iter().collect();
        let view = crate::backend::substrate_read::show_view_select(
            &self.pool,
            self.profile_id,
            ResourceId::from(new_id),
            &sections,
        )
        .await
        .map_err(TemperError::from)?;
        Ok(CommandOutput::new(view))
    }

    #[act_span]
    pub async fn update_resource(
        &self,
        cmd: UpdateResource,
    ) -> Result<CommandOutput<ResourceView>, TemperError> {
        // The inbound id IS the substrate resource id (native-id addressing — synthesis carries
        // resource ids verbatim, so no origin_uri remap).
        let new_id = uuid::Uuid::from(cmd.resource);
        // A conversion takes any doc-type name, as create does, but never an empty one.
        if let Some(type_to) = cmd.move_to.as_ref().and_then(|m| m.type_to.as_deref()) {
            require_doc_type(type_to)?;
        }
        // Auth before any write (WS2): the caller must be able to modify this resource. This is
        // the write floor's pool-side fast-fail (`modify_floor_fast_fail`), kept because the door
        // reads the resource before its transaction opens — `native_resource_identity` and
        // `readback::ensure_visible` below are visibility-gated and would answer an erased id
        // `NotFound` before the in-transaction floor could classify it. Same classifier, so the same answer
        // (410 to a husk holder, else 403); the floor that binds the write runs again at the head
        // of the transaction below.
        self.modify_floor_fast_fail(ResourceId::from(new_id))
            .await?;
        // A precondition's own shape is refused next, before anything is read: every rule in
        // `refuse_malformed` is a function of the request alone.
        //
        // The body condition is `expect.body` and the `If-Match` header together, parsed here: a
        // `*`, an unparseable header, or a header that disagrees with `expect.body` is a `400`
        // that reads no state. Whether it holds is judged only under the lock, after the read
        // gate, so a caller who cannot read the resource never learns it from a `412`.
        let meta_expect = cmd
            .expect
            .as_ref()
            .map(|e| e.meta())
            .filter(|m| !m.is_empty());
        if let Some(expect) = cmd.expect.as_ref() {
            if expect.is_empty() || meta_expect.is_some() {
                precondition::refuse_malformed(&expect.meta(), cmd.open_meta_add.as_ref())?;
            }
        }
        let body_condition = temper_core::types::precondition::body_condition(
            cmd.expect.as_ref().and_then(|e| e.body.as_deref()),
            cmd.if_match.as_deref(),
        )
        .map_err(TemperError::BadRequest)?;
        let conditional = cmd.expect.is_some() || body_condition.is_some();
        let appends = cmd.body.as_ref().is_some_and(|b| b.append.is_some());
        let append_key = AppendKey::of(&cmd)?;
        // F-2, re-home arm. The gate above authorizes the resource being MOVED; it says nothing about
        // where it is moved TO. A context-move destination arrives resolved through the surfaces'
        // READ-gated `resolve_context_ref`, so without this a caller who may modify R and may merely
        // *read* context C could re-home R into C. Gated here, beside the modify check, so both
        // authorizations precede every mutation rather than sitting next to the write that consumes
        // the destination (`rehome_to`, below).
        if let Some(ctx_to) = cmd.move_to.as_ref().and_then(|m| m.context_to) {
            self.check_context_authorable(uuid::Uuid::from(ctx_to))
                .await?;
        }
        // Correlation-integrity gate for any claimed invocation — additive to the modify authz above,
        // before any mutation. No-op when the act carries no invocation.
        self.check_act_invocation(cmd.act.invocation).await?;
        let owner = writes::resolve_profile(&self.pool, *self.profile_id)
            .await
            .map_err(api_err)?;
        let emitter = writes::resolve_emitter(&self.pool, owner, cmd.origin.marker())
            .await
            .map_err(api_err)?;

        let mut body = cmd.body.as_ref().map(|b| b.content.clone());
        // Honor caller-supplied precomputed chunks on the revise too (client did extract→chunk→embed):
        // carry the vectors verbatim instead of re-embedding server-side. Absent ⇒ server chunks +
        // embeds `body` (fallback). Reverses PR#71's discard contract.
        let incoming_chunks: Option<Vec<temper_substrate::content::IncomingChunk>> =
            match cmd.body.as_ref().and_then(|b| b.chunks_packed.as_deref()) {
                Some(packed) => Some(unpack_incoming_chunks(packed)?),
                None => None,
            };
        // Identity is first-class on the cmd: `cmd.title` updates the kb_resources.title
        // column on any PATCH, independent of whether managed_meta is present (a §7-Die key,
        // never a property).
        let title: Option<String> = cmd.title.clone();
        // The open-tier shape gate (the same as create's): reject a recognized open_meta key
        // carrying the wrong shape before it lands as a property row. Auth ran above; this is the
        // validate-before-write step. Covers both the managed+open and open-only branches below.
        // Runs on the SET half only: a null-valued key is a delete verb, not a value, so
        // `{"tags": null}` must not fail the recognized-key shape check that `tags` be an array.
        let (open_sets, open_unsets) = split_open_meta_nulls(cmd.open_meta.as_ref());
        validate_open_meta_shape(open_sets.as_ref())?;
        refuse_cross_tier_unsets(&open_unsets)?;
        let mut properties: Vec<(String, serde_json::Value)> = Vec::new();
        // Validate whenever the caller touches managed_meta OR identity: a title change must
        // still satisfy the schema (e.g. non-empty `temper-title`), so a title-only PATCH runs
        // the pipeline with an empty managed value.
        if cmd.managed_meta.is_some() || cmd.title.is_some() {
            let incoming = match &cmd.managed_meta {
                Some(mm) => {
                    serde_json::to_value(mm).map_err(|e| TemperError::Api(e.to_string()))?
                }
                None => serde_json::json!({}),
            };

            // Update-time validation (mirror create's strip→defaults→validate pipeline). Update
            // carries no doc_type/context, so take the EFFECTIVE values from the current row
            // (already visibility-gated via the modify floor above).
            let current =
                native_resource_identity(&self.pool, self.profile_id, ResourceId::from(new_id))
                    .await?;
            // A type change arrives as `temper-type` in managed_meta (the PUT /meta path) or
            // `move_to.type_to` (the file-move path); else the doc type is unchanged.
            let effective_doc_type = incoming
                .get("temper-type")
                .and_then(|v| v.as_str())
                .or_else(|| cmd.move_to.as_ref().and_then(|m| m.type_to.as_deref()))
                .unwrap_or(current.doc_type_name.as_str())
                .to_owned();
            // The `temper-context` VALIDATION token — a slug or a raw home UUID, never a display
            // name. `context_name` is the obvious field to reach for here and is the bug: a
            // context legally named `working agreements` fails the schema's slug pattern, so every
            // managed-tier write to every resource in it 400s. Create never saw it because its
            // token is a UUID, which matches the pattern by accident.
            let effective_context = cmd
                .move_to
                .as_ref()
                .and_then(|m| m.context_to.map(|id| id.to_string()))
                .or_else(|| current.context_slug.clone())
                // A cogmap-homed resource has NO context slug (nor name), so both are `None` and
                // the token would fall through to `""` — which fails the pattern just as a spaced
                // name does. Create never hit this either: its token is `home.id`, the cogmap
                // UUID. Falling back to the same id is what makes the two paths symmetric.
                .or_else(|| current.cogmap_id.map(|id| id.to_string()))
                .unwrap_or_default();
            // Effective identity seeds the validation document: `cmd.title` else the current
            // title; `cmd.slug` else the canonical slug derived from the effective title (so the
            // `temper-slug`-required schemas don't FALSE-reject a valid update).
            let effective_title = cmd.title.clone().unwrap_or_else(|| current.title.clone());
            let effective_slug = cmd
                .slug
                .clone()
                .unwrap_or_else(|| temper_workflow::operations::sluggify(&effective_title));

            // Validate via the SHARED pipeline (see `validate_managed_meta_pipeline`) — the same
            // strip → defaults → validate as create; PROPAGATE the typed BadRequest (an
            // out-of-enum value or an unknown doc_type → 400, the create contract). Identity is
            // injected into the validation document from the effective title/slug, so a partial
            // update never false-rejects. The assembled set is validation-only; update persists
            // the raw caller keys (partial PATCH), so the return is discarded.
            validate_managed_meta_pipeline(ManagedValidationParams {
                raw_managed: incoming.clone(),
                doc_type: &effective_doc_type,
                title: &effective_title,
                validator_slug: &effective_slug,
                context_token: &effective_context,
                id: new_id,
                created: current.created,
                // What this resource already holds, so a full-tier restate of a stray field is
                // not refused with no door able to remove it. Withheld when the act CHANGES the
                // doc type: the old kind's stored state is not the new kind's to carry, and a
                // caller assembling a retype payload can simply drop the field.
                stored_managed: (effective_doc_type == current.doc_type_name)
                    .then(|| serde_json::to_value(&current.managed_meta))
                    .transpose()
                    .map_err(|e| TemperError::Api(e.to_string()))?,
            })?;

            // Write only the caller-supplied keys (PATCH is a partial merge; `PropertySet`
            // asserts per key, so unsupplied keys are untouched — DON'T write the defaulted
            // validation set). `properties_from_meta` filters to §7-Property keys, so the
            // §7-Die identity keys + the §7-ReconcileToDocType `temper-type` never become rows.
            properties = properties_from_meta(&incoming, open_sets.as_ref());
        } else if open_sets.is_some() {
            properties = properties_from_meta(&serde_json::Value::Null, open_sets.as_ref());
        }

        // Additive open-tier keys. They are put on top of what is stored under R's writer lock, below.
        // Everything the request alone decides is done here, before any lock: a caller who cannot
        // read R gets GET's 404, a malformed add gets its 400, and repeats are dropped.
        let mut added = Vec::new();
        if let Some(add) = cmd.open_meta_add.as_ref() {
            readback::ensure_visible(&self.pool, self.profile_id, ResourceId::from(new_id))
                .await
                .map_err(map_readback_err)?;
            added = open_meta_add_properties(add, cmd.open_meta.as_ref())?;
        }
        // Where the union goes among the properties: ahead of a type move's `doc_type`.
        let add_at = properties.len();

        // A type-move sets the authoritative `doc_type` property; a context-move re-homes.
        let mut rehome_to = None;
        if let Some(mv) = &cmd.move_to {
            if let Some(type_to) = &mv.type_to {
                properties.push(("doc_type".to_owned(), serde_json::json!(type_to)));
            }
            if let Some(ctx_to) = mv.context_to {
                // The ContextId was resolved and visibility-gated at the handler boundary
                // (parse_context_ref + resolve_context_ref) and WRITE-gated at the top of this
                // command (`check_context_authorable`, F-2). Use it directly; no third lookup.
                rehome_to = Some(ctx_to);
            }
        }

        // A conditional write must write something, judged on the assembled write; then the
        // caller's read standing, on the pool, before any lock is taken. A non-reader (one who may
        // modify a resource it cannot read) gets GET's 404 here and takes no lock, so no
        // expectation is ever judged for it. The managed `current` above was read before the
        // transaction; it is not what the precondition is judged on.
        if conditional {
            precondition::refuse_without_a_write(
                !properties.is_empty()
                    || !added.is_empty()
                    || !open_unsets.is_empty()
                    || body.is_some()
                    || title.is_some()
                    || rehome_to.is_some()
                    || cmd.goal.is_some(),
            )?;
        }
        // An append asks for read standing too, guarded or not: it is composed from the body as it
        // stands, and a caller told 404 after it landed would send it again.
        if conditional || appends {
            readback::ensure_visible(&self.pool, self.profile_id, ResourceId::from(new_id))
                .await
                .map_err(map_readback_err)?;
        }
        // The body an append would leave now, so that it can be prepared before the transaction as
        // any body is. The one it does leave is composed again under the lock, below.
        if let (true, Some(text)) = (appends, body.as_mut()) {
            let mut conn = self.pool.acquire().await.map_err(tx_err)?;
            // A key that landed is usually answered here, before the body is read and embedded for
            // nothing. A key landing while this runs is caught by the same check under the lock.
            if let Some(key) = &append_key {
                if let Some(token) = key
                    .landed(&mut conn, ResourceId::from(new_id), self.profile_id)
                    .await?
                {
                    drop(conn);
                    return self.answer_without_writing(new_id, token).await;
                }
            }
            let now = self
                .body_to_append_to(&mut conn, ResourceId::from(new_id))
                .await?;
            *text = writes::append_to_body(&now, text).0;
        }

        // A retried body save that already landed may be answered `200` without writing, but only
        // when the request is the body and nothing else: a whole-body save (no block addressed,
        // no sources) with no property, unset, title, move or goal. Anything else it carried would
        // be silently dropped by a no-op answer, so such a request is refused `412` instead.
        let retried_save = cmd
            .body
            .as_ref()
            .filter(|b| {
                b.append.is_none()
                    && b.content_block.is_none()
                    && b.sources.is_empty()
                    && !b.content.is_empty()
                    && properties.is_empty()
                    && open_unsets.is_empty()
                    && title.is_none()
                    && rehome_to.is_none()
                    && cmd.goal.is_none()
                    && cmd.open_meta_add.is_none()
            })
            .map(|b| b.content.clone());

        // ActContext → EventContext: every sub-event of the update fan-out is correlated + authored.
        let act_ctx = act_context(&cmd.act);
        // Defer embedding (issue #299) only when this revise re-blocks the body server-side: a
        // non-empty body change with no precomputed chunks, and the deployment drain is enabled. A
        // meta-only update (body None) re-chunks nothing, so there is nothing to defer or enqueue.
        let defer = incoming_chunks.is_none()
            && body.as_deref().is_some_and(|b| !b.is_empty())
            && crate::services::embed_service::async_embed_enabled();
        // Declared before `params`, which borrows it.
        let landing: (String, usize);
        let mut params = writes::UpdateParams {
            resource: ResourceId::from(new_id),
            body: body.as_deref(),
            title: title.as_deref(),
            origin_uri: None,
            // Set below, once an `open_meta_add` is resolved under the lock.
            properties: &[],
            unset_keys: &open_unsets,
            chunks: incoming_chunks,
            sources: body_sources(cmd.body.as_ref()),
            content_block: cmd.body.as_ref().and_then(|b| b.content_block),
            rehome_to,
            emitter,
        };
        // One transaction for the update AND its goal-edge patch, floored at its head (resource
        // erasure spec D13): the floor's `FOR KEY SHARE` holds until commit, so the write either
        // lands before an erasure or is refused after it — never separated from its check.
        // The body is prepared (chunked, embedded inline unless deferred) BEFORE the transaction
        // opens: an inline embed held under the floor's act-queue entry and lock, the goal-patch
        // lock and R's row would make other writers and an erasure act wait that long (found by
        // both second-round reviews).
        let prepared = writes::prepare_update_body(&mut params, defer).map_err(api_err)?;
        let (mut tx, mut goals_held) = self
            .begin_floored_update(ResourceId::from(new_id), cmd.goal.as_ref())
            .await?;
        // GOAL ROWS FIRST: a goal patch locks the goal rows it touches before the update and the
        // goal-edge folds lock edge, block and remote-source rows — the NEW goal's (a set), whose
        // `FOR KEY SHARE` the edge's target clause (`check_endpoint_readable_in_tx`) takes, and
        // the CURRENT goal's (a set or a clear), whose edge `fold_goal_edges` folds — after the
        // goal-patch advisory lock that serializes goal patches on this resource
        // (`lock_goal_rows`). Taken after the edge rows, an erasure of a goal (which holds the
        // goal's `FOR UPDATE` and then folds every edge touching it) deadlocks against this
        // update. Taken first, the update either locks the goal before the act and the act waits
        // for the commit, or waits on the act having written nothing and then reads its outcome:
        // the target clause reads a new goal erased and refuses the whole update;
        // `fold_goal_edges` reads the current goal's edge already folded and skips it. The source's
        // own row comes next: `update_resource_in_tx` takes it `FOR NO KEY UPDATE` at its head,
        // before any child row, so two updates of this resource serialize there.
        if let Some(patch) = &cmd.goal {
            goals_held = match self
                .lock_goal_rows(&mut tx, new_id, patch, goals_held)
                .await
            {
                Ok(held) => held,
                Err(refusal) => return Err(write_floor::rollback_with(tx, refusal).await),
            };
        }
        // A keyed append that already landed is answered before anything is judged: its own write
        // moved the body, so a guard it was first sent with no longer holds.
        if let Some(key) = &append_key {
            let resource = ResourceId::from(new_id);
            let landed = match self.lock_and_ensure_visible(&mut tx, resource).await {
                Ok(()) => match key.hold_caller(&mut tx, self.profile_id).await {
                    Ok(()) => key.landed(&mut tx, resource, self.profile_id).await,
                    Err(refusal) => Err(refusal),
                },
                Err(refusal) => Err(refusal),
            };
            match landed {
                Ok(None) => {}
                // The token is the first answer's, not the current body's: text added since is text
                // this caller has not been told of, and a save guarded by this token must not
                // replace it.
                Ok(Some(token)) => {
                    write_floor::rollback_with(tx, ()).await;
                    return self.answer_without_writing(new_id, token).await;
                }
                Err(refusal) => return Err(write_floor::rollback_with(tx, refusal).await),
            }
        }
        // The precondition, under R's writer lock (see `judge_precondition`). The body is already
        // prepared above, so a save refused here has still paid for its chunking and any inline
        // embed: the guard can be judged only under the lock, and the embed must not be.
        if conditional {
            let judged = self
                .judge_precondition(
                    &mut tx,
                    ResourceId::from(new_id),
                    meta_expect.as_ref(),
                    body_condition.as_ref(),
                    retried_save.as_deref(),
                )
                .await;
            match judged {
                Ok(None) => {}
                // A retried save that already landed.
                Ok(Some(token)) => {
                    write_floor::rollback_with(tx, ()).await;
                    return self.answer_without_writing(new_id, token).await;
                }
                Err(refusal) => return Err(write_floor::rollback_with(tx, refusal).await),
            }
        }
        // An append lands on the body as it stands under the lock, not on the one read above. If
        // another write came between, a chunk that differs lands without a vector, because nothing
        // is embedded while the lock is held; it is embedded after the commit, below.
        let mut body_moved = false;
        let mut sources_from = 0;
        if let (true, Some(added)) = (appends, cmd.body.as_ref()) {
            let composed = self
                .compose_append(&mut tx, ResourceId::from(new_id), &added.content)
                .await;
            landing = match composed {
                Ok(composed) => composed,
                Err(refusal) => return Err(write_floor::rollback_with(tx, refusal).await),
            };
            body_moved = params.body != Some(landing.0.as_str());
            params.body = Some(&landing.0);
            sources_from = landing.1;
        }
        let wrote_body = params.body.is_some();
        if !added.is_empty() {
            let resource = ResourceId::from(new_id);
            match self
                .open_meta_union(&mut tx, resource, added, cmd.open_meta.as_ref())
                .await
            {
                Ok(added) => drop(properties.splice(add_at..add_at, added)),
                Err(refusal) => return Err(write_floor::rollback_with(tx, refusal).await),
            }
        }
        params.properties = &properties;
        // The home a move left, as the write reports it: read under the resource's row lock before
        // the move fires, so a concurrent move cannot make it name the wrong home. Its regions
        // still count the resource as a member, so it is settled after the commit as a deletion's
        // home is (below). None when the update moved nothing, or moved the resource to the home
        // it was already in.
        let left_home = writes::update_resource_in_tx_prepared(
            &mut tx,
            params,
            prepared,
            sources_from,
            act_ctx.clone(),
        )
        .await
        .map_err(write_err)?
        .left_home;

        // Project the goal-edge patch (issue 019f3d55). `Set` folds any existing `advances`→goal
        // edge and asserts the new one (replace-in-place); `Clear` folds without re-asserting;
        // `None` leaves the goal edge untouched. The floor above is this update's own auth; the
        // edge adds its own clauses 2 and 3 (F-1), including the read check on the goal being
        // linked to. All of it runs on the update's transaction, so a refused goal rolls the whole
        // update back — no title or body lands without the goal it was sent with.
        //
        // Clause 1 (`can_modify_resource` on the source) is NOT re-run: the source IS the resource
        // floored above, in this transaction, under a lock held to commit. Nothing this update
        // writes can take that admission away: it never soft-deletes, and a re-home moves the
        // resource only into a context `check_context_authorable` admitted, which is
        // `can_modify_resource`'s own container-write arm on the new home.
        let goal_patched = match cmd.goal {
            Some(GoalPatch::Set(goal)) => {
                let folded = Self::fold_goal_edges(&mut tx, new_id, emitter, &act_ctx).await;
                match folded {
                    Ok(()) => self
                        .assert_edge_from_source_home_in_tx(
                            &mut tx,
                            SourceHomedEdge {
                                src: new_id,
                                tgt: goal.into(),
                                tgt_table: RelationshipTarget::Resource,
                                tgt_lock: if goals_held.contains(&goal) {
                                    TargetLock::Held
                                } else {
                                    TargetLock::Take
                                },
                                edge_kind: graph::EdgeKind::LeadsTo,
                                polarity: graph::Polarity::Forward,
                                label: GOAL_EDGE_LABEL,
                                weight: 1.0,
                                emitter,
                            },
                            act_ctx,
                        )
                        .await
                        .map(|_| ()),
                    Err(e) => Err(e),
                }
            }
            Some(GoalPatch::Clear) => {
                Self::fold_goal_edges(&mut tx, new_id, emitter, &act_ctx).await
            }
            None => Ok(()),
        };
        // A refused goal (the edge's clauses 2 and 3) rolls the whole update back, explicitly.
        if let Err(refusal) = goal_patched {
            return Err(write_floor::rollback_with(tx, refusal).await);
        }
        // The answer's body token, for a request that wrote the body: the whole readable body
        // this transaction leaves, read through the one assembler on the transaction itself, so
        // it describes exactly this write's bytes (a per-block write included) and never a later
        // writer's. A pool read here could not see the uncommitted write; a read after the commit
        // could see the next one. A meta-only update pays nothing and answers no token.
        let body_token = if wrote_body {
            match readback::body_on(&mut tx, ResourceId::from(new_id)).await {
                Ok(read) => Some(temper_core::body_token(&read.content)),
                Err(e) => return Err(write_floor::rollback_with(tx, map_readback_err(e)).await),
            }
        } else {
            None
        };
        if let (Some(key), Some(token)) = (&append_key, &body_token) {
            if let Err(e) = key
                .record(&mut tx, ResourceId::from(new_id), self.profile_id, token)
                .await
            {
                return Err(write_floor::rollback_with(tx, e).await);
            }
        }
        tx.commit().await.map_err(tx_err)?;

        // With async embedding on, the drain fills what an append could not prepare (`defer` is then
        // already set). With it off nothing may be draining, so it is done here, and queued only if
        // that fails.
        let embed_later = defer || (body_moved && !self.embed_now(new_id).await);
        if embed_later {
            // Enqueue the off-request backfill for the revised chunks. Resource-id single-flight means a
            // re-enqueue over an in-flight embed dedups; the reaper covers a lost one. A failed enqueue
            // never fails the revise (the body is FTS-searchable now).
            if let Err(e) = crate::services::workflow_job_service::enqueue_resource(
                &self.pool,
                new_id,
                Persona::Embed.as_str(),
                DispatchType::Embed.as_str(),
            )
            .await
            {
                tracing::warn!(
                    resource_id = %new_id,
                    error = %e,
                    "failed to enqueue embed backfill on update; resource is FTS-only until re-driven"
                );
            }
        }

        // T6 — tick the two region clocks (spec §3.5). This is the write that matters most: a task
        // moving to `done` is an UPDATE, it rewrites a `temper-stage` property row, and that row is an
        // input to goal liveness but NOT to formation — so the telos moves while membership cannot.
        // The cheap clock exists to make that visible immediately instead of waiting for ~5 unrelated
        // writes to trip the formation threshold.
        match region_clocks::home_of(&self.pool, new_id).await {
            Ok(Some(anchor)) => self.queue_region_clocks(anchor, emitter).await,
            // No home row ⇒ no anchor whose regions this write could affect ⇒ no clocks to tick.
            Ok(None) => {}
            Err(e) => tracing::warn!(
                resource_id = %new_id,
                error = %e,
                "could not resolve home anchor; region clocks not ticked"
            ),
        }
        // A move settles the home it left, as a deletion settles its home: the resource left that
        // home's regions, and the tick's departure gate (`resource_deleted_since`, which counts a
        // move's departure as it counts a deletion) re-derives them at the next drain. The same
        // settle follows either exit, so the old home's readers cannot tell a move from a deletion
        // by what follows the departure (owner ruling 2026-11-06; migration 20261117000040).
        if let Some(left) = left_home {
            self.queue_region_clocks(left, emitter).await;
        }

        // If this update rehomed the resource, enqueue a shape-reconcile job for the destination
        // home. The staleness triple already makes rehomed artifacts read as
        // `DeclaredNotYetChecked`; this enqueue is what moves them to a real verdict. Same
        // self-healing posture as the region clocks above — never fails the write.
        if let Some(dest) = rehome_to {
            self.queue_shape_reconcile(HomeAnchor::Context(dest), emitter)
                .await;
        }

        // Set 3 — refresh the revised finding's evidential-standing memo (same self-healing posture as
        // the region clocks above). Unlike the region tick this needs no home anchor: the memo keys on
        // the finding itself, so it always fires on a resource update.
        self.tick_resource_standing(ResourceId::from(new_id)).await;

        let mut view =
            native_resource_view(&self.pool, self.profile_id, ResourceId::from(new_id)).await?;
        // Only ever the in-transaction token above; the post-commit read never fills it.
        view.body_token = body_token;
        Ok(CommandOutput::new(view))
    }

    #[act_span]
    pub async fn delete_resource(
        &self,
        cmd: DeleteResource,
    ) -> Result<CommandOutput<()>, TemperError> {
        // The inbound id IS the substrate resource id (no origin_uri remap).
        let new_id = uuid::Uuid::from(cmd.resource);
        let resource = ResourceId::from(new_id);
        // Correlation-integrity gate — additive to the modify floor below, before the write. It
        // reads the invocation, never the resource, so running it ahead of the floor discloses
        // nothing about the resource.
        self.check_act_invocation(cmd.act.invocation).await?;
        let act_ctx = act_context(&cmd.act);

        // Admission first, UNLOCKED, on the pool (`write_floor::modify_admission_unlocked` — the
        // floor's admission and classification without its lock): a caller the floor refuses gets
        // its 403/410 here and never queues for, or holds, the `FOR UPDATE` below — which would
        // otherwise let a refused caller stall every writer on the resource for as long as its
        // transaction lived. It binds nothing; the floor inside the transaction decides.
        write_floor::modify_admission_unlocked(&self.pool, self.profile_id, resource).await?;

        // Auth before any write (WS2), inside the delete's own transaction (resource erasure spec
        // D13). ORDER IS LOAD-BEARING: `FOR UPDATE` on the row FIRST, the floor SECOND.
        //
        // `FOR UPDATE` is what serializes a soft delete against every other write on the
        // resource: the floor's `FOR KEY SHARE` does not conflict with the `FOR NO KEY UPDATE` the
        // soft-delete flip takes, so without it a write that had passed its floor could land on a
        // resource soft-deleted a moment later. Taking it before the floor means the floor's
        // `FOR KEY SHARE` is already covered by this transaction's stronger lock. The reverse order
        // deadlocks: two concurrent deletes of one resource would each hold `KEY SHARE` and each
        // wait on the other to upgrade to `FOR UPDATE`.
        //
        // The lock bound and the act queue come before even that lock, for the reason the floor
        // takes them before its own: a delete waiting on an erasure act is cut off at the bound,
        // and one arriving after the act queues behind it instead of holding R's row while the
        // act waits for it (`write_floor::queue_behind_acts`).
        let mut tx = self.pool.begin().await.map_err(tx_err)?;
        if let Err(refusal) = write_floor::bound_lock_waits(&mut tx).await {
            return Err(write_floor::rollback_with(tx, refusal).await);
        }
        if let Err(refusal) = write_floor::queue_behind_acts(&mut tx, resource).await {
            return Err(write_floor::rollback_with(tx, refusal).await);
        }
        sqlx::query!(
            "SELECT id FROM kb_resources WHERE id = $1 FOR UPDATE",
            resource.uuid(),
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(tx_err)?;
        // The floor again, under the lock: the admission above was a snapshot, and a write or an
        // erasure may have committed between it and the lock. This call is the one that binds.
        let floored = write_floor::modify_floor_in_tx(&mut tx, self.profile_id, resource).await;
        if let Err(refusal) = floored {
            return Err(write_floor::rollback_with(tx, refusal).await);
        }
        // Resolved only after the floor admits, on the delete's own transaction.
        let emitter = self.resolve_actor_in_tx(&mut tx, cmd.origin).await?;
        writes::delete_resource_in_tx(&mut tx, resource, emitter, act_ctx)
            .await
            .map_err(tx_err)?;
        tx.commit().await.map_err(tx_err)?;

        // Queue the region settle for the anchor the deleted resource was homed in — the same
        // enqueue posture create and update use, and never failing the write for the same reason.
        // The tick's gate treats a delete as its own pressure (`resource_deleted_since`): the
        // centroid the dead member still sits inside is a stored aggregate, wrong the moment the
        // event lands, so the next drain re-derives it without waiting for the count threshold —
        // which a quiet anchor would otherwise never reach.
        match region_clocks::home_of(&self.pool, new_id).await {
            Ok(Some(anchor)) => self.queue_region_clocks(anchor, emitter).await,
            // No home row ⇒ no anchor whose regions this write could affect ⇒ no clocks to tick.
            Ok(None) => {}
            Err(e) => tracing::warn!(
                resource_id = %new_id,
                error = %e,
                "could not resolve home anchor; region clocks not queued on delete"
            ),
        }

        Ok(CommandOutput::new(()))
    }

    /// Attach provenance sources to an existing resource's block without a body revise (issue #355).
    /// Records `kb_block_provenance` rows only — no re-chunk/re-embed, body_hash unchanged. Gated on
    /// `can_modify_resource` (auth before write), like every other resource mutation. Returns the
    /// updated resource view (the resource's own state is unchanged, but returning it keeps the
    /// surface's response shape uniform with `update_resource`).
    #[act_span]
    pub async fn annotate_resource(
        &self,
        cmd: AnnotateResource,
    ) -> Result<CommandOutput<ResourceView>, TemperError> {
        // The inbound id IS the substrate resource id (no origin_uri remap).
        let new_id = uuid::Uuid::from(cmd.resource);
        // Correlation-integrity gate for any claimed invocation — additive to the modify floor,
        // which runs inside the write's transaction below. It reads the invocation, never the
        // resource, so running it first discloses nothing about the resource.
        self.check_act_invocation(cmd.act.invocation).await?;
        // A source-less annotate has nothing to attribute — reject before resolving anything (the
        // substrate rejects it too, but a 400 here is the honest surface error).
        if cmd.sources.is_empty() {
            return Err(TemperError::BadRequest(
                "annotate requires at least one source (--sources)".to_owned(),
            ));
        }
        // Reuse the shared sources→Incorporation mapping (position → accretion seq) so annotate and
        // the body-revise `--sources` path derive seq identically.
        let sources: Vec<temper_substrate::payloads::Incorporation> = cmd
            .sources
            .iter()
            .enumerate()
            .map(|(i, source)| temper_substrate::payloads::Incorporation {
                source: source.clone(),
                seq: i as i32,
            })
            .collect();
        let act_ctx = act_context(&cmd.act);
        // Auth before any write (WS2): the modify floor, at the head of the write's own
        // transaction (resource erasure spec D13), so the check and the annotate cannot separate.
        let mut tx = self.begin_floored(ResourceId::from(new_id)).await?;
        // Resolved only after the floor admits, on the annotate's own transaction.
        let emitter = self.resolve_actor_in_tx(&mut tx, cmd.origin).await?;
        writes::annotate_block_sources_in_tx(
            &mut tx,
            writes::AnnotateParams {
                resource: ResourceId::from(new_id),
                sources,
                content_block: cmd.content_block,
                emitter,
            },
            act_ctx,
        )
        .await
        .map_err(write_err)?;
        tx.commit().await.map_err(tx_err)?;
        let view =
            native_resource_view(&self.pool, self.profile_id, ResourceId::from(new_id)).await?;
        Ok(CommandOutput::new(view))
    }

    /// Commit one data artifact to a resource. Gated on `can_modify_resource` (auth before
    /// write). The substrate hashes the content, calls `data_artifact_commit()` SQL, and
    /// returns the new `DataArtifactId`; the backend reads the committed artifact back as
    /// an `ArtifactView` for the response, beside the notice an uncompilable shape in force owes.
    #[act_span]
    pub async fn commit_data_artifact(
        &self,
        cmd: CommitDataArtifact,
    ) -> Result<CommandOutput<ArtifactCommitResponse>, TemperError> {
        // U+0000 in the family name or the content, refused by name before anything is read:
        // Postgres cannot store the character, so binding it would fail in the database, as a
        // fault. The check reads the request alone, so refusing ahead of the modify floor
        // discloses nothing about the resource. Every door that commits reaches it here: the MCP
        // tool and the CLI relay the request to the API, which reads it into this command.
        // A family name past its cap is refused the same way, naming the cap: one past the
        // family-name indexes' row limit would otherwise fail in the database too.
        if let Some(refusal) =
            unstorable_nul(&cmd.kind, "content", &cmd.content).or_else(|| overlong_kind(&cmd.kind))
        {
            return Err(TemperError::DataArtifactRefusal(refusal));
        }
        // Correlation-integrity gate for any claimed invocation. It reads the invocation, never the
        // resource, so running it ahead of the modify floor (inside the write's transaction,
        // below) discloses nothing about the resource.
        self.check_act_invocation(cmd.act.invocation).await?;
        // Parse intent string → substrate enum (reuses the same parser the read path uses).
        let intent = crate::backend::substrate_read::parse_intent_str(&cmd.intent)
            .map_err(|e| TemperError::BadRequest(e.to_string()))?;
        // Convert wire KindOwnerInput → substrate KindOwner, if provided.
        let kind_owner = cmd.kind_owner.map(|ko| match ko {
            KindOwnerInput::Profile(id) => temper_substrate::payloads::KindOwner::Profile(id),
            KindOwnerInput::Team(id) => temper_substrate::payloads::KindOwner::Team(id),
        });
        let act_ctx = act_context(&cmd.act);
        // Auth before any write (WS2): the modify floor, at the head of the write's own
        // transaction (resource erasure spec D13), so the check and the commit cannot separate.
        let mut tx = self.begin_floored(cmd.resource).await?;
        // Resolved only after the floor admits, on the commit's own transaction.
        let emitter = self.resolve_actor_in_tx(&mut tx, cmd.origin).await?;
        let committed = writes::commit_data_artifact_in_tx(
            &mut tx,
            writes::CommitDataArtifactParams {
                resource: cmd.resource,
                kind: &cmd.kind,
                kind_owner,
                intent,
                precedence: cmd.precedence,
                content: &cmd.content,
                supersedes: &cmd.supersedes,
                emitter,
            },
            act_ctx,
        )
        .await;
        let committed = match committed {
            Ok(committed) => committed,
            Err(e) => return Err(write_floor::rollback_with(tx, write_err(e)).await),
        };
        let artifact_id = committed.id;
        tx.commit().await.map_err(tx_err)?;
        // An uncompilable shape in force records the artifact unchecked and owes the committer a
        // notice. It names what the compile refused **only to a committer who can already read that
        // shape**, and gives anyone else the fixed sentence (shape ruling R4), so the notice is
        // never a window onto a shape its reader could not open. The question is asked after the
        // commit, on its own connection: asked inside the transaction, a fault on it would abort
        // the transaction and the commit would silently roll back. A fault leaves the fixed
        // sentence, never a server error over an artifact that landed.
        let uncompilable_shape_notice = match &committed.uncompilable_shape {
            None => None,
            Some(shape) => Some(self.uncompilable_shape_notice(shape).await),
        };
        // Read back the committed artifact as an ArtifactView for the response.
        let view =
            crate::backend::substrate_read::get_artifact(&self.pool, self.profile_id, artifact_id)
                .await
                .map_err(api_err)?
                .ok_or_else(|| {
                    TemperError::Api(
                "artifact committed but not found on readback — possible race or auth mismatch"
                    .to_string(),
            )
                })?;
        Ok(CommandOutput::new(ArtifactCommitResponse {
            artifact_id: view.artifact_id,
            artifact: view,
            uncompilable_shape_notice,
        }))
    }

    #[act_span]
    pub async fn assert_relationship(
        &self,
        cmd: AssertRelationship,
    ) -> Result<CommandOutput<temper_core::types::ids::EdgeId>, TemperError> {
        // Source and target ids ARE the substrate resource ids (synthesis carries resource ids verbatim)
        // — used directly, no origin_uri remap (the prior bimap collapsed empty-origin_uri resources
        // onto one arbitrary id).
        let src_next = uuid::Uuid::from(cmd.source);
        // Auth before any write (WS2) is the three edge-creation clauses (source modify + container
        // write + target read, F-1), below: clause 1 is the write floor this door runs at the head
        // of its transaction (the same call `assert_edge_from_source_home_in_tx` makes), clauses 2 and 3
        // live in `assert_edge_from_source_home_in_tx`, shared with the goal-edge projections. They
        // are not restated here.
        //
        // Correlation-integrity gate — additive to that authz, never a substitute. It runs first
        // because it validates the act envelope rather than the subject, and it writes nothing.
        self.check_act_invocation(cmd.act.invocation).await?;

        let tgt_next = uuid::Uuid::from(cmd.target);
        let act_ctx = act_context(&cmd.act);

        // Clause 1 — the write floor on the SOURCE — at the head of the edge write's own
        // transaction (resource erasure spec D13), exactly as `assert_edge_from_source_home_in_tx` runs
        // it. This door opens the transaction itself rather than calling that pool form because
        // the edge carries the caller's emitter, and the emitter is resolved only after the floor
        // admits: a principal the floor refuses (a read-only machine client has no emitter to
        // resolve) must get the floor's 403/410, not a 500.
        //
        // Ahead of it, the target's lock when a person erasure takes that one first.
        let mut tx = self.pool.begin().await.map_err(tx_err)?;
        let source = ResourceId::from(src_next);
        let ordered = match cmd.target_table {
            RelationshipTarget::Resource => {
                write_floor::lock_target_if_an_act_takes_it_first(
                    &mut tx,
                    self.profile_id,
                    source,
                    ResourceId::from(tgt_next),
                )
                .await
            }
            RelationshipTarget::Blob => Ok(TargetLock::Take),
        };
        let floored = match ordered {
            Ok(lock) => write_floor::modify_floor_in_tx(&mut tx, self.profile_id, source)
                .await
                .map(|()| lock),
            Err(refusal) => Err(refusal),
        };
        let tgt_lock = match floored {
            Ok(lock) => lock,
            Err(refusal) => return Err(write_floor::rollback_with(tx, refusal).await),
        };
        let emitter = self.resolve_actor_in_tx(&mut tx, cmd.origin).await?;
        // Home-detect + kernel-vs-context branch is shared with the create/update goal-edge
        // projection via `assert_edge_from_source_home_in_tx`, which owns clauses 2 and 3 (F-1):
        // container-write on the source's home, then the TARGET's read floor — an erased or
        // soft-deleted target stays that clause's 404, never the source floor's 410.
        let edge = match self
            .assert_edge_from_source_home_in_tx(
                &mut tx,
                SourceHomedEdge {
                    src: src_next,
                    tgt: tgt_next,
                    tgt_table: cmd.target_table,
                    tgt_lock,
                    edge_kind: cmd.edge_kind,
                    polarity: cmd.polarity,
                    label: &cmd.label,
                    weight: cmd.weight,
                    emitter,
                },
                act_ctx,
            )
            .await
        {
            Ok(edge) => edge,
            Err(refusal) => return Err(write_floor::rollback_with(tx, refusal).await),
        };
        tx.commit().await.map_err(tx_err)?;
        Ok(CommandOutput::new(edge))
    }

    #[act_span]
    pub async fn retype_relationship(
        &self,
        cmd: RetypeRelationship,
    ) -> Result<CommandOutput<temper_core::types::ids::EdgeId>, TemperError> {
        // The edge handle on the substrate backend IS the substrate edge id (returned by assert).
        let handle = uuid::Uuid::from(cmd.edge_handle);
        // Auth before any write (WS2): the edge's source resource AND container-write on the edge's
        // home — the same clauses that governed asserting it (F-1). See `check_edge_mutable`. It
        // runs at the head of the write's own transaction, so the source's write floor holds its
        // row lock until the retype commits (resource erasure spec D13).
        let mut tx = self.begin_edge_mutation(handle, cmd.act.invocation).await?;
        // Resolved only after the gates admit, on the write's own transaction: a principal they
        // refuse (a read-only machine client has no emitter to resolve) must get their answer,
        // not a 500.
        let emitter = self.resolve_actor_in_tx(&mut tx, cmd.origin).await?;
        let act_ctx = act_context(&cmd.act);
        writes::retype_relationship_in_tx(
            &mut tx,
            EdgeId::from(handle),
            map_edge_kind(cmd.edge_kind),
            map_polarity(cmd.polarity),
            emitter,
            act_ctx,
        )
        .await
        .map_err(tx_err)?;
        tx.commit().await.map_err(tx_err)?;
        Ok(CommandOutput::new(cmd.edge_handle))
    }

    #[act_span]
    pub async fn reweight_relationship(
        &self,
        cmd: ReweightRelationship,
    ) -> Result<CommandOutput<temper_core::types::ids::EdgeId>, TemperError> {
        let handle = uuid::Uuid::from(cmd.edge_handle);
        // Auth before any write (WS2): the edge's source resource AND container-write on the edge's
        // home — the same clauses that governed asserting it (F-1). See `check_edge_mutable`. It
        // runs at the head of the write's own transaction (resource erasure spec D13).
        let mut tx = self.begin_edge_mutation(handle, cmd.act.invocation).await?;
        // Resolved only after the gates admit, on the write's own transaction: a principal they
        // refuse (a read-only machine client has no emitter to resolve) must get their answer,
        // not a 500.
        let emitter = self.resolve_actor_in_tx(&mut tx, cmd.origin).await?;
        let act_ctx = act_context(&cmd.act);
        writes::reweight_relationship_in_tx(
            &mut tx,
            EdgeId::from(handle),
            cmd.weight,
            emitter,
            act_ctx,
        )
        .await
        .map_err(tx_err)?;
        tx.commit().await.map_err(tx_err)?;
        Ok(CommandOutput::new(cmd.edge_handle))
    }

    #[act_span]
    pub async fn fold_relationship(
        &self,
        cmd: FoldRelationship,
    ) -> Result<CommandOutput<temper_core::types::ids::EdgeId>, TemperError> {
        let handle = uuid::Uuid::from(cmd.edge_handle);
        // Auth before any write (WS2): the edge's source resource AND container-write on the edge's
        // home — the same clauses that governed asserting it (F-1). See `check_edge_mutable`. It
        // runs at the head of the write's own transaction (resource erasure spec D13).
        let mut tx = self.begin_edge_mutation(handle, cmd.act.invocation).await?;
        // Resolved only after the gates admit, on the write's own transaction: a principal they
        // refuse (a read-only machine client has no emitter to resolve) must get their answer,
        // not a 500.
        let emitter = self.resolve_actor_in_tx(&mut tx, cmd.origin).await?;
        let act_ctx = act_context(&cmd.act);
        writes::fold_relationship_in_tx(
            &mut tx,
            EdgeId::from(handle),
            cmd.reason.as_deref(),
            emitter,
            act_ctx,
        )
        .await
        .map_err(tx_err)?;
        tx.commit().await.map_err(tx_err)?;
        Ok(CommandOutput::new(cmd.edge_handle))
    }

    /// Record an auditor's signed verdict on one `(block, source)` citation (Set 5, spec §4.1-4.3).
    ///
    /// **Authorization lives HERE, not on a surface and not in a service.** This backend is the
    /// single chokepoint every surface (HTTP, MCP, CLI) funnels through, so a gate placed here
    /// cannot be forgotten by a new caller — the failure mode a surface-only gate has (`db_backend`'s
    /// own F1 create-into-cogmap note in `create_resource_unread` says the same thing about the
    /// same hazard).
    /// There is exactly ONE `authorize::<AuditAuthority>` for this command in the codebase; a second
    /// one on the HTTP service would be a double gate free to drift from this one.
    ///
    /// The four steps below are ordered, and the order is not stylistic:
    ///
    /// 1. **Authorize** — before any mutation (auth before writes), over the finding *derived from
    ///    the block*. Moving it after the write is a write-then-check; moving it after step 2 would
    ///    let an unauthorized caller probe invocation existence through the 404/409 split.
    /// 2. **Correlation integrity** — ADDITIVE to step 1, never a substitute for it. Step 1 asks
    ///    *may I audit this finding?*; this asks *is the envelope I am claiming open, and mine?*
    ///    (`Self::check_act_invocation`). Confusing the two is what the `AssertRelationship` doc's
    ///    *"correlation never authorizes the write"* exists to prevent. Dropping it would let the
    ///    auditor stamp acts onto a closed or unreadable run.
    /// 3. **Write** — append-only; the projector never supersedes an earlier verdict.
    /// 4. **Tick** — the standing memo, AFTER the write, so it recomputes over the landed audit.
    ///    Ticking earlier would refresh the pre-audit state and leave the memo stale.
    #[act_span]
    pub async fn record_citation_audit(
        &self,
        cmd: RecordCitationAudit,
    ) -> Result<CommandOutput<uuid::Uuid>, TemperError> {
        // A caller-fault guard, NOT a gate: `kb_citation_audits.value` carries the same bound as a
        // CHECK (`20260724000110_citation_audits.sql:28`), which would otherwise reach the caller as
        // a 500 for what is plainly a bad request. It runs first because it names nothing about the
        // subject — it leaks nothing an unauthorized caller could not compute unaided — so the
        // four-step order above is untouched. `contains` also rejects NaN, which no JSON surface can
        // deliver but the type permits.
        if !(-1.0..=1.0).contains(&cmd.value) {
            return Err(TemperError::BadRequest(format!(
                "citation audit value {} is outside [-1.0, 1.0]",
                cmd.value
            )));
        }
        // The second caller-fault guard, and it is REQUIRED here rather than optional: only
        // resource-kind citations are auditable (spec §6.2), and the authorization subject is the
        // citation — which needs the source's uuid, a thing `ProvenanceSource::Remote` does not
        // have. So the discrimination happens once, at the command boundary, before a subject can
        // exist. It also renders the §6.2 rejection as the caller fault it is: the SQL `RAISE` that
        // used to be the only guard reached the caller as a 500, unlike the range check beside it.
        // The `RAISE` stays as the backstop for any non-Rust writer.
        let source_id = match &cmd.source {
            temper_core::types::provenance::ProvenanceSource::Resource(id) => *id,
            _ => {
                return Err(TemperError::BadRequest(
                    "only resource-kind citations are auditable".to_string(),
                ))
            }
        };
        // 1. AUTHORIZE. The subject is the CITATION — the block, the source, and the finding the
        //    block resolves to server-side. The command deliberately carries no finding id, so a
        //    caller cannot authorize over one finding while writing onto a block of another
        //    (`authz/audit_gate.rs`, `CitationSubject`). `AuditAuthority` admits a principal that
        //    can READ the finding and the cited source and did NOT contribute this citation — the
        //    deliberate widening of spec §7, narrowed back by the self-audit arm; the machine
        //    conjunct was removed by product decision so a human may audit (`audit_gate.rs`'s
        //    module doc carries the decision). Every denial arm renders `NotFound`, which
        //    `From<ApiError>` carries through as `TemperError::NotFound` (`crate::error`'s
        //    `impl From<ApiError> for TemperError`) — no existence oracle beside the leak-safe
        //    evidence read.
        let subject = citation_subject(&self.pool, cmd.block, source_id).await?;
        // The gate dispatches the caller principal arm-for-arm (`self.principal()`): the
        // classified arm the surface minted. Same gate, one spelling, the caller's own arm.
        let proof = authorize::<AuditAuthority>(&self.pool, self.principal(), subject).await?;
        // 2. Correlation integrity — additive to the authorization above, before any mutation.
        self.check_act_invocation(cmd.act.invocation).await?;

        // 2b. The citation must actually exist. `(block, source)` being a live citation is a
        //    CALLER FAULT when it is not — a transposed source id — so it renders 400, like the
        //    range and source-kind guards above it, rather than surfacing the SQL `RAISE` as a 500.
        //    The `RAISE` in `citation_audit` stays as the backstop for any non-Rust writer.
        //
        //    DELIBERATELY AFTER `authorize`, not before: this predicate answers "does this citation
        //    exist?", and answering it for a caller who has not yet proved it may read the finding
        //    would turn the write path into the existence oracle every denial arm's `NotFound` is
        //    there to prevent. Authorization first, then caller-fault diagnostics.
        let is_live: Option<bool> = sqlx::query_scalar!(
            "SELECT citation_is_live($1, 'resource'::provenance_source_kind, $2)",
            *cmd.block,
            source_id,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(api_err)?;
        if is_live != Some(true) {
            return Err(TemperError::BadRequest(format!(
                "(block {}, source {source_id}) is not a live citation",
                *cmd.block
            )));
        }

        let owner = writes::resolve_profile(&self.pool, *self.profile_id)
            .await
            .map_err(api_err)?;
        let emitter = writes::resolve_emitter(&self.pool, owner, cmd.origin.marker())
            .await
            .map_err(api_err)?;
        // Through the shared mapping, like every other authored write. This built the same three
        // fields by hand until PR C — the eleventh copy of an intention nine others had already
        // extracted — which is why an audit's ids reached no span at all: `act_context` is where the
        // recording lives, so bypassing it silently opted out of the act-span convention.
        let act_ctx = act_context(&cmd.act);
        // 3. WRITE. Append-only: `_project_citation_audited` inserts a new row and supersedes
        //    nothing, so a later verdict never erases an earlier one.
        let audit = writes::record_citation_audit_with(
            &self.pool,
            writes::CitationAuditParams {
                block: cmd.block,
                source: cmd.source,
                value: cmd.value,
                reason: cmd.reason.as_deref(),
                emitter,
            },
            act_ctx,
        )
        .await
        .map_err(api_err)?;

        // 4. TICK. Set 5 spec §4.3 CONFORMs to `tick_resource_standing`'s established policy
        //    verbatim, including **never fail the write**: the audit has committed and the memo is a
        //    write-cost optimization over it, so a refresh failure is logged and swallowed there.
        //    The finding comes from `proof.subject()`, not from a second lookup — reading the scope
        //    back out of the sealed proof is the whole point of it carrying one.
        self.tick_resource_standing(proof.subject().finding()).await;

        Ok(CommandOutput::new(audit))
    }

    /// Upserts the clustering `facet` property (`kb_properties`) on a resource — **one row per inner
    /// key** of `values`, folding the prior row for each key named and leaving unnamed marks untouched.
    /// Mirrors `assert_relationship`/`fold_relationship`'s auth + owner/emitter resolution, gated on
    /// the TARGET resource directly (facets have no source/target split).
    ///
    /// When the command carries a `property_key`, the write is instead a keyed single-row assert of
    /// `values` under that key — the edge span qualification's write action (`anchored-at`) — and is
    /// edge-owned only. Both modes answer to the gates and the validation HERE, in the shared
    /// dispatch every skin (HTTP, MCP, CLI) reaches, so no surface can bypass them.
    #[act_span]
    pub async fn set_facet(
        &self,
        cmd: SetFacet,
    ) -> Result<CommandOutput<Vec<PropertyId>>, TemperError> {
        // Auth before any write (WS2), dispatched on the owner kind — the two are NOT the same
        // question, and neither gate subsumes the other.
        //
        // A resource-owned facet asks "may I modify this resource?". An edge-owned facet asks the
        // edge's own mutability question, which `check_edge_mutable` already owns for
        // retype/reweight/fold: the caller must see the edge (its home and both endpoints
        // readable; else `NotFound`, as for a missing edge), the edge's SOURCE resource must be
        // modifiable, AND the caller must have container-write on the edge's home. Calling it here rather than restating those
        // clauses is what keeps facet-writing an edge and re-typing one answering to one
        // definition — otherwise a caller could facet an edge they may not otherwise touch.
        //
        // Both arms gate INSIDE the write's own transaction (resource erasure spec D13), so the
        // check and the facet cannot separate: the resource arm through the modify floor, the
        // edge arm through `check_edge_mutable`, whose resource-source clause is that same floor.
        // Ahead of either, only the shape refusal runs, and it reads nothing.
        let act_ctx = act_context(&cmd.act);
        let property_ids = match cmd.owner {
            PropertyOwner::Resource { id } => {
                if cmd.property_key.is_some() {
                    return Err(TemperError::BadRequest(
                        "a keyed property write qualifies a relationship, not a resource; \
                         address the edge's facet surface"
                            .to_string(),
                    ));
                }
                // Correlation-integrity gate — additive to the authz, before the write. It reads
                // the invocation, never the resource, so running it ahead of the floor discloses
                // nothing about the resource.
                self.check_act_invocation(cmd.act.invocation).await?;
                let mut tx = self.begin_floored(id).await?;
                // Resolved only after the floor admits, on the facet write's own transaction.
                let emitter = self.resolve_actor_in_tx(&mut tx, cmd.origin).await?;
                let property_ids = writes::set_facet_in_tx(
                    &mut tx,
                    cmd.owner,
                    &cmd.values,
                    cmd.weight,
                    emitter,
                    act_ctx,
                )
                .await
                .map_err(map_facet_write_err)?;
                tx.commit().await.map_err(tx_err)?;
                property_ids
            }
            PropertyOwner::Edge { id } => {
                let mut tx = self.pool.begin().await.map_err(tx_err)?;
                // The edge gate, then the keyed write's structure, then the correlation-integrity
                // gate (additive to the authz) — all on the facet write's own transaction, and a
                // refusal of any of them rolls it back before it is answered.
                let gated = match self.check_edge_mutable(&mut tx, uuid::Uuid::from(id)).await {
                    Ok(()) => match self
                        .validate_keyed_edge_write(
                            &mut tx,
                            uuid::Uuid::from(id),
                            cmd.property_key.as_deref(),
                            &cmd.values,
                        )
                        .await
                    {
                        Ok(()) => {
                            self.check_act_invocation_on(&mut *tx, cmd.act.invocation)
                                .await
                        }
                        Err(refusal) => Err(refusal),
                    },
                    Err(refusal) => Err(refusal),
                };
                if let Err(refusal) = gated {
                    return Err(write_floor::rollback_with(tx, refusal).await);
                }
                // Resolved only after the gates admit (see the resource arm).
                let emitter = self.resolve_actor_in_tx(&mut tx, cmd.origin).await?;
                let property_ids = match cmd.property_key {
                    None => writes::set_facet_in_tx(
                        &mut tx,
                        cmd.owner,
                        &cmd.values,
                        cmd.weight,
                        emitter,
                        act_ctx,
                    )
                    .await
                    .map_err(map_facet_write_err)?,
                    Some(key) => {
                        let id = writes::assert_keyed_property_in_tx(
                            &mut tx,
                            cmd.owner,
                            &key,
                            &cmd.values,
                            cmd.weight,
                            emitter,
                            act_ctx,
                        )
                        .await
                        .map_err(map_keyed_facet_write_err)?;
                        vec![id]
                    }
                };
                tx.commit().await.map_err(tx_err)?;
                property_ids
            }
        };
        Ok(CommandOutput::new(property_ids))
    }

    /// Retract one facet row owned by an edge — the row-grain correction affordance for the
    /// `anchored-at` span qualifications. The write side of `DELETE
    /// /api/relationships/{edge_handle}/facets/{property_id}`, the `facet_retract` tool, and
    /// `temper edge facet-retract`.
    ///
    /// The gate is the same authority the edge facet write asks — `check_edge_mutable`, the
    /// retype/reweight/fold gate, which strictly implies read. Authority is caller-derived,
    /// never author-vested: a demoted former member loses this verb with every other verb.
    ///
    /// The refusal for a foreign, missing, or already-retracted `property_id` is ONE shape —
    /// the projector's own zero-rows outcome rendered `NotFound` — so the error never acts as
    /// an existence oracle over property rows.
    #[act_span]
    pub async fn retract_facet(
        &self,
        cmd: RetractFacet,
    ) -> Result<CommandOutput<temper_core::types::ids::PropertyId>, TemperError> {
        let handle = uuid::Uuid::from(cmd.edge_handle);
        // Auth before any write (WS2) — the same clauses that governed asserting the row
        // (F-1). See `check_edge_mutable`. It runs at the head of the retract's own transaction
        // (resource erasure spec D13), so the source's write floor holds to commit.
        let mut tx = self.begin_edge_mutation(handle, cmd.act.invocation).await?;
        // Resolved only after the gates admit, on the write's own transaction: a principal they
        // refuse (a read-only machine client has no emitter to resolve) must get their answer,
        // not a 500.
        let emitter = self.resolve_actor_in_tx(&mut tx, cmd.origin).await?;
        let act_ctx = act_context(&cmd.act);
        let retracted = writes::retract_property_in_tx(
            &mut tx,
            temper_core::types::ids::EdgeId::from(handle),
            cmd.property_id,
            emitter,
            act_ctx,
        )
        .await
        .map_err(write_err)?;
        tx.commit().await.map_err(tx_err)?;
        Ok(CommandOutput::new(retracted))
    }

    /// One idempotent desired-state reconcile run as a SINGLE `SERIALIZABLE` transaction: the
    /// `admin_reconcile` envelope open, every kernel mutation, and the envelope close all commit
    /// atomically (the system actor fires every mutation). Atomicity makes a half-open envelope
    /// structurally impossible — any error before commit drops the transaction → Postgres rolls back
    /// EVERYTHING (mutations + the open), so there is no Failed-close path and no stale-open lock.
    /// SERIALIZABLE makes concurrent reconciles abort-and-retry (SQLSTATE 40001 → `Conflict`) instead of
    /// corrupting state — the old app-level open-invocation "mutex" is gone.
    ///
    /// **Reconcile requires authorship of the map, by regime** (ruled 2026-10-01), decided once,
    /// HERE, on the shared write path. A map in the admin-only regime (the L0 kernel, or a map
    /// bound to temper-system or the gating team — only a system admin authors those, by design;
    /// `access_service::cogmap_write_requires_admin`) requires a system admin. Every other map is
    /// gated by `check_cogmap_authorable` — for a system admin too: reach on an ordinary map comes
    /// from a grant, as everywhere else in the map model. The gate runs first, ahead of the
    /// system-actor resolution and of the pre-flight, which reads the map's contents: a caller who
    /// may not author the map learns nothing from how its manifest would have failed.
    #[act_span]
    pub async fn reconcile_cognitive_map(
        &self,
        cmd: ReconcileCognitiveMap,
    ) -> Result<CommandOutput<ReconcileOutcome>, TemperError> {
        let cogmap_uuid = uuid::Uuid::from(cmd.cogmap_id);
        let cogmap = CogmapId::from(cogmap_uuid);

        self.authorize_reconcile(cogmap).await?;

        // The system actor: every kernel mutation fires under (owner = system profile, emitter = system
        // entity) — the L0 birth migration's actor.
        let (owner, emitter) = readback::system_actor(&self.pool).await.map_err(api_err)?;

        // PRE-FLIGHT (FIX #3) — fail fast + loud on an unresolved edge target, BEFORE opening the
        // transaction, so a bad manifest writes NOTHING. A quick read on the pool; the authoritative
        // in-tx read still happens inside `reconcile_apply`.
        self.preflight_validate_edge_targets(cogmap_uuid, &cmd.request)
            .await?;

        // ONE SERIALIZABLE transaction for the whole run. `SET TRANSACTION ISOLATION LEVEL SERIALIZABLE`
        // must precede any query in the transaction — it is the first statement after BEGIN.
        let mut tx = self.pool.begin().await.map_err(api_err)?;
        sqlx::query!("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
            .execute(&mut *tx)
            .await
            .map_err(api_err)?;

        // The run fires under the system actor and takes no modify floor, so an erased caller is
        // refused here. This reads the run's own snapshot: an act that commits after it is met by
        // `hold_caller_to_commit`, below.
        if let Err(refusal) = write_floor::refuse_erased_caller(&mut tx, self.profile_id).await {
            return Err(write_floor::rollback_with(tx, refusal).await);
        }

        // OPEN the envelope (top-level: `parent: None`, so the delegation gate is not exercised).
        let inv = writes::open_invocation_in_tx(
            &mut tx,
            writes::OpenParams {
                trigger_kind: "admin_reconcile".to_string(),
                originating: cogmap,
                parent: None,
                scoped_entity: emitter,
                emitter,
            },
        )
        .await
        .map_err(api_err)?;

        // The run's authored-act context: every mutation reconcile_apply fires correlates to THIS
        // reconcile's own minted envelope (`inv`) and carries the caller's authorship. Any
        // caller-supplied `cmd.act.invocation` is ignored — the reconcile owns its envelope.
        // The caller's `correlation` DOES pass through: it is act-grain, not run-grain, so a
        // reconcile issued as one beat of a larger act stays stitched to it.
        let run_ctx = EventContext {
            invocation: Some(inv),
            correlation: cmd.act.correlation,
            authorship: cmd.act.authorship.clone(),
        };
        // Recorded from `run_ctx`, not `cmd.act`: this reconcile fires under the invocation it just
        // opened, so the inbound act's invocation (if any) is not what the events will carry.
        record_act_span(&run_ctx);

        // APPLY on the same connection. On ANY error the `?` returns here with `tx` dropped → full
        // rollback (mutations + the envelope open). No Failed-close needed.
        let outcome = self
            .reconcile_apply(&mut tx, cogmap, &cmd.request, owner, emitter, run_ctx)
            .await?;

        // Last, once the run holds every resource it writes: the order the act takes them in.
        write_floor::hold_caller_to_commit(&mut tx, self.profile_id)
            .await
            .map_err(map_commit_err)?;

        // CLOSE the envelope `Completed` in the same transaction.
        let outcome_json =
            serde_json::to_value(&outcome).map_err(|e| TemperError::Api(e.to_string()))?;
        writes::close_invocation_in_tx(
            &mut tx,
            inv,
            cogmap,
            temper_substrate::payloads::Disposition::Completed,
            outcome_json,
            emitter,
        )
        .await
        .map_err(api_err)?;

        // COMMIT — a serialization failure (40001) maps to `Conflict` (retryable), any other DB error to
        // a 500. Success returns the outcome.
        match tx.commit().await {
            Ok(()) => Ok(CommandOutput::new(outcome)),
            Err(e) => Err(map_commit_err(e)),
        }
    }

    /// Genesis (create) a new cognitive map (cogmap + telos charter resource) from a manifest, under the
    /// system actor, as a SINGLE `SERIALIZABLE` transaction. Idempotent at a given id: re-genesis
    /// returns the existing identity with `created: false` and fires NOTHING. Create is open to any
    /// authenticated profile (no surface admin gate). Two guards live HERE: a caller-supplied
    /// `cogmap_id`/`telos_resource_id` is honored only for a system-admin (else server-minted — a
    /// non-admin can never place a map at a chosen, e.g. reserved, id), and the creator is granted
    /// read+write+grant on the new map (below).
    pub async fn create_cognitive_map(
        &self,
        cmd: CreateCognitiveMap,
    ) -> Result<CommandOutput<CreateCogmapOutcome>, TemperError> {
        // Reserved-id hardening: honor a caller-supplied id ONLY for a system-admin. A non-admin's ids
        // are ignored and the server mints fresh uuidv7s, so a non-admin can never place a map at a
        // chosen (e.g. reserved L0/system) id. Explicit-id genesis stays operator work. Resolving the
        // identity HERE (not deferring to the firing arm's `unwrap_or_else`) lets the existence
        // pre-check key on the realized id and lets the outcome echo a stable id even on the mint path.
        //
        // The admin question is answered by minting the proof from the classified caller
        // (`Principal::system_admin`): a machine is never an admin, a person is asked through
        // `require_system_admin`. A non-admin genesis is legal — only the id-honoring arm narrows —
        // so the answer is an `Option`, and a DB error still propagates rather than reading as
        // "not an admin".
        let caller_is_admin = self
            .principal()
            .system_admin(&self.pool)
            .await
            .map_err(|e| TemperError::Api(e.to_string()))?
            .is_some();
        let requested_cogmap_id = if caller_is_admin {
            cmd.request.cogmap_id
        } else {
            None
        };
        let requested_telos_id = if caller_is_admin {
            cmd.request.telos_resource_id
        } else {
            None
        };
        let cogmap_id = requested_cogmap_id
            .map(CogmapId::from)
            .unwrap_or_else(|| CogmapId::from(uuid::Uuid::now_v7()));
        let telos_resource_id = requested_telos_id
            .map(ResourceId::from)
            .unwrap_or_else(|| ResourceId::from(uuid::Uuid::now_v7()));
        let cogmap_uuid = uuid::Uuid::from(cogmap_id);

        // IDEMPOTENT NO-OP (FIX #3): re-genesis at an existing id is a no-op. `_project_cogmap_seeded`
        // does plain INSERTs (no ON CONFLICT), so a second genesis at a live id would duplicate-key.
        // Pre-check existence on the pool BEFORE opening any transaction: if the map exists, return its
        // STORED telos id with `created: false` and open NO envelope / fire NOTHING (no duplicate
        // kb_events row). The `kb_cogmaps` PK is the concurrency backstop — a genesis race that slips
        // past this read maps to a duplicate-key/serialization error → `Conflict` at commit.
        if let Some(existing_telos) = sqlx::query_scalar!(
            "SELECT telos_resource_id FROM kb_cogmaps WHERE id = $1",
            cogmap_uuid,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(api_err)?
        {
            // The no-op answers only a caller who reads the map (task `01a1933d`; ported from
            // temper#1283): it hands back the charter id. A system admin who named someone else's
            // private map is told what they hit, as every door tells them; anyone else is told the
            // id is taken and nothing more.
            let readable = sqlx::query_scalar!(
                r#"SELECT cogmap_readable_by_profile($1, $2) AS "r!: bool""#,
                uuid::Uuid::from(self.profile_id),
                cogmap_uuid,
            )
            .fetch_one(&self.pool)
            .await
            .map_err(api_err)?;
            if !readable {
                if caller_is_admin {
                    if let Some(stop) = crate::authz::personal_space::others_personal_space(
                        &self.pool,
                        temper_substrate::payloads::RefTarget {
                            kind: temper_substrate::payloads::AnchorTable::Cogmaps,
                            id: cogmap_uuid,
                        },
                        self.profile_id,
                    )
                    .await?
                    {
                        return Err(crate::authz::personal_space::refusal(&self.pool, stop)
                            .await?
                            .into());
                    }
                }
                return Err(TemperError::Conflict(
                    "a cognitive map already exists at this id".to_string(),
                ));
            }
            return Ok(CommandOutput::new(CreateCogmapOutcome {
                cogmap_id: cogmap_uuid,
                telos_resource_id: existing_telos,
                created: false,
            }));
        }

        // The system actor: genesis fires under (owner = system profile, emitter = system entity) — the
        // L0 birth migration's actor (mirrors reconcile).
        let (owner, emitter) = readback::system_actor(&self.pool).await.map_err(api_err)?;

        // Charter blocks: client-embedded chunks carried verbatim (NO server ONNX). Absent telos ⇒ an
        // empty charter (the map is born empty, deliverable later via reconcile's `CharterSet`).
        let blocks = match &cmd.request.telos {
            Some(telos) => prepare_telos_blocks(telos)?,
            None => Vec::new(),
        };

        // ONE SERIALIZABLE transaction for the whole run (mirrors reconcile). `SET TRANSACTION ISOLATION
        // LEVEL SERIALIZABLE` must be the first statement after BEGIN.
        let mut tx = self.pool.begin().await.map_err(api_err)?;
        sqlx::query!("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
            .execute(&mut *tx)
            .await
            .map_err(api_err)?;

        // FIRE GENESIS FIRST — unlike reconcile (which reconciles an EXISTING map), genesis CREATES the
        // cogmap, and `kb_invocations.originating_cogmap_id` FK-references `kb_cogmaps(id)` (the
        // `delegated_launch` projection RAISEs if the originating cogmap is absent). So the cogmap must
        // exist before the envelope can reference it. The `cogmap_seeded` event is its own correlation
        // root (matching reconcile's mutations, which the envelope likewise does not stamp).
        let (born_cogmap, born_telos) = fire_with(
            &mut tx,
            SeedAction::CogmapGenesis {
                name: &cmd.request.name,
                telos_title: &cmd.request.telos_title,
                charter: &blocks,
                cogmap_id: Some(cogmap_id),
                telos_resource_id: Some(telos_resource_id),
                owner,
                emitter,
            },
            EventContext::default(),
        )
        .await
        .map_err(api_err)?
        .cogmap_genesis()
        .map_err(api_err)?;

        let outcome = CreateCogmapOutcome {
            cogmap_id: uuid::Uuid::from(born_cogmap),
            telos_resource_id: uuid::Uuid::from(born_telos),
            created: true,
        };

        // OPEN the `admin_genesis` envelope on the now-existing cogmap, then CLOSE it `Completed` — both
        // in the same transaction, bracketing the genesis the way `admin_reconcile` brackets a reconcile
        // run. On ANY error before commit the `?` drops `tx` → full rollback (the genesis AND the open).
        let inv = writes::open_invocation_in_tx(
            &mut tx,
            writes::OpenParams {
                trigger_kind: "admin_genesis".to_string(),
                originating: born_cogmap,
                parent: None,
                scoped_entity: emitter,
                emitter,
            },
        )
        .await
        .map_err(api_err)?;

        let outcome_json =
            serde_json::to_value(&outcome).map_err(|e| TemperError::Api(e.to_string()))?;
        writes::close_invocation_in_tx(
            &mut tx,
            inv,
            born_cogmap,
            temper_substrate::payloads::Disposition::Completed,
            outcome_json,
            emitter,
        )
        .await
        .map_err(api_err)?;

        // Creator bootstrap grant (access-capability arc, D3b §3.B): the INVOKING admin
        // (`self.profile_id`) — NOT the system actor genesis fires under — is the GRANTEE and the
        // `granted_by` of read+write+grant on the map they just created. Cogmaps have no ownership
        // floor, so without this the creator could never author or add a co-author to their own
        // (still-unbound) map once the Q-A tightening lands.
        //
        // Routed through the Task 5 grant chokepoint (`access_service::insert_grant` →
        // `_admin_grant_created`) rather than a raw INSERT: this grant confers `can_grant`, and every
        // write that moves grant authority must land a `grant_created` event. It joins THIS
        // transaction (the fn takes a `PgConnection`), so grant + event + genesis commit or roll back
        // together.
        //
        // EMITTER = the SYSTEM entity, deliberately. Everything else in this transaction
        // (`cogmap_seeded`, the `admin_genesis` envelope open/close) fires under the system actor
        // because genesis IS a system act; the creator's authorship is carried where it belongs, in
        // the payload's `granted_by`. `can_delete` is false — matching the capabilities the raw
        // INSERT set, and satisfying the DB coherence CHECK (`write|delete|grant ⇒ read`).
        //
        // The chokepoint upserts (`ON CONFLICT DO UPDATE`) and emits UNCONDITIONALLY, where the raw
        // INSERT it replaces did `ON CONFLICT DO NOTHING`. That is not a behavior change here: only
        // the create path reaches this line (re-genesis at a live id returned the no-op earlier, and a
        // genesis that raced past that pre-check duplicate-keys on `kb_cogmaps`), so `born_cogmap` is
        // always a freshly-minted id that cannot already carry a grant. The conflict arm is
        // unreachable, and the event is always a fresh `grant_created` with no `previous`.
        let creator = uuid::Uuid::from(self.profile_id);
        // The `Birth` warrant, and the ONLY `BornSubject` in the crate — the paragraph above is its
        // justification: `born_cogmap` is minted in this very transaction, so there is no prior
        // authority over it that any gate could have checked. `BornSubject` cannot verify that; the
        // call-site-count test in `authz/grant.rs` is what keeps this the only place claiming it.
        let born = crate::authz::BornSubject::minted_in_this_transaction(
            temper_substrate::payloads::RefTarget {
                kind: temper_substrate::payloads::AnchorTable::Cogmaps,
                id: uuid::Uuid::from(born_cogmap),
            },
        );
        crate::services::access_service::insert_grant(
            &mut tx,
            &crate::authz::GrantWarrant::Birth(&born),
            &crate::services::access_service::InsertGrantParams {
                principal_table: "kb_profiles".to_string(),
                principal_id: creator,
                can_read: true,
                can_write: true,
                can_delete: false,
                can_grant: true,
                granted_by_profile_id: creator,
            },
            emitter,
        )
        .await
        .map_err(|e| TemperError::Api(e.to_string()))?;

        // The map's creator (task `01a1933d`) is recorded from this self-grant by the
        // `kb_access_grants_records_cogmap_creator` trigger (migration `20261115000000`), in this
        // transaction: genesis fires as the system actor, so the projection cannot know it.

        // COMMIT — serialization failure (40001) → `Conflict` (a genesis race), any other DB error → 500.
        match tx.commit().await {
            Ok(()) => Ok(CommandOutput::new(outcome)),
            Err(e) => Err(map_commit_err(e)),
        }
    }

    /// Open an agent-invocation envelope, returning the server-minted invocation id. AUTH BEFORE
    /// WRITE: the acting profile must be able to AUTHOR the originating cogmap
    /// (`check_cogmap_authorable`, an explicit write grant), **regardless of `parent_cogmap`**.
    /// Claiming a slot on a map's accountability ledger is an authoring act; read-to-open lets a mere
    /// reader post (inert) envelopes as ledger noise.
    ///
    /// **This deliberately amends F2**, which kept a READ gate for delegated opens
    /// (`temper-artifacts:specs/2026-07-06-container-write-cascade-and-authz-hardening-design.md`
    /// §"self-attributed vs delegated"). That split was justified by "the substrate's parent→originating
    /// delegation lineage is the real control" — but the substrate check is
    /// `cogmaps_share_a_team(parent, originating)`, which takes **two cogmap ids and no principal**, so it
    /// cannot constrain the caller at all; and its premise, "a parent that authored may delegate", is
    /// enforced nowhere — nothing verifies the parent consented, authored, or exists as a principal.
    /// Worse, `cogmaps_share_a_team` is reflexive for any team-joined map, so `parent == originating` —
    /// a value every caller already holds — downgraded the gate and reopened the exact ledger-noise
    /// vector F2 existed to close. Production bore this out: 47 of 47 opens on the L0 kernel map were
    /// self-parented by a principal with no write grant on it.
    ///
    /// `parent_cogmap` therefore reverts to what the WS7 design called it — a recorded *delegation
    /// binding*, validated for plausibility by the substrate's team check, never an authorization
    /// discount. Self-parenting stays legal and is simply inert.
    ///
    /// Deny → 403, before any `writes::` call. The id is minted by `writes::open_invocation`
    /// (server-mint v1, never caller-supplied).
    pub async fn open_invocation(
        &self,
        cmd: OpenInvocation,
    ) -> Result<CommandOutput<uuid::Uuid>, TemperError> {
        // Auth before any write. One gate, not two: `parent_cogmap` is provenance, not authority.
        let originating = uuid::Uuid::from(cmd.originating_cogmap);
        self.check_cogmap_authorable(originating).await?;

        let owner = writes::resolve_profile(&self.pool, *self.profile_id)
            .await
            .map_err(api_err)?;
        let emitter = writes::resolve_emitter(&self.pool, owner, cmd.origin.marker())
            .await
            .map_err(api_err)?;

        let invocation = writes::open_invocation(
            &self.pool,
            writes::OpenParams {
                trigger_kind: cmd.trigger_kind,
                originating: cmd.originating_cogmap,
                parent: cmd.parent_cogmap,
                scoped_entity: emitter,
                emitter,
            },
        )
        .await
        .map_err(api_err)?;
        Ok(CommandOutput::new(invocation.uuid()))
    }

    /// Close an agent-invocation envelope with a terminal disposition + opaque outcome. ONE gated
    /// lookup does auth + existence + terminal-state in a single round-trip: the row is returned only
    /// when the acting profile can read the originating cogmap, so absent and unreadable collapse to a
    /// uniform 404 (no existence oracle — matching the `invocation_show` deny→None contract). Close is
    /// a one-shot terminal transition; a non-open envelope is a 409 (append-only — a re-close would
    /// append a second `invocation_closed` event and overwrite the terminal record). All before any
    /// `writes::` call.
    pub async fn close_invocation(
        &self,
        cmd: CloseInvocation,
    ) -> Result<CommandOutput<()>, TemperError> {
        // Auth + existence in one query: the gate is in the WHERE, so a row comes back only for a
        // readable invocation. Absent OR unreadable → no row → uniform NotFound (404), never 403
        // (which would confirm the id exists). The `status` rides along for the terminal guard.
        let row = sqlx::query!(
            "SELECT originating_cogmap_id, status \
               FROM kb_invocations \
              WHERE id = $1 \
                AND anchor_readable_by_profile($2, 'kb_cogmaps', originating_cogmap_id)",
            cmd.invocation,
            *self.profile_id,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(api_err)?
        .ok_or_else(|| TemperError::NotFound(format!("invocation {} not found", cmd.invocation)))?;

        // Append-only: close is a one-shot terminal transition. Re-closing a completed/failed/abandoned
        // envelope would append a second close event and overwrite its terminal record — reject it.
        if row.status != "open" {
            return Err(TemperError::Conflict(format!(
                "invocation {} is already '{}' — close is a one-shot terminal transition",
                cmd.invocation, row.status
            )));
        }
        let originating = row.originating_cogmap_id;

        let owner = writes::resolve_profile(&self.pool, *self.profile_id)
            .await
            .map_err(api_err)?;
        let emitter = writes::resolve_emitter(&self.pool, owner, cmd.origin.marker())
            .await
            .map_err(api_err)?;

        writes::close_invocation(
            &self.pool,
            InvocationId::from(cmd.invocation),
            CogmapId::from(originating),
            map_disposition(cmd.disposition),
            cmd.outcome,
            emitter,
        )
        .await
        .map_err(api_err)?;
        Ok(CommandOutput::new(()))
    }

    /// Record a completed steward run's cursors on a cogmap (T4a). AUTH BEFORE WRITE: one gated lookup
    /// does existence + read-visibility (absent/unreadable → uniform 404, no existence oracle) and
    /// rides the cogmap-write capability along; a readable-but-not-writable cogmap → 403. The target
    /// event must exist (the FK enforces it; a clean 404 beats a raw FK violation). This is a direct
    /// UPDATE of operational cursor state — NOT an authored cognitive act — so it fires no event; when
    /// T5 wires steward-run-completion it will move these cursors as part of the invocation-close
    /// event instead of calling this bare setter.
    ///
    /// It writes TWO cursors in one statement — the event watermark and the boundary fingerprint —
    /// and **each is independently optional**, with a different rule for absence:
    ///
    /// - no `event_id` → the watermark holds. The hygiene check below is skipped because there is
    ///   nothing to check, not because it was relaxed; a supplied id is validated exactly as before.
    /// - no `boundary_fingerprint` → the boundary is settled to its **write-time** shape rather than
    ///   the run's read-time shape. Degraded, and deliberately still a write: see the UPDATE.
    ///
    /// Returns the cursors as stored, read back from the UPDATE — both inputs have a server-side rule
    /// applied, so echoing the request would report state that may not exist.
    pub async fn advance_steward_watermark(
        &self,
        cmd: AdvanceStewardWatermark,
    ) -> Result<CommandOutput<AdvanceWatermarkAck>, TemperError> {
        let can_write: bool = sqlx::query_scalar!(
            r#"
            SELECT cogmap_authorable_by_profile($2, $1) AS "can_write!"
              FROM kb_cogmaps
             WHERE id = $1
               AND anchor_readable_by_profile($2, 'kb_cogmaps', $1)
            "#,
            *cmd.cogmap,
            *self.profile_id,
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(api_err)?
        .ok_or_else(|| {
            TemperError::NotFound(format!("cognitive map {} not found", cmd.cogmap.uuid()))
        })?;
        if !can_write {
            // No read probe here, and none is owed: `anchor_readable_by_profile` is in the WHERE
            // above, so a row reaching this line proves the caller reads the map. This is the
            // refusal the production steward met once per run on L0 and could not act on.
            return Err(self.cogmap_refusal_for_reader(cmd.cogmap.uuid()).await);
        }

        // Watermark hygiene (issue #459): the advance target must be a real kb_events row within this
        // cogmap's change-detection scope (anchored to a context some joined team can reach), not any
        // global kb_events.id — so the cursor can't jump to a resource id or an unrelated event.
        // `max_event_id` from steward_ingest_delta is in this scope by construction, so a well-formed
        // advance always passes. A non-scoped (or nonexistent) event collapses to one NotFound — no
        // oracle distinguishing the two. (Cross-team content leak-safety is enforced downstream at the
        // resource grain by the cogmap-principal distillation, not here.)
        //
        // Skipped — never relaxed — when no event id is supplied: a boundary-only advance has no
        // target, and there is nothing for this gate to be an opinion about. Every id that IS supplied
        // faces exactly the check it faced before the field became optional.
        if let Some(event_id) = cmd.event_id {
            let in_window: bool = sqlx::query_scalar!(
                r#"SELECT steward_event_in_ingest_window($1, $2) AS "in_window!""#,
                *cmd.cogmap,
                event_id,
            )
            .fetch_one(&self.pool)
            .await
            .map_err(api_err)?;
            if !in_window {
                return Err(TemperError::NotFound(format!(
                    "event {} is not in cognitive map {}'s ingest window",
                    event_id,
                    cmd.cogmap.uuid()
                )));
            }
        }

        // Both cursors move in ONE statement, structurally — how far the run read, and what shape its
        // scope had while reading. If they could advance independently, a boundary change would either
        // re-fire forever (fingerprint never stored) or be lost (stored without the events it implied).
        //
        // The two COALESCEs are NOT the same idea, and reading them as symmetric is the trap:
        //
        //  $2 — no event id ⇒ keep the stored watermark. The run genuinely read no new events (an
        //       empty window is why it has no id), so leaving the cursor put is exact, not degraded.
        //
        //  $3 — no fingerprint ⇒ compute the boundary HERE, at write time. This is the degraded path
        //       and it should be legible as such: the correct value is the one the run READ, because
        //       only that value lets a boundary change occurring mid-run survive into the next tick.
        //       Recomputing here marks such a change as already-seen. It is still far better than
        //       storing NULL, which is "never snapshotted" and would make this cogmap report
        //       `boundary_moved` on every tick forever — the same hot loop as the empty-window case,
        //       entered through a different door. Callers holding the delta's value must pass it.
        //
        // `steward_boundary_fingerprint($1)` is the FUNCTION, not the same-named column: it takes the
        // bind parameter, and a column reference cannot be applied to an argument. No ambiguity, but
        // it reads like one.
        //
        // The fingerprint gets no hygiene check, unlike the event id above, and that asymmetry is
        // deliberate: an event id can name a row outside this cogmap's window, but any string is a
        // syntactically valid fingerprint, so there is nothing to validate against. The blast radius is
        // bounded — a wrong value either mismatches (an extra tick) or matches (one missed boundary
        // move) — and the caller has already passed the cogmap-write gate.
        //
        // RETURNING, not a follow-up SELECT: the ack must report what this statement stored, and both
        // values are decided inside it.
        let stored = sqlx::query!(
            r#"
            UPDATE kb_cogmaps
               SET steward_watermark_event_id = COALESCE($2, steward_watermark_event_id),
                   steward_boundary_fingerprint =
                       COALESCE($3::text, steward_boundary_fingerprint($1))
             WHERE id = $1
            RETURNING steward_watermark_event_id  AS "watermark: uuid::Uuid",
                      steward_boundary_fingerprint AS "boundary_fingerprint: String"
            "#,
            *cmd.cogmap,
            cmd.event_id,
            cmd.boundary_fingerprint.as_deref(),
        )
        .fetch_one(&self.pool)
        .await
        .map_err(api_err)?;

        // A clean advance IS steward-run completion — complete the active job atomically so the
        // concurrency race closes (the cursors only move on clean completion). This holds for a
        // boundary-only advance too: a run that distilled a moved boundary and had no event to advance
        // to is a completed run, and leaving its job open would be the hot loop's second half.
        // A no-op when no job is active (e.g. a manual advance outside the dispatch loop).
        // ApiError → TemperError via `?`.
        crate::services::workflow_job_service::complete(
            &self.pool,
            *cmd.cogmap,
            Persona::Steward.as_str(),
            DispatchType::Steward.as_str(),
        )
        .await?;

        Ok(CommandOutput::new(AdvanceWatermarkAck {
            cogmap_id: cmd.cogmap.uuid(),
            watermark: stored.watermark,
            boundary_fingerprint: stored.boundary_fingerprint,
        }))
    }

    /// Run one deterministic steward-dispatch pass (reap → sweep → enqueue → claim) and return the
    /// claimed jobs for fan-out. See [`StewardDispatchTick`].
    pub async fn steward_dispatch_tick(
        &self,
        cmd: StewardDispatchTick,
    ) -> Result<CommandOutput<Vec<temper_core::types::workflow_job::ClaimedJob>>, TemperError> {
        use crate::services::{steward_service, workflow_job_service};
        use temper_core::types::workflow_job::{clamp_steward_cap, DEFAULT_STEWARD_LEASE_SECONDS};

        // 1. Reap stale leases (crashed runs → retry/dead) before claiming.
        workflow_job_service::reap(&self.pool, "lease expired").await?;

        // 2. Deterministic sweep over the readable team-joined maps.
        let drifted =
            steward_service::drift_sweep(&self.pool, self.profile_id, cmd.threshold).await?;

        // 3. Enqueue each drifted map (deduped by the in-flight index — already-active maps skip).
        for row in &drifted {
            workflow_job_service::enqueue(
                &self.pool,
                row.cogmap_id,
                Persona::Steward.as_str(),
                DispatchType::Steward.as_str(),
            )
            .await?;
        }

        // 4. Claim up to `cap` for fan-out (one isolated session per claimed job downstream), stamping
        //    each claimed row with this tick's correlation. That stamp is the ONLY carrier of the tick
        //    id into the data layer: `invocation_open` inherits it from the active job, so a session's
        //    invocation joins back to its tick with nothing asked of the agent.
        //
        //    `self.profile_id` also scopes the claim, exactly as it scopes step 2's sweep — see
        //    `workflow_job_service::claim`'s doc comment for why passing the same principal here
        //    cannot claim less than this tick just enqueued.
        //    `clamp_steward_cap` bounds the claim to `[1, MAX_STEWARD_DISPATCH_CAP]`; a bare `as i32`
        //    would wrap a large `cap` negative and reach Postgres as a negative LIMIT.
        let cap = clamp_steward_cap(cmd.cap);
        let claimed = workflow_job_service::claim(
            &self.pool,
            Persona::Steward.as_str(),
            DispatchType::Steward.as_str(),
            cap,
            DEFAULT_STEWARD_LEASE_SECONDS,
            cmd.correlation,
            self.profile_id,
        )
        .await?;

        Ok(CommandOutput::new(claimed))
    }

    /// One citation-auditor dispatch pass (Set 5, spec §6.1): reap → sweep → GROUP BY COGMAP →
    /// enqueue → claim.
    ///
    /// Structurally the steward's tick with one extra step, and that step is the whole point. The
    /// sweep is finding-grained; the queue's single-flight index is cogmap-grained
    /// (`migrations/20260705000001_workflow_jobs.sql:43-45`). Enqueuing per swept row would create
    /// the first job per cogmap and let `workflow_job_enqueue`'s `ON CONFLICT DO NOTHING` (same
    /// migration) discard the rest **without an error** — N findings silently becoming 1. So
    /// `auditor_service::group_by_cogmap` collapses the sweep first, and each cogmap's whole finding
    /// list rides one job's payload for the session to iterate.
    ///
    /// Auth is **two gates, not one**, and the fix wave added both halves for the same reason.
    ///
    /// 1. **Who may tick at all.** `require_machine_principal` (private, so a plain span — a public item cannot intra-doc-link one) — only a registered, unrevoked
    ///    machine principal. The endpoint exists for exactly one caller per persona and the
    ///    `kb_machine_clients` registration already names it. Without this, any authenticated
    ///    principal could run the tick.
    /// 2. **What a tick may claim.** The sweep was already principal-scoped in SQL
    ///    (`audit_drift_sweep` routes through `steward_candidate_cogmaps` AND `resources_visible_to`),
    ///    but the CLAIM was not scoped at all — it filtered on `(persona, dispatch_type, status)` and
    ///    nothing else. So the tick enqueued *this* principal's work and then claimed *anyone's*,
    ///    handing back each stolen job's `cogmap_id` and full finding-id list and leaving the real
    ///    auditor's queue empty. `claim_audit` now passes the principal, and
    ///    `workflow_job_claim` constrains the claimable set through the same
    ///    `steward_candidate_cogmaps` the sweep uses (`20260724000130_audit_drift_sweep.sql`).
    ///
    /// Neither half subsumes the other: gate 1 stops a human running the pipeline, gate 2 stops one
    /// registered machine reading another tenant's work.
    pub async fn auditor_dispatch_tick(
        &self,
        cmd: AuditorDispatchTick,
    ) -> Result<CommandOutput<Vec<temper_core::types::auditor::ClaimedAuditJob>>, TemperError> {
        use crate::services::{auditor_service, workflow_job_service};
        use temper_core::types::workflow_job::{clamp_auditor_cap, DEFAULT_AUDITOR_LEASE_SECONDS};

        // 0. AUTH BEFORE ANY WRITE. `reap` below mutates rows, so the gate precedes it. Dispatches
        // the caller principal arm-for-arm (`self.principal()`).
        require_machine_principal(&self.pool, self.principal()).await?;

        // 1. Reap stale leases (crashed runs → retry/dead) before claiming. Shared with the steward
        //    tick — the reaper is persona-agnostic, exactly as the queue is.
        workflow_job_service::reap(&self.pool, "lease expired").await?;

        // 2. Deterministic, principal-scoped sweep over cogmap-homed findings with incomplete
        //    audit coverage or stale citations, in the sweep's own rank-interleaved order.
        let drifted = auditor_service::drift_sweep(&self.pool, self.profile_id, cmd.cap).await?;

        // 3. Expand each swept finding into the citations THIS principal has not already weighed.
        //    Without this the session was handed findings and told not to re-check, so it re-weighed
        //    every citation of a partially-audited finding on every tick (20260727000050).
        let auditable =
            auditor_service::expand_to_citations(&self.pool, self.profile_id, &drifted).await?;

        // 4. Collapse citation grain → queue grain, then enqueue ONE job per cogmap carrying its
        //    citation list. Already-active maps skip via the in-flight index.
        for work in auditor_service::group_by_cogmap(&auditable) {
            let payload = serde_json::to_value(&work.payload).map_err(|e| {
                crate::error::ApiError::Internal(format!(
                    "citation-audit job payload for cogmap {} is not serializable: {e}",
                    work.cogmap_id
                ))
            })?;
            workflow_job_service::enqueue_with_payload(
                &self.pool,
                work.cogmap_id,
                Persona::Auditor.as_str(),
                DispatchType::CitationAudit.as_str(),
                payload,
            )
            .await?;
        }

        // 5. Claim for fan-out, stamping this tick's correlation onto each claimed row exactly as
        //    the steward tick does — `invocation_open` inherits it, so an auditor session's
        //    invocation joins back to its tick with nothing asked of the agent.
        //
        //    The claim limit is `cap` — the SAME number the sweep took as its finding budget, reused
        //    rather than made a second knob. It can never truncate this tick's own work (grouping
        //    only ever collapses, so jobs <= findings <= cap), and reusing it means a tick whose
        //    sweep came back empty still drains jobs a previous, cap-limited tick left pending.
        //    `clamp_auditor_cap` is what keeps the reuse honest: an unclamped `cap` reached
        //    `LIMIT` as an i64-to-i32 WRAP (2147483648 → -2147483648 → a Postgres error surfacing as
        //    a 500 from user input), and a large positive one was the amplifier for the claim's
        //    missing scoping.
        let limit = clamp_auditor_cap(cmd.cap);
        let claimed = workflow_job_service::claim_audit(
            &self.pool,
            Persona::Auditor.as_str(),
            DispatchType::CitationAudit.as_str(),
            limit,
            DEFAULT_AUDITOR_LEASE_SECONDS,
            cmd.correlation,
            self.profile_id,
        )
        .await?;

        Ok(CommandOutput::new(claimed))
    }

    /// Complete the cogmap's active citation-audit job — the auditor session's last act (spec §6.5).
    ///
    /// AUTH BEFORE WRITE, through the policy layer like every other Set 5 decision:
    /// `AuditorJobAuthority` (`authz/audit_gate.rs` — private, hence a plain span), whose arms, probes and `NotFound` dialect are
    /// named there. It replaced a hand-rolled `anchor_readable_by_profile` lookup inlined here — the
    /// one Set 5 gate that was not a `ScopedAuthority`, and therefore the one the spec never
    /// reviewed.
    ///
    /// **The gate is coarse on purpose and the effect is precise.** The gate answers "may you speak
    /// about this cogmap's auditor queue?"; the *claim* check lives in
    /// `workflow_job_complete_claimed`, which transitions only a row that is `in_progress` **and**
    /// `claimed_by_profile_id = this principal`. That split is what makes "there is no job for you"
    /// a no-op rather than a refusal — a manual audit outside the dispatch loop, an
    /// already-completed job and a reaped lease are all legitimate — while still closing both abuses
    /// the shipped `workflow_job_complete` allowed: terminating a never-dispatched `pending` job
    /// (indefinite suppression of a cogmap's auditing) and freeing another session's in-flight slot
    /// (duplicate concurrent audit sessions appending to a trail that cannot retract).
    ///
    /// `None` therefore means "nothing of yours was in flight". Not an error: the session's written
    /// verdicts stand either way.
    pub async fn complete_auditor_job(
        &self,
        cmd: CompleteAuditorJob,
    ) -> Result<CommandOutput<Option<uuid::Uuid>>, TemperError> {
        // The gate dispatches the caller principal arm-for-arm (`self.principal()`).
        let proof =
            authorize::<AuditorJobAuthority>(&self.pool, self.principal(), cmd.cogmap).await?;

        let completed = crate::services::workflow_job_service::complete_claimed(
            &self.pool,
            *proof.subject(),
            Persona::Auditor.as_str(),
            DispatchType::CitationAudit.as_str(),
            self.profile_id,
        )
        .await?;

        Ok(CommandOutput::new(completed))
    }

    /// Re-materialize a cogmap's regions when its formation delta clears the threshold (T4b). AUTH
    /// BEFORE WRITE: one gated lookup does existence + read-visibility (absent/unreadable → uniform
    /// 404), rides the cogmap-write capability along (readable-but-not-writable → 403), and reads the
    /// current materialize watermark in the same round-trip. The threshold gate is a cheap event count
    /// — deliberately cheaper than the load-and-cluster it guards — so below threshold this is an
    /// idempotent no-op (`materialized: false`) that never touches the substrate. At/above threshold it
    /// delegates to the existing incremental-materialize path (which fires `region_materialized` and
    /// advances `shape_materialized_event_id` via its projection); NO new clustering logic lives here.
    pub async fn materialize_on_threshold(
        &self,
        cmd: MaterializeOnThreshold,
    ) -> Result<CommandOutput<MaterializeAck>, TemperError> {
        // Auth + watermark, per anchor kind. The two arms are separate `query!` macros rather than one
        // runtime query with an interpolated table name: the table cannot be a bind parameter, and the
        // HomeAnchor enum is closed, so matching to a literal keeps compile-time SQL checking on both
        // arms. Each kind's WRITE predicate differs (`cogmap_authorable_by_profile` /
        // `context_authorable_by_profile`) — write requires DIRECT membership with an authoring role,
        // which is a different axis from the read gate in the WHERE clause. Auth before write.
        let (can_write, watermark) = match cmd.anchor {
            HomeAnchor::Cogmap(cogmap) => {
                let row = sqlx::query!(
                    r#"
                    SELECT cogmap_authorable_by_profile($2, $1) AS "can_write!",
                           shape_materialized_event_id AS "watermark: uuid::Uuid"
                      FROM kb_cogmaps
                     WHERE id = $1
                       AND anchor_readable_by_profile($2, 'kb_cogmaps', $1)
                    "#,
                    *cogmap,
                    *self.profile_id,
                )
                .fetch_optional(&self.pool)
                .await
                .map_err(api_err)?
                .ok_or_else(|| {
                    TemperError::NotFound(format!("cognitive map {} not found", cogmap.uuid()))
                })?;
                (row.can_write, row.watermark)
            }
            HomeAnchor::Context(context) => {
                let row = sqlx::query!(
                    r#"
                    SELECT context_authorable_by_profile($2, $1) AS "can_write!",
                           shape_materialized_event_id AS "watermark: uuid::Uuid"
                      FROM kb_contexts
                     WHERE id = $1
                       AND anchor_readable_by_profile($2, 'kb_contexts', $1)
                    "#,
                    *context,
                    *self.profile_id,
                )
                .fetch_optional(&self.pool)
                .await
                .map_err(api_err)?
                .ok_or_else(|| {
                    TemperError::NotFound(format!("context {} not found", context.uuid()))
                })?;
                (row.can_write, row.watermark)
            }
        };
        if !can_write {
            // Both arms' `WHERE` carries `anchor_readable_by_profile`, so a row reaching here proves
            // the caller reads the anchor — the precondition `cogmap_authorship_refusal` requires.
            // The context arm keeps the argument-free refusal: extending the disclosure to
            // `context_authorable_by_profile` is a separate decision, deliberately not taken here.
            return Err(match cmd.anchor {
                HomeAnchor::Cogmap(cogmap) => self.cogmap_refusal_for_reader(cogmap.uuid()).await,
                HomeAnchor::Context(_) => TemperError::Forbidden,
            });
        }

        let formation_events = temper_substrate::replay::formation_touched_count_since(
            &self.pool, cmd.anchor, watermark,
        )
        .await
        .map_err(api_err)?;
        let threshold = cmd.threshold.unwrap_or(DEFAULT_MATERIALIZE_THRESHOLD);

        if formation_events < threshold {
            return Ok(CommandOutput::new(MaterializeAck::new(
                cmd.anchor,
                false,
                formation_events,
                threshold,
            )));
        }

        // Attribute the materialize to the entity that seeded this anchor — the earliest
        // anchor-produced event's emitter, a real referent (mirrors the substrate harness).
        //
        // `fetch_optional`, not `fetch_one`. The old code fetched one and reasoned "at/above threshold
        // there is at least one anchored formation event, so this always resolves" — true only while
        // `threshold >= 1`. A caller passing `--threshold 0` makes `0 >= 0` hold on an anchor with NO
        // events at all, and the emitter lookup then finds nothing: `fetch_one` would raise RowNotFound
        // and surface as a 500. Pre-existing on the cogmap path; the flip would have inherited it.
        // Absent an emitter there is nothing to attribute AND nothing to materialize, so the honest
        // answer is the same idempotent no-op the below-threshold branch returns.
        let emitter: Option<uuid::Uuid> = sqlx::query_scalar!(
            r#"
            SELECT emitter_entity_id AS "emitter!"
              FROM kb_events
             WHERE producing_anchor_table = $1 AND producing_anchor_id = $2
             ORDER BY occurred_at ASC
             LIMIT 1
            "#,
            cmd.anchor.table(),
            cmd.anchor.uuid(),
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(api_err)?;
        let Some(emitter) = emitter else {
            return Ok(CommandOutput::new(MaterializeAck::new(
                cmd.anchor,
                false,
                formation_events,
                threshold,
            )));
        };

        // The lens is the ONLY thing that differs between materializing a context and a cogmap —
        // `default_lens_for` keeps that choice in one place. A context under the declared-graph-only
        // `telos-default` (w_cos = 0) carries no facets and would form nothing.
        let outcome = temper_substrate::write::incremental_materialize(
            &self.pool,
            cmd.anchor,
            default_lens_for(cmd.anchor),
            EntityId::from(emitter),
        )
        .await
        .map_err(api_err)?;
        // This materialize loaded outside its transaction, so it can have loaded a resource erased
        // before it committed and kept it a live member. No job wraps this path, so follow it as the
        // region drain follows a completed job. Never fails the materialize that already committed.
        if let Err(e) = crate::services::region_service::requeue_if_erased_members(
            &self.pool, cmd.anchor, emitter,
        )
        .await
        {
            tracing::warn!(
                anchor = %cmd.anchor.uuid(),
                error = %e,
                "failed to check for erased live members after a materialize"
            );
        }

        Ok(CommandOutput::new(
            MaterializeAck::new(cmd.anchor, true, formation_events, threshold)
                .with_outcome(outcome.regions as i64, outcome.membership_fingerprint),
        ))
    }

    /// One bounded, resumable re-blocking step. AUTH BEFORE WRITE, per row: every candidate runs
    /// the same `can_modify_resource` gate train a single body update runs, so the batch mints
    /// no authority — an out-of-grant row declines `denied` in the receipt while the rest of
    /// the batch completes. The `All` scope claims a reach ordinary visibility does not yield,
    /// so it is gated at this seam by `is_system_admin` (the same check `require_system_admin`
    /// applies at the surface; the backend re-asks because it, not the surface, is the shared
    /// seam). Resource/Context scopes enumerate through the caller's own visibility
    /// (`resources_visible_to`), so the candidate set never exceeds what the caller can see.
    ///
    /// Enumeration is one bounded candidate query per invocation — `is_active AND
    /// ingest_state = 'complete'` (+ context join), `ORDER BY id`, keyed on `after_id` — and
    /// the cursor rides the receipt. Complete-only enumeration is deliberate: the op refuses
    /// still-arriving rows, so enumerating them would burn the window on guaranteed declines.
    /// Because of it, one additional count per invocation reports the scope's still-arriving
    /// (`in_progress`) population in the summary — the receipt names that population, it never
    /// hides behind the gate; the addressed-resource arm needs no count, its own state refusal
    /// reaching the receipt per row. An ended ingest (`cancelled` or `abandoned`) is neither a
    /// candidate nor counted: a context or deployment walk skips it, and it appears only when
    /// the resource is addressed directly, where it declines `byteless`. `dry_run` routes every candidate to the read-only survey
    /// (the same machinery the act runs, minus the write); the act is `reblock_resource_in_tx`
    /// under the invoking operator's emitter with a batch correlation id in the `EventContext`,
    /// in the candidate's own transaction behind the write floor (`reblock_candidate`).
    /// Per-resource declines are typed per class — the gate's refusal is `denied` (an erased
    /// candidate included: the floor's 410 classification never surfaces in this 200); the op's own
    /// refusals arrive as `in_progress`, `byteless`, or `drift`, each with the human remediation
    /// in the row's detail. An errored row declines-and-continues — a batch never rolls back
    /// over one bad row, in either arm; the row ships one bounded static sentence
    /// (`ROW_ERROR_MESSAGE`) and the real diagnostic is log-only under the batch correlation id,
    /// never raw internal error text in a 200 body.
    pub async fn reblock_resources(
        &self,
        cmd: ReblockResources,
    ) -> Result<CommandOutput<ReblockReceipt>, TemperError> {
        // A non-positive limit would make `LIMIT $n` unbounded (Postgres reads a negative LIMIT
        // as no limit) — the one direction the bounded-invocation clause cannot bend.
        if cmd.limit <= 0 {
            return Err(TemperError::BadRequest(
                "reblock_resources: limit must be positive — every invocation is bounded"
                    .to_owned(),
            ));
        }

        // The SystemAdmin gate for the deployment-wide arm, minted from the classified caller: a
        // machine is refused without a query, a person must be a system admin.
        if matches!(cmd.scope, ReblockScope::All) {
            self.require_system_admin().await?;
        }

        // The invoking operator is the emitter of every act this batch fires. Resolved once, and
        // only when the first candidate's floor admits (`reblock_candidate`): it describes the
        // CALLER, not any row, so a failure is a failed invocation — but a caller every row's
        // floor refuses (a read-only machine client has no emitter to resolve) must get its
        // `denied` rows, not a 500. The survey arm fires nothing and never resolves it.
        let mut emitter: Option<EntityId> = None;
        // The batch correlation id: minted per invocation, stamped on every fired event, echoed
        // in the receipt. A grouping key, never a capability.
        let correlation = temper_core::types::ids::CorrelationId::from(uuid::Uuid::now_v7());
        let act_ctx = EventContext {
            correlation: Some(correlation),
            ..EventContext::default()
        };

        // One bounded candidate query per scope arm. The scopes' WHERE shapes differ for real
        // (an addressed resource is not enumerated-and-filtered; the deployment-wide arm rides
        // no visibility at all), so each arm is its own compile-time-checked statement — the
        // closed-enum shape `materialize_on_threshold` uses.
        let candidates: Vec<uuid::Uuid> = match &cmd.scope {
            ReblockScope::Resource(id) => {
                // An ADDRESSED resource is gated, not enumerated: no ingest_state filter — the
                // op's own state-column refusal reaches the receipt. Invisible-or-absent is the
                // leak-safe NotFound (no existence oracle), exactly as `show` reads.
                let row = sqlx::query!(
                    r#"SELECT r.id FROM kb_resources r
                         WHERE r.id = $1 AND r.is_active
                           AND EXISTS (SELECT 1 FROM resources_visible_to($2) v
                                        WHERE v.resource_id = r.id)"#,
                    id,
                    *self.profile_id,
                )
                .fetch_optional(&self.pool)
                .await
                .map_err(api_err)?;
                match row {
                    Some(row) => vec![row.id],
                    // A miss is the leak-safe NotFound, except to a caller who holds an erased
                    // husk: they get the 410 every other door gives them (ruled 2026-09-30), so
                    // reblock never reads erasure as "never existed" to someone who can read it.
                    None => {
                        let resource = ResourceId::from(*id);
                        return Err(
                            match crate::backend::substrate_read::husk_held_by(
                                &self.pool,
                                self.profile_id,
                                resource,
                            )
                            .await
                            {
                                Ok(true) => TemperError::ResourceErased(resource),
                                Ok(false) => {
                                    TemperError::NotFound(format!("resource {id} not found"))
                                }
                                Err(e) => api_err(e),
                            },
                        );
                    }
                }
            }
            ReblockScope::Context(context) => sqlx::query!(
                r#"SELECT r.id FROM kb_resources r
                          JOIN kb_resource_homes h ON h.resource_id = r.id
                         WHERE r.is_active
                           AND r.ingest_state = 'complete'
                           AND h.anchor_table = 'kb_contexts'
                           AND h.anchor_id = $1
                           AND EXISTS (SELECT 1 FROM resources_visible_to($2) v
                                        WHERE v.resource_id = r.id)
                           AND ($3::uuid IS NULL OR r.id > $3)
                         ORDER BY r.id
                         LIMIT $4"#,
                context,
                *self.profile_id,
                cmd.after_id,
                cmd.limit,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(api_err)?
            .into_iter()
            .map(|row| row.id)
            .collect(),
            // Personal space is enumerated only for its owner (task `01a191b4`): another person's
            // personal resources would come back as named `denied` rows, telling the operator what
            // exists there. The deployment-wide arm otherwise rides no visibility at all.
            ReblockScope::All => sqlx::query!(
                r#"SELECT r.id FROM kb_resources r
                         WHERE r.is_active
                           AND r.ingest_state = 'complete'
                           AND ($1::uuid IS NULL OR r.id > $1)
                           AND COALESCE(resource_personal_owner(r.id) = $3, true)
                         ORDER BY r.id
                         LIMIT $2"#,
                cmd.after_id,
                cmd.limit,
                *self.profile_id,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(api_err)?
            .into_iter()
            .map(|row| row.id)
            .collect(),
        };

        // Enumeration is complete-only, so the scope's still-arriving (`in_progress`) uploads
        // would otherwise be invisible to the operator. One bounded count per invocation —
        // mirroring its arm's candidate shape (same scope WHERE, same visibility predicate, no
        // candidate window; the count describes the scope, not the page) — names that
        // population in the summary. The resource arm counts none: an addressed row is gated,
        // not enumerated, and the op's own state refusal reaches the receipt per row.
        let in_progress: u64 = match &cmd.scope {
            ReblockScope::Resource(_) => 0,
            ReblockScope::Context(context) => sqlx::query_scalar!(
                r#"SELECT count(*) AS "count!" FROM kb_resources r
                            JOIN kb_resource_homes h ON h.resource_id = r.id
                           WHERE r.is_active
                             AND r.ingest_state = 'in_progress'
                             AND h.anchor_table = 'kb_contexts'
                             AND h.anchor_id = $1
                             AND EXISTS (SELECT 1 FROM resources_visible_to($2) v
                                          WHERE v.resource_id = r.id)"#,
                context,
                *self.profile_id,
            )
            .fetch_one(&self.pool)
            .await
            .map_err(api_err)? as u64,
            ReblockScope::All => sqlx::query_scalar!(
                r#"SELECT count(*) AS "count!" FROM kb_resources r
                         WHERE r.is_active
                           AND r.ingest_state = 'in_progress'
                           AND COALESCE(resource_personal_owner(r.id) = $1, true)"#,
                *self.profile_id,
            )
            .fetch_one(&self.pool)
            .await
            .map_err(api_err)? as u64,
        };

        let mut outcomes: Vec<ReblockCandidate> = Vec::with_capacity(candidates.len());
        for id in candidates {
            let outcome = if cmd.dry_run {
                // The survey arm: the act's machinery, read-only. It writes nothing, so the floor
                // runs on a pool connection (`modify_floor_fast_fail` — the same lock, admission and
                // classification) with no transaction for it to bind. A per-row error takes the
                // SAME bounded row-error path as the act — one poisoned candidate is a receipt
                // row, never an aborted invocation, so the declines-and-continues sentence above
                // holds for both arms.
                match self.modify_floor_fast_fail(ResourceId::from(id)).await {
                    // An erased candidate is the same `denied` row a forbidden one is: a 410
                    // never rides inside this 200 batch.
                    Err(TemperError::Forbidden | TemperError::ResourceErased(_)) => {
                        ReblockOutcome::Denied
                    }
                    Err(e) => row_error(correlation, id, e),
                    Ok(()) => {
                        match writes::survey_reblock_resource(&self.pool, ResourceId::from(id))
                            .await
                        {
                            Ok(temper_substrate::writes::ReblockSurvey::NoOp) => {
                                ReblockOutcome::NoOp
                            }
                            Ok(temper_substrate::writes::ReblockSurvey::WouldChange) => {
                                ReblockOutcome::WouldChange
                            }
                            Ok(temper_substrate::writes::ReblockSurvey::Declined { reason }) => {
                                map_decline(reason)
                            }
                            Err(e) => row_error(correlation, id, e),
                        }
                    }
                }
            } else {
                self.reblock_candidate(
                    ResourceId::from(id),
                    &mut emitter,
                    cmd.origin,
                    act_ctx.clone(),
                    correlation,
                )
                .await?
            };
            outcomes.push(ReblockCandidate {
                resource: id,
                outcome,
            });
        }

        let summary = ReblockSummary {
            reblocked: outcomes
                .iter()
                .filter(|o| matches!(o.outcome, ReblockOutcome::Reblocked { .. }))
                .count() as u64,
            would_change: outcomes
                .iter()
                .filter(|o| matches!(o.outcome, ReblockOutcome::WouldChange))
                .count() as u64,
            no_op: outcomes
                .iter()
                .filter(|o| matches!(o.outcome, ReblockOutcome::NoOp))
                .count() as u64,
            declined: outcomes
                .iter()
                .filter(|o| {
                    matches!(
                        o.outcome,
                        ReblockOutcome::Denied
                            | ReblockOutcome::InProgress { .. }
                            | ReblockOutcome::Byteless { .. }
                            | ReblockOutcome::Drift { .. }
                    )
                })
                .count() as u64,
            error: outcomes
                .iter()
                .filter(|o| matches!(o.outcome, ReblockOutcome::Error { .. }))
                .count() as u64,
            in_progress,
        };
        let after_id = outcomes.last().map(|o| o.resource);

        Ok(CommandOutput::new(ReblockReceipt {
            dry_run: cmd.dry_run,
            correlation_id: correlation.uuid(),
            outcomes,
            summary,
            after_id,
        }))
    }

    /// Begin a segmented (multi-block) ingest: create the resource with segment 0 as its body
    /// block, record the per-resource source-provenance row (`kb_ingestion_records`), and return
    /// the landed set plus the live `body_hash`.
    ///
    /// One command per inbound call — surfaces do not compose these steps themselves. `cmd.origin`
    /// attributes the create; `seg.total_blocks_hint` and `seg.block_budget` are recorded by the
    /// caller's own bookkeeping and are deliberately not validated here (the budget is a client-side
    /// determinism aid, not a server-enforced limit).
    #[act_span]
    pub async fn begin_segmented_ingest(
        &self,
        cmd: CreateResource,
        seg: SegmentedBegin,
    ) -> Result<CommandOutput<SegmentedBeginResponse>, TemperError> {
        // A segmented upload is byte-provenance-bearing by design (concatenated segments must
        // reproduce the source), so block 0 must carry the prose: a chunks-only begin would land
        // a byteless block 0 and make the finalize-time blocking policy application decline — a
        // caller-crafted shape that would silently commit an unpoliced partition. (Content-only
        // begins are the MCP shape; content + chunks the CLI's; both carry the text.)
        match cmd.body.as_ref().map(|b| b.content.is_empty()) {
            Some(true) | None => {
                return Err(TemperError::BadRequest(
                    "segmented begin requires non-empty content (a segment is source bytes, not \
                     just chunks)"
                        .to_owned(),
                ));
            }
            Some(false) => {}
        }
        // `origin_uri` feeds the ingestion record below, so take it before `cmd` moves into create.
        let origin_uri = cmd.origin_uri.clone().unwrap_or_default();

        // Block 0 lands via the ordinary create path — segmented ingest changes how the *rest* of
        // the body arrives, not how a resource is created. Auth, home resolution, and doc-type
        // defaults all come along with it.
        //
        // `segmented = true` is the ONE difference, and it is the whole point of W2 PR 1: the resource
        // is born `ingest_state = 'in_progress'`, so if this upload is killed before `finalize` it is
        // excluded from list and search rather than sitting there looking like a whole document. It
        // stays addressable by `show` (and resumable) throughout.
        //
        // `create_resource_unread`, not `create_resource_inner`: nothing reads the resource back
        // until the ingestion record below has passed its floor and landed (resource erasure spec
        // D13). The only read this door answers with is the landed-block set.
        // The per-resource source-provenance row is written at begin (design §4 point 4), floored,
        // on the create's own transaction — see `record_ingestion_source_in_tx`.
        let resource_id = self
            .create_resource_unread(
                cmd,
                Some(IngestionSource {
                    source_uri: &origin_uri,
                    source_hash: seg.source_hash.as_deref(),
                }),
            )
            .await?;

        let landed = Self::landed_blocks(&self.pool, resource_id).await?;
        Ok(CommandOutput::new(SegmentedBeginResponse {
            resource_id: resource_id.uuid(),
            // Client-side ingest-session id — see `SegmentedBeginResponse::correlation_id`'s doc
            // for why this is not yet threaded onto the server's event ledger.
            correlation_id: uuid::Uuid::now_v7(),
            blocks: landed.blocks,
            body_hash: landed.body_hash,
        }))
    }

    /// Append one segment to a resource whose block 0 already landed. Idempotent in the substrate
    /// on `(resource, seq, block merkle)` — re-appending an already-landed segment is a no-op that
    /// still returns the current landed set.
    ///
    /// `payload.chunks_packed` may be absent, in which case the backend chunks the segment text
    /// itself (the MCP surface has no embedder). `origin` attributes the emitted `block_created`
    /// event to the calling surface — a parameter, not a constant, because CLI, API, and MCP all
    /// reach this path.
    pub async fn append_block(
        &self,
        resource: ResourceId,
        payload: AppendBlockPayload,
        origin: Surface,
    ) -> Result<CommandOutput<BlocksResponse>, TemperError> {
        // Auth before any write (WS2): the write floor's pool-side fast-fail
        // (`modify_floor_fast_fail`), kept because this door prepares the block before its write
        // transaction opens — the prior block's breadcrumb read and, on the chunks-absent arm,
        // server-side chunking and (unless embedding is deferred) inline embedding. A caller the
        // floor refuses must get its answer (410 to a husk holder, else 403) before any of that
        // runs, and before the profile and emitter resolution below, which a refused principal
        // with no emitter would fail as a 500. The floor that binds the write runs again at the
        // head of the transaction below.
        self.modify_floor_fast_fail(resource).await?;
        // Then the payload's own integrity, before anything is prepared or written.
        validate_append(&payload)?;
        let owner = writes::resolve_profile(&self.pool, *self.profile_id)
            .await
            .map_err(api_err)?;
        let emitter = writes::resolve_emitter(&self.pool, owner, origin.marker())
            .await
            .map_err(api_err)?;

        // Bring-your-own chunks (the CLI) ride through verbatim — ONNX-free, `seq` authoritative
        // (`AppendParams.block.seq`), same no-embed path as create/update. Absent chunks (MCP, and
        // any programmatic client without an embedder) are chunked server-side, seeding the heading
        // breadcrumb from the prior block so `header_path` is continuous across the boundary.
        let mut block = match payload.chunks_packed.as_deref() {
            Some(packed) => {
                let chunks = unpack_incoming_chunks(packed)?;
                temper_substrate::content::prepare_block_from_chunks(
                    payload.seq as i32,
                    None,
                    chunks,
                )
            }
            None => {
                let breadcrumb =
                    temper_substrate::readback::trailing_breadcrumb(&self.pool, resource)
                        .await
                        .map_err(api_err)?;
                // The create path's predicate (`chunks.is_none() && !body.is_empty() &&
                // async_embed_enabled()`), reduced to its residual: this arm IS the chunks-absent
                // case, and `validate_append` already guaranteed non-empty content.
                let defer = crate::services::embed_service::async_embed_enabled();
                if defer {
                    temper_substrate::content::prepare_block_deferred_with_prefix(
                        payload.seq as i32,
                        None,
                        &payload.content,
                        &breadcrumb,
                    )
                } else {
                    temper_substrate::content::prepare_block_with_prefix(
                        payload.seq as i32,
                        None,
                        &payload.content,
                        &breadcrumb,
                    )
                    .map_err(api_err)?
                }
            }
        };
        // The segment's raw bytes (byte-exact after PR 2's non-normalizing segmenter) are stored
        // verbatim in kb_block_content. `payload.content` is the raw segment text on BOTH arms — the
        // chunks-packed (CLI) arm carries it alongside the packed chunks. An empty segment (which
        // `validate_append` already refuses) would store no bytes rather than an empty verbatim row —
        // the same "empty ⇒ no verbatim guarantee" invariant the create/update paths enforce.
        block.raw_text = (!payload.content.is_empty()).then(|| payload.content.clone());

        // The modify floor at the head of the append's own transaction (resource erasure spec
        // D13), so the check and the append cannot separate: an erasure or soft delete that landed
        // while the block was being prepared is answered here, and nothing is appended.
        let mut tx = self.begin_floored(resource).await?;
        writes::append_block_in_tx(
            &mut tx,
            writes::AppendParams {
                resource,
                block: &block,
                // Per-segment block provenance: the caller's declared sources are recorded against
                // this appended block (list position → accretion `seq`), the same projector path as
                // the create/update body sources. Empty = an un-attributed append.
                sources: incorporations_from_sources(&payload.sources),
                emitter,
            },
            EventContext::default(),
        )
        .await
        .map_err(append_err)?;
        tx.commit().await.map_err(tx_err)?;

        let landed = Self::landed_blocks(&self.pool, resource).await?;
        Ok(CommandOutput::new(landed))
    }

    /// Declare a segmented ingest complete: validates the landed block count + body merkle
    /// against the caller's expectation, then fires `resource_finalized`. `origin` attributes that
    /// event to the calling surface, as on [`Self::append_block`].
    pub async fn finalize_ingest(
        &self,
        resource: ResourceId,
        payload: FinalizePayload,
        origin: Surface,
    ) -> Result<CommandOutput<()>, TemperError> {
        // Auth before any write (WS2): the modify floor, at the head of the finalize's own
        // transaction (resource erasure spec D13), so the check and the finalize cannot separate.
        // No pool fast-fail: nothing runs before the transaction opens — the write-path policy
        // application already runs inside the finalize's transaction.
        let mut tx = self.begin_floored(resource).await?;
        // Resolved only after the floor admits, on the finalize's own transaction.
        let emitter = self.resolve_actor_in_tx(&mut tx, origin).await?;

        writes::finalize_ingest_in_tx(
            &mut tx,
            writes::FinalizeParams {
                resource,
                expected_blocks: payload.expected_blocks,
                expected_body_hash: payload.expected_body_hash,
                expected_content_hash: payload.expected_content_hash,
                emitter,
            },
        )
        .await
        .map_err(finalize_err)?;
        tx.commit().await.map_err(tx_err)?;

        Ok(CommandOutput::new(()))
    }

    /// The currently landed segment set for a resource, plus its live `body_hash` — backs the
    /// resume/progress read `GET /api/resources/{id}/blocks`. Takes no `origin`: it emits no event,
    /// so it resolves no emitter, and a parameter nothing consumes would be a lie.
    pub async fn list_blocks(
        &self,
        resource: ResourceId,
    ) -> Result<CommandOutput<BlocksResponse>, TemperError> {
        // Gated the same as append/finalize (not a general visibility passthrough): an
        // in-progress segmented ingest's landed-block set is caller-private until finalized.
        self.check_can_modify_next(resource.uuid()).await?;
        let landed = Self::landed_blocks(&self.pool, resource).await?;
        Ok(CommandOutput::new(landed))
    }
}

impl DbBackend {
    /// One candidate of [`Self::reblock_resources`]'s act arm: the modify floor at the head of
    /// the candidate's own transaction (resource erasure spec D13), then the shipped op on that
    /// transaction, then the commit — so the check and the re-block cannot separate.
    ///
    /// Every per-row answer is a receipt row. A floor refusal is `denied` whether the floor
    /// classified it `Forbidden` or `ResourceErased`: a 410 never rides inside a 200 batch. A
    /// fault — of the floor, the op or the commit — is the bounded `row_error`, and the
    /// transaction rolls back on drop. The one `Err` is the caller's emitter failing to resolve,
    /// which is a failed invocation (it describes the caller, not the row); `emitter` caches the
    /// resolution across candidates, and nothing resolves it before a floor has admitted.
    async fn reblock_candidate(
        &self,
        resource: ResourceId,
        emitter: &mut Option<EntityId>,
        origin: Surface,
        act_ctx: EventContext,
        correlation: temper_core::types::ids::CorrelationId,
    ) -> Result<ReblockOutcome, TemperError> {
        let id = resource.uuid();
        let mut tx = match self.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => return Ok(row_error(correlation, id, e)),
        };
        match write_floor::modify_floor_in_tx(&mut tx, self.profile_id, resource).await {
            Ok(()) => {}
            Err(TemperError::Forbidden | TemperError::ResourceErased(_)) => {
                // The refusal is a receipt row, but the candidate's transaction still ends here,
                // explicitly, so its row lock is not held across the next candidate's work.
                return Ok(write_floor::rollback_with(tx, ReblockOutcome::Denied).await);
            }
            Err(e) => return Ok(row_error(correlation, id, e)),
        }
        let emitter = match *emitter {
            Some(resolved) => resolved,
            None => {
                // On the candidate's own transaction, never the pool (see `begin_floored`).
                let resolved = self.resolve_actor_in_tx(&mut tx, origin).await?;
                *emitter = Some(resolved);
                resolved
            }
        };
        let outcome = match writes::reblock_resource_in_tx(
            &mut tx,
            writes::ReblockParams { resource, emitter },
            act_ctx,
        )
        .await
        {
            Ok(writes::ReblockOutcome::Reblocked { event }) => ReblockOutcome::Reblocked {
                event: event.uuid(),
            },
            Ok(writes::ReblockOutcome::NoOp) => ReblockOutcome::NoOp,
            Ok(writes::ReblockOutcome::Declined { reason }) => map_decline(reason),
            Err(e) => return Ok(row_error(correlation, id, e)),
        };
        match tx.commit().await {
            Ok(()) => Ok(outcome),
            Err(e) => Ok(row_error(correlation, id, e)),
        }
    }

    /// Structural validation for a keyed edge-owner write, applied BEFORE any fire so a refusal
    /// appends no ledger event — the error body is the record.
    ///
    /// The keyed write admits exactly one key — `anchored-at` (the span qualification's
    /// vocabulary) — and its rows carry declared structure: the value must be exactly
    /// `{"endpoint": "source"|"target", "address": "<resource-uuid>#<block-uuid>"}`, the named
    /// endpoint's side must be a resource (blocks live on `kb_resources` only — a cogmap or blob
    /// side carries nothing to anchor), and the address's resource half must BE that endpoint.
    ///
    /// The validation probes STRUCTURE only. It never asks whether the addressed block row
    /// exists, is live, or is visible: a write-time existence probe would be an existence
    /// oracle, and would fail writes whose target folds later anyway. Resolution is the read
    /// contract's to state. The value is stored verbatim — nothing here normalizes a spelling.
    ///
    /// A keyed write under the clustering `facet` key is refused outright: the facet verb owns
    /// that key and writes one row per inner key; a keyed single-row write under it would land
    /// the whole-object pre-grain shape the projector layer retired.
    async fn validate_keyed_edge_write(
        &self,
        conn: &mut sqlx::PgConnection,
        edge_id: uuid::Uuid,
        property_key: Option<&str>,
        value: &serde_json::Value,
    ) -> Result<(), TemperError> {
        use temper_core::types::facet_requests::{
            AnchorAddress, AnchoredAtEndpoint, ANCHORED_AT_PROPERTY_KEY,
        };
        let Some(key) = property_key else {
            return Ok(());
        };
        if key == "facet" {
            return Err(TemperError::BadRequest(
                "the clustering facet key rides the facet verb, which writes one row per \
                 inner key of the object"
                    .to_string(),
            ));
        }
        if key != ANCHORED_AT_PROPERTY_KEY {
            return Err(TemperError::BadRequest(format!(
                "the keyed edge write admits only \"{ANCHORED_AT_PROPERTY_KEY}\"; got \
                 \"{key}\" — ordinary edge facets ride the clustering facet verb"
            )));
        }

        let declared = format!(
            "an {ANCHORED_AT_PROPERTY_KEY} value must be exactly \
             {{\"endpoint\": \"source\"|\"target\", \"address\": \"<resource-uuid>#<block-uuid>\"}}"
        );
        let Some(obj) = value.as_object() else {
            return Err(TemperError::BadRequest(declared));
        };
        if obj.len() != 2 || !obj.contains_key("endpoint") || !obj.contains_key("address") {
            return Err(TemperError::BadRequest(declared));
        }
        let endpoint = obj["endpoint"]
            .as_str()
            .and_then(AnchoredAtEndpoint::parse)
            .ok_or_else(|| {
                TemperError::BadRequest(format!(
                    "an {ANCHORED_AT_PROPERTY_KEY} endpoint must be \"source\" or \"target\""
                ))
            })?;
        let address = obj["address"].as_str().ok_or_else(|| {
            TemperError::BadRequest(format!(
                "an {ANCHORED_AT_PROPERTY_KEY} address must be a \
                 \"<resource-uuid>#<block-uuid>\" string"
            ))
        })?;
        let Some(addr) = AnchorAddress::parse(address) else {
            return Err(TemperError::BadRequest(format!(
                "an {ANCHORED_AT_PROPERTY_KEY} address must be one canonical \
                 \"<resource-uuid>#<block-uuid>\" pair — exactly one '#', both halves bare \
                 lowercase uuids — got {address:?}"
            )));
        };

        // The named endpoint's own columns decide the side. `check_edge_mutable` has already
        // refused a missing or folded edge; the arm below keeps this sound standalone.
        let row = sqlx::query!(
            "SELECT source_table, source_id, target_table, target_id \
               FROM kb_edges WHERE id = $1",
            edge_id
        )
        .fetch_optional(&mut *conn)
        .await
        .map_err(api_err)?
        .ok_or_else(|| TemperError::NotFound(format!("edge {edge_id} not found")))?;
        let (side_table, side_id) = match endpoint {
            AnchoredAtEndpoint::Source => (row.source_table.as_str(), row.source_id),
            AnchoredAtEndpoint::Target => (row.target_table.as_str(), row.target_id),
        };
        if side_table != "kb_resources" {
            return Err(TemperError::BadRequest(format!(
                "the {} endpoint is a {side_table} row; blocks live on kb_resources only, so \
                 only a resource side is anchorable",
                endpoint.as_str()
            )));
        }
        if side_id != addr.resource {
            return Err(TemperError::BadRequest(format!(
                "the address's resource half must be the edge's {} endpoint id, got {}",
                endpoint.as_str(),
                addr.resource
            )));
        }
        Ok(())
    }
}

/// Pre-flight validation (FIX #3): every reconcile edge target must resolve to a kernel resource that
/// either already exists (the live slice) or is being created/kept this run (`request.entries`).
impl DbBackend {
    async fn preflight_validate_edge_targets(
        &self,
        cogmap_uuid: uuid::Uuid,
        request: &ReconcileCogmapRequest,
    ) -> Result<(), TemperError> {
        use std::collections::HashSet;

        let live = readback::kernel_slice(&self.pool, CogmapId::from(cogmap_uuid))
            .await
            .map_err(api_err)?;

        // The resolvable set: stable ids of live resources ∪ this request's entry ids (bare uuids
        // from the wire), so key on the inner uuid of the typed `resource_id`.
        let mut known: HashSet<uuid::Uuid> = HashSet::new();
        for r in &live {
            known.insert(r.resource_id.uuid());
        }
        for e in &request.entries {
            known.insert(e.id);
        }

        let unresolved = |id: uuid::Uuid| {
            TemperError::BadRequest(format!(
                "reconcile: edge target {id} resolves to no kernel resource"
            ))
        };

        // Every outgoing edge's target must resolve.
        for entry in &request.entries {
            for edge in &entry.edges {
                if !known.contains(&edge.to) {
                    return Err(unresolved(edge.to));
                }
            }
        }
        // Every fold_edges endpoint (both ends) must resolve.
        for t in &request.fold_edges {
            if !known.contains(&t.from) {
                return Err(unresolved(t.from));
            }
            if !known.contains(&t.to) {
                return Err(unresolved(t.to));
            }
        }
        Ok(())
    }
}

/// Map a `tx.commit()` error: a SERIALIZABLE serialization failure (SQLSTATE `40001`) is a concurrent-
/// reconcile conflict → retryable [`TemperError::Conflict`]; any other DB error is a 500 ([`api_err`]).
fn map_commit_err(e: sqlx::Error) -> TemperError {
    if let sqlx::Error::Database(db) = &e {
        if db.code().as_deref() == Some("40001") {
            return TemperError::Conflict(
                "reconcile conflicted with a concurrent run; retry".to_string(),
            );
        }
    }
    api_err(e)
}

/// Map a `set_facet_with` write error: a unique-violation (SQLSTATE `23505`, the
/// `uq_kb_properties_active` guard) means an active facet with this key is already set on the
/// resource → [`TemperError::Conflict`] (409), not a 500 — the caller must fold the prior facet
/// before re-setting (the steward's fold-then-set loop, D8). Any other error stays a 500
/// ([`api_err`]). The substrate write returns `anyhow::Error`, so the sqlx error is found by
/// walking the source chain rather than a single downcast.
fn map_facet_write_err(e: anyhow::Error) -> TemperError {
    conflict_if_unique_violation(
        e,
        "a facet with this key is already set on the resource; fold it before re-setting",
    )
}

/// The keyed verb's race arm: the unique-active index fired on a concurrently-asserted
/// identical row. A bare retry acks the surviving row (insert-if-not-live) — folding is
/// never part of this verb's remediation.
fn map_keyed_facet_write_err(e: anyhow::Error) -> TemperError {
    conflict_if_unique_violation(
        e,
        "an identical row was asserted concurrently; retry the write — it acks the existing row",
    )
}

fn conflict_if_unique_violation(e: anyhow::Error, conflict: &str) -> TemperError {
    for cause in e.chain() {
        if let Some(sqlx::Error::Database(db)) = cause.downcast_ref::<sqlx::Error>() {
            if db.code().as_deref() == Some("23505") {
                return TemperError::Conflict(conflict.to_string());
            }
        }
    }
    tx_err(e)
}

/// Map a `resource_finalize` write error, preserving its custom SQLSTATEs (W2 PR 5) so the caller gets
/// a client-actionable status **and a reconciliation path** instead of an opaque 500. Without this the
/// RAISE — wrapped in `anyhow` by the substrate write and flattened by [`api_err`] — surfaces as a
/// generic `Internal`, which the CLI cannot branch on and would resume into a loop. Walks the source
/// chain like [`map_facet_write_err`] (the sqlx error sits under `anyhow`'s `?`):
///   - `TF001`/`TF002` (block-count / body_hash merkle) → 409 `Conflict` — **RESUMABLE**: re-list and
///     append the gap, then re-finalize.
///   - `TF003` (raw-bytes integrity) → 422 [`TemperError::ContentIntegrity`] — **NOT resumable**: the
///     committed bytes are wrong and `block_append` refuses to overwrite a seq, so the caller must
///     discard the resource and re-upload.
///   - `TF004` (the ingest is `cancelled` or `abandoned`) → 409 [`TemperError::IngestEnded`] via
///     [`ingest_ended_conflict`] — **NOT resumable**: the ingest is terminal.
///
/// The RAISE messages are safe to surface (the caller's own state).
fn finalize_err(e: anyhow::Error) -> TemperError {
    for cause in e.chain() {
        if let Some(sqlx::Error::Database(db)) = cause.downcast_ref::<sqlx::Error>() {
            match db.code().as_deref() {
                Some("TF001") | Some("TF002") => {
                    return TemperError::Conflict(db.message().to_string())
                }
                Some("TF003") => return TemperError::ContentIntegrity(db.message().to_string()),
                Some("TF004") => return ingest_ended_conflict(db.message()),
                _ => {}
            }
        }
    }
    tx_err(e)
}

/// Map a `block_append` write error: `TF004` (the ingest is `cancelled` or `abandoned`) →
/// [`ingest_ended_conflict`]'s 409, everything else → [`tx_err`]. Walks the source chain like
/// [`finalize_err`].
fn append_err(e: anyhow::Error) -> TemperError {
    for cause in e.chain() {
        if let Some(sqlx::Error::Database(db)) = cause.downcast_ref::<sqlx::Error>() {
            if db.code().as_deref() == Some("TF004") {
                return ingest_ended_conflict(db.message());
            }
        }
    }
    tx_err(e)
}

/// The 409 for SQLSTATE `TF004`, raised by `resource_finalize` and `block_append` when the
/// resource's ingest is terminal (`cancelled` or `abandoned`, migration 20261003000110). Unlike
/// `TF001`/`TF002`'s 409 it is NOT resumable — no append or re-finalize can continue this ingest —
/// so it travels under its own code (`INGEST_ENDED`), which a resuming client branches on to drop
/// its resume record and start a new upload. The message says the same to a reader.
fn ingest_ended_conflict(message: &str) -> TemperError {
    TemperError::IngestEnded(format!(
        "{message} — the ingest has ended and is not resumable; start a new upload"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The union compares by JSON equality, as the wire's own `==` does: `1` and `1.0` are two
    /// members, `0.0` and `-0.0` one, and an object is itself whatever order its keys were sent in.
    #[test]
    fn a_union_keeps_order_and_json_equality() {
        let parse = |s: &str| serde_json::from_str::<serde_json::Value>(s).expect("json");
        let base = parse(r#"["b", "b", 1, 0.0, {"x": 1, "y": [1]}, null]"#);
        let incoming = parse(
            r#"[1.0, 1, -0.0, 0, "1", {"y": [1], "x": 1}, {"x": 1, "y": [1.0]}, null, [1], [1.0],
                [1], true, "a", "b", "a", 18446744073709551615, -1]"#,
        );
        let incoming = incoming.as_array().expect("a list");
        let union = union_list(Some(&base), incoming);
        assert_eq!(
            union,
            parse(
                r#"["b", "b", 1, 0.0, {"x": 1, "y": [1]}, null, 1.0, 0, "1", {"x": 1, "y": [1.0]},
                    [1], [1.0], true, "a", 18446744073709551615, -1]"#
            )
        );
        // The same answer as looking each member up in the list itself.
        let mut looked_up = base.as_array().expect("a list").clone();
        for item in incoming {
            if !looked_up.contains(item) {
                looked_up.push(item.clone());
            }
        }
        assert_eq!(union, serde_json::Value::Array(looked_up));
        assert_eq!(
            union_list(Some(&serde_json::json!("not a list")), &[]),
            serde_json::json!([])
        );
    }

    /// FAILS IF the union compares each member with every other: it runs under a writer lock, on a
    /// list as long as the caller likes. Comparisons are counted, never timed.
    #[test]
    fn a_union_does_not_compare_every_pair() {
        use std::cell::Cell;
        thread_local!(static COMPARED: Cell<usize> = const { Cell::new(0) });
        #[derive(Clone)]
        struct Counted(usize);
        impl PartialEq for Counted {
            fn eq(&self, other: &Self) -> bool {
                COMPARED.set(COMPARED.get() + 1);
                self.0 == other.0
            }
        }
        impl Eq for Counted {}
        impl std::hash::Hash for Counted {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                self.0.hash(state);
            }
        }
        const N: usize = 2_000;
        let stored: Vec<_> = (0..N).map(Counted).collect();
        let sent: Vec<_> = (N / 2..2 * N).map(Counted).collect();
        assert_eq!(union_in_order(&stored, &sent).len(), 2 * N);
        // Every pair would be about 3.6 million; a set compares about once per repeat.
        let compared = COMPARED.get();
        assert!(compared < 5 * N, "{compared} comparisons for {N} stored");
    }

    /// Resource create and update reach the wire through `tx_err` → [`api_err`]: an over-size
    /// open-meta value (`54000` from `uq_kb_properties_active`) must come back a `400`, not the
    /// `500` issue #1258 reported. Anything else keeps the `500` class.
    #[test]
    fn an_over_size_value_is_a_bad_request_at_the_write_bridge() {
        let e = anyhow::Error::from(crate::error::sqlstate_error(
            crate::error::PROGRAM_LIMIT_EXCEEDED,
        ))
        .context("fire_with: PropertyAssert");
        match tx_err(e) {
            TemperError::BadRequest(msg) => {
                assert_eq!(msg, crate::error::VALUE_TOO_LARGE_MESSAGE)
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
        assert!(matches!(
            api_err(crate::error::sqlstate_error("XX000")),
            TemperError::Api(_)
        ));
    }

    /// Ties [`ACT_SPAN_FIELDS`] to the attribute that actually builds the act spans.
    ///
    /// The constant existed to give the convention one definition, but nothing connected it to the
    /// eleven write commands that spelled the fields out for themselves — so it could have claimed a
    /// field no span carried, and the e2e gate (which asserts on fields it *finds*) would still have
    /// passed. Same defect `macro_declares_every_root_trace_field` closed for the root span.
    mod act_span_convention {
        use super::*;
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::layer::{Context, Layer};
        use tracing_subscriber::prelude::*;

        /// What a span's static metadata promises: its name, and the fields it declares.
        #[derive(Clone, Debug)]
        struct SpanShape {
            name: String,
            fields: Vec<String>,
        }

        /// Records the *declared* metadata of every span opened while it is installed — declared,
        /// not recorded, because a deferred field is `Empty` until something fills it and the
        /// question here is what the attribute promises.
        #[derive(Clone, Default)]
        struct DeclaredSpans(Arc<Mutex<Vec<SpanShape>>>);

        impl<S: tracing::Subscriber> Layer<S> for DeclaredSpans {
            fn on_new_span(
                &self,
                attrs: &tracing::span::Attributes<'_>,
                _id: &tracing::Id,
                _ctx: Context<'_, S>,
            ) {
                let metadata = attrs.metadata();
                self.0.lock().expect("not poisoned").push(SpanShape {
                    name: metadata.name().to_string(),
                    fields: metadata
                        .fields()
                        .iter()
                        .map(|field| field.name().to_string())
                        .collect(),
                });
            }
        }

        /// Stands in for a write command. The body is irrelevant; the attribute is the subject.
        /// The argument is named for what a real command carries — bodies, tokens, secrets — so the
        /// `skip_all` assertion below reads as the thing it is protecting.
        #[act_span]
        fn a_write_command(_secret: &str) {}

        #[test]
        fn act_span_declares_every_act_field() {
            let captured = DeclaredSpans::default();
            let subscriber = tracing_subscriber::registry().with(captured.clone());
            tracing::subscriber::with_default(subscriber, || a_write_command("hunter2"));

            let spans = captured.0.lock().expect("not poisoned");
            let act = spans
                .first()
                .expect("`#[act_span]` opened no span at all")
                .clone();
            let declared = &act.fields;

            for field in ACT_SPAN_FIELDS {
                assert!(
                    declared.iter().any(|d| d == field),
                    "`{field}` is in ACT_SPAN_FIELDS but `#[act_span]` does not declare it, so the \
                     convention names a field no act span carries. Declared: {declared:?}"
                );
            }

            // The span is named for the command, which is the whole reason this is an attribute
            // rather than a shared span-building function: `tracing` bakes the name into static
            // metadata, so one function would give all eleven commands one name.
            assert_eq!(
                act.name, "a_write_command",
                "the act span lost its per-command name"
            );

            // `skip_all` is folded into the macro precisely so it cannot be forgotten at a new call
            // site. Commands hold request bodies and secrets; `#[instrument]` records every argument
            // by default.
            assert!(
                !declared.iter().any(|d| d == "_secret"),
                "an argument reached the span's fields — `skip_all` is not in the expansion, and \
                 the next command to carry a token will log it. Declared: {declared:?}"
            );
        }
    }

    mod create_sources {
        use super::*;
        use temper_substrate::payloads::ProvenanceSource;

        fn body_with(content: &str, sources: Vec<ProvenanceSource>) -> BodyUpdate {
            let mut b = BodyUpdate::new(content.to_owned());
            b.sources = sources;
            b
        }

        #[test]
        fn synthesizes_remote_from_external_origin_when_no_declared_sources() {
            // The #352 default: a URL origin with a body but no explicit sources → one Remote row.
            let body = body_with("distilled body", vec![]);
            let out = create_sources(Some(&body), "https://Example.com/issue/42");
            assert_eq!(out.len(), 1);
            assert_eq!(
                out[0].source,
                ProvenanceSource::Remote("https://Example.com/issue/42".to_owned()),
                "origin URL carried verbatim; the projector normalizes the dedup key"
            );
            assert_eq!(out[0].seq, 0);
        }

        #[test]
        fn declared_sources_win_over_origin_default() {
            // Explicit `--sources` (here a resource ref) short-circuits — no Remote synthesized.
            let res = ProvenanceSource::Resource(uuid::Uuid::now_v7());
            let body = body_with("distilled body", vec![res.clone()]);
            let out = create_sources(Some(&body), "https://example.com/x");
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].source, res);
        }

        #[test]
        fn no_synthesis_for_internal_origin_scheme() {
            // MCP's default `mcp://agent/{uuid}` (and `kb://`/`temper://`) is not an external source.
            let body = body_with("body", vec![]);
            assert!(create_sources(Some(&body), "mcp://agent/abc").is_empty());
            assert!(create_sources(Some(&body), "kb://ctx/task/x").is_empty());
            assert!(create_sources(Some(&body), "").is_empty());
        }

        #[test]
        fn no_synthesis_without_a_body_block_to_attribute() {
            // A metadata-only create (no body / empty body) has no block to cite, so no provenance.
            assert!(create_sources(None, "https://example.com/x").is_empty());
            let empty = body_with("", vec![]);
            assert!(create_sources(Some(&empty), "https://example.com/x").is_empty());
        }
    }
}

/// The seam's two admin-only arms mint `SystemAdmin` from the classified caller: a machine is
/// refused even when the database would call its profile an admin, and an admin person still passes.
/// The machine here is `test_support::governed_machine_caller` — a boolean read would admit it, so
/// each machine assertion fails if its arm stops deciding through the type.
#[cfg(all(test, feature = "test-db"))]
mod admin_arm_tests;
