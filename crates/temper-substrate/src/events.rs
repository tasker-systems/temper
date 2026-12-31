//! The Rust fire-event action — the single "speak-as" firing surface for temper-substrate seeding, scenario
//! loading, and tests.
//!
//! The decided design (deliverable 2) is a **hybrid**: the SQL functions stay the atomic
//! event+materialize+commit mechanism, and this Rust action lets Rust *speak-as* the firing — mirroring
//! production's `append_and_project` while keeping temper-substrate's single-SQL-call atomicity. Every
//! mutation goes through [`fire`] instead of an inline `sqlx::query!("SELECT some_fn(...)")`, so there is
//! exactly one firing surface. [`fire`] dispatches each [`SeedAction`] to its SQL function (which emits
//! the event + projects in one txn) and returns the produced ids as a typed [`Fired`] record-set —
//! sparing callers a re-fetch (convergence guidance).
//!
//! The event taxonomy is a temper-substrate-local [`EventKind`] surfaced by [`SeedAction::event_type`]. It is
//! written **for parity** with `temper_events::EventType`'s seeding variants (same names, same
//! `as_canonical_name` values) so unifying the two at deliverable 6 is a mechanical merge — but
//! temper-substrate deliberately does **not** depend on temper-events: its `kb_events` shape is incommensurate
//! with the artifact's (`emitter_entity_id`/`producing_anchor_*` vs `profile_id`/`topic_id`/`scope_id`),
//! and temper-events' live sqlx macros are incompatible with the substrate's sqlx cache preparation.
//! temper-substrate keeps its own SQL-function write path; this enum is the typed source for the
//! canonical names only.

use crate::affinity::EdgeKind;
use crate::content::{PreparedBlock, PreparedChunk};
use crate::ids::{
    BlobId, BlockId, CogmapId, ContextId, CorrelationId, DataArtifactId, EdgeId, EntityId, EventId,
    InvocationId, LensId, ProfileId, PropertyId, RegionId, ResourceId, ShapeId,
};
use crate::payloads;
use crate::scenario::model::LensDef;
use anyhow::{Context, Result};
use temper_core::types::home::HomeAnchor;
use temper_core::types::property_owner::PropertyOwner;
use uuid::Uuid;

/// The seeding event taxonomy (mirrors the `kb_event_types` seeding names registered in
/// `tests/fixtures/seeds/system.yaml`). Parity-shaped with `temper_events::EventType`'s seeding variants
/// so deliverable-6 unification is a rename-free merge. `RelationshipAsserted` is the only one that
/// overlaps production's existing taxonomy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    CogmapSeeded,
    ResourceCreated,
    ResourceUpdated,
    ResourceDeleted,
    ResourceRehomed,
    /// A resource left a home: anchored on the home it left, carrying only its id
    /// (migration 20261116000020). Written by a move and by an erasure; it projects nothing.
    ResourceDeparted,
    ResourceReassigned,
    ContextReassigned,
    ContextRenamed,
    /// A context flipped `is_active` to false and had its slug mangled to free the address
    /// (spec 2026-08-25). Fires from `context_retire`; `_project_context_retired` is the pure
    /// re-apply replay calls, matching `ContextRenamed`'s split.
    ContextRetired,
    /// The reverse of [`EventKind::ContextRetired`]: `is_active` back to true, slug re-derived.
    /// Fires from `context_restore`.
    ContextRestored,
    /// An estate context erased by the person act (20261022100000, R7): retired, its name and slug
    /// replaced by the sentinels the payload carries. Fires only from `principal_erasure_execute`;
    /// `_project_context_erased` is the pure re-apply replay calls.
    ContextErased,
    RelationshipAsserted,
    RelationshipRetyped,
    RelationshipReweighted,
    PropertyAsserted,
    PropertySet,
    /// Retract one property row (`property_retracted`) — the correction verb for edge-owned
    /// rows (the `anchored-at` span qualifications). Registered since the canonical seed
    /// (`20260624000003`) with no write path until now; permissive (NULL `payload_schema`), the
    /// `property_set` precedent. Fires from `SeedAction::PropertyRetract`; projected by the
    /// edge-bound fold in `project_property_retracted`, which replay re-runs (the payload
    /// carries the row id, so every replay retracts the same row).
    PropertyRetracted,
    /// Unset one property KEY on a resource (`property_unset`) — the key-grain delete behind
    /// an explicit `null` value in an update's `open_meta`. Registered permissive (NULL
    /// `payload_schema`) by the `property_unset_event` migration, the `property_set` /
    /// `property_retracted` precedent. Fires from `SeedAction::PropertyUnset`; projected by
    /// the owner-bound fold in `_project_property_unset` (through `project_property_unset`),
    /// which replay re-runs (the payload carries the key, so every replay folds the same key's
    /// live set).
    PropertyUnset,
    /// One data artifact committed to a resource (spec 2026-08-20). The payload carries the
    /// content HASH; the bytes ride a sidecar into `kb_data_artifact_content`.
    DataArtifactCommitted,
    /// A shape declared for a data-artifact family within one home (spec 2026-08-21). The shape
    /// registry's governance event: assert/fold, keyed per home, enforced Rust-side.
    ShapeDeclared,
    LensCreated,
    RegionMaterialized,
    /// The cheap clock's act (T6, spec §3.5): salience recomputed against a moved telos, with NO
    /// formation. Deliberately absent from `STRUCTURAL_EVENTS`/`CONTENT_EVENTS`, so it never advances
    /// the threshold the expensive clock gates on.
    SalienceRefreshed,
    RelationshipFolded,
    BlockMutated,
    /// The `block_provenance_annotated` event (issue #355) — attach provenance sources to an existing
    /// block without a content revise. Records `kb_block_provenance` rows only; touches no chunks.
    BlockProvenanceAnnotated,
    /// The (now fired) `block_created` event — one appended segment of a segmented ingest
    /// (`SeedAction::BlockAppend`). Was seeded but dormant before streaming ingestion (Beat 1).
    BlockCreated,
    /// The `resource_finalized` event — a segmented ingest declares itself complete
    /// (`resource_finalize`, after validating `expected_blocks` + `expected_body_hash`).
    ///
    /// It was **projection-less** until W2 PR 1, and — because no `EventKind` variant existed —
    /// `from_canonical_name` returned `None` for it, so `replay` bailed with "no projector for event
    /// type resource_finalized" against any database that had ever run a segmented ingest. Now it
    /// projects `kb_resources.ingest_state = 'complete'`, and replay reproduces it like any other act.
    ResourceFinalized,
    CharterSet,
    DelegatedLaunch,
    InvocationClosed,
    // ── Admin-ledger events (spec 2026-07-16) ──
    // NULL-anchored (the cognition firewall): they ride kb_events but carry no cognition projection,
    // so replay walks them as no-ops (see replay.rs). `admin_ledger_opened` is born by migration
    // 20260717000020; `grant_created`/`grant_revoked` were seeded 2026-06-24 and start firing in
    // Task 5. Their EventKind variants land here now because the epoch event's mere existence would
    // otherwise make `replay::from_canonical_name` return None and hard-fail on the unknown type.
    /// The ledger's epoch marker — "administration begins here" (spec §8). Projection-less forever.
    AdminLedgerOpened,
    /// A capability grant recorded on the admin ledger (spec §5). Fires from Task 5's grant chokepoint.
    GrantCreated,
    /// A capability revocation recorded on the admin ledger (spec §5). Fires from Task 5's chokepoint.
    GrantRevoked,
    /// A Slack principal unbound from a temper profile. Fires from the SQL chokepoint
    /// `_admin_slack_disconnected`, on both the self-serve and admin arms.
    SlackPrincipalDisconnected,
    /// A system admin's retirement of the Slack link's vaulted grants: a run starting, before any
    /// token is sent, and each grant retired. Fires from `_admin_slack_vault_retire_run_started`
    /// and `_admin_slack_vault_retire_grant`; identity bindings are kept.
    SlackVaultRetire,
    /// A webhook received from a remote system (S2 chunk B). Fires from
    /// `intake_service::receive_webhook`. PERMISSIVE (NULL `payload_schema`) and therefore absent
    /// from `TYPED_EVENT_NAMES` — which is exactly why its missing arm went unnoticed: the
    /// round-trip test iterates the typed names, so a foreign type contributes nothing to it. It
    /// still needs an arm, because `replay()` resolves EVERY `kb_events` row through
    /// `from_canonical_name` and errors on a miss. See `FOREIGN_EVENT_NAMES`.
    WebhookReceived,
    /// A steward's judgment on one routed delivery (S2 chunk C). Fires from
    /// `delivery_service::record_disposition`, which appends it in the same transaction as the
    /// delivery row's update — so a judgment on the ledger and a judgment on the row it judged
    /// cannot disagree.
    SubscriptionDeliveryDisposed,
    /// One principal-admission transition (spec 2026-07-20 §10, D4). Fires from the per-act
    /// transition functions in `20260720000030`. One kind for all nine acts — the act rides in
    /// the payload; the type boundary worth drawing is standing-vs-governance (spec §2).
    PrincipalStandingChanged,
    /// A principal gained or lost the authority to change the rules (spec 2026-07-20 D10). Fires
    /// from the same transition functions, paired with a standing change when a demote is a
    /// consequence of `Revoke`/`Deactivate`.
    PrincipalGovernanceChanged,
    /// The erasure act's completion event (spec 2026-08-31, D1) — the ONE admin event of a
    /// completed erasure, identity + content as payload data. Category `admin`, NULL-anchored
    /// (the cognition firewall): an authority act has no cognition home. TYPED, registered by
    /// the erasure vocabulary migration; execution lands with the erasure build.
    PrincipalErased,
    /// The erasure act's refusal face (spec 2026-08-31, D6) — one type, three reason codes in
    /// the payload. Same `admin` / NULL-anchored posture. TYPED; execution lands with the
    /// erasure build.
    PrincipalErasureRefused,
    /// Resource erasure's completion event (spec 2026-09-28, D1): one admin event per erasure,
    /// beside one `relationship_folded` per ended edge. Category `admin`, NULL-anchored. TYPED;
    /// registered by `20260929000010`, executed by a later build.
    ResourceErased,
    /// Resource erasure's refusal face (spec 2026-09-28, D5), shared with the block history
    /// scrub (D11). Same `admin` / NULL-anchored posture.
    ResourceErasureRefused,
    /// The block history scrub (spec 2026-09-28, D11): prior revisions and non-current chunks of
    /// a live resource's blocks emptied. Same `admin` / NULL-anchored posture.
    BlockHistoryScrubbed,
    /// The field scrub (field-grain scrub spec S4): every prior value of a surviving resource's
    /// title, origin URI or property family redacted, and today's value too when cleared. Same
    /// `admin` / NULL-anchored posture.
    ResourceScrubbed,
    /// One edge of an estate erased (erasure estate-homed edges): a folded edge homed in a
    /// context of the person's estate, its trail redacted to sentinels. Same `admin` /
    /// NULL-anchored posture, one event per edge.
    EdgeErased,
    /// One recorded write to `kb_team_members` — an add, a role change or a removal (team-role
    /// rank spec C8). Category `admin`, NULL-anchored, written only by
    /// `_admin_team_membership_write` in the same statement as the row.
    TeamMembershipChanged,
    /// A child team linked under, or detached from, a parent (team-authority fixes D3). Category
    /// `admin`, NULL-anchored, written only by `_admin_team_parent_link_write` in the same statement
    /// as the `kb_teams_parents` row.
    TeamParentLinkChanged,
    /// A context shared into, or unshared from, a team (#1522). Category `admin`, NULL-anchored,
    /// written only by `_admin_context_share_write` in the same statement as the
    /// `kb_team_contexts` row.
    ContextShareChanged,
    /// A cognitive map bound to, or unbound from, a team (#1522). Category `admin`, NULL-anchored,
    /// written only by `_admin_cogmap_team_binding_write` in the same statement as the
    /// `kb_team_cogmaps` row.
    CogmapTeamBindingChanged,
    /// A team created, soft-deleted, restored, slug-renamed or auto-join-changed (team DAG and
    /// lifecycle doors D8). Category `admin`, NULL-anchored, written only by
    /// `_admin_team_lifecycle_write` in the same statement as the `kb_teams` change.
    TeamLifecycleChanged,
    /// A SAML group mapping created or removed by a system admin. Category `admin`,
    /// NULL-anchored, written only by `_admin_saml_group_mapping_write` in the same statement as
    /// the `kb_saml_group_mappings` row.
    SamlGroupMappingChanged,
    /// The upstream OpenID Connect sign-in connector set or removed by a system admin. Category
    /// `admin`, NULL-anchored, written only by `_admin_oidc_connector_write` in the same statement
    /// as the `kb_oidc_idp` row.
    OidcConnectorChanged,
    /// A `public_within` row opened, closed, lapsed or cascade-deleted.
    /// Category `admin`, NULL-anchored. Row STATE is replayed from `kb_team_public_within`.
    TeamPublicWithinChanged,
    /// A `public_within` row started or stopped conferring without being opened or closed.
    /// Category `admin`, NULL-anchored.
    PublicWithinEffectChanged,
    /// A team's `public_within` forbid changed (on the root, the instance-wide off). Category
    /// `admin`, NULL-anchored.
    PublicWithinPolicyChanged,
    /// An erasure declared, with its map and holder snapshot (erasure estate-membership spec D6).
    /// Category `admin`, NULL-anchored. Registered before its writer; its projector writes the
    /// erasure record tables.
    ErasureDeclared,
    /// An item mapped into an erasure after its declaration (D4.1). Category `admin`,
    /// NULL-anchored.
    ErasureMemberArrived,
    /// The closing survey sealed an erasure's scope (D4.1). Category `admin`, NULL-anchored.
    ErasureScopeSealed,
    /// An arrival after an erasure completed reopened it (D1). Category `admin`, NULL-anchored.
    ErasureReopened,
    /// The drain's summary of one batch: a non-authority record of each item's outcome (D5).
    /// Category `admin`, NULL-anchored.
    ErasureBatchApplied,
    /// The completion step ran for an erasure; it may repeat (D6). Category `admin`,
    /// NULL-anchored.
    ErasureCompleted,
    /// An auditor's signed verdict on one `(block, source)` citation (Set 5, spec §4.1-4.2).
    /// Append-only — fires `citation_audited`, projected by `_project_citation_audited` into
    /// `kb_citation_audits` with no supersession. Registered permissive (NULL `payload_schema`),
    /// like `BlockProvenanceAnnotated`, by the post-canonical-seed migration `20260724000110`.
    CitationAudited,
    /// Commit one blob (spec: binary blobs — external, content-addressed, related by edges,
    /// 2026-09-01, D4; identity per home — D2 as amended). Fires `blob_committed`, projected
    /// by `_project_blob_committed` into `kb_blobs` get-or-create on (home, content_hash) —
    /// the home rides the row; there is no homes table. TYPED, with the committed
    /// schemars fixture stamped by the boot-seed and registered by `20260903000020`. The payload
    /// carries the hash, never the bytes — the bytes live at the content-addressed pathname in
    /// external object storage.
    BlobCommitted,
    /// Re-cut one resource's blocks along section boundaries (the re-block substrate,
    /// 2026-09-04). Fires `resource_reblocked`, projected by `_project_resource_reblocked`:
    /// fold the superseded blocks, insert the created ones (reparenting EXISTING chunk rows),
    /// apply kept blocks' seq moves — one transaction, because the partial
    /// `UNIQUE (resource_id, seq) WHERE NOT is_folded` rejects every intermediate state. The
    /// payload carries the whole re-partition manifest, so replay re-derives nothing.
    /// TYPED, registered by `20260905000010`. Deliberately NOT a `CONTENT_EVENTS` member —
    /// region formation reads membership/edges/facets and chunk content, none of which a
    /// re-partition changes.
    ResourceReblocked,
    /// Strike one blob — the shared emptying act behind the ordinary delete and erasure
    /// (ruled 2026-09-06, the delete-act design). Fires `blob_deleted`, projected by
    /// `_project_blob_deleted`: the row empties into the D5.2 shape (pathname/type/bytes
    /// nulled; hash, home and owner kept) and the strike touches NO edge — a folded relation
    /// reads as deliberately ended, which a strike must never say (the strike empties the row;
    /// edges persist and render absent because the blob is gone). TYPED, identity-only —
    /// custody is derivable from the persisted edges, never stamped. Registered by the strike
    /// substrate (`20260906000010`); the erasure arm registers and fires its OWN type through
    /// the same SQL wrapper and projector, which take the event type as a parameter.
    BlobDeleted,
    /// Erase one blob — the ERASURE arm's strike vocabulary (ruled 2026-09-06: the erasure arm
    /// registers and fires its OWN type through the shared wrapper). Fires `blob_erased`,
    /// projected by the SAME `_project_blob_deleted`: the row empties into the identical D5.2
    /// shape — no row-shape marker of which act emptied it exists, the ledger alone tells
    /// delete from erasure, and the strike folds no edge. TYPED, category `domain` (the
    /// wrapper refuses anything else in its own voice), registered by the erasure vocabulary
    /// migration.
    BlobErased,
}

