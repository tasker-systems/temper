//! Typed event payloads — the ledger's wire contract (2026-06-09 event-payload-formalization spec §3).
//!
//! One struct per event type; `fire()` serializes these into `kb_events.payload` and the SQL
//! `_project_<type>` halves read ONLY the payload. The boundary-shared types have been lifted to
//! temper-core (ids; and now `AgentAuthorship`/`ConfidenceBand`, re-exported below); the remaining
//! payload structs stay HERE as the substrate's wire contract, parity-shaped for a later temper-core
//! lift at convergence (same pattern as the local `EventKind`). The committed JSON-Schema snapshots
//! (tests/fixtures/payloads/) are the cross-system contract meanwhile.
//!
//! The exclusion rule: DERIVED STATE IS NEVER PAYLOAD. Embeddings (recomputed/copied; model identity
//! rides event metadata), block_body_hash / resource body_hash (merkles over carried chunk hashes),
//! and region readouts (centroid/cohesion/salience) are all derivable — the payload records inputs
//! and acts, never derivations.

use crate::affinity::EdgeKind;
use crate::content::PreparedBlock;
use crate::ids::{
    BlobId, BlockId, ChunkId, CogmapId, ContextId, DataArtifactId, EdgeId, EntityId, EventId,
    InvocationId, LensId, ProfileId, PropertyId, RegionId, ResourceId, ShapeId,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
// The erasure family's wire shapes live in temper-core (every wire type does); the ledger payloads
// below embed some of them, re-exported here so `payloads::` stays a complete vocabulary.
pub use temper_core::types::erasure::{
    ErasureAct, ErasureKind, ErasureMemberRefusalReason, ErasureMemberTable, ErasureTargetOutcome,
    RecordedRefusalReason, RedactedEventFields, ResourceErasureRefusalReason, RetainedCategory,
    RetentionCategory, ScrubFieldKind, ScrubbedField,
};
use temper_core::types::home::HomeAnchor;
use temper_core::types::property_owner::PropertyOwner;
use temper_core::types::slack::IdpRevocation;
use uuid::Uuid;

// ── shared shapes ───────────────────────────────────────────────────────────

/// A polymorphic anchor/endpoint reference. Serializes table names exactly as the DDL spells them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub enum AnchorTable {
    #[serde(rename = "kb_contexts")]
    Contexts,
    #[serde(rename = "kb_cogmaps")]
    Cogmaps,
    #[serde(rename = "kb_resources")]
    Resources,
    #[serde(rename = "kb_edges")]
    Edges,
    #[serde(rename = "kb_content_blocks")]
    ContentBlocks,
    #[serde(rename = "kb_teams")]
    Teams,
    #[serde(rename = "kb_profiles")]
    Profiles,
    #[serde(rename = "kb_connections")]
    Connections,
    #[serde(rename = "kb_machine_clients")]
    MachineClients,
    // A binary blob (D3): an edge ENDPOINT — the kb_edges endpoint CHECK admits 'kb_blobs' —
    // and, as the relationship payload's source/target, a participant of `relationship_asserted`.
    // Never an anchor: a blob is not a home for anything (properties, membership and region
    // CHECKs stay closed), which is why there is no `EdgeHome::Blob` beside `Context`/`Cogmap`.
    // Plain comment on purpose — a doc comment would split the flat enum into a oneOf branch and
    // reshape nine published payload schemas (see `Events` below).
    #[serde(rename = "kb_blobs")]
    Blobs,
    // An **event**, and the only variant that is never an *anchor*.
    //
    // It exists for one thing: `references`' `derived_from`, which is event-to-event lineage and
    // has no other representable target (`correlation_id` groups a multi-event act — it is the
    // wrong grain and cannot point in a direction). Nothing anchors ON an event, so this variant
    // must never reach `AnchorRef`; that is why there is no `AnchorRef::event` constructor beside
    // `resource`/`cogmap`/`context`/`edge`, and why `EventRef::derived_from` builds its
    // `RefTarget` directly.
    //
    // DELIBERATELY `//` AND NOT `///`. A doc comment on a variant makes schemars split it out of
    // the flat string enum into its own `oneOf` branch carrying this prose — which would change
    // the SHAPE of nine published payload schemas (the boot-seed stamps them into
    // `kb_event_types.payload_schema`), not just their value list, and stamp this paragraph into
    // prod's registry for nine event types that can never carry the variant. Measured, not
    // assumed: the regen emitted exactly that `oneOf` before this was changed back. Keep any
    // rationale for a variant of this enum as a plain comment.
    #[serde(rename = "kb_events")]
    Events,
}

impl AnchorTable {
    /// The DDL table name, exactly as the `#[serde(rename)]` above spells it.
    ///
    /// Exists because the authorization predicates take the table as a `&str`
    /// (`can(p_principal_table, …, p_subject_table, …)`, and hence
    /// `access_service::can_administer_grant`), and the admin ledger has to hand them one.
    /// Deliberately NOT `serde_json::to_string` — that yields a *quoted* `"kb_contexts"`, which
    /// matches no row, and it launders a typed enum through a string round-trip to reach a value
    /// the type already knows.
    ///
    /// No `_ =>` arm: a new variant must be a compile error here, not a silent wrong table name.
    /// `anchor_table_str_matches_the_serde_rename` pins the two spellings together.
    pub fn as_str(self) -> &'static str {
        match self {
            AnchorTable::Contexts => "kb_contexts",
            AnchorTable::Cogmaps => "kb_cogmaps",
            AnchorTable::Blobs => "kb_blobs",
            AnchorTable::Resources => "kb_resources",
            AnchorTable::Edges => "kb_edges",
            AnchorTable::ContentBlocks => "kb_content_blocks",
            AnchorTable::Teams => "kb_teams",
            AnchorTable::Profiles => "kb_profiles",
            AnchorTable::Connections => "kb_connections",
            AnchorTable::MachineClients => "kb_machine_clients",
            AnchorTable::Events => "kb_events",
        }
    }
}

impl From<HomeAnchor> for AnchorTable {
    fn from(a: HomeAnchor) -> Self {
        match a {
            HomeAnchor::Context(_) => AnchorTable::Contexts,
            HomeAnchor::Cogmap(_) => AnchorTable::Cogmaps,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct AnchorRef {
    pub table: AnchorTable,
    pub id: Uuid,
}

/// The `rel` vocabulary of `kb_events."references"`. The first three are the column's original
/// documented set; `Subject`/`Principal` are the admin-ledger extension (spec 2026-07-16 §5);
/// `Request` and `Erasure` belong to the erasure act. No CHECK constrains the column, so this enum
/// is the only enforcement — keep it exhaustive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefRel {
    /// **RESERVED AND UNCLAIMED — retired 2026-08-19, not activated.** Written by nothing, and
    /// deliberately so. Enrichment does NOT supersede: the external-emitters design's own model is
    /// *append-only refinement* (`kb_events` is append-only, so a refined radius cannot overwrite
    /// the coarse one), which is the opposite of supersession. An earlier sentence in that design
    /// claimed enrichment "activates all three" rels while describing only two; this variant was
    /// that sentence's third.
    ///
    /// Kept rather than deleted because a stored `"supersedes"` string that no longer decodes
    /// makes `admin_ledger_service::to_wire_page` fail the WHOLE page — one bad row would deny an
    /// entire audit read. Deleting it is cheap today (no row carries it) and buys nothing.
    ///
    /// **"Unused" here does not mean "available."** A future claimant must re-open the decision in
    /// `019f51e3-726b-75e3-ab55-0b80524073f2` ("`references` is either populated and consumed, or
    /// gone") rather than reading this silence as an invitation.
    #[serde(rename = "supersedes")]
    Supersedes,
    /// Event-to-event lineage. `correlation_id` cannot carry this: it is act-grain ("groups a
    /// multi-event act"), and it groups without pointing — lineage is directed.
    #[serde(rename = "derived_from")]
    DerivedFrom,
    #[serde(rename = "touches")]
    Touches,
    /// What the act was performed ON (the grant's subject, the machine provisioned).
    #[serde(rename = "subject")]
    Subject,
    /// WHO the act was performed FOR (the team granted, the profile promoted).
    #[serde(rename = "principal")]
    Principal,
    /// The erasure act's opaque request reference (erasure spec D1: one request, one
    /// operator, one reference; ruled 2026-09-09 that the reference is `references`
    /// apparatus, never payload). The target's `id` IS the reference — a token the
    /// operator's DSAR records mint. It addresses no row in any table: `kb_events` is
    /// spelled because the vocabulary demands a kind and the token's only ledger life is
    /// ON these events — match it, never resolve it.
    #[serde(rename = "request")]
    Request,
    /// One resource erasure a person erasure ran: the target is that resource erasure's event
    /// (`kb_events`), one reference per erasure, in the order the act ran them. Written only by
    /// SQL — the person-erasure writers (20261021100000 onward) build it in `principal_erased`'s
    /// references — so no Rust constructor exists; the variant is here so the ledger can DECODE
    /// what those writers already store, and an undecodable rel fails the whole admin-ledger page.
    ///
    /// **Not mirrored on the wire yet.** `temper_core`'s `LedgerRefRel` has no `erasure`, and
    /// `admin_ledger_service::reaches_the_wire` withholds it — see that function for why.
    #[serde(rename = "erasure")]
    Erasure,
}

/// `AnchorRef`'s wire shape inside `references`: `{kind, id}` rather than `{table, id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefTarget {
    pub kind: AnchorTable,
    pub id: Uuid,
}

impl From<AnchorRef> for RefTarget {
    fn from(a: AnchorRef) -> Self {
        RefTarget {
            kind: a.table,
            id: a.id,
        }
    }
}

/// One typed provenance pointer in `kb_events."references"`.
///
/// This is the admin ledger's ONLY read path. Admin events are NULL-anchored (the cognition
/// firewall), which makes them invisible to every anchor-scoped reader — so identity must live
/// here, where the GIN index (`idx_kb_events_references`) can find it and no cognition reader
/// looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRef {
    pub rel: RefRel,
    /// Spelled `target` with a `kind` field to match the column's documented shape.
    pub target: RefTarget,
}

impl EventRef {
    /// What the act was performed on.
    pub fn subject(target: impl Into<RefTarget>) -> Self {
        EventRef {
            rel: RefRel::Subject,
            target: target.into(),
        }
    }

    /// Who the act was performed for.
    pub fn principal(target: impl Into<RefTarget>) -> Self {
        EventRef {
            rel: RefRel::Principal,
            target: target.into(),
        }
    }

    /// Which event this one was derived from — the lineage link S4's enrichment needs.
    ///
    /// Takes an `EventId` rather than `impl Into<RefTarget>` on purpose: `derived_from`'s target is
    /// an event and nothing else, and the narrow signature is what makes that unforgeable at the
    /// call site. It also builds the `RefTarget` directly rather than going through `AnchorRef` —
    /// an event is never an *anchor*, so there is no `AnchorRef::event` for it to route through.
    pub fn derived_from(event: EventId) -> Self {
        EventRef {
            rel: RefRel::DerivedFrom,
            target: RefTarget {
                kind: AnchorTable::Events,
                id: event.uuid(),
            },
        }
    }
}

impl AnchorRef {
    pub fn resource(id: ResourceId) -> Self {
        AnchorRef {
            table: AnchorTable::Resources,
            id: id.uuid(),
        }
    }
    pub fn cogmap(id: CogmapId) -> Self {
        AnchorRef {
            table: AnchorTable::Cogmaps,
            id: id.uuid(),
        }
    }
    pub fn context(id: ContextId) -> Self {
        AnchorRef {
            table: AnchorTable::Contexts,
            id: id.uuid(),
        }
    }
    /// A **blob** as an edge endpoint — the `relationship_asserted` payload's source/target for a
    /// blob-related edge (D3). A blob is never a home and never a property owner: this constructor
    /// exists for the relation write path alone, which is why `PropertyOwner::from(AnchorRef)` and
    /// `_property_owner_anchor` have no blob arm to keep honest.
    pub fn blob(id: BlobId) -> Self {
        AnchorRef {
            table: AnchorTable::Blobs,
            id: id.uuid(),
        }
    }
    /// An **edge** as a property owner — the `owner` of a `property_asserted` / `property_set`
    /// payload whose facet hangs off a relationship rather than a resource
    /// (`kb_properties.owner_table = 'kb_edges'`, which the canonical DDL has always admitted).
    /// The event still anchors on a context or cogmap: `_property_owner_anchor` resolves it from
    /// the edge's own `home_anchor_*` columns.
    pub fn edge(id: EdgeId) -> Self {
        AnchorRef {
            table: AnchorTable::Edges,
            id: id.uuid(),
        }
    }
}

/// The one place a [`PropertyOwner`] becomes a payload `owner`. `PropertyOwner` is the *typed* owner
/// (exactly the two kinds the write path serves); `AnchorRef` is the *wire* owner (all nine anchor
/// tables). Mapping in one impl keeps the narrowing honest — a new `PropertyOwner` arm cannot reach
/// the wire without a match arm here.
impl From<PropertyOwner> for AnchorRef {
    fn from(owner: PropertyOwner) -> Self {
        match owner {
            PropertyOwner::Resource { id } => AnchorRef::resource(id),
            PropertyOwner::Edge { id } => AnchorRef::edge(id),
        }
    }
}

/// kb_edges.polarity. The projection's only non-parameter column today — carried explicitly so the
/// payload covers every projected column (spec §9 column-coverage obligation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub enum EdgePolarity {
    #[default]
    Forward,
    Inverse,
}

impl EdgePolarity {
    /// Parse a `polarity` SQL enum label into the typed polarity — used by synthesis to carry a
    /// production `kb_resource_edges.polarity` text value verbatim (§4). `None` for an unrecognized
    /// label (escalates at the call site).
    pub fn from_sql(s: &str) -> Option<Self> {
        match s {
            "forward" => Some(EdgePolarity::Forward),
            "inverse" => Some(EdgePolarity::Inverse),
            _ => None,
        }
    }
}

/// Content-addressed chunk reference: structure + hash, NEVER prose (CAS rule, spec §0.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ChunkManifest {
    pub chunk_id: ChunkId,
    pub chunk_index: i32,
    pub content_hash: String,
}

/// One block's manifest. `block_body_hash` deliberately absent — it is sha256(ordered chunk hashes),
/// derived in the projector (the derived-state rule applied to the spec's own §3 sketch).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct BlockManifest {
    pub block_id: BlockId,
    pub seq: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub chunks: Vec<ChunkManifest>,
    /// The ordered sources this block's content was incorporated from — recorded into
    /// `kb_block_provenance` by the projector. Empty (and skipped on the wire) for the
    /// scenario/charter paths; set by the resource create/update write path from the caller's sources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incorporated: Vec<Incorporation>,
}

impl From<&crate::content::PreparedChunk> for ChunkManifest {
    fn from(c: &crate::content::PreparedChunk) -> Self {
        ChunkManifest {
            chunk_id: c.chunk_id,
            chunk_index: c.chunk_index,
            content_hash: c.content_hash.clone(),
        }
    }
}

impl From<&PreparedBlock> for BlockManifest {
    fn from(b: &PreparedBlock) -> Self {
        BlockManifest {
            block_id: b.block_id,
            seq: b.seq,
            role: b.role.clone(),
            chunks: b
                .chunks
                .iter()
                .map(|c| ChunkManifest {
                    chunk_id: c.chunk_id,
                    chunk_index: c.chunk_index,
                    content_hash: c.content_hash.clone(),
                })
                .collect(),
            incorporated: b.incorporated.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct TelosManifest {
    pub resource_id: ResourceId,
    pub title: String,
    pub origin_uri: String,
    pub blocks: Vec<BlockManifest>,
}

// ── the content sidecar (NOT payload — persisted to the CAS, never on the ledger) ──

/// Either a fresh f32 vector (fire path) or pgvector's text form (replay path); the SQL projector
/// casts both. `None`/absent ⇒ NULL embedding (e.g. the pure-SQL 03_seed path; embed_chunks backfills).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EmbeddingRepr {
    Vector(Vec<f32>),
    Text(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkContent {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<EmbeddingRepr>,
    /// Production heading metadata (§8 carry-as-is): persisted onto `kb_chunks.header_path` /
    /// `heading_depth` by `_insert_chunk`, never part of the manifest/CAS hash. Skipped when absent
    /// (the scenario-authoring path) so the columns stay NULL exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading_depth: Option<i16>,
    /// sha256 of the model that produced [`Self::embedding`] — persisted onto
    /// `kb_chunks.embedded_with` by `_insert_chunk`, and the dirty flag the re-embed drain reads.
    ///
    /// **Declared by whoever produced the vector, never assumed by the receiver.** The CLI embeds
    /// client-side and its chunks are stored *verbatim*, so if the server stamped these with its own
    /// model identity it would be vouching for a vector it never computed — and an older CLI still
    /// POSTing fp32 vectors would have them silently marked current, which is the exact bug this
    /// column exists to make impossible.
    ///
    /// Absent ⇒ NULL ⇒ unknown provenance ⇒ **stale**, so the drain re-embeds it server-side. That is
    /// the safe default: a client that says nothing gets its work redone, not trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedded_with: Option<String>,
}

/// Insert one run of prepared chunks into a `{chunk_id: {content, embedding}}` sidecar map (keyed by
/// chunk id string — JSONB object keys are strings). The single place that maps a `PreparedChunk` to
/// its sidecar entry, shared by the block-iterating [`content_sidecar`] (create paths) and the
/// `block_mutated` fire arm (revise path) so the two can never disagree on the entry shape.
pub fn content_sidecar_chunks(
    map: &mut HashMap<String, ChunkContent>,
    chunks: &[crate::content::PreparedChunk],
) {
    for c in chunks {
        map.insert(
            c.chunk_id.to_string(),
            ChunkContent {
                content: c.content.clone(),
                // A deferred chunk (`embedding: None`) drops the sidecar `embedding` key entirely
                // (skip_serializing_if), which `_insert_chunk` reads as a NULL vector — the write-side
                // half of the async-embed path (issue #299). An embedded chunk carries its vector.
                embedding: c.embedding.clone().map(EmbeddingRepr::Vector),
                // Carried, not invented: whoever produced the vector already declared its model.
                embedded_with: c.embedded_with.clone(),
                header_path: c.header_path.clone(),
                heading_depth: c.heading_depth,
            },
        );
    }
}

/// Build the `{chunk_id: {content, embedding}}` sidecar `cogmap_genesis`/`resource_create` take as
/// `p_content`, over an ordered run of blocks.
pub fn content_sidecar(blocks: &[PreparedBlock]) -> HashMap<String, ChunkContent> {
    let mut map = HashMap::new();
    for b in blocks {
        content_sidecar_chunks(&mut map, &b.chunks);
    }
    map
}

/// One block's verbatim source bytes + their bare-hex sha256 — the value under a `__blocks` entry.
/// The projector stores this into `kb_block_content` (`content_hash` computed here so the DB never
/// re-derives it — the Rust `sha256_hex` is the byte-exact twin of the SQL `encode(sha256(…),'hex')`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockContent {
    pub content: String,
    pub content_hash: String,
}

impl BlockContent {
    /// Hash `raw` with the same function the chunk/body merkles use, so a block's stored `content_hash`
    /// byte-matches what PR 5's finalize integrity check and PR 4's readback expect.
    pub fn of(raw: &str) -> Self {
        BlockContent {
            content: raw.to_owned(),
            content_hash: crate::content::sha256_hex(raw),
        }
    }
}

/// The full content sidecar (`p_content`): the flat `{chunk_id: {...}}` chunk map, PLUS an optional
/// reserved `__blocks` key carrying each block's raw source bytes. The `__blocks` key is **extended
/// onto** the chunk map, never a reshape — the projectors read the sidecar only by keyed chunk-UUID
/// lookup and never iterate it, so an old projector simply never sees `__blocks` (both deploy-skew
/// directions safe, no shape-sniffing, no two-deploy split). See migration
/// `20260714000002_block_content_verbatim.sql`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ContentSidecar {
    #[serde(flatten)]
    pub chunks: HashMap<String, ChunkContent>,
    /// `{ <block-key>: {content, content_hash} }`. `<block-key>` is the block's **seq** on the
    /// create/append paths and its **block id** on the mutate path (the update path hardcodes seq 0
    /// and addresses blocks by id). Absent ⇒ no block carries verbatim bytes ⇒ the resource stays
    /// `body_storage = 'derived'`.
    #[serde(rename = "__blocks", default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<HashMap<String, BlockContent>>,
}

/// [`content_sidecar`] plus the reserved `__blocks` map keyed by block **seq** — the create/append
/// sidecar. A block whose `raw_text` is `None` (the charter/scenario paths) contributes no `__blocks`
/// entry; if no block carries bytes the `__blocks` key is omitted entirely (honest `derived`).
pub fn content_sidecar_with_blocks(blocks: &[PreparedBlock]) -> ContentSidecar {
    let chunks = content_sidecar(blocks);
    let mut raw: HashMap<String, BlockContent> = HashMap::new();
    for b in blocks {
        if let Some(text) = &b.raw_text {
            raw.insert(b.seq.to_string(), BlockContent::of(text));
        }
    }
    ContentSidecar {
        chunks,
        blocks: (!raw.is_empty()).then_some(raw),
    }
}

// ── the six live payloads ───────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct CogmapSeeded {
    pub cogmap_id: CogmapId,
    pub name: String,
    pub owner_profile_id: ProfileId,
    pub telos: TelosManifest,
}

/// `charter_set` payload — replace a cogmap's telos charter with this ordered role-tagged block set.
/// `blocks` is the same `BlockManifest` shape `CogmapSeeded::telos.blocks` carries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct CharterSet {
    pub cogmap_id: CogmapId,
    pub blocks: Vec<BlockManifest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ResourceCreated {
    pub resource_id: ResourceId,
    pub title: String,
    pub origin_uri: String,
    pub home: AnchorRef,
    pub owner_profile_id: ProfileId,
    /// The home's originator (§2: "carrying its current originator/owner"). Absent ⇒ the projector
    /// COALESCEs it to `owner_profile_id` (the scenario path, where originator≡owner). Synthesis sets
    /// it explicitly so a production row whose originator differs from its owner survives the carry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub originator_profile_id: Option<ProfileId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_type: Option<String>,
    pub blocks: Vec<BlockManifest>,
    /// This create OPENS a segmented ingest — block 0 has landed but the rest of the body has not, so
    /// `_project_resource_created` births the resource `ingest_state = 'in_progress'` and only
    /// `resource_finalize` may flip it to `complete`. `false` (the default) for every ordinary create,
    /// which is atomic and is therefore born complete.
    ///
    /// A plain flag, never content — it is safe in the ledger (the CAS rule bars only chunk prose and
    /// vectors). `skip_serializing_if` keeps an ordinary create's payload BYTE-IDENTICAL to today's, so
    /// the create-dedup precheck is untouched; and its absence is what makes an old app's payload read
    /// as `complete` on a new projector (`coalesce(…, false)`). Additive in both skew directions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub segmented: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct RelationshipAsserted {
    pub edge_id: EdgeId,
    pub source: AnchorRef,
    pub target: AnchorRef,
    pub edge_kind: EdgeKind,
    #[serde(default)]
    pub polarity: EdgePolarity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub weight: f64,
    pub home: AnchorRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct PropertyAsserted {
    pub property_id: PropertyId,
    pub owner: AnchorRef,
    pub property_key: String,
    pub value: serde_json::Value,
    pub weight: f64,
}

/// How a reader should select among a resource's artifacts of one family. The **closed** selection
/// vocabulary, and the only question a reader cannot function without: given a collection, which do
/// I take?
///
/// It deliberately carries no ordering (that is `precedence`) and no timing (that is the row's
/// `created` and its folded chain). Mixing those in was the earlier draft's mistake — an intent
/// that also implied an order would have two ways to say the same thing and they would disagree.
///
/// The SQL side enforces the same three terms with a CHECK constraint, so a caller that bypasses
/// this type still cannot store a fourth. Keep the `serde` renames pinned to that CHECK.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ArtifactIntent {
    /// Replaces earlier artifacts of its family. A reader takes the newest live `Current`.
    ///
    /// Note what this does NOT do: declaring `Current` does not itself fold anything. The writer
    /// still names what it supersedes, because the store cannot know whether this run replaces the
    /// last one — see `DataArtifactCommitted::supersedes`.
    Current,
    /// A peer in a series, not a replacement. A reader takes them all, ordered by `precedence`, and
    /// compares. Measurement runs live here.
    Member,
    /// Never auto-selected. Addressable by explicit reference only.
    Pinned,
}

/// The owner whose namespace a family name lives in. A bare `"query-plan"` is never a complete
/// reference; the pair `(kind_owner, artifact_kind)` is.
///
/// Registering a shape for a family validates the existing backlog and records a conformance
/// verdict against every artifact of that family — so under a flat namespace one tenant's
/// registration would stamp verdicts on another tenant's data, which it cannot even read.
/// Qualification makes that impossible by construction rather than by a resolution rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub enum KindOwner {
    #[serde(rename = "kb_profiles")]
    Profile(Uuid),
    #[serde(rename = "kb_teams")]
    Team(Uuid),
}

impl KindOwner {
    pub fn owner_table(&self) -> &'static str {
        match self {
            KindOwner::Profile(_) => "kb_profiles",
            KindOwner::Team(_) => "kb_teams",
        }
    }

    pub fn owner_id(&self) -> Uuid {
        match self {
            KindOwner::Profile(id) | KindOwner::Team(id) => *id,
        }
    }
}

/// Commit one data artifact to a resource (spec: resource-owned data artifacts, 2026-08-20).
///
/// **The body is NOT here, and that is the design.** The payload carries `content_hash`; the bytes
/// ride a sidecar into `kb_data_artifact_content` and are proved by that hash — the same shape
/// `kb_block_content` already uses, where replay re-supplies verbatim bytes rather than
/// reconstructing them from an event. Replay's purpose for the ledger is *provenance*: resources
/// are the replayable-difference core, and artifacts are event-sourced for governance and
/// consistency. Consequence: the ledger stays light regardless of artifact size.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct DataArtifactCommitted {
    /// Identity-as-input: minted by the caller and carried here so replay reproduces the same row
    /// id. `kb_data_artifacts.id` deliberately has no DEFAULT for this reason.
    pub artifact_id: DataArtifactId,
    pub resource_id: ResourceId,
    /// The namespace half of the family name. Resolved at COMMIT (defaulting from the owning
    /// resource's home) rather than at projection: a context's owner can change, so re-resolving
    /// during replay would qualify an old artifact with today's owner and break the byte-exact
    /// diff. Identity-as-input applies to the namespace too.
    pub kind_owner: KindOwner,
    /// The bare family name, qualified by `kind_owner`. Carries no implication that a shape has
    /// been registered — persistence never requires a prior declaration.
    pub artifact_kind: String,
    pub intent: ArtifactIntent,
    /// Ordering among peers. Meaningful for `Member`; carried for all so a reader never has to
    /// branch on intent to sort.
    pub precedence: f64,
    /// Bare sha256 hex of the content's raw bytes — the `sha256_hex` twin, exactly as
    /// `kb_block_content.content_hash`.
    pub content_hash: String,
    pub content_bytes: i64,
    /// The artifacts THIS one replaces, named explicitly by the writer.
    ///
    /// Empty is the common case and means "this replaces nothing". The store never infers
    /// supersession from recency, ordering or family: it cannot know whether run #2 supersedes run
    /// #1, and only the writer can. This field is that knowledge, made explicit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<DataArtifactId>,
}

/// Commit one blob (spec: binary blobs — external, content-addressed, related by edges,
/// 2026-09-01; D2/D4).
///
/// **The bytes are NOT here and never were** — stricter than `DataArtifactCommitted`, which
/// carries a JSONB sidecar: a blob's bytes live in external object storage at the
/// content-addressed pathname, so there is no sidecar at all and the ledger's business is
/// provenance only (`ledger-carries-hash-not-bytes`).
///
/// Deliberately divergent from `DataArtifactCommitted` (spec D10, declared not omitted): no
/// `intent` — a blob is addressed by id and its bytes are immutable, so there is no selection
/// question to answer; no `supersedes` — revision is a new blob plus relation re-pointing,
/// never a fold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct BlobCommitted {
    /// Identity-as-input: minted by the caller and carried here so replay reproduces the same
    /// row id. `kb_blobs.id` deliberately has no DEFAULT for this reason.
    pub blob_id: BlobId,
    /// The blob's home — polymorphic over `(kb_contexts, kb_cogmaps)`, carried resolved. A blob
    /// homed in a context or cogmap is visible to that home's readers
    /// (`blob-visibility-self-contained`); relations never widen this — the edge's home gates
    /// the edge, not the blob (spec D3).
    pub home: AnchorRef,
    /// The blob's owning profile (the homes row's owner), the `ResourceCreated` shape.
    pub owner_profile_id: ProfileId,
    /// The home's originator. Absent ⇒ the projector COALESCEs it to the owner
    /// (originator≡owner), the `ResourceCreated` pattern.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub originator_profile_id: Option<ProfileId>,
    /// Bare sha256 hex of the blob's raw bytes — the dedup key (`kb_blobs.content_hash` UNIQUE)
    /// and the erasure act's join key (its redacted set keys on content hash).
    pub content_hash: String,
    /// The content-addressed external path: `{hash[0:2]}/{hash}`. The SQL wrapper refuses a
    /// payload whose pathname is anything else — addressing is enforced, not assumed (D1).
    pub blob_pathname: String,
    /// The stored media type, allowlist-checked at commit; the refusal names the vocabulary (D9).
    pub content_type: String,
    /// Surfaced so a reader can decide whether to fetch. Never the bytes themselves.
    pub content_bytes: i64,
}

/// Strike one blob — the shared emptying act behind BOTH forms, the ordinary delete and
/// erasure (ruled 2026-09-06: one byte-fate, one emptied-row shape; the ledger alone tells
/// them apart). Identity-only, the `ResourceDeleted` shape: the event's envelope carries the
/// home (producing anchor), the actor (`emitter_entity_id`), and the time (`occurred_at`);
/// custody is derivable by replay from the persisted edges and the peers' homes, so it is
/// never stamped. `kb_events."references"` is erasure's apparatus and is never populated here.
///
/// The projection empties the row into the D5.2 shape — pathname/type/bytes nulled, the hash
/// and home and owner kept — so the row shape carries no marker of WHICH act emptied it, and
/// a re-commit of identical bytes into the same home mints a fresh row (the per-home UNIQUE
/// is partial on live rows). Attribution never breaks at a delete: `owner_profile_id`
/// survives; it dies only at erasure, by the pseudonym break, never by nulling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct BlobDeleted {
    pub blob_id: BlobId,
}

/// Erase one blob — the erasing acts' OWN strike vocabulary, fired through the SAME
/// `blob_delete` wrapper and `_project_blob_deleted` projector as [`BlobDeleted`] (ruled
/// 2026-09-06: the emptying shape and the byte fate are shared, the vocabulary never is). Both
/// erasing acts fire it: person erasure for the blobs homed in the subject's estate, resource
/// erasure for each related blob its operator lists. Identity-only, the exact `BlobDeleted`
/// shape: the envelope carries the home (producing anchor), the actor (`emitter_entity_id`),
/// and the time (`occurred_at`).
///
/// The row empties into the IDENTICAL D5.2 shape — there is deliberately no row-shape marker
/// of which act emptied it, and the ledger alone tells delete from erasure. This event's row
/// write breaks no attribution: under person erasure the pseudonym break does that. The hash
/// stays on the emptied row. Nothing refuses re-admission of the erased bytes: a later commit
/// of identical bytes is an ordinary write that mints a fresh live row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct BlobErased {
    pub blob_id: BlobId,
}

/// The conformance state of a data artifact against any shape declared for its family.
///
/// This is where `unchecked-never-reads-as-checked` gets its first purchase: the reader is told
/// "unchecked" rather than shown a field that is merely empty. Every retrieved artifact carries
/// this, so a reader never has to infer conformance from the absence of a verdict.
///
/// Until the shape registry exists (Beat D or later), every artifact is permanently
/// [`ShapeState::NeverDeclared`] — no shape has been registered for any family, so there is nothing
/// to conform to or diverge from. The SQL read functions hardcode `'never_declared'`; this enum
/// makes the value typed on the Rust side so a `""` or `NULL` is a decode error, not a silent
/// "looks fine."
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShapeState {
    /// No shape has been declared for this artifact's family. The artifact is useful and
    /// first-class; this state is not a degradation.
    NeverDeclared,
    /// A shape is in force for the artifact's family and the artifact conforms to it.
    DeclaredSatisfied,
    /// A shape is in force for the artifact's family and the artifact does not conform. In
    /// `advisory` mode the commit succeeds and is recorded as non-conforming; in `enforcing`
    /// mode the commit is refused and no artifact row is written.
    DeclaredNotSatisfied,
    /// A shape was registered for the artifact's family but the validation sweep has not yet
    /// reached this artifact. The reader is told "not yet checked" rather than shown an empty
    /// verdict field — `unchecked-never-reads-as-checked` gets no purchase here.
    ///
    /// It also means the shape in force cannot be compiled (malformed, or not a field
    /// tree): the commit is recorded without a verdict, under `enforcing` as under `advisory`,
    /// and the sweep skips it, so the artifact stays here until a steward amends the shape.
    DeclaredNotYetChecked,
}

/// The closed enforcement vocabulary (spec §6). A shape is `advisory` by default: a non-conforming
/// commit is recorded, never refused. An `enforcing` shape refuses a non-conforming commit and the
/// refusal carries what failed. The SQL CHECK constraint and the wrapper's refusal both name this
/// set; keep the `serde` renames pinned to the CHECK.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum EnforcementMode {
    /// Default. A non-conforming commit succeeds and is recorded as non-conforming.
    Advisory,
    /// A non-conforming commit is refused, and the refusal carries what failed.
    Enforcing,
}

/// Declare a shape for a data-artifact family within one home (spec: data-artifact shape registry,
/// 2026-08-21, §3–§4).
///
/// The shape is **homed polymorphically** over `(kb_contexts, kb_cogmaps)` and **keyed per home**,
/// not per owner: a shape declared in a context you cannot read must not verdict your data. The
/// `(home_anchor, kind_owner, artifact_kind)` triple is unique among non-folded rows, so the
/// shape in force is singular per family per home. Amending a shape folds the prior row and inserts
/// a new one; `shape_version` is the chain depth (assert/fold, the same revision pattern
/// `kb_data_artifacts` keeps).
///
/// The `schema` is a JSON Schema (draft 2020-12) validated Rust-side — there is no in-database
/// validator. `enforcement` carries the closed vocabulary the register closes over.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ShapeDeclared {
    /// Identity-as-input: minted by the caller and carried here so replay reproduces the same row
    /// id. `kb_data_artifact_shapes.id` deliberately has no DEFAULT for this reason.
    pub shape_id: ShapeId,
    /// The home the shape is declared in — polymorphic over `(kb_contexts, kb_cogmaps)`. A shape
    /// never verdicts data its declarer cannot read, because the home bounds the reach.
    pub home_anchor: AnchorRef,
    /// The namespace half of the family name, `(kind_owner, artifact_kind)`. Resolved by the SQL
    /// wrapper from the home when the caller names none (the same defaulting
    /// `_data_artifact_kind_owner` already does for commits), so replay never re-derives a
    /// namespace.
    pub kind_owner: KindOwner,
    /// The bare family name, qualified by `kind_owner`. Carries no implication that a shape has been
    /// registered — persistence never requires a prior declaration.
    pub artifact_kind: String,
    /// The JSON Schema (draft 2020-12) governing this family. Validated Rust-side.
    pub schema: serde_json::Value,
    /// Whether a non-conforming commit is refused (`enforcing`) or merely recorded (`advisory`).
    pub enforcement: EnforcementMode,
    /// The chain depth of the assert/fold lineage — 1 for the first declaration, N for the Nth
    /// amendment. A verdict recorded against a folded version stops matching, and the artifact
    /// reads as unchecked until reconciled.
    pub shape_version: i32,
}

/// Set a **single-valued** property (WS6 4c): the projection folds prior active rows for
/// `(owner, property_key)` then inserts this value, so the key holds exactly one current value (the
/// resource-frontmatter shape, where each managed/open key has one value). Distinct from
/// `PropertyAsserted` (append — the multi-valued facet shape, kept for `facet_set`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct PropertySet {
    pub property_id: PropertyId,
    pub owner: AnchorRef,
    pub property_key: String,
    pub value: serde_json::Value,
    pub weight: f64,
}

/// Retract one property row — the correction verb for edge-owned rows (`property_retracted`).
/// The payload is **owner-shaped**, never `edge_id`-spelled: the element trail matches
/// `edge_id`-carrying payloads and stays blind to property lifecycle exactly as it is for
/// `property_asserted`.
///
/// The row's id rides the payload (identity-as-input — the same id the assert payload carried),
/// so a replay retracts the same row every time. Ships permissive (no registry stamp, no schema
/// snapshot), the `property_set` precedent: typed struct, NULL `payload_schema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct PropertyRetracted {
    /// The owner the retraction is bound to — the retracting edge for this build. The
    /// projector's predicate is edge-bound to this owner; a foreign owner is indistinguishable
    /// from a missing row.
    pub owner: AnchorRef,
    /// The retracted row's id — the assert payload's own id, carried again so replay reproduces
    /// the fold exactly.
    pub property_id: PropertyId,
}

/// Unset one property KEY on a resource owner — the key-grain correction verb for
/// resource-owned rows (`property_unset`). Resource-owned rows are addressed BY KEY, never by
/// row id (they have no stable external id — the `facet_retract` door's refusal says exactly
/// this), so the payload carries `(owner, property_key)` and the projector folds every live
/// row for that key: the key vanishes from the projected meta, and a later `property_set`
/// re-creates it fresh. Permissive (NULL `payload_schema`), the `property_set` /
/// `property_retracted` precedent: typed struct, no registry schema stamp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct PropertyUnset {
    /// The owner the unset is bound to — `kb_resources` for this build. The projector's
    /// predicate is owner-bound to this ref, so a foreign owner folds nothing.
    pub owner: AnchorRef,
    /// The key whose live rows fold. Addressed by key, not by row id.
    pub property_key: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct LensWeights {
    pub express: f64,
    pub contains: f64,
    pub leads_to: f64,
    pub near: f64,
    pub prop: f64,
    /// The sparse exact-kNN cosine weight — the regime switch (spec §3.1). **Defaulted, not required:**
    /// `kb_events` is append-only, so the `lens_created` events for the pre-kernel lenses are immortal
    /// and carry no `cos` key. A required field would break `replay`'s round-trip through this struct
    /// on every one of them. The default (0.0) is exactly what those lenses ARE — declared-only.
    #[serde(default)]
    pub cos: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct SalienceWeights {
    pub telos: f64,
    #[serde(rename = "ref")]
    pub reference: f64,
    pub central: f64,
}

/// The kNN graph's construction params. Defaulted for the same append-only reason as
/// [`LensWeights::cos`], and to the same values the SQL columns default to — so a pre-kernel
/// `lens_created` event replays to exactly the row that already exists.
fn default_knn_k() -> u32 {
    12
}
fn default_cos_floor() -> f64 {
    0.55
}

/// The goal-liveness constants (spec §3.4) — a context's telos is the liveness-weighted centroid of
/// its goals, and these are the terms of that weighting.
///
/// Grouped rather than flattened onto [`LensCreated`] because they travel as one calibration, and
/// because they are read ONLY on the context branch of the telos: a cogmap declares its telos as a
/// charter resource and never consults them.
///
/// Defaulted as a whole (`#[serde(default)]` on the field) for the same append-only reason as
/// [`LensWeights::cos`]: `kb_events` is immutable, so every `lens_created` event written before T5
/// carries no `telos` key and must still round-trip through `replay`. The values below mirror the SQL
/// column defaults and `_project_lens_created`'s COALESCEs — one calibration, declared in three
/// places that must agree, so replaying an old event reproduces exactly the row that already exists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct TelosConstants {
    #[serde(default = "default_halflife_days")]
    pub halflife_days: f64,
    #[serde(default = "default_sw_in_progress")]
    pub sw_in_progress: f64,
    #[serde(default = "default_sw_backlog")]
    pub sw_backlog: f64,
    /// **Calibrated to 0.0**, and that is load-bearing rather than a rounding-down of 0.15. A positive
    /// weight here is summed over EVERY closed task under a goal, and closing a task *touches* it — so
    /// the decay term is ~1.0 for exactly the tasks that just finished. Measured on the @me/temper
    /// census the spec nominates as its fixture (§3.4, §5), 0.15 ranked the `Maintenance` goal (68
    /// done, 0 in progress) **first of 32**, above every arc under active development. Old completed
    /// work is history, not purpose.
    #[serde(default = "default_sw_done")]
    pub sw_done: f64,
    #[serde(default = "default_damper_paused")]
    pub damper_paused: f64,
    #[serde(default = "default_damper_completed")]
    pub damper_completed: f64,
    /// Cosine-distance threshold above which a telos move triggers a salience-only refresh — gate 1 of
    /// the two-clock trigger (spec §3.5).
    ///
    /// Small by design, and NOT a deadband against a noisy baseline: the telos is a liveness-weighted
    /// centroid, and a pure advance of wall-clock time scales every goal's liveness by one common
    /// factor, which cancels in the normalisation. So time alone cannot rotate the telos — drift is
    /// float noise until the goal census actually changes. Epsilon clears that noise and nothing more;
    /// widening it would only delay the refresh a closing task is supposed to trigger *now*.
    #[serde(default = "default_drift_epsilon")]
    pub drift_epsilon: f64,
}