impl EventKind {
    /// The canonical `kb_event_types.name` for this kind.
    pub fn as_canonical_name(self) -> &'static str {
        match self {
            EventKind::CogmapSeeded => "cogmap_seeded",
            EventKind::ResourceCreated => "resource_created",
            EventKind::ResourceUpdated => "resource_updated",
            EventKind::ResourceDeleted => "resource_deleted",
            EventKind::ResourceRehomed => "resource_rehomed",
            EventKind::ResourceDeparted => "resource_departed",
            EventKind::ResourceReassigned => "resource_reassigned",
            EventKind::ContextReassigned => "context_reassigned",
            EventKind::ContextRenamed => "context_renamed",
            EventKind::ContextRetired => "context_retired",
            EventKind::ContextRestored => "context_restored",
            EventKind::ContextErased => "context_erased",
            EventKind::RelationshipAsserted => "relationship_asserted",
            EventKind::RelationshipRetyped => "relationship_retyped",
            EventKind::RelationshipReweighted => "relationship_reweighted",
            EventKind::PropertyAsserted => "property_asserted",
            EventKind::PropertySet => "property_set",
            EventKind::PropertyRetracted => "property_retracted",
            EventKind::PropertyUnset => "property_unset",
            EventKind::DataArtifactCommitted => "data_artifact_committed",
            EventKind::ShapeDeclared => "shape_declared",
            EventKind::LensCreated => "lens_created",
            EventKind::RegionMaterialized => "region_materialized",
            EventKind::SalienceRefreshed => "salience_refreshed",
            EventKind::RelationshipFolded => "relationship_folded",
            EventKind::BlockMutated => "block_mutated",
            EventKind::BlockProvenanceAnnotated => "block_provenance_annotated",
            EventKind::BlockCreated => "block_created",
            EventKind::ResourceFinalized => "resource_finalized",
            EventKind::CharterSet => "charter_set",
            EventKind::DelegatedLaunch => "delegated_launch",
            EventKind::InvocationClosed => "invocation_closed",
            EventKind::AdminLedgerOpened => "admin_ledger_opened",
            EventKind::GrantCreated => "grant_created",
            EventKind::GrantRevoked => "grant_revoked",
            EventKind::SlackPrincipalDisconnected => "slack_principal_disconnected",
            EventKind::SlackVaultRetire => "slack_vault_retire",
            EventKind::WebhookReceived => "webhook_received",
            EventKind::SubscriptionDeliveryDisposed => "subscription_delivery_disposed",
            EventKind::PrincipalStandingChanged => "principal_standing_changed",
            EventKind::PrincipalGovernanceChanged => "principal_governance_changed",
            EventKind::PrincipalErased => "principal_erased",
            EventKind::PrincipalErasureRefused => "principal_erasure_refused",
            EventKind::ResourceErased => "resource_erased",
            EventKind::ResourceErasureRefused => "resource_erasure_refused",
            EventKind::BlockHistoryScrubbed => "block_history_scrubbed",
            EventKind::ResourceScrubbed => "resource_scrubbed",
            EventKind::EdgeErased => "edge_erased",
            EventKind::TeamMembershipChanged => "team_membership_changed",
            EventKind::TeamParentLinkChanged => "team_parent_link_changed",
            EventKind::ContextShareChanged => "context_share_changed",
            EventKind::CogmapTeamBindingChanged => "cogmap_team_binding_changed",
            EventKind::TeamLifecycleChanged => "team_lifecycle_changed",
            EventKind::SamlGroupMappingChanged => "saml_group_mapping_changed",
            EventKind::OidcConnectorChanged => "oidc_connector_changed",
            EventKind::TeamPublicWithinChanged => "team_public_within_changed",
            EventKind::PublicWithinEffectChanged => "public_within_effect_changed",
            EventKind::PublicWithinPolicyChanged => "public_within_policy_changed",
            EventKind::ErasureDeclared => "erasure_declared",
            EventKind::ErasureMemberArrived => "erasure_member_arrived",
            EventKind::ErasureScopeSealed => "erasure_scope_sealed",
            EventKind::ErasureReopened => "erasure_reopened",
            EventKind::ErasureBatchApplied => "erasure_batch_applied",
            EventKind::ErasureCompleted => "erasure_completed",
            EventKind::CitationAudited => "citation_audited",
            EventKind::BlobCommitted => "blob_committed",
            EventKind::ResourceReblocked => "resource_reblocked",
            EventKind::BlobDeleted => "blob_deleted",
            EventKind::BlobErased => "blob_erased",
        }
    }

    /// Parse a canonical `kb_event_types.name` back into an `EventKind`.
    ///
    /// The exact inverse of [`Self::as_canonical_name`]; returns `None` for
    /// names outside the owned set. Lets Rust-side dispatch (e.g. ledger
    /// replay) match the typed enum instead of branching on raw strings, so a
    /// new variant is a compile error rather than a runtime `bail!`.
    pub fn from_canonical_name(name: &str) -> Option<Self> {
        Some(match name {
            "cogmap_seeded" => EventKind::CogmapSeeded,
            "resource_created" => EventKind::ResourceCreated,
            "resource_updated" => EventKind::ResourceUpdated,
            "resource_deleted" => EventKind::ResourceDeleted,
            "resource_rehomed" => EventKind::ResourceRehomed,
            "resource_departed" => EventKind::ResourceDeparted,
            "resource_reassigned" => EventKind::ResourceReassigned,
            "context_reassigned" => EventKind::ContextReassigned,
            "context_renamed" => EventKind::ContextRenamed,
            "context_retired" => EventKind::ContextRetired,
            "context_restored" => EventKind::ContextRestored,
            "context_erased" => EventKind::ContextErased,
            "relationship_asserted" => EventKind::RelationshipAsserted,
            "relationship_retyped" => EventKind::RelationshipRetyped,
            "relationship_reweighted" => EventKind::RelationshipReweighted,
            "property_asserted" => EventKind::PropertyAsserted,
            "property_set" => EventKind::PropertySet,
            "property_retracted" => EventKind::PropertyRetracted,
            "property_unset" => EventKind::PropertyUnset,
            "data_artifact_committed" => EventKind::DataArtifactCommitted,
            "shape_declared" => EventKind::ShapeDeclared,
            "lens_created" => EventKind::LensCreated,
            "region_materialized" => EventKind::RegionMaterialized,
            "salience_refreshed" => EventKind::SalienceRefreshed,
            "relationship_folded" => EventKind::RelationshipFolded,
            "block_mutated" => EventKind::BlockMutated,
            "block_provenance_annotated" => EventKind::BlockProvenanceAnnotated,
            "block_created" => EventKind::BlockCreated,
            "resource_finalized" => EventKind::ResourceFinalized,
            "charter_set" => EventKind::CharterSet,
            "delegated_launch" => EventKind::DelegatedLaunch,
            "invocation_closed" => EventKind::InvocationClosed,
            "admin_ledger_opened" => EventKind::AdminLedgerOpened,
            "grant_created" => EventKind::GrantCreated,
            "grant_revoked" => EventKind::GrantRevoked,
            "slack_principal_disconnected" => EventKind::SlackPrincipalDisconnected,
            "slack_vault_retire" => EventKind::SlackVaultRetire,
            "webhook_received" => EventKind::WebhookReceived,
            "subscription_delivery_disposed" => EventKind::SubscriptionDeliveryDisposed,
            "principal_standing_changed" => EventKind::PrincipalStandingChanged,
            "principal_governance_changed" => EventKind::PrincipalGovernanceChanged,
            "principal_erased" => EventKind::PrincipalErased,
            "principal_erasure_refused" => EventKind::PrincipalErasureRefused,
            "resource_erased" => EventKind::ResourceErased,
            "resource_erasure_refused" => EventKind::ResourceErasureRefused,
            "block_history_scrubbed" => EventKind::BlockHistoryScrubbed,
            "resource_scrubbed" => EventKind::ResourceScrubbed,
            "edge_erased" => EventKind::EdgeErased,
            "team_membership_changed" => EventKind::TeamMembershipChanged,
            "team_parent_link_changed" => EventKind::TeamParentLinkChanged,
            "context_share_changed" => EventKind::ContextShareChanged,
            "cogmap_team_binding_changed" => EventKind::CogmapTeamBindingChanged,
            "team_lifecycle_changed" => EventKind::TeamLifecycleChanged,
            "saml_group_mapping_changed" => EventKind::SamlGroupMappingChanged,
            "oidc_connector_changed" => EventKind::OidcConnectorChanged,
            "team_public_within_changed" => EventKind::TeamPublicWithinChanged,
            "public_within_effect_changed" => EventKind::PublicWithinEffectChanged,
            "public_within_policy_changed" => EventKind::PublicWithinPolicyChanged,
            "erasure_declared" => EventKind::ErasureDeclared,
            "erasure_member_arrived" => EventKind::ErasureMemberArrived,
            "erasure_scope_sealed" => EventKind::ErasureScopeSealed,
            "erasure_reopened" => EventKind::ErasureReopened,
            "erasure_batch_applied" => EventKind::ErasureBatchApplied,
            "erasure_completed" => EventKind::ErasureCompleted,
            "citation_audited" => EventKind::CitationAudited,
            "blob_committed" => EventKind::BlobCommitted,
            "resource_reblocked" => EventKind::ResourceReblocked,
            "blob_deleted" => EventKind::BlobDeleted,
            "blob_erased" => EventKind::BlobErased,
            _ => return None,
        })
    }
}

/// Where an asserted edge homes — polymorphic per the payload's `AnchorRef`
/// (`kb_cogmaps` | `kb_contexts`); the typed fire-path mirror of edge-home
/// polymorphism (WS6 adjudication §2: context-homed edges gate by context-share).
#[derive(Debug, Clone, Copy)]
pub enum EdgeHome {
    Cogmap(CogmapId),
    Context(ContextId),
}

impl EdgeHome {
    fn anchor_ref(self) -> payloads::AnchorRef {
        match self {
            EdgeHome::Cogmap(c) => payloads::AnchorRef::cogmap(c),
            EdgeHome::Context(c) => payloads::AnchorRef::context(c),
        }
    }
}