fn default_halflife_days() -> f64 {
    30.0
}
fn default_sw_in_progress() -> f64 {
    1.0
}
fn default_sw_backlog() -> f64 {
    0.35
}
fn default_sw_done() -> f64 {
    0.0
}
fn default_damper_paused() -> f64 {
    0.3
}
fn default_damper_completed() -> f64 {
    0.4
}
fn default_drift_epsilon() -> f64 {
    1e-6
}

impl Default for TelosConstants {
    fn default() -> Self {
        TelosConstants {
            halflife_days: default_halflife_days(),
            sw_in_progress: default_sw_in_progress(),
            sw_backlog: default_sw_backlog(),
            sw_done: default_sw_done(),
            damper_paused: default_damper_paused(),
            damper_completed: default_damper_completed(),
            drift_epsilon: default_drift_epsilon(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct LensCreated {
    pub lens_id: LensId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cogmap_id: Option<CogmapId>,
    pub name: String,
    pub selection_kind: String,
    pub weights: LensWeights,
    pub salience: SalienceWeights,
    pub resolution: f64,
    #[serde(default = "default_knn_k")]
    pub knn_k: u32,
    #[serde(default = "default_cos_floor")]
    pub cos_floor: f64,
    #[serde(default)]
    pub telos: TelosConstants,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct RegionMaterialized {
    /// The anchor the regions were formed over — a context OR a cognitive map (spec §3.6 M2).
    /// Supersedes `cogmap_id`.
    pub home_anchor_table: AnchorTable,
    pub home_anchor_id: Uuid,
    /// VESTIGIAL, dual-written through the expand window. `kb_events` is APPEND-ONLY: every
    /// `region_materialized` event written before T3 carries this key and no anchor pair, and those
    /// rows are immortal. Keeping it written (and OPTIONAL, so a context act can omit it) is what lets
    /// the ledger probe in `replay::last_materialize_event` read old and new acts with one query.
    /// `None` for a context anchor. Do not read this in new code.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cogmap_id: Option<CogmapId>,
    pub lens_id: LensId,
    /// Max event id over the substrate at load time — the point-in-time the projection saw.
    pub watermark_event_id: EventId,
    /// The per-lens membership signature (sorted member-uuid join). Doubles as the drift-detection
    /// decision's persisted fingerprint artifact.
    pub membership_fingerprint: String,
    pub region_ids: Vec<RegionId>,
    /// **The telos as this act computed it** — `anchor_telos_embedding` rendered to pgvector's text
    /// form (the codebase's established vector round-trip; cf. `replay.rs`'s `embedding::text`).
    /// `_project_region_materialized` writes it to the anchor's `telos_centroid`, which is what T6's
    /// drift gate measures against.
    ///
    /// It rides the payload rather than being recomputed at projection time because the anchor tables
    /// are PROJECTIONS: replay must reproduce every column byte-for-byte. Liveness carries an
    /// `exp(−idle/halflife)` term, so a recompute under replay's later `now()` weights each goal
    /// differently in the ~16th digit — the centroid is mathematically invariant to that (the uniform
    /// factor cancels), but the float rounding is not PROVABLY identical after the cast to
    /// `vector(768)`. Replaying the recorded bytes has no float question at all. It is also the more
    /// honest record: the act asserts *at watermark W, this anchor's telos was V*.
    ///
    /// **Serialized even when `None`** — no `skip_serializing_if`. The projection distinguishes "key
    /// absent" (a pre-T6 event: leave the column alone) from "key present and null" (a context whose
    /// last live goal just closed: genuinely has no telos, snapshot NULL). Adding a skip here would
    /// collapse the two and pin a stale vector forever.
    #[serde(default)]
    pub telos_centroid: Option<String>,
}

/// The cheap clock's act (spec §3.5): an anchor's salience was recomputed against a moved telos,
/// **without** running formation.
///
/// It exists as an event for one reason: the telos snapshot it re-arms lives on a PROJECTION table, so
/// a direct write would make the anchor unreproducible under replay (exactly the hole T5 left on
/// `kb_contexts`, invisible only because that table is not in `PROJECTION_DUMPS`).
///
/// **Deliberately not a formation event.** `salience_refreshed` appears in neither `STRUCTURAL_EVENTS`
/// nor `CONTENT_EVENTS` (`replay.rs`), so `formation_touched_count_since` does not count it and the
/// cheap clock can never advance the threshold the expensive clock gates on. If it could, every closing
/// task would nudge the anchor toward the re-cluster the two clocks exist to avoid.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct SalienceRefreshed {
    pub home_anchor_table: AnchorTable,
    pub home_anchor_id: Uuid,
    pub lens_id: LensId,
    /// The telos this refresh re-armed the drift gate to — see [`RegionMaterialized::telos_centroid`].
    #[serde(default)]
    pub telos_centroid: Option<String>,
    /// How many live regions had their telos term and salience recomputed. Derived compute, recorded
    /// for audit; the region ROWS are re-provable by re-derivation, not replayed from here.
    pub regions_refreshed: i64,
}

// ── the designed-but-unbuilt families (schemas now, wiring later — spec §3) ──

/// Mirrors production `temper-core/src/types/relationship_events.rs` + `edge_id` (identity-as-input).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct RelationshipRetyped {
    pub edge_id: EdgeId,
    pub edge_kind: EdgeKind,
    pub polarity: EdgePolarity,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct RelationshipReweighted {
    pub edge_id: EdgeId,
    pub weight: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct RelationshipFolded {
    pub edge_id: EdgeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct RelationshipDecayed {
    pub edge_id: EdgeId,
    /// Multiplicative decay factor applied to the edge weight (0.0..1.0) — production's shape.
    pub factor: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct RelationshipCorrected {
    pub edge_id: EdgeId,
    /// Structured account of the wrongness — the scar (production's shape).
    pub scar: String,
}

// ── resource mutations (WS6 4c live write path) ──────────────────────────────

/// Soft-delete a resource — projection flips `is_active`. Identity-only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ResourceDeleted {
    pub resource_id: ResourceId,
}

/// Update mutable `kb_resources` columns. Each field is optional — absent ⇒ the projector COALESCEs to
/// the current value, so a partial update carries only what changed (`title`/`origin_uri` are the §9
/// invariants this covers; stage/mode/effort/doc_type live as properties, set via `facet_set`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ResourceUpdated {
    pub resource_id: ResourceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_uri: Option<String>,
}

/// Re-home a resource (context move) — re-point its single `kb_resource_homes` row to `home`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ResourceRehomed {
    pub resource_id: ResourceId,
    pub home: AnchorRef,
}

/// Reassign a resource's owner — set its home row's `owner_profile_id` to `to_profile_id`.
/// `from_profile_id` is recorded for the audit trail; the projector writes only the new owner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ResourceReassigned {
    pub resource_id: ResourceId,
    pub from_profile_id: ProfileId,
    pub to_profile_id: ProfileId,
}

/// Reassign a context's owner — set `kb_contexts.(owner_table, owner_id)` to the target.
/// Owner is polymorphic (`kb_profiles` | `kb_teams`), so both ends carry table + id.
/// `from_owner_*` is recorded for the audit trail; the projector writes only the new owner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ContextReassigned {
    pub context_id: ContextId,
    pub from_owner_table: String,
    pub from_owner_id: Uuid,
    pub to_owner_table: String,
    pub to_owner_id: Uuid,
}

/// Rename a context in place — set `kb_contexts.(name, slug)` to the target pair.
/// The owner is untouched; this moves the identity pair under the same, unchanged owner.
/// `from_name`/`from_slug` are recorded for the audit trail; the projector writes only the new
/// pair. That pair is not decoration: `kb_contexts` has **no `updated` column** and keeps no
/// before-image, so a rename bumps no row-level timestamp and the event trail is the entirety of
/// what makes a completed rename attributable. A payload carrying only `to_*` would leave nothing
/// on disk able to say what the context used to be called.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ContextRenamed {
    pub context_id: ContextId,
    pub from_name: String,
    pub from_slug: String,
    pub to_name: String,
    pub to_slug: String,
}

/// Retire a context in place — flip `kb_contexts.is_active` to false and mangle its slug so the
/// address frees for reuse. `from_slug`/`to_slug` are recorded for the audit trail; the projector
/// writes only `to_slug`. Carried for the same reason `ContextRenamed` carries its `from_*` fields:
/// `kb_contexts` has no `updated` column, so attributability rests entirely on the trail, not on
/// any before-image the row itself keeps.
///
/// No `name` field: retirement never touches the name. No `is_active` field: the event NAME
/// carries that (`context_retired` vs `context_restored`), and a payload that could disagree with
/// its own event type is a bug waiting to happen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ContextRetired {
    pub context_id: ContextId,
    pub from_slug: String,
    pub to_slug: String,
}

/// Restore a retired context in place — flip `kb_contexts.is_active` back to true and set the
/// slug to the re-derived address. The mirror of [`ContextRetired`]; see its doc comment for why
/// there is no `name` field and no `is_active` field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ContextRestored {
    pub context_id: ContextId,
    pub from_slug: String,
    pub to_slug: String,
}

// `ProvenanceSource` is the shared wire carrier — canonical home `temper_core::types::provenance`
// (CLAUDE.md: "the wire type lives in temper-core", the same chain as authorship below). Re-exported
// so substrate's `payloads::ProvenanceSource` users (`Incorporation`, `BlockProvenanceCorrected`, and
// the projectors) stay stable.
pub use temper_core::types::provenance::ProvenanceSource;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct Incorporation {
    pub source: ProvenanceSource,
    pub seq: i32,
}

/// Payload for the (now fired) `block_created` event — one appended segment.
/// The projector (`block_append` → `_project_blocks`) reads `resource_id` + the
/// single-block manifest; the content sidecar carries the chunk prose/embeddings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct BlockCreated {
    pub resource_id: ResourceId,
    pub block: BlockManifest,
}

/// Payload for `resource_finalized` — a segmented ingest declared complete.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ResourceFinalized {
    pub resource_id: ResourceId,
    pub expected_blocks: u32,
    pub expected_body_hash: String,
    /// Bare-hex sha256 of the full raw body, for the finalize integrity check (W2 PR 5). MUST be
    /// omitted from the JSON when absent: `resource_finalize` guards on `p_payload ?
    /// 'expected_content_hash'` (key **presence**), so a serialized `null` would wrongly trip the
    /// check for a `None` (MCP / legacy) caller. `skip_serializing_if` keeps the key absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_content_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct BlockMutated {
    pub block_id: BlockId,
    pub chunks: Vec<ChunkManifest>,
    #[serde(default)]
    pub incorporated: Vec<Incorporation>,
    /// Whole-body replace semantics: the revised text is the resource's ENTIRE new body, so the
    /// projector folds every sibling live block (their chunk generations retire; the folded rows
    /// keep revisions and provenance as ledger history). `false` — the serde default, so every
    /// pre-existing event replays identically — for a per-block revise (`content_block`
    /// addressing), where siblings are untouched. Absent from the payload JSON when `false` is
    /// meaningless to older readers either way: readers of `block_mutated` key on
    /// `block_id`/`chunks`, never on the absence of this key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replaces_body: bool,
}

/// Payload for `block_provenance_annotated` — attach provenance sources to an EXISTING block
/// without revising its content (issue #355). Carries only the block id + the ordered incorporation
/// list; the projector records them into `kb_block_provenance` via the same `_insert_block_provenance`
/// helper the create/revise paths use, but touches NO chunks — no re-chunk, no re-embed, no
/// `block_body_hash` recompute. `incorporated` is non-empty by construction (the `block_annotate`
/// write path rejects an empty list — an annotate with nothing to attribute is a caller error, not a
/// silent no-op).
///
/// Registered **permissive** (NULL `payload_schema`), like `resource_updated`/`invocation_closed`:
/// it is a post-canonical-seed event added by migration `20260710000001`, so it cannot join the
/// bootseed-stamped typed registry (that set is pinned to the immutable canonical-seed vocabulary via
/// `system.yaml`, and `TYPED_EVENT_NAMES` must equal it). The payload is instead validated Rust-side
/// through `verify_ledger_roundtrip`. The `JsonSchema` derive stays for parity with the other payload
/// structs even though no committed snapshot is stamped for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct BlockProvenanceAnnotated {
    pub block_id: BlockId,
    pub incorporated: Vec<Incorporation>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct BlockFolded {
    pub block_id: BlockId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct BlockProvenanceCorrected {
    pub block_id: BlockId,
    pub source: ProvenanceSource,
    pub scar: String,
}

/// Payload for `citation_audited` (Set 5, spec §4.1-4.2) — an auditor's signed verdict on one
/// `(block, source)` citation, appended to the immutable `kb_citation_audits` trail. No
/// supersession: a later audit never overwrites an earlier one, even an opposite-signed one
/// (spec §4.1).
///
/// `source` is the plain typed [`ProvenanceSource`], exactly like [`BlockProvenanceCorrected`]
/// above. Its derived `#[serde(tag = "kind", content = "value")]` shape is what
/// `_project_citation_audited` reads (`#>> '{source,kind}'` / `#>> '{source,value}'`), which is
/// in turn the shape `_insert_block_provenance` has always read
/// (`20260704000003_block_provenance_write_path.sql:29-30`). One spelling of a citation source
/// across Rust and SQL, so the two cannot drift.
///
/// `value` is the signed defensibility verdict, constrained to `[-1.0, 1.0]` by the table's CHECK
/// — the range is enforced in SQL, not here, so every writer (Rust, MCP, a future direct caller)
/// is held to it rather than only the ones that go through this struct.
///
/// Registered **permissive** (NULL `payload_schema`), like `block_provenance_annotated`: a
/// post-canonical-seed event added by migration `20260724000110`, so it is NOT in
/// [`TYPED_EVENT_NAMES`] and gets no committed JSON-Schema snapshot. Validated Rust-side through
/// [`verify_ledger_roundtrip`] instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct CitationAudited {
    pub block_id: BlockId,
    pub source: ProvenanceSource,
    pub value: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

// ── invocation envelope + agent-authorship payloads ─────────────────────────

// Per-act agent-authorship metadata — the canonical home is now `temper_core::types::authorship`
// (CLAUDE.md: "the wire type lives in temper-core"). Re-exported here so substrate's
// `payloads::{AgentAuthorship, ConfidenceBand}` call sites (events.rs `EventContext`, the metadata
// serialization, temper-agents) stay stable. Authorship rides `kb_events.metadata`, invisible to
// projections/affinity by construction.
pub use temper_core::types::authorship::{AgentAuthorship, ConfidenceBand};

/// Terminal disposition of an invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Completed,
    Failed,
    Abandoned,
}

/// `delegated_launch` payload — opens an invocation envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct DelegatedLaunch {
    pub invocation_id: InvocationId,
    pub trigger_kind: String,
    pub originating_cogmap_id: CogmapId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_cogmap_id: Option<CogmapId>,
    pub scoped_entity_id: EntityId,
}

/// `invocation_closed` payload — closes an invocation with a terminal outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct InvocationClosed {
    pub invocation_id: InvocationId,
    pub disposition: Disposition,
    #[serde(default)]
    pub outcome: serde_json::Value,
}

// ── admin-ledger payloads (spec 2026-07-16) ─────────────────────────────────
//
// NULL-anchored authority acts (the cognition firewall): they ride kb_events but no cognition
// reader consults them. Subjects are spelled `subject_table`/`subject_id` — NEVER `resource_id`/
// `owner`/`block_id`/`edge_id`, which `element_trail_*` match on by key shape (spec §5, tested).
// The SQL chokepoint that writes these lives in migration 20260717000030 (Task 5); these structs are
// the typed wire contract the SQL-built payloads are validated against by `verify_ledger_roundtrip`.

/// The four capability bits of a grant. Reused for `GrantCreated::previous`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct GrantCapabilities {
    pub can_read: bool,
    pub can_write: bool,
    pub can_delete: bool,
    pub can_grant: bool,
}

/// `grant_created` — a capability grant recorded on the admin ledger. Carries `previous` only when
/// the upsert replaced an existing grant (an upsert that changes capabilities returns inserted=false,
/// so the before/after is what makes a real authority change legible).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct GrantCreated {
    pub subject_table: AnchorTable,
    pub subject_id: Uuid,
    pub principal_table: AnchorTable,
    pub principal_id: Uuid,
    pub can_read: bool,
    pub can_write: bool,
    pub can_delete: bool,
    pub can_grant: bool,
    pub granted_by: ProfileId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<GrantCapabilities>,
}

/// `grant_revoked` — a capability revocation recorded on the admin ledger. The grant row is DELETEd
/// (it is the current-state projection); this event is the temporal record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct GrantRevoked {
    pub subject_table: AnchorTable,
    pub subject_id: Uuid,
    pub principal_table: AnchorTable,
    pub principal_id: Uuid,
    pub revoked_by: ProfileId,
}

/// `admin_ledger_opened` — the ledger's epoch marker. The time is the event's own `occurred_at`
/// (`ledger_epoch` reads it there); the payload carries only the human note that says why nothing
/// precedes it. No `opened_at` field — a timestamp in a payload duplicates `occurred_at` and this
/// module's rule is that derived/carried state (timestamps included) never lives in the payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct AdminLedgerOpened {
    pub note: String,
}

/// `slack_principal_disconnected` — the audit record of a Slack principal being unbound from a
/// temper profile. The subject is the **profile**, not the link: `AnchorTable` has no
/// `kb_profile_auth_links` variant, and the auth-link row is deleted by the same act that emits
/// this — so the row it describes no longer exists to point at. `disconnected_by` is the acting
/// profile; it EQUALS the subject on the self-serve arm and DIFFERS on the admin arm, and telling
/// those two apart is most of why this event is worth having.
///
/// `idp_revocation` carries what happened to the grant AT SLACK, because "the binding is gone" and
/// "the token is dead" are different facts and an offboarding auditor needs the second one. The
/// unbind commits regardless of the revoke outcome (the revoke is best-effort by design — Slack
/// being down must not block the only unbind lever), so without this field a disconnect performed
/// while Slack was unreachable would read, on the ledger, as indistinguishable from a clean one.
/// It is `temper_core`'s own three-state enum rather than a copy: the ledger and the HTTP surface
/// then cannot disagree about what `revoked` means.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct SlackPrincipalDisconnected {
    pub subject_table: AnchorTable,
    pub subject_id: Uuid,
    pub slack_principal_id: String,
    pub disconnected_by: ProfileId,
    pub idp_revocation: IdpRevocation,
}