/// One seeding mutation, carrying its params (typed ids — bare `Uuid` only at the SQL-bind boundary).
/// Most variants fire a reusable SQL mutation function; `PropertyRetract` and `PropertyUnset` append
/// their event directly. `Materialize` fires `region_materialize`, the one writer of
/// `region_materialized` acts.
#[derive(Debug)]
pub enum SeedAction<'a> {
    CogmapGenesis {
        name: &'a str,
        telos_title: &'a str,
        /// The Rust-prepared charter blocks (block-0 statement, questions-with-context, framing).
        charter: &'a [PreparedBlock],
        /// The id to mint the cogmap under (identity-as-input; the projection reads `cogmap_id` from the
        /// payload — this is how the L0 migration supplies a reserved id). `None` ⇒ a fresh
        /// `Uuid::now_v7()` is minted (the scenario path). Mirrors `ResourceCreate::resource_id`.
        cogmap_id: Option<CogmapId>,
        /// The id to mint the telos charter resource under. `None` ⇒ a fresh `Uuid::now_v7()` is minted.
        telos_resource_id: Option<ResourceId>,
        owner: ProfileId,
        emitter: EntityId,
    },
    ResourceCreate {
        title: &'a str,
        origin_uri: &'a str,
        /// The id to mint the resource under (PR#124 identity-as-input; the projection reads
        /// `resource_id` from the payload). `None` ⇒ a fresh `Uuid::now_v7()` is minted (the scenario
        /// path — every seeded resource is genuinely new). Synthesis passes `Some(prod_id)` so the
        /// production resource id survives the flip verbatim and externally-held `ref`s do not dangle.
        resource_id: Option<ResourceId>,
        /// The resource's home anchor — polymorphic per `AnchorRef` (`kb_cogmaps` for the scenario
        /// path; `kb_contexts` for synthesized, context-homed resources, §2).
        home: payloads::AnchorRef,
        owner: ProfileId,
        /// The home's originator (§2). `None` ⇒ the projector COALESCEs it to `owner` (scenario path,
        /// originator≡owner); synthesis sets it so a distinct production originator survives.
        originator: Option<ProfileId>,
        blocks: &'a [PreparedBlock],
        doc_type: Option<&'a str>,
        emitter: EntityId,
        /// This create OPENS a segmented ingest (`begin_segmented_ingest`) — the resource is born
        /// `ingest_state = 'in_progress'` and only `resource_finalize` may complete it. `false` for
        /// every ordinary create: a one-shot create is atomic, so there is no interruption window and
        /// nothing to finalize. See `payloads::ResourceCreated::segmented`.
        segmented: bool,
    },
    RelationshipAssert {
        /// The edge's source — polymorphic per [`payloads::AnchorRef`]: a resource on every
        /// incumbent path, and a **blob** on the blob-relation write path (D3: relations are
        /// ordinary edges; the kb_edges endpoint CHECK admits `kb_blobs`). The projector reads
        /// the table straight from the payload, so no SQL changed when this widened.
        src: payloads::AnchorRef,
        /// The edge's target — same polymorphism as `src`. A blob target on the
        /// derivation-source write path (resource → blob, `derivation_source`).
        tgt: payloads::AnchorRef,
        kind: EdgeKind,
        /// The edge's polarity, carried verbatim (§4). The scenario paths pass
        /// `payloads::EdgePolarity::Forward`; synthesis carries the production value.
        polarity: payloads::EdgePolarity,
        label: Option<&'a str>,
        weight: f64,
        home: EdgeHome,
        emitter: EntityId,
    },
    /// Append a multi-valued facet (`property_key = "facet"`) to an owner. The owner is a
    /// [`PropertyOwner`], not a `ResourceId`: a facet may qualify a **relationship** as well as a
    /// thing, and the anchor the event lands on is resolved per owner kind by
    /// `_property_owner_anchor` (a resource's home; an edge's own `home_anchor_*`).
    FacetSet {
        owner: PropertyOwner,
        values: &'a serde_json::Value,
        weight: f64,
        emitter: EntityId,
    },
    /// Assert one keyed property on a resource (WS6 §7 synthesis: one `kb_properties` row per surviving
    /// manifest key). Unlike `FacetSet` (which hardcodes `property_key="facet"` for the scenario
    /// value-map), this carries an arbitrary `key`/`value` pair — but fires the SAME key-agnostic
    /// `facet_set` SQL function, so the owner resource's home anchors the event (errors if homeless).
    PropertyAssert {
        resource: ResourceId,
        key: &'a str,
        value: &'a serde_json::Value,
        weight: f64,
        emitter: EntityId,
    },
    /// Assert one keyed property row on any owner with an anchor — the key-carrying, edge-owner
    /// write behind the edge facet surface's keyed mode (`anchored-at` span qualifications).
    /// Unlike [`SeedAction::FacetSet`] the key is carried, not hardcoded to `"facet"`; unlike
    /// [`SeedAction::PropertySet`] there is no fold — exactly one row is appended, the value
    /// whole, under the payload's own `property_id` (identity-as-input, so a replay reproduces
    /// the row id). Fires the SAME key-agnostic `facet_set` SQL function, so the owner's anchor
    /// resolves per kind via `_property_owner_anchor`.
    KeyedPropertyAssert {
        owner: PropertyOwner,
        key: &'a str,
        value: &'a serde_json::Value,
        weight: f64,
        emitter: EntityId,
    },
    /// Retract one property row bound to its owning edge — the correction verb for the
    /// `anchored-at` span qualifications. No SQL mutation function: the event appends through
    /// the shared `_event_append` chokepoint and the projection runs in Rust
    /// (`project_property_retracted`), the same reconciliation shape `Materialize` uses for
    /// its function-less event. The projector's edge-bound predicate renders the caller's
    /// refusal: zero rows folded (foreign owner, missing id, already retracted) is
    /// [`crate::writes::PropertyRetractError`], one shape for all three.
    PropertyRetract {
        edge: EdgeId,
        property_id: PropertyId,
        emitter: EntityId,
    },
    /// Unset one property KEY on a resource — the key-grain delete verb. No SQL mutation
    /// function: the event appends through the shared `_event_append` chokepoint, then
    /// `project_property_unset` runs the projection, the SQL function `_project_property_unset`.
    /// Idempotent: zero live rows (absent or already-unset key) folds nothing and succeeds —
    /// delete semantics, and a modify-gated caller can already read the meta, so a silent
    /// no-op discloses nothing a read would not.
    PropertyUnset {
        resource: ResourceId,
        key: &'a str,
        emitter: EntityId,
    },
    /// Set a SINGLE-valued property: folds prior active `(owner, key)` rows then asserts this value, so
    /// the key holds one current value (the resource-frontmatter shape). Multi-valued facets use
    /// [`SeedAction::FacetSet`] / [`SeedAction::PropertyAssert`] (append).
    PropertySet {
        resource: ResourceId,
        key: &'a str,
        value: &'a serde_json::Value,
        weight: f64,
        emitter: EntityId,
    },
    /// Commit one data artifact to a resource.
    ///
    /// `kind_owner` is `None` in the ordinary case: the SQL wrapper defaults the family namespace
    /// from the owning resource's home and writes the resolved value INTO the payload before the
    /// event is appended. Pass `Some` only to name another owner's namespace deliberately.
    DataArtifactCommit {
        resource: ResourceId,
        kind: &'a str,
        kind_owner: Option<payloads::KindOwner>,
        intent: payloads::ArtifactIntent,
        precedence: f64,
        /// The bytes. Hashed here, carried to the projector as the `__content` sidecar — never
        /// inside the event payload itself.
        content: &'a serde_json::Value,
        supersedes: &'a [DataArtifactId],
        emitter: EntityId,
    },
    /// Declare a shape for a data-artifact family within one home (spec 2026-08-21).
    ///
    /// `kind_owner` is `None` in the ordinary case: the SQL wrapper defaults the family namespace
    /// from the home and writes the resolved value INTO the payload before the event is appended,
    /// the same identity-as-input pattern `DataArtifactCommit` uses. Pass `Some` only to name
    /// another owner's namespace deliberately.
    ///
    /// The `home` names where the shape lives — polymorphic over `(kb_contexts, kb_cogmaps)`. A
    /// shape never verdicts data its declarer cannot read, because the home bounds the reach.
    ShapeDeclare {
        home: payloads::AnchorRef,
        kind: &'a str,
        kind_owner: Option<payloads::KindOwner>,
        schema: &'a serde_json::Value,
        enforcement: payloads::EnforcementMode,
        emitter: EntityId,
    },
    /// Commit one blob (spec: binary blobs, 2026-09-01, D2/D4/D9). The bytes are already in
    /// object storage at the content-addressed pathname — this action carries the hash, never
    /// the bytes, and the caller's id mints the row (identity-as-input).
    ///
    /// `max_bytes`/`allowlist` are the D9 policy, passed through to the SQL wrapper so the
    /// refusal names the vocabulary from the same values that enforce it. They are
    /// configuration, not code — the caller reads them from config and passes them here.
    BlobCommit {
        id: BlobId,
        home: payloads::AnchorRef,
        owner: ProfileId,
        /// Absent ⇒ originator≡owner (the ResourceCreated COALESCE).
        originator: Option<ProfileId>,
        content_hash: String,
        content_type: String,
        content_bytes: i64,
        max_bytes: i64,
        allowlist: &'a [String],
        emitter: EntityId,
    },
    /// Strike one blob (ruled 2026-09-06 — the shared emptying act). The row empties into the
    /// D5.2 shape and the event appends in the SAME transaction; the strike touches no edge.
    /// The SQL wrapper decides the byte fate from the same-transaction live-row refcount and
    /// returns whether the provider bytes are releasable — the CALLER deletes them after the
    /// commit (a provider call cannot join the transaction).
    BlobDelete { blob: BlobId, emitter: EntityId },
    /// Erase one blob (the erasure act's strike arm). Same act as [`SeedAction::BlobDelete`]
    /// through the SAME act-parameterized wrapper — same D5.2 emptying, same byte fate, no
    /// edge touched — speaking the ERASURE vocabulary (`blob_erased`): the ledger alone tells
    /// the two acts apart.
    BlobErase { blob: BlobId, emitter: EntityId },
    LensCreate {
        /// `None` ⇒ a global system lens (`cogmap_id NULL`).
        cogmap: Option<CogmapId>,
        lens: &'a LensDef,
        emitter: EntityId,
    },
    Materialize {
        /// The anchor the regions were formed over — a context OR a cognitive map.
        anchor: HomeAnchor,
        lens: LensId,
        /// Max event id over the substrate at load time — the point-in-time the projection saw.
        watermark: EventId,
        membership_fingerprint: &'a str,
        region_ids: &'a [RegionId],
        /// The telos as this act computed it (pgvector text form), recorded so the projection — and
        /// therefore replay — can write the anchor's snapshot from the ledger rather than recompute it.
        /// `None` when the anchor has no telos (a context with no live, embedded goals).
        telos: Option<&'a str>,
        emitter: EntityId,
    },
    /// The cheap clock (T6, spec §3.5): re-arm the drift gate after a salience-only refresh.
    SalienceRefresh {
        anchor: HomeAnchor,
        lens: LensId,
        /// The telos the refresh recomputed salience against — the new snapshot.
        telos: Option<&'a str>,
        regions_refreshed: i64,
        emitter: EntityId,
    },
    RelationshipFold {
        edge: EdgeId,
        reason: Option<&'a str>,
        emitter: EntityId,
    },
    BlockMutate {
        block: BlockId,
        /// The revised body as a single prepared block's worth of chunks (re-embedded inline).
        chunks: &'a [PreparedChunk],
        /// The revised block's RAW source bytes, stored verbatim in `kb_block_content` (keyed by
        /// block id — this path hardcodes seq 0 and addresses blocks by id). `None` on paths that
        /// carry no whole-block prose (the scenario CONFORM revise without a body); then the revision
        /// stores no bytes and the resource drops to `body_storage = 'derived'`. Unlike `chunks`, the
        /// raw text rides the `SeedAction` variant, not `PreparedBlock`, because this path fires from
        /// bare chunks with no `PreparedBlock` in hand. See `content_sidecar_with_blocks`'s sibling
        /// construction in `materialize`.
        raw: Option<&'a str>,
        /// Sources this revision incorporated — recorded into `kb_block_provenance` by the projector.
        /// `&[]` for the scenario/charter/no-source paths; the resource-update write path passes the
        /// caller's sources.
        incorporated: &'a [payloads::Incorporation],
        /// Whole-body replace semantics (the write-path update's default): the revised text is the
        /// resource's ENTIRE new body, so the projector folds every sibling live block (their chunk
        /// generations retire; the folded rows keep revisions and provenance as history). `false`
        /// for a per-block revise (`content_block` addressing) — siblings are untouched.
        replaces_body: bool,
        emitter: EntityId,
    },
    /// Attach provenance sources to an EXISTING block without a content revise (issue #355). Unlike
    /// `BlockMutate` (which supersedes chunks and re-embeds), this records `kb_block_provenance` rows
    /// only — no chunk touch, no re-embed, `block_body_hash` unchanged. `incorporated` must be
    /// non-empty (the SQL entry fn rejects an empty list).
    BlockAnnotate {
        block: BlockId,
        incorporated: &'a [payloads::Incorporation],
        emitter: EntityId,
    },
    /// Re-cut one resource's blocks along section boundaries (the re-block substrate). The
    /// manifest is computed by the Rust op — `temper_ingest`'s section slicing plus the
    /// chunk-hash diff against the live blocks — and rides the payload whole. `slices` carries
    /// each CREATED block's verbatim source bytes for the `__blocks` sidecar (keyed by block
    /// id, the mutate-path keying); no chunk content rides the sidecar on the shipped op
    /// shape, because every chunk id references an existing CAS row the projector reparents in
    /// place. On the whole-body replace shape (`manifest.replaces_body`) `chunks` carries the
    /// created blocks' PREPARED chunks — new ids, content, and embeddings ride the sidecar's
    /// chunk map exactly as `BlockMutate`'s do, and the projector inserts them.
    ResourceReblock {
        manifest: payloads::ResourceReblocked,
        slices: &'a [(BlockId, String)],
        /// The created blocks' prepared chunks, in manifest order. Empty unless
        /// `manifest.replaces_body` — the op shape inserts nothing.
        chunks: &'a [crate::content::PreparedChunk],
        emitter: EntityId,
    },
    /// Record an auditor's signed verdict on one `(block, source)` citation (Set 5, spec
    /// §4.1-4.2). Append-only — fires `citation_audited`, projected into `kb_citation_audits`
    /// with no supersession (a later verdict never overwrites an earlier one).
    CitationAudit {
        block: BlockId,
        source: payloads::ProvenanceSource,
        value: f64,
        reason: Option<&'a str>,
        emitter: EntityId,
    },
    /// Append a NEW block at `block.seq` to an existing resource (segmented ingest).
    /// Unlike `BlockMutate` (revise-in-place), this creates a fresh block and fires
    /// the `block_created` event. Idempotent in SQL on (resource, seq, block merkle).
    BlockAppend {
        resource: ResourceId,
        block: &'a PreparedBlock,
        emitter: EntityId,
    },
    /// Replace a cogmap's telos charter with a full role-tagged block set (post-birth populate). The
    /// genesis leaves the telos empty and `BlockMutate` is revise-only, so this is the only primitive that
    /// can deliver (0→N) or re-deliver (N→M) a charter: it folds the prior blocks then projects `blocks`.
    CharterSet {
        cogmap: CogmapId,
        /// The Rust-prepared charter blocks (statement, questions-with-context, framing), pre-embedded.
        blocks: &'a [PreparedBlock],
        emitter: EntityId,
    },
    // ── WS6 4c resource + relationship mutations (live write path) ──
    ResourceDelete {
        resource: ResourceId,
        emitter: EntityId,
    },
    ResourceUpdate {
        resource: ResourceId,
        /// Mutable `kb_resources` columns; `None` ⇒ unchanged (projector COALESCEs).
        title: Option<&'a str>,
        origin_uri: Option<&'a str>,
        emitter: EntityId,
    },
    ResourceRehome {
        resource: ResourceId,
        /// The destination anchor (a `kb_contexts` ref for a context move).
        home: payloads::AnchorRef,
        emitter: EntityId,
    },
    ResourceReassign {
        resource: ResourceId,
        from_profile: ProfileId,
        to_profile: ProfileId,
        emitter: EntityId,
    },
    ContextReassign {
        context: ContextId,
        from_owner_table: &'a str,
        from_owner_id: Uuid,
        to_owner_table: &'a str,
        to_owner_id: Uuid,
        emitter: EntityId,
    },
    ContextRename {
        context: ContextId,
        from_name: &'a str,
        from_slug: &'a str,
        to_name: &'a str,
        to_slug: &'a str,
        emitter: EntityId,
    },
    ContextRetire {
        context: ContextId,
        from_slug: &'a str,
        to_slug: &'a str,
        emitter: EntityId,
    },
    ContextRestore {
        context: ContextId,
        from_slug: &'a str,
        to_slug: &'a str,
        emitter: EntityId,
    },
    RelationshipRetype {
        edge: EdgeId,
        kind: EdgeKind,
        polarity: payloads::EdgePolarity,
        emitter: EntityId,
    },
    RelationshipReweight {
        edge: EdgeId,
        weight: f64,
        emitter: EntityId,
    },
    InvocationOpen {
        invocation: InvocationId,
        trigger_kind: &'a str,
        originating: CogmapId,
        parent: Option<CogmapId>,
        scoped_entity: EntityId,
        emitter: EntityId,
    },
    InvocationClose {
        invocation: InvocationId,
        disposition: payloads::Disposition,
        outcome: serde_json::Value,
        originating: CogmapId,
        emitter: EntityId,
    },
}

impl SeedAction<'_> {
    /// The taxonomy tag this action fires (the typed source for the canonical event name).
    pub fn event_type(&self) -> EventKind {
        match self {
            SeedAction::CogmapGenesis { .. } => EventKind::CogmapSeeded,
            SeedAction::ResourceCreate { .. } => EventKind::ResourceCreated,
            SeedAction::RelationshipAssert { .. } => EventKind::RelationshipAsserted,
            SeedAction::FacetSet { .. } => EventKind::PropertyAsserted,
            SeedAction::PropertyAssert { .. } => EventKind::PropertyAsserted,
            SeedAction::KeyedPropertyAssert { .. } => EventKind::PropertyAsserted,
            SeedAction::PropertyRetract { .. } => EventKind::PropertyRetracted,
            SeedAction::PropertyUnset { .. } => EventKind::PropertyUnset,
            SeedAction::PropertySet { .. } => EventKind::PropertySet,
            SeedAction::DataArtifactCommit { .. } => EventKind::DataArtifactCommitted,
            SeedAction::ShapeDeclare { .. } => EventKind::ShapeDeclared,
            SeedAction::BlobCommit { .. } => EventKind::BlobCommitted,
            SeedAction::BlobDelete { .. } => EventKind::BlobDeleted,
            SeedAction::BlobErase { .. } => EventKind::BlobErased,
            SeedAction::LensCreate { .. } => EventKind::LensCreated,
            SeedAction::Materialize { .. } => EventKind::RegionMaterialized,
            SeedAction::SalienceRefresh { .. } => EventKind::SalienceRefreshed,
            SeedAction::RelationshipFold { .. } => EventKind::RelationshipFolded,
            SeedAction::BlockMutate { .. } => EventKind::BlockMutated,
            SeedAction::BlockAnnotate { .. } => EventKind::BlockProvenanceAnnotated,
            SeedAction::ResourceReblock { .. } => EventKind::ResourceReblocked,
            SeedAction::CitationAudit { .. } => EventKind::CitationAudited,
            SeedAction::BlockAppend { .. } => EventKind::BlockCreated,
            SeedAction::CharterSet { .. } => EventKind::CharterSet,
            SeedAction::ResourceDelete { .. } => EventKind::ResourceDeleted,
            SeedAction::ResourceUpdate { .. } => EventKind::ResourceUpdated,
            SeedAction::ResourceRehome { .. } => EventKind::ResourceRehomed,
            SeedAction::ResourceReassign { .. } => EventKind::ResourceReassigned,
            SeedAction::ContextReassign { .. } => EventKind::ContextReassigned,
            SeedAction::ContextRename { .. } => EventKind::ContextRenamed,
            SeedAction::ContextRetire { .. } => EventKind::ContextRetired,
            SeedAction::ContextRestore { .. } => EventKind::ContextRestored,
            SeedAction::RelationshipRetype { .. } => EventKind::RelationshipRetyped,
            SeedAction::RelationshipReweight { .. } => EventKind::RelationshipReweighted,
            SeedAction::InvocationOpen { .. } => EventKind::DelegatedLaunch,
            SeedAction::InvocationClose { .. } => EventKind::InvocationClosed,
        }
    }
}

/// The ids a fired action produced (record-set return). Variant matches the [`SeedAction`] fired; the
/// caller statically knows which it fired, so the accessors below extract the expected payload.
#[derive(Debug, Clone)]
pub enum Fired {
    CogmapGenesis {
        cogmap: CogmapId,
        telos_resource: ResourceId,
    },
    Resource(ResourceId),
    Context(ContextId),
    Relationship(EdgeId),
    /// The property rows a facet/property fire produced. **Plural:** a `facet` assert writes one
    /// row per inner key, so one act can mint many rows and a scalar here could only name one of
    /// them arbitrarily. A non-facet key yields exactly one element.
    Facet(Vec<PropertyId>),
    Lens(LensId),
    Materialize(EventId),
    Block(BlockId),
    /// The audit row id a `CitationAudit` fire produced (bare `Uuid` — there is no
    /// `CitationAuditId` newtype; `kb_citation_audits` rows are addressed only by this write path
    /// and Task 3's decay aggregation, neither of which needs cross-crate type safety yet).
    CitationAudit(Uuid),
    /// The telos resource id a `CharterSet` fire replaced the charter on.
    Charter(ResourceId),
    Invocation(InvocationId),
    /// The artifact row a `DataArtifactCommit` fire produced, and the conformance verdict
    /// computed at commit time. Singular — one commit, one artifact (unlike `Facet`, where a
    /// multi-valued key mints a row per inner key). The `shape_state` is `NeverDeclared` when no
    /// shape governs the artifact's family; `DeclaredSatisfied` or `DeclaredNotSatisfied` when a
    /// shape is in force and the content was validated against it in Rust; `DeclaredNotYetChecked`
    /// when the shape in force could not be compiled (no verdict row is written), whatever its
    /// enforcement — and then `uncompilable_shape` names that shape and what its compile refused
    /// first, so the door can tell the committer the shape needs amending.
    DataArtifact {
        artifact: DataArtifactId,
        shape_state: payloads::ShapeState,
        uncompilable_shape: Option<crate::writes::UncompilableShapeInForce>,
    },
    /// The shape row a `ShapeDeclare` fire produced. Singular — one declaration, one shape row
    /// (assert/fold: a prior row is folded, not superseded in place).
    Shape(ShapeId),
    /// The blob row a `BlobCommit` fire produced — the EXISTING id on a dedup hit within the
    /// payload's own home (D2 get-or-create, per-home as amended: same bytes in one scope is
    /// one row; the returned id is always the caller's own handle).
    Blob(BlobId),
    /// The strike a `BlobDelete` fire performed. `released` is the same-transaction
    /// live-row refcount's verdict — true when the struck row was the LAST live row
    /// carrying its content hash, so the provider bytes at `pathname` are releasable
    /// (the caller deletes them AFTER the commit). False means another live home still
    /// references the bytes — the strike empties the row and the bytes stay.
    BlobStrike {
        blob: BlobId,
        released: bool,
        pathname: String,
    },
    /// The event id a `ResourceReblock` fire appended (the manifest rode the payload, so the
    /// event id is the only new identity — the created block ids were minted by the op and
    /// carried in).
    ResourceReblock(EventId),
    /// The row a `PropertyRetract` fire folded — the caller's own property id, echoed. A fold
    /// mints nothing: zero rows folded is a refusal, never an empty success.
    PropertyRetract(PropertyId),
    /// How many live rows a `PropertyUnset` fire folded. Zero is SUCCESS here — an absent or
    /// already-unset key is an idempotent no-op, the delete-verb semantics (contrast
    /// `PropertyRetract`, whose zero is a refusal because its caller addresses a row id).
    PropertyUnset(u64),
}

impl Fired {
    /// Extract the artifact id a `DataArtifactCommit` fire produced.
    pub fn data_artifact(self) -> Result<DataArtifactId> {
        match self {
            Fired::DataArtifact { artifact, .. } => Ok(artifact),
            other => anyhow::bail!("expected Fired::DataArtifact, got {other:?}"),
        }
    }

    /// Extract the artifact id and conformance verdict a `DataArtifactCommit` fire produced.
    pub fn data_artifact_verdict(self) -> Result<(DataArtifactId, payloads::ShapeState)> {
        match self {
            Fired::DataArtifact {
                artifact,
                shape_state,
                ..
            } => Ok((artifact, shape_state)),
            other => anyhow::bail!("expected Fired::DataArtifact, got {other:?}"),
        }
    }

    /// Extract the shape id a `ShapeDeclare` fire produced.
    pub fn shape(self) -> Result<ShapeId> {
        match self {
            Fired::Shape(id) => Ok(id),
            other => anyhow::bail!("expected Fired::Shape, got {other:?}"),
        }
    }

    /// Extract the blob id a `BlobCommit` fire produced (the pre-existing id on a dedup hit).
    pub fn blob(self) -> Result<BlobId> {
        match self {
            Fired::Blob(id) => Ok(id),
            other => anyhow::bail!("expected Fired::Blob, got {other:?}"),
        }
    }

    /// Extract the strike verdict a `BlobDelete` fire produced: the struck row's id, whether
    /// the provider bytes are releasable (the same-transaction refcount's answer), and the
    /// content-addressed pathname to delete them at when they are.
    pub fn blob_strike(self) -> Result<(BlobId, bool, String)> {
        match self {
            Fired::BlobStrike {
                blob,
                released,
                pathname,
            } => Ok((blob, released, pathname)),
            other => anyhow::bail!("expected Fired::BlobStrike, got {other:?}"),
        }
    }

    /// Extract the event id a `ResourceReblock` fire produced.
    pub fn reblocked_event(self) -> Result<EventId> {
        match self {
            Fired::ResourceReblock(id) => Ok(id),
            other => anyhow::bail!("expected Fired::ResourceReblock, got {other:?}"),
        }
    }

    /// Extract the cogmap + telos-resource ids a `CogmapGenesis` fire produced.
    pub fn cogmap_genesis(self) -> Result<(CogmapId, ResourceId)> {
        match self {
            Fired::CogmapGenesis {
                cogmap,
                telos_resource,
            } => Ok((cogmap, telos_resource)),
            other => anyhow::bail!("expected Fired::CogmapGenesis, got {other:?}"),
        }
    }

    /// Extract the resource id a `ResourceCreate` fire produced.
    pub fn resource(self) -> Result<ResourceId> {
        match self {
            Fired::Resource(id) => Ok(id),
            other => anyhow::bail!("expected Fired::Resource, got {other:?}"),
        }
    }

    /// Extract the edge id a `RelationshipAssert` fire produced (so a follow-up `RelationshipFold`
    /// can target it — the §4 assert+fold pair).
    pub fn relationship(self) -> Result<EdgeId> {
        match self {
            Fired::Relationship(id) => Ok(id),
            other => anyhow::bail!("expected Fired::Relationship, got {other:?}"),
        }
    }

    /// Extract the event id a `Materialize` fire produced.
    pub fn materialize_event(self) -> Result<EventId> {
        match self {
            Fired::Materialize(id) => Ok(id),
            other => anyhow::bail!("expected Fired::Materialize, got {other:?}"),
        }
    }