/// `slack_vault_retire` — a system admin retiring the Slack link's vaulted grants after the
/// identity provider they came from was replaced. Each refresh token is revoked at the revocation
/// endpoint the admin names, and its vault row is then deleted; the identity bindings are kept.
///
/// `act` says which record this is. A `run_started` record is appended before the run sends any
/// token anywhere, so the ledger names the endpoint before the endpoint receives anything; it has
/// no subject. A `grant_retired` record is written by the same statement that deletes one vault
/// row, after the endpoint answered success for its token; its subject is the profile that held
/// the grant. Every record of one run shares the run's correlation id. No record carries a token
/// or a Slack principal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct SlackVaultRetire {
    pub act: SlackVaultRetireAct,
    /// `kb_profiles` on a `grant_retired` record; absent on `run_started`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_table: Option<AnchorTable>,
    /// The profile that held the grant, on a `grant_retired` record; absent on `run_started`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<Uuid>,
    /// The system admin running the retirement.
    pub actor: ProfileId,
    /// The revocation endpoint the tokens are sent to.
    pub revoke_url: String,
    /// The client id the revocations are made under.
    pub client_id: String,
    /// The run's cutoff, RFC 3339: only grants last sealed before it are retired.
    pub sealed_before: String,
    /// On `run_started`: how many grants were last sealed before the cutoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible: Option<u32>,
}

/// Which record of a vault retirement a [`SlackVaultRetire`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SlackVaultRetireAct {
    /// The run is about to send tokens to the endpoint.
    RunStarted,
    /// One grant's token was revoked and its vault row deleted.
    GrantRetired,
}

/// `principal_standing_changed` — one principal-admission transition (spec 2026-07-20 §10, D4).
///
/// ONE EVENT TYPE FOR ALL NINE ACTS, with the act in the payload. Nine types would mean nine
/// schema snapshots, nine registrations and nine roundtrip arms for a distinction already carried
/// in a field. The type boundary that IS worth drawing is standing-vs-governance, because that is
/// the boundary spec §2 separates: "may you act" and "may you govern" are two questions.
///
/// `prior` is `None` exactly once per principal — the `provision` that created them.
/// `actor` is `None` for the boot-seed genesis act and for backfilled rows: there is no actor to
/// name, and inventing one would put a fabricated attribution on the ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct PrincipalStandingChanged {
    pub subject_table: AnchorTable,
    pub subject_id: Uuid,
    pub act: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior: Option<String>,
    pub resulting: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// `principal_governance_changed` — a principal gained or lost the authority to change the rules
/// (spec 2026-07-20 D10).
///
/// Separate from `PrincipalStandingChanged` because governance is the separate question. A demote
/// fired as a consequence of `Revoke`/`Deactivate` emits BOTH events in the same transaction, and
/// the pair is what makes the causal story legible in the ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct PrincipalGovernanceChanged {
    pub subject_table: AnchorTable,
    pub subject_id: Uuid,
    /// `granted` | `revoked`.
    pub change: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

// ── the erasure act (spec 2026-08-31, D1/D6) ─────────────────────────────────

/// `principal_erased` — the ONE admin event of a completed erasure (erasure spec D1).
///
/// ONE TYPE for identity erasure and content erasure: the distinction rides the per-target
/// outcomes as data, never the type boundary — two types would cost the pairing (one request,
/// one operator, one reference) and double registration for no additional guarantee. The
/// subject is the PSEUDONYM the act itself broke; the event never re-identifies — no name, no
/// email, no case description. The request reference does not ride here: it lives on
/// `kb_events."references"`, the apparatus this act owns.
///
/// The redacted set is keyed on CONTENT HASH (D2) — never row ids, which would collide with
/// the trail functions' join-key shapes. The erased-content set (D4) rebuilds from these
/// payloads alone; it is a projection the replay diffs, and no write path consults it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct PrincipalErased {
    pub subject_table: AnchorTable,
    /// The pseudonym — `kb_profiles.id`. It survives; its identifying power does not (D5).
    pub subject_id: Uuid,
    /// The acting operator, distinguishable from the subject — self-serve vs administrative
    /// is a comparison the auditor needs. `None` only where no actor exists to name; inventing
    /// one would put a fabricated attribution on the ledger (the standing-event precedent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    /// The redacted set (D2): the content hashes whose projection rows this act emptied by
    /// hash. Bare sha256 hex, exactly as `content_hash` carries it — the key every reader
    /// already shares and no trail join-key shape can match. "Redacted" here means emptied by
    /// hash, never a ledger rewrite: the ledger paths this act rewrote are in `redacted_fields`
    /// below, and those of each estate resource on its own `resource_erased` record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redacted_hashes: Vec<String>,
    /// Per-target outcomes and the named remainder (D6's accepted-in-part arm): anything
    /// unhonourable is named here. Partial completion is data, never a silent success.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<ErasureTargetOutcome>,
    /// The estate the act reached (20261021100000, person-erasure design D1): the subject's @me
    /// contexts and their personal team's contexts, in id order. The redaction reads it back from
    /// here, so replay reaches the set live reached. Required, and written even when empty: the
    /// redaction raises without it, and no `principal_erased` predates it (the migration guards).
    pub estate_contexts: Vec<Uuid>,
    /// The resource erasures the act ran over the estate, in the order it ran them (D4).
    pub resource_erasures: Vec<EstateResourceErasureRef>,
    /// The estate's charters, emptied and held until map-grain erasure (D3).
    pub charters_held: Vec<Uuid>,
    /// The estate contexts' ledger copies of their names and slugs this act rewrote to the
    /// sentinels (20261022100000, R7): `context_renamed`, `context_retired` and
    /// `context_restored` paths, in the shape `resource_erased` uses. Paths only, never values.
    /// Required, and written even when empty: no `principal_erased` predates it (the migration
    /// guards).
    pub redacted_fields: Vec<RedactedEventFields>,
    /// The categories the deployment's retention policy kept (20261023100000, R4), as the policy
    /// stood when the act ran. The redaction reads them back from here, as it reads the estate, so
    /// replay keeps what live kept. Required, and written even when empty: no `principal_erased`
    /// predates it (the migration guards).
    pub retained: Vec<RetainedCategory>,
}

/// One resource erasure a person act ran: its subject and its `resource_erased` event. Keyed
/// `resource` and `event`, never `resource_id`: the completion payload carries no key the trail
/// functions join on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct EstateResourceErasureRef {
    pub resource: Uuid,
    pub event: Uuid,
    pub kind: EstateResourceErasureKind,
}

/// Whether that resource erasure was a first erasure or a completion pass (D2's `complete`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum EstateResourceErasureKind {
    Erasure,
    Completion,
}

/// The closed refusal vocabulary for `principal_erasure_refused` (erasure spec D6). No door
/// raises any principal refusal today: a non-admin is refused at the wire with no event, and a
/// re-erase is a no-op completion. The vocabulary stays registered because removing a value from
/// a closed vocabulary is not additive, and a ledger may already hold one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ErasureRefusalReason {
    /// Retired: no path raises it. A non-admin is refused at the wire with no event. The value
    /// stays registered because removing one from a closed vocabulary is not additive.
    Unauthorized,
    /// The scope cannot be honoured in full; the unhonourable part is named in `detail`
    /// (accepted-in-part lands here, never silent).
    UnhonourableScope,
    /// The system holds the data under an obligation, named in `detail`.
    IndependentObligation,
}

/// `principal_erasure_refused` — the negative face of the erasure act (erasure spec D6). No door
/// raises it today; the type stays registered so a ledger that holds one still reads and replays.
///
/// Same subject spelling as [`PrincipalErased`] (`subject_table` / `subject_id`, never the
/// trail's join-key shapes); the operator is distinguishable from the subject exactly as
/// there. One type with a reason code — three outcomes, not three types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct PrincipalErasureRefused {
    pub subject_table: AnchorTable,
    pub subject_id: Uuid,
    /// Who ATTEMPTED the erasure — an attempt leaves a trail too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    pub reason: ErasureRefusalReason,
    /// The named unhonourable part, or the obligation held — the reason's evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

// ── resource erasure (spec 2026-09-28, D1/D5/D11/D12) ─────────────────────────

/// `resource_erased` — the ONE admin event of a completed resource erasure (resource erasure
/// spec D1).
///
/// The subject is keyed `subject_table` / `subject_id`, NEVER `resource_id`:
/// `element_trail_node` joins on `payload->>'resource_id'`, and an admin payload never carries a
/// trail join-key shape, so the category firewall is not the only layer. The same rule keys
/// `folded_edges` (not `edge_id`) and `RedactedEventFields::event` (not `event_id`).
///
/// Two remainders, deliberately separate: `remainder` names what the act leaves untouched by
/// design (related blobs, derivers, cross-resource ledger text, shared remote-source URLs — D8),
/// and `ledger_remainder` names the ledger paths carrying the resource's content that the act has
/// not yet reached (D12: every one of them before sanctioned field redaction ships, none after
/// it): the resource's own trail, and, when it was ever a goal, the telos snapshots its current
/// home context recorded. The completion pass reads `ledger_remainder`, never `remainder`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ResourceErased {
    /// Always `kb_resources`.
    pub subject_table: AnchorTable,
    pub subject_id: Uuid,
    /// The acting system admin. `None` only where no actor exists to name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    /// The ledger paths this act redacted to their sentinels (D3). Empty until sanctioned field
    /// redaction ships (D12).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redacted_fields: Vec<RedactedEventFields>,
    /// The edges this act ended, each by its own `relationship_folded` event under the act's
    /// correlation id (D1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folded_edges: Vec<EdgeId>,
    /// Per-target outcomes, the principal act's template.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<ErasureTargetOutcome>,
    /// What the act names but does not touch, by design (D8). Never silent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remainder: Vec<ErasureTargetOutcome>,
    /// The ledger paths carrying the resource's content that the act has not reached yet (D12),
    /// in exactly the shape `redacted_fields` uses: its own trail's free text, and
    /// `telos_centroid` on its current home context's `region_materialized` /
    /// `salience_refreshed` events when it was ever a goal. The completion pass re-derives against the live ledger rather than
    /// trusting this list blindly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ledger_remainder: Vec<RedactedEventFields>,
}

/// `resource_erasure_refused` — the negative face of resource erasure and of the block history
/// scrub (resource erasure spec D5, D11). Keyed on the resource, spelled as [`ResourceErased`]
/// spells it: every reason is a fact about the resource, whichever act was refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ResourceErasureRefused {
    /// Always `kb_resources`.
    pub subject_table: AnchorTable,
    pub subject_id: Uuid,
    /// Who attempted the act.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    pub reason: RecordedRefusalReason,
    /// The reason's evidence, e.g. the task that owns map-grain charter erasure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Which act was refused. Absent means [`ErasureAct::Erasure`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act: Option<ErasureAct>,
    /// The blocks a refused block history scrub named. Carried here, never in `subject_ids` or
    /// `detail`; empty for an erasure refusal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Uuid>,
}

/// `block_history_scrubbed` — the remedy lighter than erasure (resource erasure spec D11): every
/// revision of each block but its current one, and every non-current chunk, emptied, on a LIVE
/// resource. CAS-only; it touches no ledger payload.
///
/// Keyed `subject_table` (`kb_content_blocks`) / `subject_ids`, never `block_id`:
/// `element_trail_node` joins on `payload->>'block_id'` (the D1 join-key rule).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct BlockHistoryScrubbed {
    /// Always `kb_content_blocks`.
    pub subject_table: AnchorTable,
    pub subject_ids: Vec<Uuid>,
    /// The acting system admin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    /// Per-block outcomes (revisions and chunks emptied).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<ErasureTargetOutcome>,
    /// True when the scrub also cancelled an in-flight ingest. Replay reads this to reproduce
    /// `ingest_state = 'cancelled'`; absent means the ingest state was untouched.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled_ingest: bool,
}

/// `resource_scrubbed` — the field scrub (field-grain scrub spec S1, S4): every prior value of a
/// resource's title, origin URI or one property family (or every family's prior history) redacted
/// from the ledger and the projection, on a resource that survives. The act is field-grain
/// despite the event's name: it never scrubs a whole resource, and never touches a block. With
/// `cleared`, today's value was cleared too, by ordinary events appended before this one in the
/// act's transaction.
///
/// Keyed `subject_table` (`kb_resources`) / `subject_id`, never `resource_id`, and the family by
/// `field.family`, never `event_id` (the D1 join-key rule). It never carries a top-level `owner`:
/// `_resource_erasure_trail_scope` joins on `payload->'owner'->>'id'`. Paths only, never values or
/// key text: the record of a redaction must not carry what was redacted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ResourceScrubbed {
    /// Always `kb_resources`.
    pub subject_table: AnchorTable,
    pub subject_id: Uuid,
    /// The acting system admin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    /// The field scrubbed, and the property family's handle when the field is one family.
    pub field: ScrubbedField,
    /// True when the act also cleared today's value. Absent means today's value was kept.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cleared: bool,
    /// The ledger paths this act redacted to their sentinels, in the shape `resource_erased` uses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redacted_fields: Vec<RedactedEventFields>,
}

/// `edge_erased` — one edge of an estate erased: a folded edge homed in a context of the person's
/// estate, every prior value of its free text on its own trail redacted to the sentinels. One
/// event per edge, category `admin`, NULL-anchored. It projects `kb_event_field_redactions` rows
/// under the `edge` authority, whose subject check reads the folded edge's home against
/// `_erasure_estate_contexts(estate_of)`.
///
/// Keyed `subject_table` (`kb_edges`) / `subject_id`, never `edge_id`, and the person by
/// `estate_of`, never `owner`: no key is a trail join-key shape (`edge_id`, `resource_id`,
/// `owner`, `source`, `target`, `block_id`), and `_edge_erasure_trail_scope` joins on `edge_id`
/// and `owner`. Paths only, never values: the record of a redaction must not carry what was
/// redacted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct EdgeErased {
    /// Always `kb_edges`.
    pub subject_table: AnchorTable,
    pub subject_id: Uuid,
    /// The acting system admin. `None` only where no actor exists to name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    /// The person whose estate homes the edge.
    pub estate_of: ProfileId,
    /// True when the act folded the edge itself, by a `relationship_folded` appended before this
    /// event in the act's transaction; false when the edge was already folded. The act always
    /// writes it; a reader takes an absent value as false.
    #[serde(default)]
    pub folded: bool,
    /// The ledger paths this act redacted to their sentinels, in the shape `resource_erased` uses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redacted_fields: Vec<RedactedEventFields>,
}

/// `erasure_declared` — an erasure declared: its kind, subject, request and manifest, the map of
/// every item it covers, and the holders who could read them. Projected into `kb_erasures`,
/// `kb_erasure_members`, `kb_erasure_former_holders` and, for an estate, `kb_erasure_estate_snapshots`.
///
/// The payload carries `erasure_id` because `_event_append` mints the event's own id and a payload
/// cannot name it. A map entry carries no status: an entry with `prior_erasure` and `prior_event`
/// is born `erased` (an earlier erasure already finished the item), and every other is born
/// `pending`.
///
/// `legacy` marks an erasure recorded from a door that names no erasure. A legacy declaration is
/// always of kind `resource` and carries no request, no manifest, no counts, no checksum and no
/// holders. Absent means false.
///
/// Erasure records are never redacted, and no key is a trail join key: an event is named by
/// `prior_event`, never `event_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ErasureDeclared {
    pub erasure_id: Uuid,
    pub kind: ErasureKind,
    /// The subject's table, as the DDL spells it: `kb_profiles` for an estate, `kb_resources` for
    /// a resource or a block erasure. Absent for a selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_table: Option<String>,
    /// The subject's id. Absent exactly when `subject_table` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<Uuid>,
    /// The declaring request's idempotency key. Absent only when `legacy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_ref: Option<Uuid>,
    /// The release semver of the erasure policy the erasure was declared under. Absent only when
    /// `legacy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_version: Option<String>,
    /// The sha256 (lowercase hex) of the canonical parsed erasure policy. Absent only when
    /// `legacy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<String>,
    /// Every item the erasure covers when declared, containers before the leaves they hold.
    pub map: Vec<ErasureMapEntry>,
    /// The declared member count per table, for an estate. Absent for a legacy erasure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<BTreeMap<ErasureMemberTable, u64>>,
    /// The map's checksum (`erasure_map_checksum`): carried by every non-legacy erasure and
    /// verified by the projector. Absent for a legacy erasure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    /// The profiles that held the erasure's items when it was declared. Empty for a legacy
    /// erasure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holders: Vec<Uuid>,
    /// True for an erasure recorded from a door that names no erasure. Absent means false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy: bool,
}

/// One item of an erasure's map, as `erasure_declared` declares it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ErasureMapEntry {
    pub table: ErasureMemberTable,
    pub id: Uuid,
    /// The container member (a context or a cogmap) of the same erasure that holds this item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ErasureMemberRef>,
    /// The earlier erasure that already finished this item. Present with `prior_event`, and the
    /// row is then born `erased`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_erasure: Option<Uuid>,
    /// The event that erased this item in the earlier erasure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_event: Option<Uuid>,
}

/// An item an erasure member names: its table, as the DDL spells it, and its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ErasureMemberRef {
    pub table: ErasureMemberTable,
    pub id: Uuid,
}

/// `erasure_member_arrived` — an item mapped into an erasure after its declaration, by the arrival
/// trigger, the closing survey or the straggler detector. Projected as a `late` member row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ErasureMemberArrived {
    pub erasure_id: Uuid,
    pub member: ErasureMemberRef,
    /// The container member of the same erasure that holds the item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ErasureMemberRef>,
    pub source: ErasureArrivalSource,
}

/// What found the item an [`ErasureMemberArrived`] record maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ErasureArrivalSource {
    /// The arrival trigger, as the item was written into the erasure's scope.
    Trigger,
    /// The closing survey, which seals the erasure's scope.
    ClosingSurvey,
    /// The straggler detector, after the scope was sealed.
    Straggler,
}

/// `erasure_scope_sealed` — the closing survey sealed an erasure's scope. A container erasure
/// cannot complete before it. Carries the count and the digest of the late members so far.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ErasureScopeSealed {
    pub erasure_id: Uuid,
    /// How many members arrived after the declaration.
    pub late_count: u64,
    /// The digest of the late members, taken over their `erasure_member_arrived` records.
    pub late_digest: String,
}

/// `erasure_reopened` — an item arrived after an erasure completed, so the completion no longer
/// holds. Its projector clears `kb_erasures.completed_event_id`, and completion runs again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ErasureReopened {
    pub erasure_id: Uuid,
    /// The `erasure_member_arrived` event that reopened the erasure.
    pub arrival_event: Uuid,
}

/// `erasure_batch_applied` — the drain's summary of one batch over one member table, and the
/// reaper's record of a `batch_fatal` item. NOT an authority: each erased item's authority is its
/// own event, named by `authority_event`. Projected as the refusals it records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ErasureBatchApplied {
    pub member_table: ErasureMemberTable,
    pub entries: Vec<ErasureBatchEntry>,
}

/// One item's outcome in an [`ErasureBatchApplied`] record. The outcome is the item's, written to
/// every open row of it, in every erasure `erasures` names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ErasureBatchEntry {
    /// The item's id, in the batch's member table.
    pub member: Uuid,
    /// The erasures whose open rows of the item the batch locked.
    pub erasures: Vec<Uuid>,
    pub outcome: ErasureBatchOutcome,
    /// The item's authorising event, when it was erased.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_event: Option<Uuid>,
    /// Why the item was set aside, when it was refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ErasureMemberRefusalReason>,
    /// The SQLSTATE of the error that refused the item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sqlstate: Option<String>,
    /// The routine that raised the refusal: a function name, never a message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine: Option<String>,
}

/// What a batch did with one item, in an [`ErasureBatchEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ErasureBatchOutcome {
    /// The item was erased, under its own authority event.
    Erased,
    /// The item was set aside with a reason.
    Refused,
}

/// `erasure_completed` — the completion step ran for an erasure: every member was closed and the
/// by-hash half applied. It may repeat, after an `erasure_reopened`; `kb_erasures` keeps the
/// latest. Carries the hashes the by-hash half redacted and the late-member digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ErasureCompleted {
    pub erasure_id: Uuid,
    /// The hashes the completion step redacted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redacted_hashes: Vec<String>,
    /// The digest of the late members, as `erasure_scope_sealed` takes it. Absent for an erasure
    /// that was never sealed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_digest: Option<String>,
}

/// `team_membership_changed` — one recorded write to `kb_team_members` (team-role rank spec C8,
/// "The event"). Written only by `_admin_team_membership_write`, in the same statement as the row.
///
/// ONE TYPE FOR ADD, CHANGE AND REMOVE, discriminated by which roles are present:
/// `previous_role` absent means the member was added, `role` absent means they were removed, both
/// present means the role changed. A change to the current role is not recorded at all.
///
/// The team is the event's `subject` reference and the member its `principal`. `actor` is absent
/// when the system acted (SAML reconcile); the event is then emitted by the `system` entity, never
/// by the member's, so the record does not reach the member through the actor axis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct TeamMembershipChanged {
    pub team_id: Uuid,
    pub profile_id: ProfileId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_role: Option<temper_core::types::team::TeamRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<temper_core::types::team::TeamRole>,
    /// The row's source: before the act for a change or remove, as written for an add.
    pub source: temper_core::types::team::TeamMemberSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    /// Who made the invitation, on `via = invitation` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invited_by: Option<ProfileId>,
    pub via: temper_core::types::team::MembershipVia,
    /// True only on an unguarded (SAML reconcile) write that left the team with no owner (spec C6,
    /// R8). Absent otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left_ownerless: bool,
}

/// `team_parent_link_changed` — a child team linked under, or detached from, a parent team
/// (team-authority fixes D3). Written only by `_admin_team_parent_link_write`, in the same statement
/// as the `kb_teams_parents` row.
///
/// A link is read reach: every member of the child reaches everything attached to the parent and
/// its ancestors. So who made a link, and who cut one, is an authority record like a membership
/// change. The parent is the event's `subject` reference and the child its `principal` reference; the
/// parent's managers read it on the subject axis. The personal-team trigger's structural link under
/// `temper-system` is a derived writer and is not recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct TeamParentLinkChanged {
    pub parent_team_id: Uuid,
    pub child_team_id: Uuid,
    pub act: TeamParentLinkAct,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
}

/// What happened to a [`TeamParentLinkChanged`] link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TeamParentLinkAct {
    /// The child was created under the parent.
    Linked,
    /// The parent's manager (or a system admin) detached the child.
    Unlinked,
}

/// `context_share_changed` — a context shared into, or unshared from, a team (#1522). Written only
/// by `_admin_context_share_write`, in the same statement as the `kb_team_contexts` row.
///
/// A share is read reach: every member of the team, and of every team beneath it, reads the context.
/// So who opened it, and who closed it, is an authority record like a grant. Both the context and
/// the team are `subject` references, so whoever administers either side reads it. An act that
/// changes nothing (sharing twice, unsharing what is not shared) is not recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ContextShareChanged {
    pub context_id: Uuid,
    pub team_id: Uuid,
    pub act: ContextShareAct,
    pub actor: ProfileId,
}

/// What happened to a [`ContextShareChanged`] share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ContextShareAct {
    /// The team gained read reach of the context.
    Shared,
    /// The team lost the read reach the share gave it.
    Unshared,
}

impl ContextShareAct {
    /// The word the payload and `_admin_context_share_write` spell this act with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Unshared => "unshared",
        }
    }
}

/// `cogmap_team_binding_changed` — a cognitive map bound to, or unbound from, a team (#1522).
/// Written only by `_admin_cogmap_team_binding_write`, in the same statement as the
/// `kb_team_cogmaps` row.
///
/// A binding is read reach, as a context share is, and one to an instance team also makes the map
/// admin-write. Both the map and the team are `subject` references. An act that changes nothing is
/// not recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct CogmapTeamBindingChanged {
    pub cogmap_id: Uuid,
    pub team_id: Uuid,
    pub act: CogmapTeamBindingAct,
    pub actor: ProfileId,
}

/// What happened to a [`CogmapTeamBindingChanged`] binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CogmapTeamBindingAct {
    /// The map was bound to the team.
    Bound,
    /// The map was unbound from the team.
    Unbound,
}

impl CogmapTeamBindingAct {
    /// The word the payload and `_admin_cogmap_team_binding_write` spell this act with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bound => "bound",
            Self::Unbound => "unbound",
        }
    }
}

/// `team_lifecycle_changed` — a team was created, soft-deleted, restored, had its slug renamed, or had
/// its `auto_join_role` changed (team DAG and lifecycle doors D8). Written only by
/// `_admin_team_lifecycle_write`, in the same statement as the `kb_teams` change (for `created`,
/// in the transaction that inserted the row).
///
/// Each act changes who reaches what: a restore revives every preserved row's reach, a rename
/// re-addresses every `+team/...` ref, an auto-join change enrols (or stops enrolling) every approved
/// profile. So each is an authority record like a parent link. The team is the event's `subject`
/// reference; its managers read it on the subject axis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct TeamLifecycleChanged {
    pub team_id: Uuid,
    pub act: TeamLifecycleAct,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    /// The value before the act: the old slug on `renamed`, the old `auto_join_role` on
    /// `auto_join_changed` (absent when it was unset). Absent on the other acts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The value after the act: the new slug on `renamed`, the new `auto_join_role` on
    /// `auto_join_changed` (absent when cleared). Absent on the other acts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

/// What happened to the team in a [`TeamLifecycleChanged`] record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TeamLifecycleAct {
    /// The team was created (by `create_team`, in its insert transaction).
    Created,
    /// The team was soft-deleted (`is_active = false`); every row is preserved.
    Deleted,
    /// A soft-deleted team was made live again; every preserved row confers again.
    Restored,
    /// The team's slug changed; `+old/...` refs stop resolving.
    Renamed,
    /// The team's `auto_join_role` was set, changed or cleared.
    AutoJoinChanged,
}

/// `saml_group_mapping_changed` — a SAML group mapping (`kb_saml_group_mappings`: an IdP's group
/// value conferring a role on a team) was created or removed by a system admin, or was elevated,
/// clamped or unclamped by a structural team act or a migration. `created` and `removed` are
/// written only by `_admin_saml_group_mapping_write`, in the same statement as the row; `elevated`
/// only by `_saml_mapping_elevations_record`; `clamped` and `unclamped` only by
/// `_saml_mappings_clamped_record`.
///
/// A mapping confers membership on every person the IdP asserts the group for, at each login's
/// reconcile, so who made one, and who removed one, is an authority record like a membership
/// change. The team is the event's `subject` reference. Removing a mapping deletes no membership:
/// the next reconcile of each member decides those.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct SamlGroupMappingChanged {
    pub act: SamlGroupMappingAct,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    /// The IdP whose assertions the mapping reads (`kb_saml_idp.idp_key`).
    pub idp_key: String,
    /// The asserted group value the mapping matches.
    pub group_value: String,
    pub team_id: Uuid,
    /// The role the mapping confers: as written on `created`, as it was on `removed`.
    pub role: temper_core::types::team::TeamRole,
    /// True on a `created` that needed the admin's explicit confirmation (an `owner` role, or an
    /// authoring role onto a team whose subtree, dead teams included, holds an auto-join team) and
    /// had it, and on every `adopted`. Absent otherwise. It records an admin's acknowledgement of a
    /// mapping's reach; it says nothing about any principal's standing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confirmed: bool,
    /// On `adopted`, the version of the migration that recorded the row as confirmed; on a
    /// `clamped` written by a migration, the version that recorded the clamp. Such a record has no
    /// person actor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration: Option<i64>,
}

/// What happened to the mapping in a [`SamlGroupMappingChanged`] record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SamlGroupMappingAct {
    /// The mapping was created.
    Created,
    /// The mapping was removed; the memberships it conferred were left in place.
    Removed,
    /// A mapping that already existed above the ceiling when the doors arrived, recorded as
    /// confirmed by the migration that introduced them (`migration` names it). No row changed.
    Adopted,
    /// A structural team act (a gating repoint, an attach, a reparent, setting auto-join, creating
    /// an auto-join team under a parent) put a pool beneath the team of an authoring-role mapping
    /// whose team held none, so the mapping now confers a role that the whole pool reads the
    /// material of. `actor` is the act's. No row changed and nothing was asked to confirm.
    Elevated,
    /// A mapping that asks for more than `watcher` on temper-system or the gating team, which an
    /// IdP group never confers there: the reconcile confers `watcher` instead, and a higher role on
    /// either team is a system admin's native act. Written by the migration that introduced the
    /// rule for each such row (`migration` names it, no person actor), and by a gating repoint for
    /// each such mapping onto the new gating team (`actor` is the repoint's). No row changed.
    Clamped,
    /// A gating repoint moved the gating team away from this mapping's team, which is an ordinary
    /// team again: the reconcile confers the mapping's own role there from each member's next login,
    /// where it conferred `watcher`. `actor` is the repoint's. No row changed.
    Unclamped,
}

/// `oidc_connector_changed` — the upstream OpenID Connect sign-in connector (`kb_oidc_idp`) was set
/// or removed by a system admin. Written only by `_admin_oidc_connector_write`, in the same
/// statement as the row.
///
/// A connector names the upstream `iss` for an instance running its own authorization server,
/// under which provider tag its subjects resolve, and which subjects' upstream email assertions are
/// believed. So each change is an authority record. The
/// record carries the row's values: as written on `set`, as they were on `removed`. It carries no
/// secret; the upstream client secret is held in the deployment's environment, never in the row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct OidcConnectorChanged {
    pub act: OidcConnectorAct,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
    /// The connector's key (`kb_oidc_idp.connector_key`).
    pub connector_key: String,
    /// The upstream issuer, exactly as an upstream `id_token` must carry it in `iss`.
    pub issuer: String,
    /// The client id this instance presents to the upstream.
    pub client_id: String,
    /// The provider tag the connector's subjects resolve under, equal to the deployment's
    /// `AUTH_PROVIDER_NAME` when written.
    pub provider_tag: String,
    /// The `sub` prefixes whose upstream `email_verified: true` is believed.
    pub verified_email_sub_prefixes: Vec<String>,
    /// Whether this is the active connector. At most one is.
    pub is_active: bool,
}

/// What happened to the connector in an [`OidcConnectorChanged`] record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OidcConnectorAct {
    /// The connector was created or changed; the record carries its values as written.
    Set,
    /// The connector was removed; the record carries its values as they were.
    Removed,
}

/// `team_public_within_changed` — a `public_within` row was opened, closed, lapsed or cascade-deleted.
/// The row lets the people under the anchor team read the team's owned contexts. Both the team (T)
/// and the anchor (A) are the event's `subject` references, so the managers of either side read it
/// on the subject axis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct TeamPublicWithinChanged {
    /// The team whose owned contexts the row opens (T).
    pub team_id: Uuid,
    /// The ancestor team whose subtree reads them (A).
    pub anchor_id: Uuid,
    pub act: PublicWithinAct,
    /// True when a system admin stood in for the anchor side.
    pub admin_act: bool,
    /// True when the row survives a pool team under the anchor (only an admin opens such a row).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_wide: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
}

/// What happened to the row in a [`TeamPublicWithinChanged`] record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PublicWithinAct {
    /// A manager of the team and a manager of the anchor (or an admin for it) opened the row.
    Opened,
    /// A manager of either side, or an admin, closed the row.
    Closed,
    /// The anchor stopped being an ancestor of the team by any path; the row was deleted and
    /// never revives.
    Lapsed,
    /// The team or the anchor was erased or hard-deleted, taking the row with it.
    CascadeDeleted,
}

/// `public_within_effect_changed` — a `public_within` row started or stopped conferring, without
/// being opened or closed. The cause is liveness (a team on the path was deleted or restored) or
/// policy (a forbid, the root's included, or a pool at the anchor). Both the team and the
/// anchor are `subject` references.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct PublicWithinEffectChanged {
    pub team_id: Uuid,
    pub anchor_id: Uuid,
    pub from: PublicWithinEffect,
    pub to: PublicWithinEffect,
    pub cause: PublicWithinCause,
    /// The admin event type of the act that caused the change, such as `team_lifecycle_changed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act: Option<String>,
    /// The correlation id shared by the causing act's records, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act_ref: Option<Uuid>,
}

/// Whether a `public_within` row confers, in a [`PublicWithinEffectChanged`] record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PublicWithinEffect {
    /// The row confers reading on the anchor's subtree.
    Effective,
    /// The row exists and confers nothing until its cause is undone.
    Dormant,
}

/// Why a row's effect changed, in a [`PublicWithinEffectChanged`] record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PublicWithinCause {
    /// The team, the anchor, or every live path between them, was soft-deleted or restored.
    Liveness,
    /// A forbid above the team (the root's included), or a pool at the anchor.
    Policy,
}

/// `public_within_policy_changed` — a team's forbid (`public_within_forbidden`) changed. A forbid
/// on the root (`temper-system`) is the instance-wide off: it makes every row confer nothing,
/// whether or not the team's tree is linked under the root. The record carries the team as its
/// `subject` reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct PublicWithinPolicyChanged {
    pub scope: PublicWithinPolicyScope,
    /// The team whose forbid changed.
    pub team_id: Uuid,
    /// The forbid before.
    pub from: bool,
    /// The value after.
    pub to: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<ProfileId>,
}

/// Which policy a [`PublicWithinPolicyChanged`] record is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PublicWithinPolicyScope {
    /// `kb_teams.public_within_forbidden`, set by the team's owner or an admin; on the root, by a
    /// system admin only.
    Team,
}

/// `subscription_delivery_disposed` — a steward's judgment on one routed event (S2 chunk C).
///
/// The disposition is an **act**, not a column write. `acted` cites what was authored; `declined`
/// records that the delivery was judged immaterial, *with* its reasoning and confidence — so a
/// decline is accountable and citable rather than a silent cursor bump. The delivery row's
/// `rationale`/`confidence` columns are a queryable projection of this payload, not a second
/// source of truth.
///
/// **The accountability carrier is the actor, not the envelope.** `decided_by_profile_id` is
/// always present; `decided_by_invocation_id` is present only when an agent acted for a cogmap,
/// because `kb_invocations.originating_cogmap_id` is `NOT NULL` and a `kb_contexts` or `kb_teams`
/// subscriber can never originate one. Requiring an envelope here would scope judgment to one of
/// the three subscriber kinds while reading as though it covered all of them — which is exactly
/// what the design said until the chunk C grounding pass caught it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct SubscriptionDeliveryDisposed {
    pub delivery_id: Uuid,
    pub subscription_id: Uuid,
    pub event_id: Uuid,
    /// `acted` | `declined`.
    pub disposition: String,
    /// Why. Required — a disposition without reasoning is the silent cursor bump this event type
    /// exists to prevent.
    pub rationale: String,
    /// The judgment's confidence in `[0,1]`.
    pub confidence: f64,
    pub decided_by_profile_id: ProfileId,
    /// Present only when an agent acted for a cogmap; `None` for a human disposition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by_invocation_id: Option<Uuid>,
}

/// One attribution row a re-block writes — the DELTA, never a re-listing.
///
/// `source` + `seq` mirror [`Incorporation`] (the `kb_block_provenance`
/// `(block_id, source_kind, source_id, contributed_by_event_id)` UNIQUE grain carries the event
/// id; `seq` is the accretion order). `carried` is the load-bearing marking: `false` for a merge
/// union (the content IS in the block, so the attribution is direct), `true` for a split copy —
/// the same source attributed to a block that holds only PART of the content it once covered,
/// distinguishable at row grain from asserted attribution and never readable as direct.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ReblockAttribution {
    pub source: ProvenanceSource,
    pub seq: i32,
    pub carried: bool,
}

/// One block a re-block CREATES: fresh identity, a slot in the new partition, and its
/// chunk assignments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ReblockCreatedBlock {
    /// Identity-as-input: minted by the operation and carried here so replay reproduces the
    /// same row id (`kb_content_blocks.id` carries a column DEFAULT, but a re-partition's block
    /// identity is chosen by the op, never minted by the projector — the create-path
    /// identity-as-input rule applied to an existing table).
    pub block_id: BlockId,
    /// The block's position in the NEW partition.
    pub seq: i32,
    /// The chunk assignments for this block, in order. SHAPE-DEPENDENT: on the shipped op shape
    /// these are EXISTING chunk rows reassigned — chunks are never inserted, deleted, or rewritten
    /// by a re-block, the `content_hash` here must equal the live row's, and the embedding rides
    /// the row through the reparent untouched. On the whole-body replace shape
    /// (`ResourceReblocked::replaces_body`) these are NEW chunk ids minted by the operation, with
    /// their content/embedding riding the sidecar map (the `block_mutate` posture) — the same
    /// manifest field carries both, discriminated by the marker. The projector derives the block's
    /// `block_body_hash` from these ordered hashes, the create-path derivation.
    pub chunks: Vec<ChunkManifest>,
    /// The attribution DELTA to write for this block. Deliberately never re-lists sources
    /// already on a kept row: the survivor's own provenance rides along untouched, and
    /// re-inserting it under a new `contributed_by_event_id` would double-count it in every
    /// standing read. Empty for an unattributed block.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attribution: Vec<ReblockAttribution>,
}

/// One block a re-block KEEPS: the row survives with its content, chunks, and provenance
/// untouched — only its `seq` may move (the projector applies the move only when it changed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ReblockKeptBlock {
    pub block_id: BlockId,
    /// The block's position in the NEW partition.
    pub seq: i32,
    /// NEW assertions only — the delta this event writes onto the survivor. Deliberately never a
    /// re-listing of the survivor's OWN rows (those ride along untouched; re-inserting them under
    /// a new `contributed_by_event_id` would double-count them in every standing read): this list
    /// carries the populations the replace-shaped partition adds — caller whole-body sources
    /// (appended across events, the same semantic as `block_mutate`'s incorporated rows and the
    /// annotate path) and absorbed unions from folded duplicates (skipping sources the survivor
    /// already holds). Empty for a kept block with nothing new to assert.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attribution: Vec<ReblockAttribution>,
}

/// `resource_reblocked` — re-cut one resource's blocks along section boundaries (the re-block
/// substrate, task 2026-09-04).
///
/// The manifest IS the operation: the mapping rides in the payload and replay re-derives
/// nothing. Three arms, mutually exhaustive over the resource's incumbent live blocks —
/// `folded` (superseded in place, history intact), `created` (fresh blocks holding
/// reassigned EXISTING chunks), and `kept` (rows that already carry exactly one section's
/// content, named by derived-hash identity, never by a heuristic). Pure metadata: no content
/// rewrite, no re-embed — `body = concat(blocks ORDER BY seq)` composes identically before
/// and after, which is the invariant the payload exists to preserve.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
pub struct ResourceReblocked {
    pub resource_id: ResourceId,
    /// The blocks the partition creates, in seq order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created: Vec<ReblockCreatedBlock>,
    /// The incumbent rows that survive unchanged (up to an explicit seq move).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<ReblockKeptBlock>,
    /// The incumbent rows the partition supersedes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folded: Vec<BlockId>,
    /// Whole-body replace semantics (the update path's arm): the sections chunk the caller's NEW
    /// body, the created blocks MINT their chunks (the content sidecar carries them — the
    /// reparent-only premise does not hold), and folded incumbents' chunk generations retire.
    /// `false` — the serde default, so every pre-existing event replays identically — for the
    /// shipped op shape: created blocks reparent EXISTING CAS rows and nothing is inserted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replaces_body: bool,
    /// Where each folded incumbent's content went — the per-folded-id disposition map (the
    /// defined-dangling-state design, D-D2). `folded` records WHICH blocks the partition
    /// supersedes; this map records what a dangling read may name as successors, captured HERE
    /// because the manifest alone cannot resolve them (a folded block absorbed into a kept
    /// block can leave no trace in the payload). Both arms populate it; a folded id absent
    /// from it (pre-map events, `charter_set`, historical `block_mutated` replaces-body folds)
    /// is the defined `unrecorded` disposition on every reading surface — never a guess.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dispositions: BTreeMap<BlockId, FoldDisposition>,
}