    /// Extract the block id a `BlockMutate` fire produced.
    pub fn block(self) -> Result<BlockId> {
        match self {
            Fired::Block(id) => Ok(id),
            other => anyhow::bail!("expected Fired::Block, got {other:?}"),
        }
    }

    /// Extract the audit id a `CitationAudit` fire produced.
    pub fn citation_audit(self) -> Result<Uuid> {
        match self {
            Fired::CitationAudit(id) => Ok(id),
            other => anyhow::bail!("expected Fired::CitationAudit, got {other:?}"),
        }
    }

    /// Extract the property id a `FacetSet` fire produced.
    pub fn facet(self) -> Result<Vec<PropertyId>> {
        match self {
            Fired::Facet(ids) => Ok(ids),
            other => anyhow::bail!("expected Fired::Facet, got {other:?}"),
        }
    }

    /// Extract the retracted row id a `PropertyRetract` fire folded.
    pub fn property_retract(self) -> Result<PropertyId> {
        match self {
            Fired::PropertyRetract(id) => Ok(id),
            other => anyhow::bail!("expected Fired::PropertyRetract, got {other:?}"),
        }
    }

    /// Extract the telos resource id a `CharterSet` fire produced.
    pub fn charter(self) -> Result<ResourceId> {
        match self {
            Fired::Charter(id) => Ok(id),
            other => anyhow::bail!("expected Fired::Charter, got {other:?}"),
        }
    }

    /// Extract the invocation id an `InvocationOpen` fire produced.
    pub fn invocation(self) -> Result<InvocationId> {
        match self {
            Fired::Invocation(id) => Ok(id),
            other => anyhow::bail!("expected Fired::Invocation, got {other:?}"),
        }
    }
}

/// Per-fire authored-act context: the agent's authorship metadata (→ kb_events.metadata), the
/// invocation it is acting under (→ kb_events.invocation_id), and the act-grain thread it belongs to
/// (→ kb_events.correlation_id). Default = a keyboard-holder/system act (no authorship, no
/// invocation, no correlation), so `fire` callers are unchanged.
///
/// Maps 1:1 to `temper_core::types::authorship::ActContext`.
#[derive(Debug, Default, Clone)]
pub struct EventContext {
    pub authorship: Option<payloads::AgentAuthorship>,
    pub invocation: Option<InvocationId>,
    pub correlation: Option<CorrelationId>,
}

impl EventContext {
    fn metadata_json(&self) -> Result<serde_json::Value> {
        Ok(match &self.authorship {
            Some(a) => serde_json::to_value(a)?,
            None => serde_json::json!({}),
        })
    }
    fn invocation_uuid(&self) -> Option<Uuid> {
        self.invocation.map(InvocationId::uuid)
    }
    /// `None` leaves `p_correlation` NULL, so `_event_append` self-roots the event
    /// (`COALESCE(p_correlation, v_ev)`) exactly as it did before correlation was threadable.
    fn correlation_uuid(&self) -> Option<Uuid> {
        self.correlation.map(CorrelationId::uuid)
    }
}

/// The projection half of `property_retracted` — the property family's one event with no SQL
/// mutation function, so fire and replay share THIS body instead of a `_project_*` function (the
/// reconciliation shape `Materialize` set for function-less events). Folds the one live row the
/// payload names, edge-bound: `id`, `owner_table = 'kb_edges'`, `owner_id` from the payload's
/// owner, and the `NOT is_folded` floor — the row persists, the partial unique index sees it as
/// gone, and the address becomes re-assertable. Idempotent by payload under replay: an
/// already-folded (or foreign, or missing) row folds zero rows — replay-normal, where the fire
/// path refuses.
///
/// The write guard runs first on the same connection (spec 2026-09-28 D13): the edge's
/// resource endpoints and then the edge row are locked `FOR KEY SHARE`, and an erased endpoint,
/// or the edge itself once an `edge_erased` record names it, refuses the fold.
pub(crate) async fn project_property_retracted(
    conn: &mut sqlx::PgConnection,
    event_id: Uuid,
    payload: &serde_json::Value,
) -> Result<u64> {
    sqlx::query!(
        "SELECT _resource_write_guard_owner('kb_edges', ($1::jsonb->'owner'->>'id')::uuid)",
        payload,
    )
    .execute(&mut *conn)
    .await?;
    let res = sqlx::query!(
        "UPDATE kb_properties \
         SET is_folded = true, last_event_id = $1 \
         WHERE id = ($2::jsonb->>'property_id')::uuid \
           AND owner_table = 'kb_edges' \
           AND owner_id = ($2::jsonb->'owner'->>'id')::uuid \
           AND NOT is_folded",
        event_id,
        payload,
    )
    .execute(&mut *conn)
    .await?;
    Ok(res.rows_affected())
}

/// The projection of `property_unset` — the key-grain delete verb's fold. The body is the SQL
/// function `_project_property_unset` (migration 20261018100000); this is its one Rust caller,
/// which the fire path and replay both reach, so every projection of the event runs that one body.
/// It runs the write guard first (spec 2026-09-28 D13: the owning resource is locked
/// `FOR KEY SHARE` and an erased one refuses the unset), then folds every live row for
/// `(owner, property_key)` — the predicate `_project_property_set` folds under, minus the
/// insert — then rebuilds the search vector when the key is `keywords`, `descriptor` or `tags`,
/// so folding the last such row leaves no stale vector. Returns the number of rows folded.
/// Idempotent under replay — a second application folds zero rows and the rebuild is a refresh.
pub(crate) async fn project_property_unset(
    conn: &mut sqlx::PgConnection,
    event_id: Uuid,
    payload: &serde_json::Value,
) -> Result<u64> {
    let folded = sqlx::query_scalar!("SELECT _project_property_unset($1, $2)", event_id, payload,)
        .fetch_one(&mut *conn)
        .await?
        .context("_project_property_unset returned null")?;
    u64::try_from(folded).context("_project_property_unset returned a negative row count")
}

/// Fire one seeding action: dispatch it to its SQL function (event + projection, one txn) and return the
/// produced ids. The caller threads a transaction (`&mut *tx`) so a run of fires commits atomically.
/// Classify one SQL error from a data-artifact wrapper call. A `RAISE EXCEPTION`
/// (SQLSTATE `P0001`) whose message carries a `data_artifact_` prefix IS the wrapper's
/// refusal — typed ([`crate::writes::DataArtifactRefusal`]) so the surfaces render its
/// words instead of the 500-class bridge. The prefix is the boundary, and keying on it is
/// the whole point: mapping by error CLASS alone would launder genuine server faults
/// (connection loss, serialization failure, an unrelated `P0001`) into caller refusals.
fn classify_data_artifact_sql_error(e: sqlx::Error) -> anyhow::Error {
    if let sqlx::Error::Database(db) = &e {
        if db.code().as_deref() == Some("P0001") && db.message().starts_with("data_artifact_") {
            return anyhow::Error::new(crate::writes::DataArtifactRefusal {
                message: db.message().to_string(),
            });
        }
    }
    e.into()
}

/// Classify one SQL error from `relationship_assert`. SQLSTATE `TF005` is its refusal of a
/// re-assertion with the other polarity (migration 20261204000010), whose DETAIL is the live
/// edge's id: typed ([`crate::writes::EdgePolarityConflict`]) so every door renders it as the
/// caller's conflict instead of the 500-class bridge. Only that code with a well-formed id is
/// typed; any other error passes through unchanged.
fn classify_relationship_assert_sql_error(
    e: sqlx::Error,
    asked: payloads::EdgePolarity,
) -> anyhow::Error {
    if let sqlx::Error::Database(db) = &e {
        if db.code().as_deref() == Some("TF005") {
            let live_edge = db
                .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
                .and_then(|pg| pg.detail())
                .and_then(|d| Uuid::parse_str(d).ok());
            if let Some(live_edge) = live_edge {
                let live = match asked {
                    payloads::EdgePolarity::Forward => payloads::EdgePolarity::Inverse,
                    payloads::EdgePolarity::Inverse => payloads::EdgePolarity::Forward,
                };
                return anyhow::Error::new(crate::writes::EdgePolarityConflict {
                    live_edge: EdgeId::from(live_edge),
                    live,
                    asked,
                });
            }
        }
    }
    e.into()
}

pub async fn fire(conn: &mut sqlx::PgConnection, action: SeedAction<'_>) -> Result<Fired> {
    fire_with(conn, action, EventContext::default()).await
}