/// The per-folded-id disposition map (D-D2) — a [`BTreeMap`] so event bytes serialize
/// deterministically ([`BlockId`] is `Ord`). Carried by `ResourceReblocked`; the dangling
/// read's folded envelope re-exports the same shape.
pub type FoldDispositions = BTreeMap<BlockId, FoldDisposition>;

/// One folded incumbent's content disposition (D-D2), recorded at computation time while the
/// fold logic still knows the mapping. Resolved read-path only: a dangling read walks the
/// folded row's `last_event_id` to the fold event and reads this map — no successor pointer
/// is born on block rows, and the ledger stays the authority.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "scenario-schema", derive(schemars::JsonSchema))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FoldDisposition {
    /// Content locatable in surviving blocks: every section holding the incumbent's FULL
    /// chunk-hash multiset names its block under `absorbers` (kept AND created — on the
    /// whole-body path a rewritten-away incumbent is absorbed into a freshly minted section,
    /// so created absorbers are the common case); every further section holding a strict
    /// subset names its block under `carried`. Absorbers can legitimately be empty: content
    /// spread across section boundaries may live everywhere in part and nowhere in whole.
    Located {
        /// Surviving blocks whose section contains the incumbent's full chunk-hash multiset.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        absorbers: Vec<BlockId>,
        /// Surviving blocks holding only part of the incumbent's content.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        carried: Vec<BlockId>,
    },
    /// Nothing locatable: the incumbent had no current chunks, or its chunk hashes appear in
    /// no section of the new partition. A named arm, never an inference — its provenance rows
    /// stay history on the folded row, and no successor is named.
    ContentGone,
}

impl FoldDisposition {
    /// The disposition from computed geometry: full-multiset homes name absorbers, partial
    /// copies name carries — and when NOTHING is locatable in any section (no chunks at all,
    /// or the caller deleted the content), the content-gone arm. Never a `Located` with
    /// nothing in it: an empty envelope would be a guess wearing Located's name.
    pub(crate) fn from_geometry(absorbers: Vec<BlockId>, carried: Vec<BlockId>) -> Self {
        if absorbers.is_empty() && carried.is_empty() {
            Self::ContentGone
        } else {
            Self::Located { absorbers, carried }
        }
    }
}

/// The typed event names — the registry-stamping and snapshot surfaces iterate this.
pub const TYPED_EVENT_NAMES: [&str; 52] = [
    "cogmap_seeded",
    "resource_created",
    "relationship_asserted",
    "property_asserted",
    "lens_created",
    "region_materialized",
    "relationship_retyped",
    "relationship_reweighted",
    "relationship_folded",
    "relationship_decayed",
    "relationship_corrected",
    "block_created",
    "block_mutated",
    "block_folded",
    "block_provenance_corrected",
    "admin_ledger_opened",
    "grant_created",
    "grant_revoked",
    "slack_principal_disconnected",
    "slack_vault_retire",
    "principal_standing_changed",
    "principal_governance_changed",
    "subscription_delivery_disposed",
    "data_artifact_committed",
    "shape_declared",
    "blob_committed",
    "resource_reblocked",
    "blob_deleted",
    "blob_erased",
    "principal_erased",
    "principal_erasure_refused",
    "resource_erased",
    "resource_erasure_refused",
    "block_history_scrubbed",
    "resource_scrubbed",
    "edge_erased",
    "team_membership_changed",
    "team_parent_link_changed",
    "context_share_changed",
    "cogmap_team_binding_changed",
    "team_lifecycle_changed",
    "saml_group_mapping_changed",
    "oidc_connector_changed",
    "team_public_within_changed",
    "public_within_effect_changed",
    "public_within_policy_changed",
    "erasure_declared",
    "erasure_member_arrived",
    "erasure_scope_sealed",
    "erasure_reopened",
    "erasure_batch_applied",
    "erasure_completed",
];

/// The typed event names retired for writing: each stays registered, typed and replayable, so old
/// ledgers replay, and `_event_append` refuses a new one. Held equal to the `kb_event_types` rows
/// whose `write_retired_at` is set (temper-services `erasure_records_schema_test`). Distinct from
/// the events test's `NO_WRITE_PATH_YET`, which admits only kinds with no `EventKind` arm: a
/// retired kind keeps its arm. Empty until the first retirement.
pub const WRITE_RETIRED: [&str; 0] = [];

// The erasure event classes. Every live SQL function and every `crates/*/src` item (a `fn`,
// `const` or `static`) that names an erasure-family kind is rostered either to one of these
// classes, and must then name the whole class, or as a reader or writer of its own kinds
// (temper-services `erasure_event_name_consumers_test`, spec D7.6). A kind added to a class therefore fails every
// consumer of that class that does not yet name it.

/// The kinds whose event is an item's own erasure authority: the event that erases one item.
pub const PER_ITEM_AUTHORITY_KINDS: [&str; 2] = ["resource_erased", "edge_erased"];

/// The kinds that authorise a ledger redaction: each projects `kb_event_field_redactions` rows
/// under its own `authority`, and a reader of those rows maps each authority back to its kind.
pub const REDACTION_AUTHORITY_KINDS: [&str; 4] = [
    "resource_erased",
    "resource_scrubbed",
    "principal_erased",
    "edge_erased",
];

/// The kinds whose payload `targets` name blobs to strike: the blob fence seeds from them.
pub const STRIKE_SOURCE_KINDS: [&str; 2] = ["resource_erased", "principal_erased"];

/// The admin erasure acts, as `_event_is_admin_act` lists them: an event correlated to one of
/// these is the act's own work, not a reader-visible change.
pub const ADMIN_ACT_KINDS: [&str; 5] = [
    "resource_erased",
    "principal_erased",
    "resource_scrubbed",
    "block_history_scrubbed",
    "edge_erased",
];

/// The erasure kinds that are an admin act by their kind alone, as `_event_is_admin_act` lists
/// them: each is anchored on the blob or context it erases, so it is withheld from a reader's
/// changes without reading a correlated record. Spec D6 makes each a per-unit erasure authority;
/// no consumer marks members by them yet.
pub const ANCHORED_ACT_KINDS: [&str; 2] = ["blob_erased", "context_erased"];

/// FOREIGN event names — registered permissive (NULL `payload_schema`) because their body is a
/// remote system's, whose shape temper does not control and cannot publish. They are deliberately
/// absent from [`TYPED_EVENT_NAMES`] (no schema to snapshot, nothing for the boot-seed to stamp).
///
/// **They still need `EventKind` arms**, and this const exists because that was not obvious enough
/// on its own: `replay()` resolves EVERY `kb_events` row through `EventKind::from_canonical_name`
/// and errors on a miss, so a foreign type with no arm breaks replay on any instance that ever
/// received one — which is what `webhook_received` did between S2 chunk B and chunk C. The typed
/// round-trip test iterates `TYPED_EVENT_NAMES` and therefore could not see it. The same test now
/// iterates this list too.
pub const FOREIGN_EVENT_NAMES: [&str; 1] = ["webhook_received"];

/// The event names classified `kb_event_types.category = 'admin'` — the ledger's own vocabulary,
/// firewalled out of every cognition read (`element_trail_node`/`_edge`, migration
/// `20260718000020`). The migration stamps these on an existing registry; this const is what
/// re-stamps them on a path that rebuilds the registry from scratch (`bootseed::seed_system` after
/// a `reset_schema` truncate), so the classification cannot be lost to a reseed.
pub const ADMIN_EVENT_NAMES: [&str; 30] = [
    "admin_ledger_opened",
    "grant_created",
    "grant_revoked",
    "slack_principal_disconnected",
    "slack_vault_retire",
    "principal_standing_changed",
    "principal_governance_changed",
    "principal_erased",
    "principal_erasure_refused",
    "resource_erased",
    "resource_erasure_refused",
    "block_history_scrubbed",
    "resource_scrubbed",
    "edge_erased",
    "team_membership_changed",
    "team_parent_link_changed",
    "context_share_changed",
    "cogmap_team_binding_changed",
    "team_lifecycle_changed",
    "saml_group_mapping_changed",
    "oidc_connector_changed",
    "team_public_within_changed",
    "public_within_effect_changed",
    "public_within_policy_changed",
    "erasure_declared",
    "erasure_member_arrived",
    "erasure_scope_sealed",
    "erasure_reopened",
    "erasure_batch_applied",
    "erasure_completed",
];

/// The event names classified `kb_event_types.category = 'system'` — configuration acts, which are
/// neither knowledge-graph history nor authority acts. Migration `20260719000010` introduced this
/// third value and moved `lens_created` into it; `20260718000020` had argued for exactly such a
/// value ("it is system configuration — a boolean would force it into a bucket that misdescribes
/// it") and then left `lens_created` misfiled under the old non-admin bucket.
///
/// Serves the same purpose as [`ADMIN_EVENT_NAMES`]: the migration stamps an existing registry,
/// this const re-stamps a registry rebuilt from scratch, so a reseed cannot silently reclassify.
pub const SYSTEM_EVENT_NAMES: [&str; 1] = ["lens_created"];

/// Proof obligation 1 (payload spec §7.1): every event on the ledger whose type is typed here must
/// deserialize into its struct. Catches drift from ANY write path — Rust, hand-SQL, foreign.
pub async fn verify_ledger_roundtrip(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let rows = sqlx::query!(
        "SELECT et.name AS type_name, e.id, e.payload \
           FROM kb_events e JOIN kb_event_types et ON et.id = e.event_type_id \
          ORDER BY e.id"
    )
    .fetch_all(pool)
    .await?;
    for r in rows {
        let res: anyhow::Result<()> = (|| {
            match r.type_name.as_str() {
                "cogmap_seeded" => {
                    serde_json::from_value::<CogmapSeeded>(r.payload.clone())?;
                }
                "resource_created" => {
                    serde_json::from_value::<ResourceCreated>(r.payload.clone())?;
                }
                "relationship_asserted" => {
                    serde_json::from_value::<RelationshipAsserted>(r.payload.clone())?;
                }
                "property_asserted" => {
                    serde_json::from_value::<PropertyAsserted>(r.payload.clone())?;
                }
                "lens_created" => {
                    serde_json::from_value::<LensCreated>(r.payload.clone())?;
                }
                "region_materialized" => {
                    serde_json::from_value::<RegionMaterialized>(r.payload.clone())?;
                }
                "relationship_folded" => {
                    serde_json::from_value::<RelationshipFolded>(r.payload.clone())?;
                }
                "block_provenance_annotated" => {
                    serde_json::from_value::<BlockProvenanceAnnotated>(r.payload.clone())?;
                }
                // citation_audited (Set 5, spec §4.1-4.2): the auditor write path
                // (`writes::record_citation_audit`) has a real emitter now, same posture as
                // block_provenance_annotated above.
                "citation_audited" => {
                    serde_json::from_value::<CitationAudited>(r.payload.clone())?;
                }
                // Admin-ledger events (spec 2026-07-16): the epoch marker and the grant chokepoint's
                // SQL-built payloads. These have write paths now (migrations 20260717000020 /
                // 20260718000010), so per the rule below they get roundtrip arms — this is where the
                // typed GrantCreated/GrantRevoked/AdminLedgerOpened contract is actually enforced
                // against real emitted payloads.
                "admin_ledger_opened" => {
                    serde_json::from_value::<AdminLedgerOpened>(r.payload.clone())?;
                }
                "grant_created" => {
                    serde_json::from_value::<GrantCreated>(r.payload.clone())?;
                }
                "grant_revoked" => {
                    serde_json::from_value::<GrantRevoked>(r.payload.clone())?;
                }
                "slack_principal_disconnected" => {
                    serde_json::from_value::<SlackPrincipalDisconnected>(r.payload.clone())?;
                }
                "slack_vault_retire" => {
                    serde_json::from_value::<SlackVaultRetire>(r.payload.clone())?;
                }
                // Principal-admission acts (spec 2026-07-20 §10, D4). The transition functions in
                // 20260720000030 emit these, so they get arms for the same reason the grant events
                // above do: this is where the typed contract meets a really-emitted payload.
                "principal_standing_changed" => {
                    serde_json::from_value::<PrincipalStandingChanged>(r.payload.clone())?;
                }
                "principal_governance_changed" => {
                    serde_json::from_value::<PrincipalGovernanceChanged>(r.payload.clone())?;
                }
                // The delivery disposition (S2 chunk C). `delivery_service::record_disposition`
                // emits it, so it gets an arm for the same reason the grant events do: this is
                // where the typed contract meets a really-emitted payload.
                "subscription_delivery_disposed" => {
                    serde_json::from_value::<SubscriptionDeliveryDisposed>(r.payload.clone())?;
                }
                // The re-block substrate: the gated write path emits it, so it gets an arm
                // for the same reason the grant events do — this is where the typed contract
                // meets a really-emitted payload.
                "resource_reblocked" => {
                    serde_json::from_value::<ResourceReblocked>(r.payload.clone())?;
                }
                // The erasure act's strike (2026-09): fired through the same `blob_delete`
                // wrapper as blob_deleted, so it gets an arm for the same reason — this is
                // where the typed contract meets a really-emitted payload.
                "blob_erased" => {
                    serde_json::from_value::<BlobErased>(r.payload.clone())?;
                }
                // The erasure act's admin pair (20260909000025): `principal_erasure_execute` /
                // `principal_erasure_refuse` emit these, so per the rule below they get arms —
                // this is where the typed contract meets a really-emitted payload (the
                // erasure_replay corpus carries real ones).
                "principal_erased" => {
                    serde_json::from_value::<PrincipalErased>(r.payload.clone())?;
                }
                "principal_erasure_refused" => {
                    serde_json::from_value::<PrincipalErasureRefused>(r.payload.clone())?;
                }
                // Resource erasure's admin vocabulary (resource erasure spec D1/D5/D11).
                // `resource_erasure_execute` emits `resource_erased` and `resource_erasure_refuse`
                // emits `resource_erasure_refused` (migration 20260929040730), and
                // `block_history_scrub_execute` emits `block_history_scrubbed` (migration
                // 20261003000210), so per the rule below they get arms.
                "resource_erased" => {
                    serde_json::from_value::<ResourceErased>(r.payload.clone())?;
                }
                "resource_erasure_refused" => {
                    serde_json::from_value::<ResourceErasureRefused>(r.payload.clone())?;
                }
                "block_history_scrubbed" => {
                    serde_json::from_value::<BlockHistoryScrubbed>(r.payload.clone())?;
                }
                // The field scrub's record (field-grain scrub spec S4), written by
                // `resource_field_scrub_execute`.
                "resource_scrubbed" => {
                    serde_json::from_value::<ResourceScrubbed>(r.payload.clone())?;
                }
                // One estate edge's erasure record (erasure estate-homed edges).
                "edge_erased" => {
                    serde_json::from_value::<EdgeErased>(r.payload.clone())?;
                }
                "team_membership_changed" => {
                    serde_json::from_value::<TeamMembershipChanged>(r.payload.clone())?;
                }
                "team_parent_link_changed" => {
                    serde_json::from_value::<TeamParentLinkChanged>(r.payload.clone())?;
                }
                "context_share_changed" => {
                    serde_json::from_value::<ContextShareChanged>(r.payload.clone())?;
                }
                "cogmap_team_binding_changed" => {
                    serde_json::from_value::<CogmapTeamBindingChanged>(r.payload.clone())?;
                }
                "team_lifecycle_changed" => {
                    serde_json::from_value::<TeamLifecycleChanged>(r.payload.clone())?;
                }
                "saml_group_mapping_changed" => {
                    serde_json::from_value::<SamlGroupMappingChanged>(r.payload.clone())?;
                }
                "oidc_connector_changed" => {
                    serde_json::from_value::<OidcConnectorChanged>(r.payload.clone())?;
                }
                "team_public_within_changed" => {
                    serde_json::from_value::<TeamPublicWithinChanged>(r.payload.clone())?;
                }
                "public_within_effect_changed" => {
                    serde_json::from_value::<PublicWithinEffectChanged>(r.payload.clone())?;
                }
                "public_within_policy_changed" => {
                    serde_json::from_value::<PublicWithinPolicyChanged>(r.payload.clone())?;
                }
                // The erasure record (erasure estate-membership spec D6). Registered before any
                // writer, so these arms first meet a payload a test appends.
                "erasure_declared" => {
                    serde_json::from_value::<ErasureDeclared>(r.payload.clone())?;
                }
                "erasure_member_arrived" => {
                    serde_json::from_value::<ErasureMemberArrived>(r.payload.clone())?;
                }
                "erasure_scope_sealed" => {
                    serde_json::from_value::<ErasureScopeSealed>(r.payload.clone())?;
                }
                "erasure_reopened" => {
                    serde_json::from_value::<ErasureReopened>(r.payload.clone())?;
                }
                "erasure_batch_applied" => {
                    serde_json::from_value::<ErasureBatchApplied>(r.payload.clone())?;
                }
                "erasure_completed" => {
                    serde_json::from_value::<ErasureCompleted>(r.payload.clone())?;
                }
                // Unlisted types (e.g. taxonomy entries no write path emits yet) are intentionally
                // not roundtripped here; add an arm when a write path begins emitting one.
                _ => {}
            }
            Ok(())
        })();
        if let Err(e) = res {
            anyhow::bail!(
                "event {} ({}) payload fails roundtrip: {e}",
                r.id,
                r.type_name
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::{PreparedBlock, PreparedChunk};

    #[test]
    fn manifest_from_prepared_block_excludes_prose_and_embedding() {
        let b = PreparedBlock {
            block_id: BlockId::from(Uuid::now_v7()),
            seq: 0,
            role: Some("statement".into()),
            chunks: vec![PreparedChunk {
                chunk_id: ChunkId::from(Uuid::now_v7()),
                chunk_index: 0,
                content_hash: "ab".repeat(32),
                content: "secret prose".into(),
                embedding: Some(vec![0.5; 4]),
                embedded_with: None,
                header_path: None,
                heading_depth: None,
            }],
            incorporated: vec![],
            raw_text: None,
        };
        let m = BlockManifest::from(&b);
        let v = serde_json::to_value(&m).unwrap();
        let text = v.to_string();
        assert!(
            !text.contains("secret prose"),
            "prose must never enter a payload"
        );
        assert!(
            !text.contains("0.5"),
            "embeddings must never enter a payload"
        );
        assert_eq!(v["block_id"], serde_json::to_value(b.block_id).unwrap());
        assert_eq!(v["chunks"][0]["content_hash"], "ab".repeat(32));
    }

    #[test]
    fn anchor_table_serializes_as_ddl_table_names() {
        assert_eq!(
            serde_json::to_value(AnchorTable::Cogmaps).unwrap(),
            serde_json::json!("kb_cogmaps")
        );
        assert_eq!(
            serde_json::to_value(AnchorTable::Resources).unwrap(),
            serde_json::json!("kb_resources")
        );
    }

    #[test]
    fn payloads_roundtrip_serde() {
        let p = RelationshipAsserted {
            edge_id: EdgeId::from(Uuid::now_v7()),
            source: AnchorRef::resource(ResourceId::from(Uuid::now_v7())),
            target: AnchorRef::resource(ResourceId::from(Uuid::now_v7())),
            edge_kind: EdgeKind::Near,
            polarity: EdgePolarity::Forward,
            label: Some("contradicts".into()),
            weight: 1.0,
            home: AnchorRef::cogmap(CogmapId::from(Uuid::now_v7())),
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["polarity"], "forward");
        assert_eq!(v["edge_kind"], "near");
        assert_eq!(
            serde_json::from_value::<RelationshipAsserted>(v).unwrap(),
            p
        );
    }

    /// The erasure act's admin pair (spec 2026-08-31, D1/D6): the subject is the pseudonym,
    /// the operator is distinguishable from it, the redacted set is hash-keyed (D2), and the
    /// refusal's reason code is the closed three-vocabulary. The request reference rides
    /// `kb_events."references"` — asserted ABSENT here, so it can never quietly move into the
    /// payload and become the re-identification vector the spec forbids.
    #[test]
    fn principal_erasure_payloads_roundtrip_serde() {
        let erased = PrincipalErased {
            subject_table: AnchorTable::Profiles,
            subject_id: Uuid::now_v7(),
            actor: Some(ProfileId::from(Uuid::now_v7())),
            redacted_hashes: vec!["ab".repeat(32)],
            targets: vec![ErasureTargetOutcome {
                target: "kb_profiles.email".into(),
                outcome: "erased".into(),
            }],
            estate_contexts: vec![Uuid::now_v7()],
            resource_erasures: vec![EstateResourceErasureRef {
                resource: Uuid::now_v7(),
                event: Uuid::now_v7(),
                kind: EstateResourceErasureKind::Erasure,
            }],
            charters_held: vec![],
            redacted_fields: vec![RedactedEventFields {
                event: EventId::from(Uuid::now_v7()),
                paths: vec!["from_name".into(), "from_slug".into()],
            }],
            retained: vec![RetainedCategory {
                category: RetentionCategory::StandingReasons,
                policy: "security-audit".into(),
                basis: "GDPR 17(3)(e)".into(),
                period: "1 year".into(),
            }],
        };
        let v = serde_json::to_value(&erased).unwrap();
        assert_eq!(v["retained"][0]["category"], "standing-reasons");
        assert!(
            !v.to_string().contains("resource_id"),
            "no trail join key rides the completion payload"
        );
        assert_eq!(v["subject_table"], "kb_profiles");
        assert!(
            v.get("request_reference").is_none() && !v.to_string().contains("reference"),
            "the request reference rides kb_events.\"references\", never the payload"
        );
        assert_eq!(
            serde_json::from_value::<PrincipalErased>(v).unwrap(),
            erased
        );

        let refused = PrincipalErasureRefused {
            subject_table: AnchorTable::Profiles,
            subject_id: Uuid::now_v7(),
            actor: Some(ProfileId::from(Uuid::now_v7())),
            reason: ErasureRefusalReason::IndependentObligation,
            detail: Some("legal-hold case 41".into()),
        };
        let v = serde_json::to_value(&refused).unwrap();
        assert_eq!(v["reason"], "independent_obligation");
        assert_eq!(
            serde_json::from_value::<PrincipalErasureRefused>(v).unwrap(),
            refused
        );
    }

    /// Asserts `v` carries none of the keys `element_trail_node` / `_edge` join on (the D1
    /// join-key rule).
    fn no_trail_key(v: &serde_json::Value, name: &str) {
        const TRAIL_KEYS: [&str; 4] = ["resource_id", "block_id", "edge_id", "event_id"];
        let text = v.to_string();
        for key in TRAIL_KEYS {
            assert!(
                !text.contains(&format!("\"{key}\"")),
                "{name} carries the trail join key {key:?}"
            );
        }
    }

    /// Resource erasure's admin vocabulary (spec 2026-09-28, D1/D5/D11/D12). Beyond the round
    /// trip, this pins the join-key rule: no payload carries `resource_id`, `block_id`, `edge_id`
    /// or `event_id` as a key, because `element_trail_node` / `_edge` join on exactly those, and an
    /// admin payload must not match a trail even if the category firewall were removed.
    #[test]
    fn resource_erasure_payloads_roundtrip_and_carry_no_trail_join_key() {
        let fields = RedactedEventFields {
            event: EventId::from(Uuid::now_v7()),
            paths: vec!["title".into(), "origin_uri".into()],
        };
        let erased = ResourceErased {
            subject_table: AnchorTable::Resources,
            subject_id: Uuid::now_v7(),
            actor: Some(ProfileId::from(Uuid::now_v7())),
            redacted_fields: vec![],
            folded_edges: vec![EdgeId::from(Uuid::now_v7())],
            targets: vec![ErasureTargetOutcome {
                target: "kb_block_content.content".into(),
                outcome: "emptied".into(),
            }],
            remainder: vec![ErasureTargetOutcome {
                target: "kb_blobs".into(),
                outcome: "named, not struck".into(),
            }],
            ledger_remainder: vec![fields.clone()],
        };
        let v = serde_json::to_value(&erased).unwrap();
        assert_eq!(v["subject_table"], "kb_resources");
        assert!(
            v.get("redacted_fields").is_none(),
            "an empty redaction set is omitted, as cut 1 emits it"
        );
        assert_eq!(v["ledger_remainder"][0]["paths"][1], "origin_uri");
        no_trail_key(&v, "resource_erased");
        assert_eq!(serde_json::from_value::<ResourceErased>(v).unwrap(), erased);

        // The completion pass's input and output share one shape (D12).
        let completion = ResourceErased {
            redacted_fields: vec![fields],
            ledger_remainder: vec![],
            ..erased
        };
        let v = serde_json::to_value(&completion).unwrap();
        no_trail_key(&v, "resource_erased (completion)");
        assert_eq!(
            serde_json::from_value::<ResourceErased>(v).unwrap(),
            completion
        );

        let refused = ResourceErasureRefused {
            subject_table: AnchorTable::Resources,
            subject_id: Uuid::now_v7(),
            actor: Some(ProfileId::from(Uuid::now_v7())),
            reason: RecordedRefusalReason::CharterResource,
            detail: Some("map-grain erasure: task 01a0e960-0ca2-7f42-b33e-1ed19b024e6b".into()),
            act: None,
            blocks: vec![],
        };
        let v = serde_json::to_value(&refused).unwrap();
        assert_eq!(v["reason"], "charter_resource");
        no_trail_key(&v, "resource_erasure_refused");
        assert_eq!(
            serde_json::from_value::<ResourceErasureRefused>(v).unwrap(),
            refused
        );

        let scrubbed = BlockHistoryScrubbed {
            subject_table: AnchorTable::ContentBlocks,
            subject_ids: vec![Uuid::now_v7(), Uuid::now_v7()],
            actor: Some(ProfileId::from(Uuid::now_v7())),
            targets: vec![],
            cancelled_ingest: false,
        };
        let v = serde_json::to_value(&scrubbed).unwrap();
        assert_eq!(v["subject_table"], "kb_content_blocks");
        no_trail_key(&v, "block_history_scrubbed");
        assert_eq!(
            serde_json::from_value::<BlockHistoryScrubbed>(v).unwrap(),
            scrubbed
        );
    }

    #[test]
    fn refusal_without_act_reads_as_erasure() {
        let v = serde_json::json!({
            "subject_table": "kb_resources",
            "subject_id": Uuid::now_v7(),
            "reason": "already_erased",
        });
        let refused: ResourceErasureRefused = serde_json::from_value(v).unwrap();
        assert_eq!(refused.act, None);
        assert!(refused.blocks.is_empty());
        let back = serde_json::to_value(&refused).unwrap();
        assert!(back.get("act").is_none() && back.get("blocks").is_none());
    }

    #[test]
    fn scrub_refusal_round_trips_its_act_and_blocks() {
        let refused = ResourceErasureRefused {
            subject_table: AnchorTable::Resources,
            subject_id: Uuid::now_v7(),
            actor: Some(ProfileId::from(Uuid::now_v7())),
            reason: RecordedRefusalReason::AlreadyErased,
            detail: None,
            act: Some(ErasureAct::BlockHistoryScrub),
            blocks: vec![Uuid::now_v7(), Uuid::now_v7()],
        };
        let v = serde_json::to_value(&refused).unwrap();
        assert_eq!(v["act"], "block_history_scrub");
        assert_eq!(v["blocks"].as_array().unwrap().len(), 2);
        no_trail_key(&v, "resource_erasure_refused (scrub)");
        assert_eq!(
            serde_json::from_value::<ResourceErasureRefused>(v).unwrap(),
            refused
        );
    }

    /// The field scrub's record (field-grain scrub spec S1, S4): `field` names the field by kind,
    /// and a property family by its handle under `family`, never by `event_id`; `cleared` is
    /// present only when the act cleared today's value too.
    #[test]
    fn resource_scrubbed_round_trips_with_and_without_cleared_and_family() {
        let family = EventId::from(Uuid::now_v7());
        let cleared_family = ResourceScrubbed {
            subject_table: AnchorTable::Resources,
            subject_id: Uuid::now_v7(),
            actor: Some(ProfileId::from(Uuid::now_v7())),
            field: ScrubbedField {
                kind: ScrubFieldKind::Property,
                family: Some(family),
            },
            cleared: true,
            redacted_fields: vec![RedactedEventFields {
                event: EventId::from(Uuid::now_v7()),
                paths: vec!["key".into(), "value".into()],
            }],
        };
        let v = serde_json::to_value(&cleared_family).unwrap();
        assert_eq!(v["subject_table"], "kb_resources");
        assert_eq!(v["field"]["kind"], "property");
        assert_eq!(v["field"]["family"], serde_json::to_value(family).unwrap());
        assert_eq!(v["cleared"], true);
        assert_eq!(
            serde_json::from_value::<ResourceScrubbed>(v).unwrap(),
            cleared_family
        );

        let kept_title = ResourceScrubbed {
            subject_table: AnchorTable::Resources,
            subject_id: Uuid::now_v7(),
            actor: None,
            field: ScrubbedField {
                kind: ScrubFieldKind::Title,
                family: None,
            },
            cleared: false,
            redacted_fields: vec![RedactedEventFields {
                event: EventId::from(Uuid::now_v7()),
                paths: vec!["title".into()],
            }],
        };
        let v = serde_json::to_value(&kept_title).unwrap();
        assert_eq!(v["field"]["kind"], "title");
        assert!(
            v["field"].get("family").is_none(),
            "a field with no family handle omits it"
        );
        assert!(v.get("cleared").is_none(), "keep mode omits `cleared`");
        let back: ResourceScrubbed = serde_json::from_value(v).unwrap();
        assert!(!back.cleared, "an absent `cleared` reads as keep mode");
        assert_eq!(back, kept_title);
    }

    #[test]
    fn scrub_field_kinds_serialize_snake_case() {
        for (kind, name) in [
            (ScrubFieldKind::Title, "title"),
            (ScrubFieldKind::OriginUri, "origin_uri"),
            (ScrubFieldKind::Property, "property"),
            (ScrubFieldKind::Properties, "properties"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), name);
            assert_eq!(
                serde_json::from_value::<ScrubFieldKind>(serde_json::json!(name)).unwrap(),
                kind
            );
        }
    }

    /// The D1 join-key rule for the field scrub: no trail join key anywhere, and no top-level
    /// `owner`, because `_resource_erasure_trail_scope` joins on `payload->'owner'->>'id'`.
    #[test]
    fn resource_scrubbed_carries_no_trail_join_key_and_no_owner() {
        let scrubbed = ResourceScrubbed {
            subject_table: AnchorTable::Resources,
            subject_id: Uuid::now_v7(),
            actor: Some(ProfileId::from(Uuid::now_v7())),
            field: ScrubbedField {
                kind: ScrubFieldKind::Property,
                family: Some(EventId::from(Uuid::now_v7())),
            },
            cleared: true,
            redacted_fields: vec![RedactedEventFields {
                event: EventId::from(Uuid::now_v7()),
                paths: vec!["key".into()],
            }],
        };
        let v = serde_json::to_value(&scrubbed).unwrap();
        no_trail_key(&v, "resource_scrubbed");
        assert!(
            v.get("owner").is_none(),
            "resource_scrubbed carries no top-level `owner`"
        );
    }

    /// `edge_erased` round-trips, and no key is a trail join-key shape: not `edge_id`, `owner`,
    /// `source` or `target`, which `_edge_erasure_trail_scope` and the trail readers join on.
    #[test]
    fn edge_erased_round_trips_and_carries_no_trail_join_key() {
        let erased = EdgeErased {
            subject_table: AnchorTable::Edges,
            subject_id: Uuid::now_v7(),
            actor: Some(ProfileId::from(Uuid::now_v7())),
            estate_of: ProfileId::from(Uuid::now_v7()),
            folded: true,
            redacted_fields: vec![RedactedEventFields {
                event: EventId::from(Uuid::now_v7()),
                paths: vec!["label".into()],
            }],
        };
        let v = serde_json::to_value(&erased).unwrap();
        assert_eq!(
            serde_json::from_value::<EdgeErased>(v.clone()).unwrap(),
            erased
        );
        no_trail_key(&v, "edge_erased");
        for key in ["owner", "source", "target"] {
            assert!(
                v.get(key).is_none(),
                "edge_erased carries no top-level `{key}`"
            );
        }
    }

    /// `team_parent_link_changed` (team-authority fixes D3): both acts round-trip, an absent actor
    /// stays absent on the wire, and no field is a trail join key.
    #[test]
    fn team_parent_link_changed_round_trips_both_acts() {
        let linked = TeamParentLinkChanged {
            parent_team_id: Uuid::now_v7(),
            child_team_id: Uuid::now_v7(),
            act: TeamParentLinkAct::Linked,
            actor: Some(ProfileId::from(Uuid::now_v7())),
        };
        let unlinked = TeamParentLinkChanged {
            act: TeamParentLinkAct::Unlinked,
            actor: None,
            ..linked.clone()
        };
        for event in [&linked, &unlinked] {
            let v = serde_json::to_value(event).unwrap();
            no_trail_key(&v, "team_parent_link_changed");
            assert_eq!(
                &serde_json::from_value::<TeamParentLinkChanged>(v).unwrap(),
                event
            );
        }
        let v = serde_json::to_value(&unlinked).unwrap();
        assert_eq!(v["act"], "unlinked");
        assert!(v.get("actor").is_none());
    }

    /// The two team-reach records (#1522): both acts of each round-trip.
    ///
    /// `cogmap_id` is a payload key here and is not a trail join key; `no_trail_key` holds that.
    #[test]
    fn team_reach_records_round_trip_both_acts() {
        let actor = ProfileId::from(Uuid::now_v7());
        for (act, word) in [
            (ContextShareAct::Shared, "shared"),
            (ContextShareAct::Unshared, "unshared"),
        ] {
            let event = ContextShareChanged {
                context_id: Uuid::now_v7(),
                team_id: Uuid::now_v7(),
                act,
                actor,
            };
            let v = serde_json::to_value(&event).unwrap();
            no_trail_key(&v, "context_share_changed");
            assert_eq!(v["act"], word);
            assert_eq!(act.as_str(), word);
            assert_eq!(
                serde_json::from_value::<ContextShareChanged>(v).unwrap(),
                event
            );
        }
        for (act, word) in [
            (CogmapTeamBindingAct::Bound, "bound"),
            (CogmapTeamBindingAct::Unbound, "unbound"),
        ] {
            let event = CogmapTeamBindingChanged {
                cogmap_id: Uuid::now_v7(),
                team_id: Uuid::now_v7(),
                act,
                actor,
            };
            let v = serde_json::to_value(&event).unwrap();
            no_trail_key(&v, "cogmap_team_binding_changed");
            assert_eq!(v["act"], word);
            assert_eq!(act.as_str(), word);
            assert_eq!(
                serde_json::from_value::<CogmapTeamBindingChanged>(v).unwrap(),
                event
            );
        }
    }

    /// `team_lifecycle_changed` (team DAG and lifecycle doors D8): every act round-trips, absent
    /// `from`/`to`/`actor` stay absent on the wire, and no field is a trail join key.
    #[test]
    fn team_lifecycle_changed_round_trips_each_act() {
        let base = TeamLifecycleChanged {
            team_id: Uuid::now_v7(),
            act: TeamLifecycleAct::Created,
            actor: Some(ProfileId::from(Uuid::now_v7())),
            from: None,
            to: None,
        };
        let renamed = TeamLifecycleChanged {
            act: TeamLifecycleAct::Renamed,
            from: Some("old".into()),
            to: Some("new".into()),
            ..base.clone()
        };
        let cleared = TeamLifecycleChanged {
            act: TeamLifecycleAct::AutoJoinChanged,
            from: Some("watcher".into()),
            ..base.clone()
        };
        let events = [
            base.clone(),
            TeamLifecycleChanged {
                act: TeamLifecycleAct::Deleted,
                actor: None,
                ..base.clone()
            },
            TeamLifecycleChanged {
                act: TeamLifecycleAct::Restored,
                ..base.clone()
            },
            renamed,
            cleared.clone(),
        ];
        for event in &events {
            let v = serde_json::to_value(event).unwrap();
            no_trail_key(&v, "team_lifecycle_changed");
            assert_eq!(
                &serde_json::from_value::<TeamLifecycleChanged>(v).unwrap(),
                event
            );
        }
        let v = serde_json::to_value(&cleared).unwrap();
        assert_eq!(v["act"], "auto_join_changed");
        assert!(v.get("to").is_none());
        let v = serde_json::to_value(&events[1]).unwrap();
        assert!(v.get("actor").is_none() && v.get("from").is_none());
    }

    /// The three `public_within` admin records: every act, effect, cause and scope round-trips,
    /// absent fields stay absent on the wire, and no field is a trail join key.
    #[test]
    fn public_within_records_round_trip() {
        let team_id = Uuid::now_v7();
        let anchor_id = Uuid::now_v7();
        let actor = Some(ProfileId::from(Uuid::now_v7()));
        for act in [
            PublicWithinAct::Opened,
            PublicWithinAct::Closed,
            PublicWithinAct::Lapsed,
            PublicWithinAct::CascadeDeleted,
        ] {
            let event = TeamPublicWithinChanged {
                team_id,
                anchor_id,
                act,
                admin_act: act == PublicWithinAct::Opened,
                instance_wide: (act == PublicWithinAct::Opened).then_some(true),
                actor,
            };
            let v = serde_json::to_value(&event).unwrap();
            no_trail_key(&v, "team_public_within_changed");
            assert_eq!(
                serde_json::from_value::<TeamPublicWithinChanged>(v).unwrap(),
                event
            );
        }
        let lapsed = serde_json::to_value(TeamPublicWithinChanged {
            team_id,
            anchor_id,
            act: PublicWithinAct::Lapsed,
            admin_act: false,
            instance_wide: None,
            actor: None,
        })
        .unwrap();
        assert_eq!(lapsed["act"], "lapsed");
        assert!(lapsed.get("actor").is_none() && lapsed.get("instance_wide").is_none());

        for (from, to, cause) in [
            (
                PublicWithinEffect::Effective,
                PublicWithinEffect::Dormant,
                PublicWithinCause::Liveness,
            ),
            (
                PublicWithinEffect::Dormant,
                PublicWithinEffect::Effective,
                PublicWithinCause::Policy,
            ),
        ] {
            let event = PublicWithinEffectChanged {
                team_id,
                anchor_id,
                from,
                to,
                cause,
                act: Some("team_lifecycle_changed".into()),
                act_ref: Some(Uuid::now_v7()),
            };
            let v = serde_json::to_value(&event).unwrap();
            no_trail_key(&v, "public_within_effect_changed");
            assert_eq!(
                serde_json::from_value::<PublicWithinEffectChanged>(v).unwrap(),
                event
            );
        }

        let team = PublicWithinPolicyChanged {
            scope: PublicWithinPolicyScope::Team,
            team_id,
            from: false,
            to: true,
            actor,
        };
        let v = serde_json::to_value(&team).unwrap();
        no_trail_key(&v, "public_within_policy_changed");
        assert_eq!(
            serde_json::from_value::<PublicWithinPolicyChanged>(v.clone()).unwrap(),
            team
        );
        assert_eq!(v["scope"], "team");
        assert_eq!(v["team_id"], serde_json::json!(team_id));
    }

    /// `team_membership_changed` (team-role rank spec C8): the three act shapes round-trip, the
    /// absent fields stay absent on the wire, and no field is a trail join key.
    #[test]
    fn team_membership_changed_round_trips_each_act_shape() {
        use temper_core::types::team::{MembershipVia, TeamMemberSource, TeamRole};
        let team_id = Uuid::now_v7();
        let member = ProfileId::from(Uuid::now_v7());
        let actor = ProfileId::from(Uuid::now_v7());
        let added = TeamMembershipChanged {
            team_id,
            profile_id: member,
            previous_role: None,
            role: Some(TeamRole::Maintainer),
            source: TeamMemberSource::Native,
            actor: Some(actor),
            invited_by: None,
            via: MembershipVia::MemberAct,
            left_ownerless: false,
        };
        let changed = TeamMembershipChanged {
            previous_role: Some(TeamRole::Owner),
            role: Some(TeamRole::Maintainer),
            via: MembershipVia::SelfAct,
            actor: Some(member),
            ..added.clone()
        };
        let removed = TeamMembershipChanged {
            previous_role: Some(TeamRole::Owner),
            role: None,
            source: TeamMemberSource::Idp,
            actor: None,
            via: MembershipVia::IdpReconcile,
            left_ownerless: true,
            ..added.clone()
        };
        for event in [&added, &changed, &removed] {
            let v = serde_json::to_value(event).unwrap();
            no_trail_key(&v, "team_membership_changed");
            assert_eq!(
                &serde_json::from_value::<TeamMembershipChanged>(v).unwrap(),
                event
            );
        }

        let v = serde_json::to_value(&added).unwrap();
        assert!(
            v.get("previous_role").is_none(),
            "an add carries no previous_role"
        );
        assert!(
            v.get("left_ownerless").is_none(),
            "false is absent on the wire"
        );
        assert!(v.get("invited_by").is_none());
        assert_eq!(v["via"], "member_act");
        assert_eq!(serde_json::to_value(&changed).unwrap()["via"], "self");

        let v = serde_json::to_value(&removed).unwrap();
        assert!(v.get("role").is_none(), "a removal carries no role");
        assert!(v.get("actor").is_none(), "the system acted");
        assert_eq!(v["left_ownerless"], true);
    }

    #[test]
    fn field_scrub_refusal_round_trips_each_new_reason() {
        for (reason, name) in [
            (
                RecordedRefusalReason::SentinelCollision,
                "sentinel_collision",
            ),
            (
                RecordedRefusalReason::ProjectionDisagrees,
                "projection_disagrees",
            ),
        ] {
            let refused = ResourceErasureRefused {
                subject_table: AnchorTable::Resources,
                subject_id: Uuid::now_v7(),
                actor: Some(ProfileId::from(Uuid::now_v7())),
                reason,
                detail: None,
                act: Some(ErasureAct::FieldScrub),
                blocks: vec![],
            };
            let v = serde_json::to_value(&refused).unwrap();
            assert_eq!(v["act"], "field_scrub");
            assert_eq!(v["reason"], name);
            assert!(v.get("blocks").is_none());
            no_trail_key(&v, "resource_erasure_refused (field scrub)");
            assert_eq!(
                serde_json::from_value::<ResourceErasureRefused>(v).unwrap(),
                refused
            );
        }
    }

    #[test]
    fn a_refusal_without_act_reads_as_erasure_whatever_its_reason() {
        for reason in ["sentinel_collision", "projection_disagrees"] {
            let v = serde_json::json!({
                "subject_table": "kb_resources",
                "subject_id": Uuid::now_v7(),
                "reason": reason,
            });
            let refused: ResourceErasureRefused = serde_json::from_value(v).unwrap();
            assert_eq!(refused.act, None);
        }
    }

    #[test]
    fn scrub_serializes_cancelled_ingest_only_when_true() {
        let mut scrubbed = BlockHistoryScrubbed {
            subject_table: AnchorTable::ContentBlocks,
            subject_ids: vec![Uuid::now_v7()],
            actor: None,
            targets: vec![],
            cancelled_ingest: false,
        };
        let v = serde_json::to_value(&scrubbed).unwrap();
        assert!(v.get("cancelled_ingest").is_none());
        no_trail_key(&v, "block_history_scrubbed (not cancelled)");
        let absent: BlockHistoryScrubbed = serde_json::from_value(v).unwrap();
        assert!(!absent.cancelled_ingest);

        scrubbed.cancelled_ingest = true;
        let v = serde_json::to_value(&scrubbed).unwrap();
        assert_eq!(v["cancelled_ingest"], true);
        no_trail_key(&v, "block_history_scrubbed (cancelled)");
        assert_eq!(
            serde_json::from_value::<BlockHistoryScrubbed>(v).unwrap(),
            scrubbed
        );
    }

    /// The erasure strike's payload is the exact `BlobDeleted` shape (ruled): identity-only —
    /// the ledger carries WHICH row, never which act's story; the wrapper and projector are
    /// shared and the row shape must stay identical.
    #[test]
    fn blob_erased_is_identity_only_like_blob_deleted() {
        let blob = BlobId::from(Uuid::now_v7());
        let erased = serde_json::to_value(BlobErased { blob_id: blob }).unwrap();
        let deleted = serde_json::to_value(BlobDeleted { blob_id: blob }).unwrap();
        assert_eq!(
            erased, deleted,
            "blob_erased carries the exact BlobDeleted shape"
        );
    }

    #[test]
    fn sidecar_keys_by_chunk_id_and_carries_prose() {
        let b = PreparedBlock {
            block_id: BlockId::from(Uuid::now_v7()),
            seq: 0,
            role: None,
            chunks: vec![PreparedChunk {
                chunk_id: ChunkId::from(Uuid::now_v7()),
                chunk_index: 0,
                content_hash: "cd".repeat(32),
                content: "the prose".into(),
                embedding: Some(vec![1.0, 2.0]),
                embedded_with: None,
                header_path: None,
                heading_depth: None,
            }],
            incorporated: vec![],
            raw_text: None,
        };
        let side = content_sidecar(std::slice::from_ref(&b));
        let entry = side.get(&b.chunks[0].chunk_id.to_string()).unwrap();
        assert_eq!(entry.content, "the prose");
        assert!(matches!(entry.embedding, Some(EmbeddingRepr::Vector(_))));
    }

    // A deferred chunk (`embedding: None`) yields a sidecar entry whose `embedding` is None, and that
    // entry serializes with the `embedding` key ABSENT — which `_insert_chunk` reads as a NULL vector
    // (issue #299). Content still rides through, so text + FTS persist while the vector is deferred.
    #[test]
    fn deferred_chunk_sidecar_entry_has_null_embedding() {
        use crate::content::prepare_block_deferred;
        let block = prepare_block_deferred(0, None, "deferred prose for the sidecar");
        let side = content_sidecar(std::slice::from_ref(&block));
        let entry = side.get(&block.chunks[0].chunk_id.to_string()).unwrap();
        assert_eq!(entry.content, "deferred prose for the sidecar");
        assert!(
            entry.embedding.is_none(),
            "deferred sidecar entry carries no vector"
        );
        // The serialized JSON drops the `embedding` key (skip_serializing_if = Option::is_none), which
        // is exactly the absent-key case the projector maps to NULL.
        let json = serde_json::to_value(entry).unwrap();
        assert!(json.get("content").is_some());
        assert!(
            json.get("embedding").is_none(),
            "absent embedding key is the projector's NULL signal: {json}"
        );
    }

    #[test]
    fn event_ref_serializes_to_the_documented_references_shape() {
        let team = Uuid::parse_str("019f6055-6aea-7aa2-a133-61552dd3d7e4").unwrap();
        let refs = vec![
            EventRef::subject(AnchorRef {
                table: AnchorTable::Connections,
                id: team,
            }),
            EventRef::principal(AnchorRef {
                table: AnchorTable::Teams,
                id: team,
            }),
        ];
        let json = serde_json::to_value(&refs).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                {"rel": "subject",   "target": {"kind": "kb_connections", "id": team}},
                {"rel": "principal", "target": {"kind": "kb_teams",       "id": team}},
            ]),
            "references must match the column's documented [{{rel, target:{{kind,id}}}}] shape"
        );
        let back: Vec<EventRef> = serde_json::from_value(json).unwrap();
        assert_eq!(back, refs, "references must round-trip");
    }

    /// `derived_from` ships ahead of its caller — S4's enrichment is what will emit it — so this is
    /// what keeps the constructor from being merely *present* rather than *witnessed*. It pins the
    /// exact bytes the GIN index must find: `kind` spells the DDL table name, and the rel is
    /// `derived_from`, not one of the four rels that already have writers.
    #[test]
    fn derived_from_points_at_an_event_in_the_documented_shape() {
        let prior = EventId::from(Uuid::parse_str("019f6055-6aea-7aa2-a133-61552dd3d7e4").unwrap());
        let refs = vec![EventRef::derived_from(prior)];

        let json = serde_json::to_value(&refs).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                {"rel": "derived_from", "target": {"kind": "kb_events", "id": prior.uuid()}},
            ]),
            "derived_from must spell the event target the way the GIN index will be queried for it"
        );

        let back: Vec<EventRef> = serde_json::from_value(json).unwrap();
        assert_eq!(back, refs, "derived_from must round-trip");
    }

    #[test]
    fn machine_clients_anchor_serializes_as_the_ddl_spells_it() {
        let j = serde_json::to_value(AnchorTable::MachineClients).unwrap();
        assert_eq!(j, serde_json::json!("kb_machine_clients"));
    }

    /// `as_str` feeds the authz predicates (`can(…, p_subject_table, …)`) while the serde rename
    /// feeds `references`. They name the same table and must never disagree: a drifted `as_str`
    /// would silently gate the admin ledger against the WRONG table — `can()` falls through to
    /// `ELSE false`, so the failure is a fail-closed 404, not an error anyone would trace back
    /// here. Asserted differentially against serde rather than against a second hand-written
    /// list, so there is exactly one source of truth for the spelling.
    #[test]
    fn anchor_table_str_matches_the_serde_rename() {
        for t in [
            AnchorTable::Contexts,
            AnchorTable::Cogmaps,
            AnchorTable::Blobs,
            AnchorTable::Resources,
            AnchorTable::Edges,
            AnchorTable::ContentBlocks,
            AnchorTable::Teams,
            AnchorTable::Profiles,
            AnchorTable::Connections,
            AnchorTable::MachineClients,
            AnchorTable::Events,
        ] {
            assert_eq!(
                serde_json::to_value(t).unwrap(),
                serde_json::json!(t.as_str()),
                "as_str() must equal the serde rename for {t:?}"
            );
        }
    }

    /// `erasure_declared` (erasure estate-membership spec D6): an estate declaration round-trips
    /// with its map, counts, checksum and holders; the counts key on the DDL table name; and no key
    /// is a trail join key.
    #[test]
    fn erasure_declared_round_trips_an_estate_declaration() {
        let context = ErasureMemberRef {
            table: ErasureMemberTable::KbContexts,
            id: Uuid::now_v7(),
        };
        let declared = ErasureDeclared {
            erasure_id: Uuid::now_v7(),
            kind: ErasureKind::Estate,
            subject_table: Some("kb_profiles".into()),
            subject_id: Some(Uuid::now_v7()),
            request_ref: Some(Uuid::now_v7()),
            manifest_version: Some("1.2.3".into()),
            manifest_digest: Some("a".repeat(64)),
            map: vec![
                ErasureMapEntry {
                    table: context.table,
                    id: context.id,
                    parent: None,
                    prior_erasure: None,
                    prior_event: None,
                },
                ErasureMapEntry {
                    table: ErasureMemberTable::KbResources,
                    id: Uuid::now_v7(),
                    parent: Some(context),
                    prior_erasure: Some(Uuid::now_v7()),
                    prior_event: Some(Uuid::now_v7()),
                },
            ],
            counts: Some(BTreeMap::from([
                (ErasureMemberTable::KbResources, 1),
                (ErasureMemberTable::KbContexts, 1),
            ])),
            checksum: Some("b".repeat(64)),
            holders: vec![Uuid::now_v7()],
            legacy: false,
        };
        let v = serde_json::to_value(&declared).unwrap();
        no_trail_key(&v, "erasure_declared");
        assert_eq!(v["kind"], "estate");
        assert_eq!(v["map"][0]["table"], "kb_contexts");
        assert_eq!(v["map"][1]["parent"]["table"], "kb_contexts");
        assert_eq!(v["counts"]["kb_resources"], 1);
        assert!(v["map"][0].get("parent").is_none());
        assert!(v.get("legacy").is_none(), "absent means not legacy");
        assert_eq!(
            serde_json::from_value::<ErasureDeclared>(v).unwrap(),
            declared
        );
    }

    /// A legacy `erasure_declared` (spec R21): `legacy` is present and true, and the request,
    /// manifest, counts, checksum and holders are absent on the wire. An absent `legacy` reads as
    /// false.
    #[test]
    fn a_legacy_erasure_declared_omits_what_a_legacy_erasure_lacks() {
        let declared = ErasureDeclared {
            erasure_id: Uuid::now_v7(),
            kind: ErasureKind::Resource,
            subject_table: Some("kb_resources".into()),
            subject_id: Some(Uuid::now_v7()),
            request_ref: None,
            manifest_version: None,
            manifest_digest: None,
            map: vec![ErasureMapEntry {
                table: ErasureMemberTable::KbResources,
                id: Uuid::now_v7(),
                parent: None,
                prior_erasure: None,
                prior_event: None,
            }],
            counts: None,
            checksum: None,
            holders: Vec::new(),
            legacy: true,
        };
        let v = serde_json::to_value(&declared).unwrap();
        no_trail_key(&v, "erasure_declared");
        assert_eq!(v["legacy"], true);
        assert_eq!(v["kind"], "resource");
        for absent in [
            "request_ref",
            "manifest_version",
            "manifest_digest",
            "counts",
            "checksum",
            "holders",
        ] {
            assert!(
                v.get(absent).is_none(),
                "a legacy declaration omits {absent}"
            );
        }
        assert_eq!(
            serde_json::from_value::<ErasureDeclared>(v.clone()).unwrap(),
            declared
        );

        let mut unmarked = v;
        unmarked.as_object_mut().unwrap().remove("legacy");
        assert!(
            !serde_json::from_value::<ErasureDeclared>(unmarked)
                .unwrap()
                .legacy
        );
    }

    #[test]
    fn erasure_kinds_serialize_as_kb_erasures_spells_them() {
        for (kind, name) in [
            (ErasureKind::Estate, "estate"),
            (ErasureKind::Resource, "resource"),
            (ErasureKind::Selection, "selection"),
            (ErasureKind::Block, "block"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), name);
            assert_eq!(
                serde_json::from_value::<ErasureKind>(serde_json::json!(name)).unwrap(),
                kind
            );
        }
    }

    /// `erasure_member_arrived`: each source round-trips, an absent parent stays absent, and no
    /// key is a trail join key.
    #[test]
    fn erasure_member_arrived_round_trips_each_source() {
        for (source, name) in [
            (ErasureArrivalSource::Trigger, "trigger"),
            (ErasureArrivalSource::ClosingSurvey, "closing_survey"),
            (ErasureArrivalSource::Straggler, "straggler"),
        ] {
            let arrived = ErasureMemberArrived {
                erasure_id: Uuid::now_v7(),
                member: ErasureMemberRef {
                    table: ErasureMemberTable::KbBlobs,
                    id: Uuid::now_v7(),
                },
                parent: (source == ErasureArrivalSource::Trigger).then(|| ErasureMemberRef {
                    table: ErasureMemberTable::KbCogmaps,
                    id: Uuid::now_v7(),
                }),
                source,
            };
            let v = serde_json::to_value(&arrived).unwrap();
            no_trail_key(&v, "erasure_member_arrived");
            assert_eq!(v["source"], name);
            assert_eq!(v["member"]["table"], "kb_blobs");
            assert_eq!(
                v.get("parent").is_some(),
                source == ErasureArrivalSource::Trigger
            );
            assert_eq!(
                serde_json::from_value::<ErasureMemberArrived>(v).unwrap(),
                arrived
            );
        }
    }

    #[test]
    fn erasure_scope_sealed_round_trips() {
        let sealed = ErasureScopeSealed {
            erasure_id: Uuid::now_v7(),
            late_count: 3,
            late_digest: "c".repeat(64),
        };
        let v = serde_json::to_value(&sealed).unwrap();
        no_trail_key(&v, "erasure_scope_sealed");
        assert_eq!(v["late_count"], 3);
        assert_eq!(
            serde_json::from_value::<ErasureScopeSealed>(v).unwrap(),
            sealed
        );
    }

    /// `erasure_reopened` names its arrival as `arrival_event`, never `event_id`.
    #[test]
    fn erasure_reopened_round_trips() {
        let reopened = ErasureReopened {
            erasure_id: Uuid::now_v7(),
            arrival_event: Uuid::now_v7(),
        };
        let v = serde_json::to_value(&reopened).unwrap();
        no_trail_key(&v, "erasure_reopened");
        assert_eq!(
            serde_json::from_value::<ErasureReopened>(v).unwrap(),
            reopened
        );
    }

    /// `erasure_batch_applied`: an erased entry carries its `authority_event` and no refusal
    /// detail, a refused one its reason, SQLSTATE and routine; absent fields stay absent; no key is
    /// a trail join key.
    #[test]
    fn erasure_batch_applied_round_trips_both_outcomes() {
        let applied = ErasureBatchApplied {
            member_table: ErasureMemberTable::KbResources,
            entries: vec![
                ErasureBatchEntry {
                    member: Uuid::now_v7(),
                    erasures: vec![Uuid::now_v7(), Uuid::now_v7()],
                    outcome: ErasureBatchOutcome::Erased,
                    authority_event: Some(Uuid::now_v7()),
                    reason: None,
                    sqlstate: None,
                    routine: None,
                },
                ErasureBatchEntry {
                    member: Uuid::now_v7(),
                    erasures: vec![Uuid::now_v7()],
                    outcome: ErasureBatchOutcome::Refused,
                    authority_event: None,
                    reason: Some(ErasureMemberRefusalReason::Defect),
                    sqlstate: Some("P0001".into()),
                    routine: Some("_resource_erasure_payload_redaction".into()),
                },
            ],
        };
        let v = serde_json::to_value(&applied).unwrap();
        no_trail_key(&v, "erasure_batch_applied");
        assert_eq!(v["member_table"], "kb_resources");
        assert_eq!(v["entries"][0]["outcome"], "erased");
        assert!(v["entries"][0].get("reason").is_none());
        assert!(v["entries"][0].get("sqlstate").is_none());
        assert_eq!(v["entries"][1]["outcome"], "refused");
        assert_eq!(v["entries"][1]["reason"], "defect");
        assert!(v["entries"][1].get("authority_event").is_none());
        assert_eq!(
            serde_json::from_value::<ErasureBatchApplied>(v).unwrap(),
            applied
        );
    }

    /// `erasure_completed`: with and without hashes and a late digest.
    #[test]
    fn erasure_completed_round_trips_with_and_without_its_optional_fields() {
        let full = ErasureCompleted {
            erasure_id: Uuid::now_v7(),
            redacted_hashes: vec!["d".repeat(64)],
            late_digest: Some("e".repeat(64)),
        };
        let bare = ErasureCompleted {
            erasure_id: Uuid::now_v7(),
            redacted_hashes: Vec::new(),
            late_digest: None,
        };
        for completed in [&full, &bare] {
            let v = serde_json::to_value(completed).unwrap();
            no_trail_key(&v, "erasure_completed");
            assert_eq!(
                &serde_json::from_value::<ErasureCompleted>(v).unwrap(),
                completed
            );
        }
        let v = serde_json::to_value(&bare).unwrap();
        assert!(v.get("redacted_hashes").is_none() && v.get("late_digest").is_none());
    }
}