/// Fire one seeding action under an explicit [`EventContext`] (authorship + invocation +
/// correlation). Every correlatable mutation arm threads `ctx` into its SQL call (→
/// `kb_events.metadata`/`invocation_id`/`correlation_id`): the authored-4
/// (`ResourceCreate`/`RelationshipAssert`/`FacetSet`/`RelationshipFold`) plus the non-authored writes
/// (`ResourceUpdate`/`ResourceDelete`/`ResourceRehome`/`ResourceReassign`/`PropertySet`/`BlockMutate`/
/// `BlockAnnotate`/`BlockAppend`/`CharterSet`/`RelationshipRetype`/`RelationshipReweight`), and the
/// keyed edge-owner write (`KeyedPropertyAssert`). The pure-seed/lens/
/// materialize arms (and the legacy 2-arg `PropertyAssert`) ignore it. [`fire`] is the
/// `EventContext::default()` delegate.
pub async fn fire_with(
    conn: &mut sqlx::PgConnection,
    action: SeedAction<'_>,
    ctx: EventContext,
) -> Result<Fired> {
    let ctx_meta = ctx.metadata_json()?;
    let ctx_inv = ctx.invocation_uuid();
    let ctx_corr = ctx.correlation_uuid();
    match action {
        SeedAction::CogmapGenesis {
            name,
            telos_title,
            charter,
            cogmap_id,
            telos_resource_id,
            owner,
            emitter,
        } => {
            let payload = payloads::CogmapSeeded {
                cogmap_id: cogmap_id.unwrap_or_else(|| CogmapId::from(Uuid::now_v7())),
                name: name.to_owned(),
                owner_profile_id: owner,
                telos: payloads::TelosManifest {
                    resource_id: telos_resource_id
                        .unwrap_or_else(|| ResourceId::from(Uuid::now_v7())),
                    title: telos_title.to_owned(),
                    origin_uri: "temper://genesis".into(),
                    blocks: charter.iter().map(payloads::BlockManifest::from).collect(),
                },
            };
            let sidecar = serde_json::to_value(payloads::content_sidecar(charter))?;
            let row = sqlx::query!(
                "SELECT cogmap_id, telos_resource_id FROM cogmap_genesis($1,$2,$3)",
                serde_json::to_value(&payload)?,
                sidecar,
                emitter.uuid(),
            )
            .fetch_one(&mut *conn)
            .await?;
            Ok(Fired::CogmapGenesis {
                cogmap: row
                    .cogmap_id
                    .context("cogmap_genesis returned null cogmap_id")?
                    .into(),
                telos_resource: row
                    .telos_resource_id
                    .context("cogmap_genesis returned null telos_resource_id")?
                    .into(),
            })
        }

        SeedAction::ResourceCreate {
            title,
            origin_uri,
            resource_id,
            home,
            owner,
            originator,
            blocks,
            doc_type,
            emitter,
            segmented,
        } => {
            let payload = payloads::ResourceCreated {
                resource_id: resource_id.unwrap_or_else(|| ResourceId::from(Uuid::now_v7())),
                title: title.to_owned(),
                origin_uri: origin_uri.to_owned(),
                home,
                owner_profile_id: owner,
                originator_profile_id: originator,
                doc_type: doc_type.map(str::to_owned),
                blocks: blocks.iter().map(payloads::BlockManifest::from).collect(),
                segmented,
            };
            let sidecar = serde_json::to_value(payloads::content_sidecar_with_blocks(blocks))?;
            let id = sqlx::query_scalar!(
                "SELECT resource_create($1,$2,$3,$4,$5,$6)",
                serde_json::to_value(&payload)?,
                sidecar,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("resource_create returned null")?;
            Ok(Fired::Resource(id.into()))
        }

        SeedAction::RelationshipAssert {
            src,
            tgt,
            kind,
            polarity,
            label,
            weight,
            home,
            emitter,
        } => {
            let payload = payloads::RelationshipAsserted {
                edge_id: EdgeId::from(Uuid::now_v7()),
                source: src,
                target: tgt,
                edge_kind: kind,
                polarity,
                label: label.map(str::to_owned),
                weight,
                home: home.anchor_ref(),
            };
            let id = sqlx::query_scalar!(
                "SELECT relationship_assert($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| classify_relationship_assert_sql_error(e, polarity))?
            .context("relationship_assert returned null")?;
            Ok(Fired::Relationship(EdgeId::from(id)))
        }

        SeedAction::FacetSet {
            owner,
            values,
            weight,
            emitter,
        } => {
            let payload = payloads::PropertyAsserted {
                property_id: PropertyId::from(Uuid::now_v7()),
                owner: payloads::AnchorRef::from(owner),
                property_key: "facet".into(),
                value: values.clone(),
                weight,
            };
            let ids = sqlx::query_scalar!(
                "SELECT facet_set($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("facet_set returned null")?;
            Ok(Fired::Facet(
                ids.into_iter().map(PropertyId::from).collect(),
            ))
        }

        SeedAction::KeyedPropertyAssert {
            owner,
            key,
            value,
            weight,
            emitter,
        } => {
            let payload = payloads::PropertyAsserted {
                property_id: PropertyId::from(Uuid::now_v7()),
                owner: payloads::AnchorRef::from(owner),
                property_key: key.to_owned(),
                value: value.clone(),
                weight,
            };
            // The same 5-arg `facet_set` call the `FacetSet` arm makes: the keyed write is a
            // correlated authored act, so its events carry the caller's invocation + authorship.
            let ids = sqlx::query_scalar!(
                "SELECT facet_set($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("facet_set returned null")?;
            Ok(Fired::Facet(
                ids.into_iter().map(PropertyId::from).collect(),
            ))
        }

        SeedAction::PropertyAssert {
            resource,
            key,
            value,
            weight,
            emitter,
        } => {
            let payload = payloads::PropertyAsserted {
                property_id: PropertyId::from(Uuid::now_v7()),
                owner: payloads::AnchorRef::resource(resource),
                property_key: key.to_owned(),
                value: value.clone(),
                weight,
            };
            // Reuses the same key-agnostic `facet_set` query as `FacetSet` — no new SQL function.
            let ids = sqlx::query_scalar!(
                "SELECT facet_set($1,$2)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
            )
            .fetch_one(&mut *conn)
            .await?
            .context("facet_set returned null")?;
            Ok(Fired::Facet(
                ids.into_iter().map(PropertyId::from).collect(),
            ))
        }

        SeedAction::PropertySet {
            resource,
            key,
            value,
            weight,
            emitter,
        } => {
            let payload = payloads::PropertySet {
                property_id: PropertyId::from(Uuid::now_v7()),
                owner: payloads::AnchorRef::resource(resource),
                property_key: key.to_owned(),
                value: value.clone(),
                weight,
            };
            let ids = sqlx::query_scalar!(
                "SELECT property_set($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("property_set returned null")?;
            Ok(Fired::Facet(
                ids.into_iter().map(PropertyId::from).collect(),
            ))
        }

        SeedAction::PropertyRetract {
            edge,
            property_id,
            emitter,
        } => {
            let payload = payloads::PropertyRetracted {
                owner: payloads::AnchorRef::edge(edge),
                property_id,
            };
            let payload_value = serde_json::to_value(&payload)?;
            // The event anchors the edge's own home — the resolution the facet_set/property_set
            // wrappers get from `_property_owner_anchor`, asked directly here because this event
            // has no SQL mutation wrapper to resolve it.
            let anchor = sqlx::query!(
                "SELECT a.anchor_table, a.anchor_id FROM _property_owner_anchor($1, $2) a",
                "kb_edges",
                edge.uuid(),
            )
            .fetch_one(&mut *conn)
            .await?;
            let anchor_table = anchor
                .anchor_table
                .context("_property_owner_anchor returned null anchor_table")?;
            let anchor_id = anchor
                .anchor_id
                .context("_property_owner_anchor returned null anchor_id")?;
            let event_id = sqlx::query_scalar!(
                "SELECT _event_append('property_retracted', $1, $2, $3, $4, \
                    p_metadata => $5, p_invocation => $6, p_correlation => $7)",
                emitter.uuid(),
                anchor_table,
                anchor_id,
                payload_value,
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("property_retracted append returned null")?;
            let folded = project_property_retracted(&mut *conn, event_id, &payload_value).await?;
            if folded == 0 {
                return Err(anyhow::Error::new(crate::writes::PropertyRetractError {
                    property_id: property_id.uuid(),
                    edge_id: edge.uuid(),
                }));
            }
            Ok(Fired::PropertyRetract(property_id))
        }

        SeedAction::PropertyUnset {
            resource,
            key,
            emitter,
        } => {
            let payload = payloads::PropertyUnset {
                owner: payloads::AnchorRef::resource(resource),
                property_key: key.to_owned(),
            };
            let payload_value = serde_json::to_value(&payload)?;
            // The event anchors the resource's home — the resolution the property_set wrapper
            // gets from `_property_owner_anchor`, asked directly here because this event has no
            // SQL mutation wrapper.
            let anchor = sqlx::query!(
                "SELECT a.anchor_table, a.anchor_id FROM _property_owner_anchor($1, $2) a",
                "kb_resources",
                resource.uuid(),
            )
            .fetch_one(&mut *conn)
            .await?;
            let anchor_table = anchor
                .anchor_table
                .context("_property_owner_anchor returned null anchor_table")?;
            let anchor_id = anchor
                .anchor_id
                .context("_property_owner_anchor returned null anchor_id")?;
            let event_id = sqlx::query_scalar!(
                "SELECT _event_append('property_unset', $1, $2, $3, $4, \
                    p_metadata => $5, p_invocation => $6, p_correlation => $7)",
                emitter.uuid(),
                anchor_table,
                anchor_id,
                payload_value,
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("property_unset append returned null")?;
            let folded = project_property_unset(&mut *conn, event_id, &payload_value).await?;
            Ok(Fired::PropertyUnset(folded))
        }

        SeedAction::DataArtifactCommit {
            resource,
            kind,
            kind_owner,
            intent,
            precedence,
            content,
            supersedes,
            emitter,
        } => {
            // The wire form of the bytes, hashed exactly as stored. `to_string` on a
            // `serde_json::Value` is deterministic for a given Value (object keys are BTreeMap-
            // ordered), so the hash a reader recomputes from the stored JSONB matches this one.
            let raw = serde_json::to_string(content)?;
            let digest = crate::content::sha256_hex(&raw);

            // ── Commit-time conformance verdict (spec §7.1, §7.2) ─────────────────────
            //
            // The shape in force is resolved through SQL — Rust never re-derives the namespace
            // or the home. When the caller omits kind_owner, the SQL resolver
            // _data_artifact_kind_owner fills it in (the same function data_artifact_commit's
            // wrapper uses), so Rust calls it here within the same transaction. Then
            // _data_artifact_shape_in_force resolves the home via _data_artifact_anchor and
            // looks up the live shape for (home, kind_owner, kind).
            //
            // If a shape is in force, the content is validated against its JSON Schema in Rust
            // (spec §7.2: there is no in-database validator). Under `enforcing` + non-conformance
            // the commit is refused and no artifact row is written. Under `advisory` the commit
            // succeeds and the verdict is DeclaredNotSatisfied. When no shape is in force the
            // verdict stays NeverDeclared — persistence never requires a prior declaration. A
            // shape that cannot be compiled has no verdict to give: see the match below.
            let (ko_table, ko_id) = match kind_owner {
                Some(ref ko) => (ko.owner_table().to_string(), ko.owner_id()),
                None => {
                    let row = sqlx::query!(
                        "SELECT owner_table, owner_id FROM _data_artifact_kind_owner($1)",
                        resource.uuid(),
                    )
                    .fetch_one(&mut *conn)
                    .await?;
                    (
                        row.owner_table
                            .context("_data_artifact_kind_owner returned null owner_table")?,
                        row.owner_id
                            .context("_data_artifact_kind_owner returned null owner_id")?,
                    )
                }
            };

            let shape = sqlx::query!(
                "SELECT shape_id, shape_version, schema, enforcement \
                 FROM _data_artifact_shape_in_force($1,$2,$3,$4)",
                resource.uuid(),
                ko_table.as_str(),
                ko_id,
                kind,
            )
            .fetch_optional(&mut *conn)
            .await?;

            // Compile once. The verdict and the one detail recorded come from a single
            // `validate` pass, which stops at the first violation, cut to a bound. Compiling a JSON Schema is the expensive part — doing it twice per
            // commit is wasteful and was flagged in review. The failure is owned strings because
            // `ValidationError` borrows from the validator (which is dropped here).
            let (shape_state, validation_failure, uncompilable_shape): (
                payloads::ShapeState,
                Option<(String, String)>,
                Option<crate::writes::UncompilableShapeInForce>,
            ) = match &shape {
                None => (payloads::ShapeState::NeverDeclared, None, None),
                Some(row) => {
                    let schema = row
                        .schema
                        .as_ref()
                        .context("shape in force returned null schema")?;
                    let enforcement = row
                        .enforcement
                        .as_deref()
                        .context("shape in force returned null enforcement despite CHECK")?;
                    // A shape that cannot be compiled (malformed, or not a field tree) has no rule
                    // to check, so the artifact is recorded unchecked under either enforcement
                    // (task 01a15661-8460-739d-9ed3-f1e8ccbf9b69). An `enforcing` family is not
                    // refused: a shape stored before the field-tree rule (v0.6.3) was enforced by
                    // the general compiler then, and refusing every commit to it would leave the
                    // family unwritable until its schema is rewritten. It reads
                    // `declared_not_yet_checked`, never as checked, and the commit names the shape
                    // so the door can say it needs amending. Declare still refuses a new one.
                    // Nothing here carries the compiler's text.
                    match crate::shape_schema::compile(schema) {
                        Ok(validator) => {
                            match crate::shape_schema::first_failure(&validator, content) {
                                None => (payloads::ShapeState::DeclaredSatisfied, None, None),
                                Some((path, msg)) if enforcement == "enforcing" => {
                                    // TYPED, not a bare bail: this is a refusal the caller can
                                    // satisfy, and the surfaces must render the violation instead
                                    // of the 500-class bridge. The message names the first
                                    // violating location and reason, cut to a bound.
                                    return Err(anyhow::Error::new(
                                        crate::writes::DataArtifactRefusal {
                                            message: format!(
                                                "data_artifact_commit: content does not conform \
                                                 to the enforcing shape in force for this family \
                                                 — {path}: {msg}"
                                            ),
                                        },
                                    ));
                                }
                                Some(failure) => (
                                    payloads::ShapeState::DeclaredNotSatisfied,
                                    Some(failure),
                                    None,
                                ),
                            }
                        }
                        Err(refused) => {
                            tracing::warn!(
                                shape_id = ?row.shape_id,
                                kind = kind,
                                kind_owner_table = %ko_table,
                                kind_owner_id = %ko_id,
                                enforcement = enforcement,
                                "shape in force cannot be compiled; the commit is recorded \
                                 without a verdict"
                            );
                            let uncompilable_shape = row.shape_id.map(|shape_id| {
                                crate::writes::UncompilableShapeInForce {
                                    shape_id,
                                    enforcing: enforcement == "enforcing",
                                    refused,
                                }
                            });
                            (
                                payloads::ShapeState::DeclaredNotYetChecked,
                                None,
                                uncompilable_shape,
                            )
                        }
                    }
                }
            };

            let payload = payloads::DataArtifactCommitted {
                artifact_id: DataArtifactId::from(Uuid::now_v7()),
                resource_id: resource,
                // A placeholder is NOT written here. When the caller names no namespace the field
                // is omitted from the JSON entirely, and the SQL wrapper fills it in before
                // appending the event — so the stored payload always carries a resolved namespace
                // and replay never has to re-derive one.
                kind_owner: kind_owner.unwrap_or(payloads::KindOwner::Profile(Uuid::nil())),
                artifact_kind: kind.to_owned(),
                intent,
                precedence,
                content_hash: digest.clone(),
                content_bytes: raw.len() as i64,
                supersedes: supersedes.to_vec(),
            };

            let mut wire = serde_json::to_value(&payload)?;
            if kind_owner.is_none() {
                // Let the wrapper's default win. Serializing `KindOwner` unconditionally would put
                // a nil profile id on the wire and the wrapper would honour it as an explicit
                // choice — a silently wrong namespace, which is worse than either a refusal or a
                // default.
                wire.as_object_mut()
                    .context("artifact payload is not an object")?
                    .remove("kind_owner");
            } else {
                // An EXPLICIT namespace must reach the wrapper the same way — top-level
                // `kind_owner_table`/`kind_owner_id`, the keys its defaulting arm and projector
                // read. `ko_table`/`ko_id` above already resolved the same pair (for the
                // shape-in-force lookup), so reuse them rather than re-derive.
                let obj = wire
                    .as_object_mut()
                    .context("artifact payload is not an object")?;
                obj.insert("kind_owner_table".to_string(), serde_json::json!(ko_table));
                obj.insert("kind_owner_id".to_string(), serde_json::json!(ko_id));
            }

            // The bytes ride their OWN argument, exactly as `resource_create(p_payload, p_content, …)`
            // does. Never inside `wire`: whatever is in the payload is what `_event_append` writes
            // verbatim into `kb_events`, so smuggling content there would put artifact bodies in the
            // ledger and silently defeat the hash-not-body property. The wrapper refuses a payload
            // carrying a content key, so this is enforced on both sides of the boundary.
            let ids = sqlx::query_scalar!(
                "SELECT data_artifact_commit($1,$2,$3,$4,$5,$6)",
                wire,
                content,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await
            .map_err(classify_data_artifact_sql_error)?
            .context("data_artifact_commit returned null")?;
            let artifact_uuid = ids.first().copied().ok_or_else(|| {
                anyhow::anyhow!("data_artifact_commit returned an empty id array")
            })?;

            // Persist the verdict so the read path can match it against the staleness triple
            // (spec §7.5). Only when a shape is in force AND was checked — NeverDeclared means no
            // shape governs the family, and DeclaredNotYetChecked (the shape could not be
            // compiled) means there was no verdict to record, so no row is written and
            // _data_artifact_shape_state reads the artifact as not yet checked. The verdict row's
            // (shape_id, shape_version, content_hash) are written here so
            // _data_artifact_shape_state can match against them on the read side.
            let checked_shape = shape
                .as_ref()
                .filter(|_| shape_state != payloads::ShapeState::DeclaredNotYetChecked);
            if let Some(row) = checked_shape {
                let satisfied = shape_state == payloads::ShapeState::DeclaredSatisfied;
                let detail = if satisfied {
                    None
                } else {
                    // Reuse the failure found during the verdict decision above —
                    // recompiling the schema a second time was wasteful and flagged in review.
                    validation_failure
                        .as_ref()
                        .map(|(path, msg)| crate::shape_schema::failure_detail(path, msg))
                };
                sqlx::query!(
                    "SELECT data_artifact_verdict_upsert($1,$2,$3,$4,$5,$6)",
                    artifact_uuid,
                    row.shape_id,
                    row.shape_version,
                    digest,
                    satisfied,
                    detail,
                )
                .execute(&mut *conn)
                .await?;
            }

            Ok(Fired::DataArtifact {
                artifact: DataArtifactId::from(artifact_uuid),
                shape_state,
                uncompilable_shape,
            })
        }

        SeedAction::ShapeDeclare {
            home,
            kind,
            kind_owner,
            schema,
            enforcement,
            emitter,
        } => {
            let payload = payloads::ShapeDeclared {
                shape_id: ShapeId::from(Uuid::now_v7()),
                home_anchor: home,
                // A placeholder is NOT written here, mirroring DataArtifactCommit. When the caller
                // names no namespace the field is omitted from the JSON entirely, and the SQL
                // wrapper fills it in before appending the event — so the stored payload always
                // carries a resolved namespace and replay never has to re-derive one.
                kind_owner: kind_owner.unwrap_or(payloads::KindOwner::Profile(Uuid::nil())),
                artifact_kind: kind.to_owned(),
                schema: schema.clone(),
                enforcement,
                // 0 is a placeholder; the SQL wrapper computes the real chain depth (version) from
                // the folded lineage and writes it INTO the payload before the event is appended, so
                // the stored payload always carries the resolved version.
                shape_version: 0,
            };

            let mut wire = serde_json::to_value(&payload)?;
            // Flatten `home_anchor` into top-level `home_anchor_table`/`home_anchor_id` so the SQL
            // wrapper can read them as top-level payload keys (matching how the projector and the
            // kb_data_artifact_shapes columns are keyed). The typed `AnchorRef` stays in the Rust
            // struct; the wire carries the flattened form.
            wire.as_object_mut()
                .context("shape payload is not an object")?
                .remove("home_anchor");
            wire.as_object_mut()
                .context("shape payload is not an object")?
                .insert(
                    "home_anchor_table".to_string(),
                    serde_json::json!(match home.table {
                        payloads::AnchorTable::Contexts => "kb_contexts",
                        payloads::AnchorTable::Cogmaps => "kb_cogmaps",
                        _ => anyhow::bail!("shape home must be a context or cogmap anchor"),
                    }),
                );
            wire.as_object_mut()
                .context("shape payload is not an object")?
                .insert("home_anchor_id".to_string(), serde_json::json!(home.id));
            match kind_owner {
                None => {
                    // Let the wrapper's default win. Serializing `KindOwner` unconditionally would put
                    // a nil profile id on the wire and the wrapper would honour it as an explicit
                    // choice — a silently wrong namespace, the same hazard DataArtifactCommit guards.
                    wire.as_object_mut()
                        .context("shape payload is not an object")?
                        .remove("kind_owner");
                }
                Some(ko) => {
                    // An EXPLICIT namespace must reach the wrapper's defaulting arm, which reads the
                    // top-level `kind_owner_table`/`kind_owner_id` keys — the same flattened form
                    // `home_anchor` takes above. The typed enum alone serializes under `kind_owner`
                    // with variant-named keys the wrapper never reads, so leaving this flatten out
                    // silently drops the caller's choice back into the default arm: an empty context
                    // refuses, and a populated one is qualified with a namespace nobody named.
                    let obj = wire
                        .as_object_mut()
                        .context("shape payload is not an object")?;
                    obj.insert(
                        "kind_owner_table".to_string(),
                        serde_json::json!(ko.owner_table()),
                    );
                    obj.insert(
                        "kind_owner_id".to_string(),
                        serde_json::json!(ko.owner_id()),
                    );
                }
            }
            // shape_version is a placeholder until the wrapper resolves the chain depth; remove it
            // so the wrapper's computed value is the only one written to the ledger.
            wire.as_object_mut()
                .context("shape payload is not an object")?
                .remove("shape_version");

            let ids = sqlx::query_scalar!(
                "SELECT data_artifact_shape_declare($1,$2,$3,$4,$5)",
                wire,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await
            .map_err(classify_data_artifact_sql_error)?
            .context("data_artifact_shape_declare returned null")?;
            Ok(Fired::Shape(
                ids.first().copied().map(ShapeId::from).ok_or_else(|| {
                    anyhow::anyhow!("data_artifact_shape_declare returned an empty id array")
                })?,
            ))
        }

        SeedAction::BlobCommit {
            id,
            home,
            owner,
            originator,
            content_hash,
            content_type,
            content_bytes,
            max_bytes,
            allowlist,
            emitter,
        } => {
            // Home must be a context or cogmap anchor — a blob is homed in resource-terms, never
            // in a resource or edge (D2). Refuse here rather than let the wrapper's refusal carry
            // a vocabulary question the caller already answered wrong.
            anyhow::ensure!(
                matches!(
                    home.table,
                    payloads::AnchorTable::Contexts | payloads::AnchorTable::Cogmaps
                ),
                "blob home must be a context or cogmap anchor"
            );

            // The content-addressed pathname is DERIVED here and verified again in SQL (D1:
            // addressing is enforced, not assumed — defense in depth across the boundary).
            let blob_pathname = crate::blob_store::blob_pathname(&content_hash);

            let payload = payloads::BlobCommitted {
                blob_id: id,
                home,
                owner_profile_id: owner,
                originator_profile_id: originator,
                content_hash: content_hash.clone(),
                blob_pathname,
                content_type,
                content_bytes,
            };

            let ids = sqlx::query_scalar!(
                "SELECT blob_commit($1,$2,$3,$4,$5,$6,$7)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                max_bytes,
                allowlist as &[String],
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("blob_commit returned null")?;
            Ok(Fired::Blob(
                ids.first()
                    .copied()
                    .map(BlobId::from)
                    .ok_or_else(|| anyhow::anyhow!("blob_commit returned an empty id array"))?,
            ))
        }

        SeedAction::BlobDelete { blob, emitter } => {
            // Identity-only payload (the ResourceDeleted shape): the envelope carries the home
            // (the wrapper resolves it off the row for the producing anchor), the actor, and
            // the time; custody is derivable by replay — never stamped.
            let payload = payloads::BlobDeleted { blob_id: blob };
            // The wrapper is act-parameterized (p_event_type): the erasure arm registers and
            // fires its own type through the same wrapper + projector; this arm speaks the
            // delete act's ruled vocabulary.
            let row = sqlx::query!(
                r#"SELECT blob_id, released, pathname
                     FROM blob_delete($1,$2,$3,$4,$5,$6)"#,
                EventKind::BlobDeleted.as_canonical_name(),
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await
            .context("blob_delete returned no row")?;
            Ok(Fired::BlobStrike {
                // The wrapper's RETURNS TABLE columns arrive as nullable OUT parameters —
                // sqlx cannot see through them — but the body guarantees all three on the
                // success path: the struck row's id, its release verdict, and its pathname
                // (an already-struck row RAISES, it never returns a null-shaped row).
                blob: BlobId::from(
                    row.blob_id
                        .expect("blob_delete returns the struck row's id"),
                ),
                released: row
                    .released
                    .expect("blob_delete always returns a release verdict"),
                pathname: row
                    .pathname
                    .expect("blob_delete returns the live row's pathname — absence RAISEs"),
            })
        }

        SeedAction::BlobErase { blob, emitter } => {
            // The ERASURE arm of the same act: identity-only payload (the exact BlobDeleted
            // shape) through the SAME act-parameterized wrapper + projector. Nothing is
            // duplicated here but the vocabulary — the row shape and byte fate are the
            // wrapper's, and no row-shape marker of which act emptied may ever exist.
            let payload = payloads::BlobErased { blob_id: blob };
            let row = sqlx::query!(
                r#"SELECT blob_id, released, pathname
                     FROM blob_delete($1,$2,$3,$4,$5,$6)"#,
                EventKind::BlobErased.as_canonical_name(),
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await
            .context("blob_delete returned no row")?;
            Ok(Fired::BlobStrike {
                blob: BlobId::from(
                    row.blob_id
                        .expect("blob_delete returns the struck row's id"),
                ),
                released: row
                    .released
                    .expect("blob_delete always returns a release verdict"),
                pathname: row
                    .pathname
                    .expect("blob_delete returns the live row's pathname — absence RAISEs"),
            })
        }

        SeedAction::LensCreate {
            cogmap,
            lens,
            emitter,
        } => {
            let payload = payloads::LensCreated {
                lens_id: LensId::from(Uuid::now_v7()),
                cogmap_id: cogmap,
                name: lens.name.clone(),
                selection_kind: "homed".into(),
                weights: payloads::LensWeights {
                    express: lens.w_express,
                    contains: lens.w_contains,
                    leads_to: lens.w_leads_to,
                    near: lens.w_near,
                    prop: lens.w_prop,
                    cos: lens.w_cos,
                },
                knn_k: lens.knn_k,
                cos_floor: lens.cos_floor,
                telos: lens.telos.clone(),
                salience: payloads::SalienceWeights {
                    telos: lens.s_telos,
                    reference: lens.s_ref,
                    central: lens.s_central,
                },
                resolution: lens.resolution,
            };
            let id = sqlx::query_scalar!(
                "SELECT lens_create($1,$2)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
            )
            .fetch_one(&mut *conn)
            .await?
            .context("lens_create returned null")?;
            Ok(Fired::Lens(id.into()))
        }

        SeedAction::Materialize {
            anchor,
            lens,
            watermark,
            membership_fingerprint,
            region_ids,
            telos,
            emitter,
        } => {
            // The emitter is the actor on whose behalf materialization runs — passed explicitly, never
            // derived from "latest event" (NULL on an empty log, arbitrary on occurred_at ties). The
            // payload records the act's full identity (anchor, lens, watermark, fingerprint, region
            // ids); region ROWS stay Rust-side derived compute (write.rs).
            let payload = payloads::RegionMaterialized {
                home_anchor_table: anchor.into(),
                home_anchor_id: anchor.uuid(),
                // dual-written through the expand window; None for a context act.
                cogmap_id: anchor.cogmap_id(),
                lens_id: lens,
                watermark_event_id: watermark,
                membership_fingerprint: membership_fingerprint.to_owned(),
                region_ids: region_ids.to_vec(),
                telos_centroid: telos.map(str::to_owned),
            };
            let id = sqlx::query_scalar!(
                "SELECT region_materialize($1,$2)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
            )
            .fetch_one(&mut *conn)
            .await?
            .context("region_materialize returned null")?;
            Ok(Fired::Materialize(EventId::from(id)))
        }

        SeedAction::SalienceRefresh {
            anchor,
            lens,
            telos,
            regions_refreshed,
            emitter,
        } => {
            let payload = payloads::SalienceRefreshed {
                home_anchor_table: anchor.into(),
                home_anchor_id: anchor.uuid(),
                lens_id: lens,
                telos_centroid: telos.map(str::to_owned),
                regions_refreshed,
            };
            let id = sqlx::query_scalar!(
                "SELECT salience_refresh($1,$2)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
            )
            .fetch_one(&mut *conn)
            .await?
            .context("salience_refresh returned null")?;
            Ok(Fired::Materialize(EventId::from(id)))
        }

        SeedAction::RelationshipFold {
            edge,
            reason,
            emitter,
        } => {
            let payload = payloads::RelationshipFolded {
                edge_id: edge,
                reason: reason.map(str::to_owned),
            };
            let id = sqlx::query_scalar!(
                "SELECT relationship_fold($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("relationship_fold returned null")?;
            Ok(Fired::Relationship(EdgeId::from(id)))
        }

        SeedAction::BlockMutate {
            block,
            chunks,
            raw,
            incorporated,
            replaces_body,
            emitter,
        } => {
            let payload = payloads::BlockMutated {
                block_id: block,
                chunks: chunks.iter().map(payloads::ChunkManifest::from).collect(),
                incorporated: incorporated.to_vec(), // recorded into kb_block_provenance by the projector
                replaces_body,
            };
            // The mutate sidecar keys `__blocks` by BLOCK ID (this path hardcodes seq 0), unlike the
            // create/append sidecar which keys by seq — hence the sibling construction rather than
            // `content_sidecar_with_blocks`.
            let mut chunk_map = std::collections::HashMap::new();
            payloads::content_sidecar_chunks(&mut chunk_map, chunks);
            let sidecar = payloads::ContentSidecar {
                chunks: chunk_map,
                blocks: raw.map(|text| {
                    std::collections::HashMap::from([(
                        block.to_string(),
                        payloads::BlockContent::of(text),
                    )])
                }),
            };
            let id = sqlx::query_scalar!(
                "SELECT block_mutate($1,$2,$3,$4,$5,$6)",
                serde_json::to_value(&payload)?,
                serde_json::to_value(&sidecar)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("block_mutate returned null")?;
            Ok(Fired::Block(BlockId::from(id)))
        }

        SeedAction::BlockAnnotate {
            block,
            incorporated,
            emitter,
        } => {
            // Annotate-only: no chunk manifest, no content sidecar. The projector records
            // provenance rows via `_insert_block_provenance` and touches nothing else.
            let payload = payloads::BlockProvenanceAnnotated {
                block_id: block,
                incorporated: incorporated.to_vec(),
            };
            let id = sqlx::query_scalar!(
                "SELECT block_annotate($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("block_annotate returned null")?;
            Ok(Fired::Block(BlockId::from(id)))
        }

        SeedAction::ResourceReblock {
            manifest,
            slices,
            chunks,
            emitter,
        } => {
            // The re-block sidecar carries NO chunk content on the shipped op shape — every
            // chunk id references an existing CAS row the projector reparents in place. Only
            // `__blocks` rides: each CREATED block's verbatim slice bytes, keyed by block id
            // (the mutate-path keying — a re-block addresses blocks by id, never by seq). On
            // the whole-body replace shape the created blocks MINT their chunks: the chunk map
            // carries each prepared chunk's content/embedding exactly as the mutate sidecar
            // does, keyed by chunk id.
            let mut chunk_map = std::collections::HashMap::new();
            payloads::content_sidecar_chunks(&mut chunk_map, chunks);
            let sidecar = payloads::ContentSidecar {
                chunks: chunk_map,
                blocks: (!slices.is_empty()).then(|| {
                    slices
                        .iter()
                        .map(|(id, text)| (id.to_string(), payloads::BlockContent::of(text)))
                        .collect::<std::collections::HashMap<_, _>>()
                }),
            };
            let id = sqlx::query_scalar!(
                "SELECT resource_reblock($1,$2,$3,$4,$5,$6)",
                serde_json::to_value(&manifest)?,
                serde_json::to_value(&sidecar)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("resource_reblock returned null")?;
            Ok(Fired::ResourceReblock(EventId::from(id)))
        }

        SeedAction::CitationAudit {
            block,
            source,
            value,
            reason,
            emitter,
        } => {
            // The float rides the payload; the auditor's OWN confidence in its verdict rides
            // `ctx_meta` instead (spec §4.2's self-grading prohibition — see `EventContext`).
            let payload = payloads::CitationAudited {
                block_id: block,
                source,
                value,
                reason: reason.map(str::to_owned),
            };
            let id = sqlx::query_scalar!(
                "SELECT citation_audit($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("citation_audit returned null")?;
            Ok(Fired::CitationAudit(id))
        }

        SeedAction::BlockAppend {
            resource,
            block,
            emitter,
        } => {
            // block_created carries the block manifest (chunk structure/hashes, never
            // prose — CAS rule) so replay reprojects via _project_block_created, exactly
            // like resource_created. Prose/embeddings ride the transient sidecar.
            let payload = payloads::BlockCreated {
                resource_id: resource,
                block: payloads::BlockManifest::from(block),
            };
            let sidecar = serde_json::to_value(payloads::content_sidecar_with_blocks(
                std::slice::from_ref(block),
            ))?;
            let id = sqlx::query_scalar!(
                "SELECT block_append($1,$2,$3,$4,$5,$6)",
                serde_json::to_value(&payload)?,
                sidecar,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("block_append returned null")?;
            Ok(Fired::Block(BlockId::from(id)))
        }

        SeedAction::CharterSet {
            cogmap,
            blocks,
            emitter,
        } => {
            let payload = payloads::CharterSet {
                cogmap_id: cogmap,
                blocks: blocks.iter().map(payloads::BlockManifest::from).collect(),
            };
            let sidecar = serde_json::to_value(payloads::content_sidecar(blocks))?;
            let telos = sqlx::query_scalar!(
                "SELECT cogmap_charter_set($1,$2,$3,$4,$5,$6)",
                serde_json::to_value(&payload)?,
                sidecar,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("cogmap_charter_set returned null")?;
            Ok(Fired::Charter(telos.into()))
        }

        SeedAction::ResourceDelete { resource, emitter } => {
            let payload = payloads::ResourceDeleted {
                resource_id: resource,
            };
            let id = sqlx::query_scalar!(
                "SELECT resource_delete($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("resource_delete returned null")?;
            Ok(Fired::Resource(ResourceId::from(id)))
        }

        SeedAction::ResourceUpdate {
            resource,
            title,
            origin_uri,
            emitter,
        } => {
            let payload = payloads::ResourceUpdated {
                resource_id: resource,
                title: title.map(str::to_owned),
                origin_uri: origin_uri.map(str::to_owned),
            };
            let id = sqlx::query_scalar!(
                "SELECT resource_update($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("resource_update returned null")?;
            Ok(Fired::Resource(ResourceId::from(id)))
        }

        SeedAction::ResourceRehome {
            resource,
            home,
            emitter,
        } => {
            let payload = payloads::ResourceRehomed {
                resource_id: resource,
                home,
            };
            let id = sqlx::query_scalar!(
                "SELECT resource_rehome($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("resource_rehome returned null")?;
            Ok(Fired::Resource(ResourceId::from(id)))
        }

        SeedAction::ResourceReassign {
            resource,
            from_profile,
            to_profile,
            emitter,
        } => {
            let payload = payloads::ResourceReassigned {
                resource_id: resource,
                from_profile_id: from_profile,
                to_profile_id: to_profile,
            };
            let id = sqlx::query_scalar!(
                "SELECT resource_reassign($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("resource_reassign returned null")?;
            Ok(Fired::Resource(ResourceId::from(id)))
        }

        SeedAction::ContextReassign {
            context,
            from_owner_table,
            from_owner_id,
            to_owner_table,
            to_owner_id,
            emitter,
        } => {
            let payload = payloads::ContextReassigned {
                context_id: context,
                from_owner_table: from_owner_table.to_string(),
                from_owner_id,
                to_owner_table: to_owner_table.to_string(),
                to_owner_id,
            };
            let id = sqlx::query_scalar!(
                "SELECT context_reassign($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("context_reassign returned null")?;
            Ok(Fired::Context(ContextId::from(id)))
        }

        SeedAction::ContextRename {
            context,
            from_name,
            from_slug,
            to_name,
            to_slug,
            emitter,
        } => {
            let payload = payloads::ContextRenamed {
                context_id: context,
                from_name: from_name.to_string(),
                from_slug: from_slug.to_string(),
                to_name: to_name.to_string(),
                to_slug: to_slug.to_string(),
            };
            let id = sqlx::query_scalar!(
                "SELECT context_rename($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("context_rename returned null")?;
            Ok(Fired::Context(ContextId::from(id)))
        }

        SeedAction::ContextRetire {
            context,
            from_slug,
            to_slug,
            emitter,
        } => {
            let payload = payloads::ContextRetired {
                context_id: context,
                from_slug: from_slug.to_string(),
                to_slug: to_slug.to_string(),
            };
            let id = sqlx::query_scalar!(
                "SELECT context_retire($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("context_retire returned null")?;
            Ok(Fired::Context(ContextId::from(id)))
        }

        SeedAction::ContextRestore {
            context,
            from_slug,
            to_slug,
            emitter,
        } => {
            let payload = payloads::ContextRestored {
                context_id: context,
                from_slug: from_slug.to_string(),
                to_slug: to_slug.to_string(),
            };
            let id = sqlx::query_scalar!(
                "SELECT context_restore($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("context_restore returned null")?;
            Ok(Fired::Context(ContextId::from(id)))
        }

        SeedAction::RelationshipRetype {
            edge,
            kind,
            polarity,
            emitter,
        } => {
            let payload = payloads::RelationshipRetyped {
                edge_id: edge,
                edge_kind: kind,
                polarity,
            };
            let id = sqlx::query_scalar!(
                "SELECT relationship_retype($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("relationship_retype returned null")?;
            Ok(Fired::Relationship(EdgeId::from(id)))
        }

        SeedAction::RelationshipReweight {
            edge,
            weight,
            emitter,
        } => {
            let payload = payloads::RelationshipReweighted {
                edge_id: edge,
                weight,
            };
            let id = sqlx::query_scalar!(
                "SELECT relationship_reweight($1,$2,$3,$4,$5)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
                ctx_meta,
                ctx_inv,
                ctx_corr,
            )
            .fetch_one(&mut *conn)
            .await?
            .context("relationship_reweight returned null")?;
            Ok(Fired::Relationship(EdgeId::from(id)))
        }

        SeedAction::InvocationOpen {
            invocation,
            trigger_kind,
            originating,
            parent,
            scoped_entity,
            emitter,
        } => {
            let payload = payloads::DelegatedLaunch {
                invocation_id: invocation,
                trigger_kind: trigger_kind.to_owned(),
                originating_cogmap_id: originating,
                parent_cogmap_id: parent,
                scoped_entity_id: scoped_entity,
            };
            let id = sqlx::query_scalar!(
                "SELECT invocation_open($1,$2)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
            )
            .fetch_one(&mut *conn)
            .await?
            .context("invocation_open returned null")?;
            Ok(Fired::Invocation(InvocationId::from(id)))
        }

        SeedAction::InvocationClose {
            invocation,
            disposition,
            outcome,
            originating: _,
            emitter,
        } => {
            let payload = payloads::InvocationClosed {
                invocation_id: invocation,
                disposition,
                outcome,
            };
            sqlx::query_scalar!(
                "SELECT invocation_close($1,$2)",
                serde_json::to_value(&payload)?,
                emitter.uuid(),
            )
            .fetch_one(&mut *conn)
            .await?;
            Ok(Fired::Invocation(invocation))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every typed event name must round-trip through `EventKind`.
    ///
    /// `from_canonical_name` ends in `_ => return None`, so unlike `as_canonical_name` it is NOT
    /// compiler-forced: a missing arm compiles cleanly and then hard-fails at RUNTIME in
    /// `replay.rs`'s "no projector for event type {name}" — against any database that has ever
    /// recorded that act. That is precisely how `resource_finalized` shipped broken (see its
    /// `EventKind` doc comment), and it stayed broken because nothing tested this function: before
    /// this test, `from_canonical_name` had zero coverage anywhere in the repo.
    ///
    /// Driven off `payloads::TYPED_EVENT_NAMES` rather than a hand-listed array so it cannot drift
    /// as names are added — that const is itself set-equality-tested against the committed snapshot
    /// fixtures by `tests/payload_schema.rs`.
    ///
    /// Does NOT cover names that live in `kb_event_types` without a `TYPED_EVENT_NAMES` entry (the
    /// NULL-`payload_schema` permissive set, e.g. `charter_set`). Closing that gap properly wants an
    /// `EventKind::ALL` const, which is a larger change than the event this test shipped with.
    ///
    /// # The four exclusions
    ///
    /// `TYPED_EVENT_NAMES` means "has a published payload schema", NOT "has a projector". Four names
    /// are registered vocabulary with **no write path**: they appear only in `canonical_seed.sql`'s
    /// registry INSERT, and `rg '_event_append\('<name>'` finds no call site for any of them. Nothing
    /// can emit them, so no database can contain one, so replay can never meet one. Their missing
    /// `EventKind` arms are latent rather than broken — the same posture `verify_ledger_roundtrip`
    /// states for its own catch-all ("taxonomy entries no write path emits yet ... add an arm when a
    /// write path begins emitting one").
    ///
    /// **If you wire a write path for any of these, delete it from this list first** — that is the
    /// moment its missing arm stops being latent and becomes the `resource_finalized` bug again.
    const NO_WRITE_PATH_YET: [&str; 4] = [
        "relationship_decayed",
        "relationship_corrected",
        "block_folded",
        "block_provenance_corrected",
    ];

    /// A foreign type with no `EventKind` arm breaks `replay()` on any instance that ever received
    /// one — `replay` resolves every `kb_events` row through `from_canonical_name` and errors on a
    /// miss. `webhook_received` shipped in that state (S2 chunk B) and nothing noticed, because the
    /// test below iterates `TYPED_EVENT_NAMES` and a permissive foreign type is deliberately absent
    /// from it. This closes the hole rather than fixing the one instance of it.
    #[test]
    fn every_foreign_event_name_round_trips_through_event_kind() {
        for name in crate::payloads::FOREIGN_EVENT_NAMES {
            let kind = EventKind::from_canonical_name(name).unwrap_or_else(|| {
                panic!(
                    "no `from_canonical_name` arm for foreign type {name:?} — replay() resolves \
                     EVERY kb_events row and will hard-fail on it"
                )
            });
            assert_eq!(kind.as_canonical_name(), name);
        }
    }

    #[test]
    fn every_emittable_typed_event_name_round_trips_through_event_kind() {
        for name in crate::payloads::TYPED_EVENT_NAMES {
            if NO_WRITE_PATH_YET.contains(&name) {
                continue;
            }
            let kind = EventKind::from_canonical_name(name).unwrap_or_else(|| {
                panic!("no `from_canonical_name` arm for {name:?} — replay will hard-fail on it")
            });
            assert_eq!(
                kind.as_canonical_name(),
                name,
                "{name:?} round-trips asymmetrically between the two name functions"
            );
        }
    }

    /// The exclusion list above must stay honest: an entry that has since gained an `EventKind` arm
    /// is a stale exclusion silently weakening the gate above. Fails when someone adds the arm but
    /// forgets to shorten the list — the opposite drift from the one the main test catches.
    #[test]
    fn the_no_write_path_exclusions_are_still_genuinely_unarmed() {
        for name in NO_WRITE_PATH_YET {
            assert!(
                EventKind::from_canonical_name(name).is_none(),
                "{name:?} now HAS an `EventKind` arm — drop it from NO_WRITE_PATH_YET so the \
                 round-trip test covers it"
            );
        }
    }

    #[test]
    fn event_type_maps_each_action_to_its_canonical_name() {
        // The fire surface is the typed source for the seeding event names.
        let charter: Vec<PreparedBlock> = Vec::new();
        let owner = ProfileId::from(Uuid::nil());
        let emitter = EntityId::from(Uuid::nil());
        assert_eq!(
            SeedAction::CogmapGenesis {
                name: "n",
                telos_title: "t",
                charter: &charter,
                cogmap_id: None,
                telos_resource_id: None,
                owner,
                emitter,
            }
            .event_type()
            .as_canonical_name(),
            "cogmap_seeded"
        );
        assert_eq!(
            SeedAction::Materialize {
                anchor: HomeAnchor::Cogmap(CogmapId::from(Uuid::nil())),
                lens: LensId::from(Uuid::nil()),
                watermark: EventId::from(Uuid::nil()),
                membership_fingerprint: "",
                region_ids: &[],
                telos: None,
                emitter,
            }
            .event_type()
            .as_canonical_name(),
            "region_materialized"
        );
        assert_eq!(
            SeedAction::RelationshipFold {
                edge: crate::ids::EdgeId::from(Uuid::nil()),
                reason: None,
                emitter,
            }
            .event_type()
            .as_canonical_name(),
            "relationship_folded"
        );
        let chunks: Vec<PreparedChunk> = Vec::new();
        assert_eq!(
            SeedAction::BlockMutate {
                block: BlockId::from(Uuid::nil()),
                chunks: &chunks,
                raw: None,
                incorporated: &[],
                replaces_body: false,
                emitter,
            }
            .event_type()
            .as_canonical_name(),
            "block_mutated"
        );
    }
}
