//! Replay primitives (payload spec §7.2): walk the ledger through the SAME `_project_*` halves
//! normal operation uses, into a freshly reset namespace, and prove the projections come back
//! byte-identical. The masked-surrogate rule: tables whose `id` carries no inbound references —
//! `kb_resource_homes`, `kb_properties`, `kb_block_revisions` — compare with `id` masked, ordered by
//! natural key; every *referenced* identity is payload-carried (identity-as-input), so all other
//! tables diff in full, ids and timestamps included (projected timestamps come from the event's
//! `occurred_at`, never `now()`).
//!
//! Region tables are excluded from the diff: they are second-order derived compute (clustering
//! output). Their proof is re-materialization — the membership fingerprint must equal the one
//! recorded in the `region_materialized` payload.
//!
//! Dumps/restores are dynamic-table operations, so this module uses runtime `sqlx::query` (the
//! established exception class) rather than compile-checked macros.

use crate::events::EventKind;
use anyhow::{Context, Result};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use temper_core::types::home::HomeAnchor;
use uuid::Uuid;

/// (table, dump-query) — canonical, deterministic row dumps. Masked tables subtract 'id' and order
/// by natural key; everything else orders by id.
const PROJECTION_DUMPS: &[(&str, &str)] = &[
    (
        "kb_resources",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM kb_resources t",
    ),
    (
        "kb_resource_homes",
        "SELECT coalesce(jsonb_agg((to_jsonb(t) - 'id') ORDER BY t.resource_id), '[]'::jsonb) FROM kb_resource_homes t",
    ),
    (
        "kb_cogmaps",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM kb_cogmaps t",
    ),
    (
        "kb_content_blocks",
        // mask current_revision_id: it points at a kb_block_revisions.id, which is freshly minted per
        // projection (that table masks its own id for the same reason), so it differs fire-vs-replay.
        "SELECT coalesce(jsonb_agg((to_jsonb(t) - 'current_revision_id') ORDER BY t.id), '[]'::jsonb) FROM kb_content_blocks t",
    ),
    // The provenance rows and their resolved remote-source rows (spec 2026-09-28 D4's build
    // check): the act re-points kb_block_provenance rows to sentinel remote-source rows
    // (upsert-then-update) and deletes exclusively-cited originals, and replay reproduces that by
    // running the same redaction body at its deferred position (D14). Without both tables in the
    // dumps, a divergence between the live act and the walk arm would pass the byte-identity diff
    // silently. Both are fully payload-derivable: a kb_block_provenance row's (block, source,
    // event) triple rides the payloads, and kb_remote_sources rows are minted deterministically by
    // `_upsert_remote_source` on the normalized URI (uri_normalized UNIQUE), so the URI pair is the
    // identity. Both entries mask their clock-minted columns (below) and compare on the URI-keyed
    // remainder.
    (
        "kb_block_provenance",
        // mask id AND source_id: source_id on a 'remote' row is a kb_remote_sources id minted by
        // uuid_generate_v7() at first-mint time — live and replay mint at different clocks, exactly
        // why kb_content_blocks masks current_revision_id. The (block, kind, normalized-URI,
        // contributing event) grain is the equivalable state; join the URI in rather than the id.
        // 'resource'/'event' sources carry a stable id as the value itself; the join surfaces NULL
        // for them and they compare on the rest.
        "SELECT coalesce(jsonb_agg((to_jsonb(t) - 'id' - 'source_id' - 'created') || jsonb_build_object('source_key', \
              CASE WHEN qrn.id IS NOT NULL THEN qrn.uri_normalized ELSE (to_jsonb(t.source_id) #>> '{}') END)
             ORDER BY t.block_id, t.accretion_seq, t.source_kind,
                      CASE WHEN qrn.id IS NOT NULL THEN qrn.uri_normalized ELSE (t.source_id)::text END), '[]'::jsonb) \
           FROM kb_block_provenance t \
           LEFT JOIN kb_remote_sources qrn ON qrn.id = t.source_id AND t.source_kind = 'remote'",
    ),
    (
        "kb_remote_sources",
        // mask id AND first_seen: the id is a clock-minted uuid at first insert, and first_seen is a
        // now() default — neither is replay-stable. The URI pair is the identity (uri_normalized is
        // UNIQUE), so ordering and equivalence ride the URIs.
        "SELECT coalesce(jsonb_agg((to_jsonb(t) - 'id' - 'first_seen') ORDER BY t.uri_normalized), '[]'::jsonb) FROM kb_remote_sources t",
    ),
    (
        "kb_chunks",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM kb_chunks t",
    ),
    (
        "kb_chunk_content",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.chunk_id), '[]'::jsonb) FROM kb_chunk_content t",
    ),
    // Artifacts diff in FULL — ids included. Every column is payload-derivable (identity and the
    // kind namespace are both identity-as-input), so there is nothing to mask and no need for the
    // region tables' re-materialization escape. This is the whole reason the metadata/bytes split
    // exists: it keeps the row byte-reconstructible while the bytes ride a sidecar.
    (
        "kb_data_artifacts",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM kb_data_artifacts t",
    ),
    (
        "kb_data_artifact_content",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.artifact_id), '[]'::jsonb) FROM kb_data_artifact_content t",
    ),
    // Blobs diff in FULL — every column is payload-derivable (identity-as-input; pathname is a
    // pure function of the hash; the home/owner columns ride the payload — D2 as amended,
    // per-home identity), so there is nothing to mask. The bytes are external and ride
    // no sidecar: replay proves the rows, the provider object's presence is D4's commit gate.
    // (kb_blob_homes no longer exists: the home folds into this row — 20260903000060.)
    (
        "kb_blobs",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM kb_blobs t",
    ),
    (
        "kb_block_revisions",
        // include `created` (the event occurred_at — replay-stable) in the mask order: a block revised
        // back to a prior body produces two revisions with the SAME (block_id, block_body_hash), and
        // ordering on that pair alone is a tie whose jsonb_agg order can differ fire-vs-replay.
        "SELECT coalesce(jsonb_agg((to_jsonb(t) - 'id') ORDER BY t.block_id, t.block_body_hash, t.created), '[]'::jsonb) FROM kb_block_revisions t",
    ),
    (
        "kb_block_content",
        // mask block_revision_id (a masked kb_block_revisions.id) and order by the bytes themselves, so
        // the comparison is over the SET of (content, content_hash) stored — the meaningful equivalence
        // (the same bytes survive), independent of which non-deterministic revision id they hang off.
        "SELECT coalesce(jsonb_agg((to_jsonb(t) - 'block_revision_id') ORDER BY t.content_hash, t.content), '[]'::jsonb) FROM kb_block_content t",
    ),
    (
        "kb_properties",
        // `asserted_by_event_id` (an event id, which replay restores) breaks the tie a resource
        // erasure makes: every row of one sentinel key carries the same `"erased"` value, so
        // (owner, key, value) alone orders them however jsonb_agg meets them (spec D4, Witness 1).
        "SELECT coalesce(jsonb_agg((to_jsonb(t) - 'id') ORDER BY t.owner_table, t.owner_id, t.property_key, t.property_value, t.asserted_by_event_id), '[]'::jsonb) FROM kb_properties t",
    ),
    (
        "kb_edges",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM kb_edges t",
    ),
    (
        "kb_event_field_redactions",
        // Projected from the `redacted_fields` of both authorising events, `resource_erased`
        // (erasure spec D3) and `resource_scrubbed` (field-grain scrub spec S6.1); every column is
        // payload-carried. `authority` completes the order: an erasure of a scrubbed path records
        // a second row for the same `(event_id, path)`.
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.event_id, t.path, t.authority), '[]'::jsonb) FROM kb_event_field_redactions t",
    ),
    (
        "kb_cogmap_lenses",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM kb_cogmap_lenses t",
    ),
    (
        "kb_invocations",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM kb_invocations t",
    ),
    // The erased-content set (D4, 20260909000015) diffs in FULL: content_hash is the primary key
    // and erased_by_event_id is payload-derivable (the admitting principal_erased event's own id,
    // restored verbatim), so there is nothing to mask. First-admit attribution (`ON CONFLICT DO
    // NOTHING`) makes the ledger-order rebuild byte-identical to the live set — this row is what
    // turns that claim into a checked one. (The walk arm refills it — `PrincipalErased` above.)
    (
        "kb_erased_content",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.content_hash), '[]'::jsonb) FROM kb_erased_content t",
    ),
    // The erasure record (erasure estate-membership spec D1, R8; migration
    // 20261201000010_erasure_records_schema.sql), projected by the six erasure record kinds' walk
    // arms below. Every id is payload-carried (the erasure id rides every record; the event ids are
    // restored with kb_events), so the tables diff in full, ordered by their natural keys. The one
    // subtraction is the map's drain working columns, which are written outside the ledger and are
    // not replayed.
    (
        "kb_erasures",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.id), '[]'::jsonb) FROM kb_erasures t",
    ),
    (
        "kb_erasure_members",
        "SELECT coalesce(jsonb_agg((to_jsonb(t) - 'attempts' - 'next_attempt_at' - 'lease_expires_at') \
              ORDER BY t.erasure_id, t.member_table, t.member_id), '[]'::jsonb) FROM kb_erasure_members t",
    ),
    (
        "kb_erasure_estate_snapshots",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.erasure_id), '[]'::jsonb) FROM kb_erasure_estate_snapshots t",
    ),
    (
        "kb_erasure_former_holders",
        "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t.erasure_id, t.profile_id), '[]'::jsonb) FROM kb_erasure_former_holders t",
    ),
];

/// Non-projected input tables, copied verbatim into the replay namespace. Restore order respects FK
/// dependencies. `kb_team_cogmaps` restores AFTER the event walk (it references projected cogmaps).
/// Teams (+ DAG) restore BEFORE profiles: the personal-team trigger fires per restored profile and
/// adopts the restored original by `kb_teams.personal_of`, creating nothing, so original team ids
/// stay intact for the kb_team_members restore (WS6 §2).
const INPUT_TABLES: &[&str] = &[
    "kb_teams",
    "kb_teams_parents",
    "kb_profiles",
    // Machine registrations restore BEFORE memberships: a personal team admits its owner's machines,
    // and `personal_team_admits` reads who registered each one (20261110000000). Without them a
    // restored machine row on its owner's personal team would be refused. They also make
    // `is_machine_profile` answer in the replay namespace as it does live.
    "kb_machine_clients",
    "kb_entities",
    "kb_team_members",
    "kb_contexts",
    "kb_team_contexts",
    // public_within rows are INPUT, restored after kb_teams and kb_profiles (both foreign keys).
    // Their events are no-ops in the walk below, like the other team records: the rows' final
    // state rides in here.
    "kb_team_public_within",
    // Grants are INPUT, not projection: replay restores kb_access_grants verbatim (the 5 pre-epoch
    // grants have no events, so rebuilding from events would report them spurious forever). The
    // grant_created/grant_revoked walk arms are no-ops (see the match below) precisely because the
    // final grant state rides in here — spec 2026-07-16 §7, Task 5 Step 5.
    "kb_access_grants",
    // Standing is INPUT for exactly the reason grants are (spec 2026-07-20 §10). The backfill
    // (20260720000050) mints a row per pre-existing principal, and those rows are pre-epoch in the
    // same sense the 5 pre-epoch grants are: no `provision` event precedes them, so rebuilding
    // standing from events would leave every migrated principal with NO ROW — and absence denies
    // (spec §7 obligation 1). Replay would therefore lock every existing principal, including
    // every admin, out of the instance. The governance table rides along for the same reason.
    "kb_principal_standing",
    "kb_principal_standing_events",
    "kb_principal_governance",
    "kb_topics",
    "kb_event_types",
    // The erasure members' closed refusal vocabulary: no event writes it, like kb_event_types.
    "kb_erasure_refusal_reasons",
    "kb_events",
];

#[derive(Debug)]
pub struct LedgerSnapshot {
    inputs: Vec<(String, serde_json::Value)>,
    team_cogmaps: serde_json::Value,
    /// event id → content sidecar for the content-bearing types, reconstructed from the CAS
    /// (kb_chunk_content prose + the stored chunk embedding as pgvector text — a derived-cache
    /// carry-over so the diff stays total without re-running ONNX).
    sidecars: HashMap<Uuid, serde_json::Value>,
}

/// Canonical dumps of every replay-diffed projection table.
pub async fn dump_projections(pool: &PgPool) -> Result<Vec<(String, serde_json::Value)>> {
    let mut out = Vec::new();
    for (table, q) in PROJECTION_DUMPS {
        let v: serde_json::Value = sqlx::query_scalar(q).fetch_one(pool).await?;
        out.push((table.to_string(), v));
    }
    Ok(out)
}

async fn dump_table(pool: &PgPool, table: &str) -> Result<serde_json::Value> {
    let q =
        format!("SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY t), '[]'::jsonb) FROM {table} t");
    Ok(sqlx::query_scalar(&q).fetch_one(pool).await?)
}

/// Capture everything replay needs, BEFORE the namespace reset. Also asserts the CAS retention
/// invariant (proof obligation 4): every chunk a content-bearing payload references must still have
/// its kb_chunk_content row — fold/supersede affect visibility, never existence.
pub async fn snapshot(pool: &PgPool) -> Result<LedgerSnapshot> {
    let mut inputs = Vec::new();
    for t in INPUT_TABLES {
        inputs.push((t.to_string(), dump_table(pool, t).await?));
    }
    let team_cogmaps = dump_table(pool, "kb_team_cogmaps").await?;

    // sidecars for the content-bearing events: payload manifests → chunk ids → CAS lookups
    let mut sidecars = HashMap::new();
    let rows = sqlx::query(
        "SELECT e.id, et.name, e.payload \
           FROM kb_events e JOIN kb_event_types et ON et.id = e.event_type_id \
          WHERE et.name IN ('cogmap_seeded','resource_created','block_created','block_mutated','charter_set','resource_reblocked') ORDER BY e.id",
    )
    .fetch_all(pool)
    .await?;
    for r in rows {
        let event_id: Uuid = r.get(0);
        let name: String = r.get(1);
        let payload: serde_json::Value = r.get(2);
        let kind = EventKind::from_canonical_name(&name)
            .with_context(|| format!("snapshot: unknown event type {name}"))?;
        let manifests = match kind {
            EventKind::CogmapSeeded => payload.pointer("/telos/blocks").cloned(),
            // charter_set carries the role-tagged block set at the top level (CharterSet::blocks),
            // same shape as resource_created — the chunk content/embeddings must be retained for replay.
            EventKind::ResourceCreated | EventKind::CharterSet => payload.get("blocks").cloned(),
            // block_created carries one block manifest under `block`; wrap it as a
            // single-element block array so the chunk-extraction loop stays uniform.
            EventKind::BlockCreated => payload
                .get("block")
                .cloned()
                .map(|block| serde_json::json!([block])),
            // block_mutated carries a flat `chunks` array (one block); wrap it as a single
            // pseudo-block so the chunk-extraction loop below stays uniform.
            EventKind::BlockMutated => payload
                .get("chunks")
                .cloned()
                .map(|chunks| serde_json::json!([{ "chunks": chunks }])),
            // A re-block reparents EXISTING chunk rows and inserts none — the chunk walk below
            // must do nothing, so an EMPTY manifest (every chunk id already has its CAS row,
            // which the walk would only re-read). Only the `__blocks` re-supply matters here.
            // EXCEPTION — the whole-body replace shape (`replaces_body` marker): its created
            // blocks MINT new chunk rows, so their chunk content re-supplies exactly like
            // `resource_created`'s block manifests.
            EventKind::ResourceReblocked => {
                if payload.get("replaces_body") == Some(&serde_json::Value::Bool(true)) {
                    // A KEPT-ONLY replace (assertion-only, section permutation) serializes no
                    // `created` key at all (skip_serializing_if) — it minted no chunks, so the
                    // empty manifest is correct, not an error.
                    Some(payload.get("created").cloned().unwrap_or(serde_json::json!([])))
                } else {
                    Some(serde_json::json!([]))
                }
            }
            // The SQL query above restricts to the three content-bearing types, so the
            // remaining variants are unreachable here — they carry no chunk manifests.
            EventKind::ResourceUpdated
            | EventKind::SalienceRefreshed
            | EventKind::ResourceDeleted
            | EventKind::ResourceRehomed
            | EventKind::ResourceDeparted
            // A segmented ingest's completion assertion. It carries no content — the bytes arrived on
            // the block_created events it is attesting to — so it needs no sidecar.
            | EventKind::ResourceFinalized
            | EventKind::RelationshipAsserted
            | EventKind::RelationshipRetyped
            | EventKind::RelationshipReweighted
            | EventKind::PropertyAsserted
            | EventKind::PropertySet
            // The row-grain correction: payload-only (the row id rides the payload), no chunk
            // content — never selected by the content-bearing filter above.
            | EventKind::PropertyRetracted
            // The key-grain delete verb: payload-only (owner + key), no chunk content — same
            // posture.
            | EventKind::PropertyUnset
            | EventKind::LensCreated
            | EventKind::RegionMaterialized
            | EventKind::RelationshipFolded
            | EventKind::BlockProvenanceAnnotated
            // citation_audited (Set 5): a signed verdict on a citation, no chunk content — never
            // selected by this function's `WHERE et.name IN (...)` filter above (it lists only
            // the five content-bearing types), so this arm exists purely to satisfy exhaustiveness.
            | EventKind::CitationAudited
            | EventKind::ResourceReassigned
            | EventKind::ContextReassigned
            // A rename moves two identity columns of one row. No content, so no sidecar.
            | EventKind::ContextRenamed
            // A retirement/restoration flips `is_active` and mangles/re-derives the slug. No
            // content, so no sidecar — same posture as `ContextRenamed`.
            | EventKind::ContextRetired
            | EventKind::ContextRestored
            // An erasure retires the context and writes sentinels into its name and slug. No
            // content, so no sidecar.
            | EventKind::ContextErased
            | EventKind::DelegatedLaunch
            | EventKind::InvocationClosed
            // Admin-ledger events (NULL-anchored, spec 2026-07-16): no content, no sidecar.
            | EventKind::AdminLedgerOpened
            | EventKind::GrantCreated
            | EventKind::GrantRevoked
            | EventKind::SlackPrincipalDisconnected
            | EventKind::SlackVaultRetire
            // Principal-admission acts (spec 2026-07-20): authority acts, not knowledge. Same
            // NULL-anchored, content-free shape as the ledger events above.
            | EventKind::PrincipalStandingChanged
            | EventKind::PrincipalGovernanceChanged
            // A team membership change (team-role rank spec C8): an authority act, NULL-anchored,
            // content-free. No sidecar.
            | EventKind::TeamMembershipChanged
            // A team parent link or unlink (team-authority fixes D3): the same posture.
            | EventKind::TeamParentLinkChanged
            // A context share or a cognitive-map binding (#1522): the same posture.
            | EventKind::ContextShareChanged
            | EventKind::CogmapTeamBindingChanged
            // A team lifecycle act (team DAG and lifecycle doors D8): the same posture.
            | EventKind::TeamLifecycleChanged
            // A SAML group mapping act: the same posture.
            | EventKind::SamlGroupMappingChanged
            // An OIDC connector act: the same posture.
            | EventKind::OidcConnectorChanged
            // The public_within records: the same posture.
            | EventKind::TeamPublicWithinChanged
            | EventKind::PublicWithinEffectChanged
            | EventKind::PublicWithinPolicyChanged
            // The erasure record (erasure estate-membership spec D6): ids, vocabulary and hashes,
            // never content. No sidecar.
            | EventKind::ErasureDeclared
            | EventKind::ErasureMemberArrived
            | EventKind::ErasureScopeSealed
            | EventKind::ErasureReopened
            | EventKind::ErasureBatchApplied
            | EventKind::ErasureCompleted
            // The erasure act's admin pair (spec 2026-08-31): authority acts about a PERSON,
            // never knowledge. Same NULL-anchored, content-free shape. The snapshot side of the
            // replay redaction needs NOTHING more than this posture, and that is the point:
            // the sidecars are read from the LIVE post-erasure CAS, so a pre-erasure event's
            // sidecar already carries the emptied bytes/redacted vector the walk arm
            // (`PrincipalErased`, below) would apply — the redacted rows reproduce through the
            // sidecars, not through a snapshot-side scan of the erased set. `principal_erased`
            // itself carries no content and so no sidecar; the set it admits is rebuilt by the
            // walk arm at the event's position.
            | EventKind::PrincipalErased
            | EventKind::PrincipalErasureRefused
            // Resource erasure's admin vocabulary (spec 2026-09-28): the same NULL-anchored,
            // content-free posture. None carries content, so none has a sidecar. What
            // `resource_erased` empties reproduces through its walk arm, which runs after the last
            // event of the act's own transaction (the deferral in `replay`, D14); the other
            // two change nothing in the walk.
            | EventKind::ResourceErased
            | EventKind::ResourceErasureRefused
            | EventKind::BlockHistoryScrubbed
            // The field scrub's record carries paths and a family handle, never content.
            | EventKind::ResourceScrubbed
            // One estate edge's erasure record carries ids and paths, never content. What it
            // empties reproduces through its walk arm, under the same span deferral as
            // `resource_erased`.
            | EventKind::EdgeErased
            // A delivery disposition (S2 chunk C) carries reasoning and confidence, not content:
            // no blocks, no chunks, no sidecar. A received webhook (S2 chunk B) carries the
            // remote's verbatim body — foreign content temper did not author and does not chunk.
            | EventKind::SubscriptionDeliveryDisposed
            // A data artifact carries structured bytes, not prose: no blocks, no chunks, and
            // deliberately nothing in the search corpus. Its sidecar is real but comes from
            // kb_data_artifact_content rather than from a chunk manifest, so it is built by the
            // separate pass below and this arm only satisfies exhaustiveness.
            | EventKind::DataArtifactCommitted
            // A shape declaration carries a JSON Schema in the payload, not prose: no blocks, no
            // chunks, no sidecar.
            | EventKind::ShapeDeclared
            // A blob commit carries the hash, never the bytes (D4): there is no sidecar at all —
            // not even a content table — because the bytes live in external object storage. The
            // provider object's presence was verified at commit and is replay's input, not its
            // output. A blob strike (20260906000010) is the same shape: identity-only payload,
            // the bytes are external and were released (or not) by the live-row refcount —
            // replay re-empties the row via the idempotent projector, it never touches bytes.
            // The ERASURE arm (`blob_erased`) is the identical shape through the same
            // projector — the vocabulary differs, the sidecar posture does not.
            | EventKind::BlobCommitted
            | EventKind::BlobDeleted
            | EventKind::BlobErased
            | EventKind::WebhookReceived => None,
        }
        .context("content-bearing payload missing blocks")?;
        let mut side = serde_json::Map::new();
        for block in manifests.as_array().context("blocks not an array")? {
            for chunk in block["chunks"].as_array().context("chunks not an array")? {
                let chunk_id: Uuid = chunk["chunk_id"]
                    .as_str()
                    .context("chunk_id missing")?
                    .parse()?;
                let row = sqlx::query(
                    "SELECT cc.content, c.embedding::text, c.embedded_with, c.header_path, c.heading_depth \
                       FROM kb_chunk_content cc JOIN kb_chunks c ON c.id = cc.chunk_id \
                      WHERE cc.chunk_id = $1",
                )
                .bind(chunk_id)
                .fetch_one(pool)
                .await
                .with_context(|| {
                    format!("CAS retention violated: chunk {chunk_id} has no content row")
                })?;
                let content: String = row.get(0);
                let embedding: Option<String> = row.get(1);
                // `embedded_with` is sidecar-only (it is NOT on the ledger payload), so replay can
                // only recover it from the projected row — exactly as it already does for the vector
                // itself. Omitting it would make every replayed chunk land NULL: the projection stops
                // being byte-identical (which is the replay-roundtrip tests assert), and a real
                // rebuild-from-ledger would silently discard all provenance and re-stale the whole
                // index.
                let embedded_with: Option<String> = row.get(2);
                // Header metadata rides the same projected row for the same reason: a
                // heading-sectioned body's chunks carry `header_path`/`heading_depth`, and a
                // sidecar without them would reproject every chunk with NULLs — invisible to
                // bodies with no headings, which is exactly why it stayed a hole until a
                // heading-sectioned resource entered the replay diff.
                let header_path: Option<String> = row.get(3);
                let heading_depth: Option<i16> = row.get(4);
                side.insert(
                    chunk_id.to_string(),
                    serde_json::json!({
                        "content": content,
                        "embedding": embedding,
                        "embedded_with": embedded_with,
                        "header_path": header_path,
                        "heading_depth": heading_depth,
                    }),
                );
            }
        }
        // Re-supply the `__blocks` sidecar (verbatim block bytes, PR 3) from kb_block_content, keyed
        // EXACTLY as the fire path keyed it: by block id for a mutate, by seq for create/append/charter.
        // The revision a given event created is found by (block_id, this event's occurred_at) — the
        // revision id itself is non-deterministic and never appears in the payload. A block that stored
        // no bytes (a `derived` block: charter/scenario) simply yields no row and is omitted, so replay
        // reproduces the same coverage — and therefore the same body_storage.
        let block_keys: Vec<(String, Uuid)> = match kind {
            EventKind::BlockMutated => {
                let bid: Uuid = payload["block_id"]
                    .as_str()
                    .context("block_mutated payload missing block_id")?
                    .parse()?;
                vec![(bid.to_string(), bid)]
            }
            // A re-block keys by BLOCK ID (the mutate-path keying — its fire arm builds `__blocks`
            // keyed by created block id), and only for the CREATED blocks: kept blocks' bytes ride
            // their untouched revisions, folded blocks' revisions are history. Each created block
            // mints exactly one revision per event, so the (block_id, occurred_at) lookup below
            // stays 1:1.
            EventKind::ResourceReblocked => payload["created"]
                .as_array()
                // Kept-only replaces (assertion-only, permutation) carry no `created` key and
                // no `__blocks` re-supply: nothing was minted.
                .map(|created| {
                    created
                        .iter()
                        .filter_map(|b| {
                            let bid: Uuid = b["block_id"].as_str()?.parse().ok()?;
                            Some((bid.to_string(), bid))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            // create/append/charter: key by seq, look up by block id — both live on the manifest.
            _ => manifests
                .as_array()
                .context("blocks not an array")?
                .iter()
                .filter_map(|b| {
                    let bid: Uuid = b["block_id"].as_str()?.parse().ok()?;
                    let seq = b["seq"].as_i64()?;
                    Some((seq.to_string(), bid))
                })
                .collect(),
        };
        let mut blocks_side = serde_json::Map::new();
        for (key, block_id) in block_keys {
            // Map this event to the revision IT created, by (block_id, this event's occurred_at). This
            // assumes ONE content-bearing revision of a block per event's occurred_at. `now()` is
            // transaction-scoped, so two revisions of one block minted in a SINGLE transaction would
            // share `created` and this lookup would become ambiguous — no current write path does that
            // (one content event per transaction), but rather than silently pick an arbitrary revision
            // (which would corrupt the replay proof, not fail it), assert the 1:1 mapping and fail loud
            // if a future batched-mutation path ever violates it.
            let rows = sqlx::query(
                "SELECT bc.content, bc.content_hash \
                   FROM kb_block_revisions r JOIN kb_block_content bc ON bc.block_revision_id = r.id \
                  WHERE r.block_id = $1 \
                    AND r.created = (SELECT occurred_at FROM kb_events WHERE id = $2)",
            )
            .bind(block_id)
            .bind(event_id)
            .fetch_all(pool)
            .await?;
            match rows.as_slice() {
                // No stored bytes for this event's revision (a `derived` block) — nothing to re-supply.
                [] => {}
                [row] => {
                    let content: String = row.get(0);
                    let content_hash: String = row.get(1);
                    blocks_side.insert(
                        key,
                        serde_json::json!({ "content": content, "content_hash": content_hash }),
                    );
                }
                _ => anyhow::bail!(
                    "replay: ambiguous block-content reconstruction — block {block_id} has {} content \
                     revisions sharing event {event_id}'s occurred_at, so (block_id, occurred_at) no \
                     longer maps to a single revision (a batched multi-revision transaction?). Failing \
                     loud rather than re-supplying arbitrary bytes.",
                    rows.len()
                ),
            }
        }
        if !blocks_side.is_empty() {
            side.insert(
                "__blocks".to_string(),
                serde_json::Value::Object(blocks_side),
            );
        }
        sidecars.insert(event_id, serde_json::Value::Object(side));
    }
    // ── data-artifact content sidecars ──────────────────────────────────────────────────────
    // Artifacts are the second content-bearing kind, and their bytes are NOT on the ledger: the
    // payload carries only `content_hash`. Replay therefore re-supplies them from the projected
    // content table, exactly as `__blocks` re-supplies verbatim block bytes above.
    //
    // Keyed by the ASSERTING event so the apply loop can hand each commit its own bytes. A folded
    // artifact still has its content row (fold affects visibility, never existence), so this is
    // deliberately not filtered on `is_folded` — filtering would drop the bytes for every
    // superseded artifact and replay would reproduce a partial content table.
    // `query!`, not a runtime `sqlx::query`, deliberately: this module's 37 exemptions are all
    // `dynamic-table` (the dump/restore loop, where the table name is a loop variable). Both tables
    // here are static literals, so none of the four documented reasons applies — and
    // audit-sqlx-macro-exceptions.sh says so plainly: "If no reason fits, that IS the answer: it
    // converts." Following the neighbours' runtime style would be exactly the "for consistency"
    // exemption that script exists to stop.
    let artifact_rows = sqlx::query!(
        "SELECT a.asserted_by_event_id, c.content \
           FROM kb_data_artifacts a JOIN kb_data_artifact_content c ON c.artifact_id = a.id"
    )
    .fetch_all(pool)
    .await?;
    for r in artifact_rows {
        sidecars.insert(r.asserted_by_event_id, r.content);
    }

    Ok(LedgerSnapshot {
        inputs,
        team_cogmaps,
        sidecars,
    })
}

async fn restore_table(pool: &PgPool, table: &str, rows: &serde_json::Value) -> Result<()> {
    // kb_profiles INSERTs fire the sync_system_membership trigger, which may insert team_members
    // rows that the verbatim restore then re-inserts — tolerate the collision there.
    let conflict = if table == "kb_team_members" {
        " ON CONFLICT (team_id, profile_id) DO NOTHING"
    } else {
        ""
    };
    let q = format!(
        "INSERT INTO {table} SELECT * FROM jsonb_populate_recordset(NULL::{table}, $1){conflict}"
    );
    // kb_events restores verbatim, including the recorded `xact_id`/`seq` and the NULLs of rows
    // that predate them (R5, migration 20261116000010). `kb_events_order_recorded` refuses both a
    // NULL order and a foreign transaction id outside replay, so the restore runs under the
    // transaction-local `temper.replaying`, as the walk below does.
    //
    // kb_team_public_within restores under the same flag: its shape guard re-judges a row against
    // today's teams and settings, and a row whose opener was since deleted, or whose team has since
    // become the gating team, is restored as it stands, not refused.
    let mut tx = pool.begin().await?;
    if table == "kb_events" || table == "kb_team_public_within" {
        sqlx::query_scalar!("SELECT set_config('temper.replaying', 'on', true)")
            .fetch_one(&mut *tx)
            .await?;
    }
    sqlx::query(&q).bind(rows).execute(&mut *tx).await?;
    // The walk orders by `seq`, so an event appended after this restore must take a `seq` above
    // every restored one. A fresh namespace's `kb_events_seq` starts at 1; advance it past the
    // restored maximum, as a dump restore does. With no recorded `seq`, the next value is 1.
    if table == "kb_events" {
        sqlx::query_scalar!(
            r#"SELECT setval('kb_events_seq', coalesce(max(seq), 1), max(seq) IS NOT NULL) AS "v!"
                 FROM kb_events"#
        )
        .fetch_one(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The walk order's `ORDER BY` list over `kb_events e`, as a literal so the walk's query stays a
/// static string. See [`replay`] for why it is this order.
macro_rules! walk_order {
    () => {
        "(e.seq IS NULL) DESC, e.seq, e.id"
    };
}

/// The walk order's `ORDER BY` list, over `kb_events` aliased `e`: the one spelling of the order
/// [`replay`] walks. Everything that must agree with the walk uses it, Rust and test helpers alike;
/// `_erasure_legacy_backfill`'s step 1 (20261201000030) spells it in SQL, and a test holds that
/// copy equal to this one. SQL that compares two events' positions uses `_event_walk_key`
/// (20261201000040), the same order as one comparable value.
pub const WALK_ORDER: &str = walk_order!();

/// Restore inputs and walk the ledger through the projection halves — the SAME code normal
/// operation runs. Call against a freshly reset (01+02, un-seeded) namespace.
///
/// **The walk order** is `ORDER BY` [`WALK_ORDER`], `(e.seq IS NULL) DESC, e.seq, e.id`: append
/// order, as the ledger records it (`20261116000010_kb_events_record_order.sql`):
///
/// - A row appended since that migration carries `seq`, drawn at insert from `kb_events_seq`. That
///   is one sequence for the whole ledger, with the default cache of 1, so `nextval` hands out
///   values in the order the appends ran, across every backend. The walk takes those rows in that
///   order: within one transaction, the order the act wrote its events; across transactions, the
///   order their appends ran.
/// - A row from before it carries NULL, and the walk takes all of those first, in id order, as
///   replay always took them: their order within a millisecond was never recorded, and none is
///   invented. First is right, because every one of them was appended before the migration added
///   the column, so before every row that carries it.
/// - The order is total and deterministic: `id`, the primary key, breaks every tie.
/// - It is not `ORDER BY e.id`. `uuid_generate_v7()` on PG17 has no order within a millisecond,
///   so two events of one transaction, or of two transactions in one millisecond, can sort either
///   way by id, and a walk by id then projects them out of order.
/// - It is not `(xact_id, seq)`. A transaction takes its `xact_id` at its first write, so an act
///   that locks its first row and then waits has the lower id while a writer that started after it
///   appends and commits first; `(xact_id, seq)` would walk the act's whole span before that
///   writer. The change feed orders by `(xact_id, seq)` under its settled horizon; the walk does
///   not.
///
/// **What remains.** Append order is not commit order, and not the order the live projections took
/// their row locks. Each event's projection runs after its append, in the appending transaction,
/// so a writer can draw its `seq` and then wait for a row another writer locked after appending
/// later.
/// Live, the later appender's projection lands first and the earlier one's over it; the walk does
/// the reverse. Only writes to the same row can differ this way. Where both writers take that row,
/// in conflicting modes, before they append, the second waits before it draws its `seq`, and the
/// walk agrees. The erasure acts and the scrubs take their subject resource `FOR UPDATE` first.
/// The block writers that race them (`block_mutate`, `resource_reblock`, `block_append`,
/// `resource_finalize`) take it `FOR KEY SHARE` in SQL before they append (20261003000110,
/// 20261004000020).
///
/// The property and title writers do not. `property_set` and `facet_set` (20260730000010),
/// `resource_update` (20260709000050) and the `property_unset` arm of `fire_with`, which appends
/// and then runs `_project_property_unset` (20261018100000), take no lock on R before
/// `_event_append`. Their first lock on R is the write guard inside the projector
/// (`_resource_write_guard`, as in `_project_resource_updated`, 20260929040730), which runs after
/// the `seq` is drawn. Against an erasure act that is harmless: the guard refuses a write that
/// waited out an act, and the write rolls back. Against a field scrub it is not. A `property_set`
/// appends at seq 10 and its guard waits on the scrub's `FOR UPDATE`; the scrub appends its clear
/// at seq 11 and commits; the set's projection then lands. Live keeps the set's value, and the walk
/// projects 10 then 11 and keeps the clear. So these writers are safe only when their caller locks
/// R before the append, and every live caller does: `update_resource_in_tx_prepared` takes
/// `lock_resource_for_write` (`FOR NO KEY UPDATE`) first, temper-services' resource doors open
/// through the write floor (`write_floor::modify_floor_in_tx`, `FOR KEY SHARE`), and a create
/// writes properties only on the resource it is creating, which no other transaction can see. A
/// new caller of these writers must take one of those locks before it fires them.
///
/// What this leaves is two writers of one row whose locks before the append do not conflict, two
/// `block_mutate`s of one block, say, each holding only `FOR KEY SHARE` on the resource when it
/// appends. Id order had the same residual and the intra-millisecond inversion besides. Where it is
/// hit the walk diverges, which the byte-identity diff reports (a write guard does not abort it;
/// see `temper.replaying` below), or it raises on a reference, which fails the replay.
///
/// **The target is marked first.** The guards stand down only under `_replay_mode()`
/// (20261203000010): `temper.replaying` on AND the database carrying the `kb_replay_target` row.
/// `_replay_target_mark()` writes that row, and the table's trigger refuses it (`check_violation`)
/// in a database whose `kb_events` holds any row, so a replay pointed at a live ledger fails here,
/// before it restores anything or lowers any guard. A walk that succeeds deletes the row as its
/// last step; one that fails leaves it, for `replay_posture()` to report.
pub async fn replay(pool: &PgPool, snap: &LedgerSnapshot) -> Result<()> {
    sqlx::query_scalar!(r#"SELECT true AS "marked!" FROM (SELECT _replay_target_mark()) m"#)
        .fetch_one(pool)
        .await?;
    for (table, rows) in &snap.inputs {
        restore_table(pool, table, rows).await?;
    }
    let events = sqlx::query(concat!(
        "SELECT e.id, et.name, e.payload, e.correlation_id, e.occurred_at \
           FROM kb_events e JOIN kb_event_types et ON et.id = e.event_type_id \
          ORDER BY ",
        walk_order!()
    ))
    .fetch_all(pool)
    .await?;
    // The per-item erasure deferral (spec 2026-09-28, D14: "the replay arm for
    // `resource_erased` applies the body only after every event that shares the act's
    // correlation id, so the act's own folds are in place whichever order they sort in"). Both
    // per-item erasure authorities take the same span rule: `resource_erased` and `edge_erased`.
    // For each such record, `apply_after` is the last event, in the walk order above, among the
    // events sharing its correlation id and its `occurred_at`; the body runs once the walk has
    // projected that event. A record that is itself the last applies at its own position. It is
    // read off the walk itself, so the deferral and the walk cannot disagree about what "last"
    // means. Under the walk's append order a unit's own fold already walks before its record; the
    // deferral is the same span rule for both, holding each body to the end of the span its
    // record shares with the other units of the act.
    //
    // The span is bounded to the act's own transaction: every event the act appends shares its
    // `occurred_at` (the column default, now() = the transaction's start), and the request
    // reference can recur on later events — a retried request refused as already erased, or a
    // caller that reuses it as an ordinary correlation — which must not pull the body past lawful
    // writes that followed the act. An event of another transaction whose append ran between two
    // of the act's appends walks at its own position inside the span, so a body the deferral holds
    // to the span's end runs after it, where live it ran before. That changes nothing unless the
    // other event's projection touched the erased resource, and a writer of that resource that
    // locks it before it appends waited on the act's `FOR UPDATE` and appended after the act's
    // whole span (the residual in the walk order above covers one that does not).
    type Span = (Uuid, Option<chrono::DateTime<chrono::Utc>>);
    let span_of = |r: &sqlx::postgres::PgRow| -> Option<Span> {
        let correlation: Option<Uuid> = r.get(3);
        correlation.map(|c| (c, r.get(4)))
    };
    // Later events overwrite earlier ones, so each span ends holding its last event in walk order.
    let mut span_last: HashMap<Span, Uuid> = HashMap::new();
    for r in &events {
        if let Some(span) = span_of(r) {
            span_last.insert(span, r.get(0));
        }
    }
    let mut apply_after: HashMap<Uuid, Uuid> = HashMap::new();
    for r in &events {
        let name: String = r.get(1);
        let Some(span) = span_of(r) else {
            continue;
        };
        if !matches!(name.as_str(), "resource_erased" | "edge_erased") {
            continue;
        }
        let id: Uuid = r.get(0);
        let last = span_last[&span];
        if last != id {
            apply_after.insert(id, last);
        }
    }
    // Deferred applications, keyed by the event after which they run: (body, subject, erasure
    // event).
    let mut pending: HashMap<Uuid, Vec<(ErasureBody, Uuid, Uuid)>> = HashMap::new();
    for r in events {
        let id: Uuid = r.get(0);
        let name: String = r.get(1);
        let payload: serde_json::Value = r.get(2);
        let kind = EventKind::from_canonical_name(&name)
            .with_context(|| format!("replay: no projector for event type {name}"))?;
        // Each event projects in its own transaction, with `temper.replaying` set LOCAL to it, so
        // in this marked target `_replay_mode()` is true: the resource write guard
        // (`_resource_write_guard`) returns at once. A lawful write the live guard admitted walks where its append ran; one
        // that walks after an erasure of its row (the residual in the walk order above) must make
        // the walk diverge (D14), not abort on the guard.
        // `set_config(.., true)` scopes the setting to this transaction, so it ends at the
        // commit below or at the rollback an early `?` return causes when the transaction drops,
        // and the pooled connection never carries it to another user. The multi-statement Rust
        // projector (`project_property_retracted`) gets its atomicity from the same transaction.
        let mut tx = pool.begin().await?;
        sqlx::query_scalar!("SELECT set_config('temper.replaying', 'on', true)")
            .fetch_one(&mut *tx)
            .await?;
        match kind {
            EventKind::CogmapSeeded => {
                let side = snap.sidecars.get(&id).context("missing sidecar")?;
                sqlx::query("SELECT _project_cogmap_seeded($1,$2,$3)")
                    .bind(id)
                    .bind(&payload)
                    .bind(side)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::ResourceCreated => {
                let side = snap.sidecars.get(&id).context("missing sidecar")?;
                sqlx::query("SELECT _project_resource_created($1,$2,$3)")
                    .bind(id)
                    .bind(&payload)
                    .bind(side)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::DataArtifactCommitted => {
                // `None` is legitimate, not an error: an artifact may be committed with no bytes
                // (the metadata row alone), and the projector inserts no content row for it. A
                // `context("missing sidecar")` here — as the block types use — would turn that
                // valid state into a replay failure.
                let side = snap.sidecars.get(&id);
                // Macro form, for the same reason as the sidecar query above: the projector name
                // is a static literal, so no `dynamic-table` claim is available to this call.
                sqlx::query!(
                    "SELECT _project_data_artifact_committed($1,$2,$3)",
                    id,
                    payload,
                    side as Option<&serde_json::Value>,
                )
                .fetch_one(&mut *tx)
                .await?;
            }
            EventKind::ShapeDeclared => {
                // A shape declaration carries its JSON Schema in the payload — no content sidecar.
                // Macro form, for the same reason as the artifact arm above: the projector name
                // is a static literal, so no `dynamic-table` claim is available to this call.
                sqlx::query!(
                    "SELECT _project_data_artifact_shape_declared($1,$2)",
                    id,
                    payload,
                )
                .fetch_one(&mut *tx)
                .await?;
            }
            EventKind::BlobCommitted => {
                // A blob commit has NO sidecar — the bytes are external (D4), so the projector
                // reads only the payload. Macro form for the same static-literal reason as the
                // arms above.
                sqlx::query!("SELECT _project_blob_committed($1,$2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            EventKind::BlobDeleted => {
                // A strike re-empties the row into the D5.2 shape — the projector's
                // `WHERE content_type IS NOT NULL` guard makes it a no-op on the replayed
                // event's own second application and on any later strike of the same row.
                // No sidecar, macro form, same reasons as the commit arm above.
                sqlx::query!("SELECT _project_blob_deleted($1,$2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            EventKind::BlobErased => {
                // The erasure arm of the same act: the SAME idempotent projector re-empties
                // the row into the identical D5.2 shape — replay reproduces the emptied state
                // without knowing or caring which act struck the row, because no row-shape
                // marker of the act exists. No sidecar, macro form, same reasons as above.
                sqlx::query!("SELECT _project_blob_deleted($1,$2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            EventKind::BlockMutated => {
                let side = snap.sidecars.get(&id).context("missing sidecar")?;
                sqlx::query("SELECT _project_block_mutated($1,$2,$3)")
                    .bind(id)
                    .bind(&payload)
                    .bind(side)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::BlockCreated => {
                let side = snap.sidecars.get(&id).context("missing sidecar")?;
                sqlx::query("SELECT _project_block_created($1,$2,$3)")
                    .bind(id)
                    .bind(&payload)
                    .bind(side)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::CharterSet => {
                let side = snap.sidecars.get(&id).context("missing sidecar")?;
                sqlx::query("SELECT _project_charter_set($1,$2,$3)")
                    .bind(id)
                    .bind(&payload)
                    .bind(side)
                    .execute(&mut *tx)
                    .await?;
            }
            // A segmented ingest completing. NO sidecar — it carries no content, only the assertion
            // that the body is all here (`resource_finalize` validated that before recording it). Two
            // args, unlike its content-bearing neighbours above.
            EventKind::ResourceFinalized => {
                sqlx::query("SELECT _project_resource_finalized($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::RelationshipAsserted => {
                sqlx::query("SELECT _project_relationship_asserted($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::PropertyAsserted => {
                sqlx::query("SELECT _project_property_asserted($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::PropertySet => {
                sqlx::query("SELECT _project_property_set($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            // property_retracted (the row-grain correction): payload-only projector, no sidecar.
            // The body is the shared `project_property_retracted` — fire and replay run ONE
            // implementation, since this event has no `_project_*` SQL function. The payload
            // carries the row id (identity-as-input), so replay re-folds the SAME row; the
            // `NOT is_folded` floor makes a re-application a zero-row no-op, never a resurrection.
            // The write guard + fold are TWO statements; the event's walk transaction holds both.
            EventKind::PropertyRetracted => {
                crate::events::project_property_retracted(&mut tx, id, &payload).await?;
            }
            // property_unset (the key-grain delete verb): payload-only projector, no sidecar —
            // the shared `project_property_unset`, which calls `_project_property_unset`, the one
            // body the fire path also reaches. The payload carries (owner, key), so replay re-folds
            // the SAME key's live set; the `NOT is_folded` floor makes a re-application a zero-row
            // no-op, never a resurrection. The write guard, the fold and the FTS rebuild run inside
            // that one function call.
            EventKind::PropertyUnset => {
                crate::events::project_property_unset(&mut tx, id, &payload).await?;
            }
            EventKind::LensCreated => {
                sqlx::query("SELECT _project_lens_created($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::RegionMaterialized => {
                sqlx::query("SELECT _project_region_materialized($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            // T6's cheap clock. Projects ONLY the telos snapshot onto the anchor — the readouts it
            // recomputed are derived compute (like the region rows), re-provable by re-derivation.
            EventKind::SalienceRefreshed => {
                sqlx::query("SELECT _project_salience_refreshed($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            // WS6 4c mutations + the relationship_folded sibling (payload-only projectors, no sidecar).
            EventKind::RelationshipFolded => {
                sqlx::query("SELECT _project_relationship_folded($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::RelationshipRetyped => {
                sqlx::query("SELECT _project_relationship_retyped($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::RelationshipReweighted => {
                sqlx::query("SELECT _project_relationship_reweighted($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            // Annotate-only provenance (issue #355): payload-only projector, no sidecar — records
            // kb_block_provenance rows, touches no chunks (so replay reprojects it without prose).
            EventKind::BlockProvenanceAnnotated => {
                sqlx::query("SELECT _project_block_annotated($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            // citation_audited (Set 5, spec §4.1-4.2): payload-only projector, no sidecar — records
            // one immutable kb_citation_audits row, idempotent on the event id (ON CONFLICT DO
            // NOTHING + fallback SELECT), so fire and replay produce identical rows.
            EventKind::CitationAudited => {
                sqlx::query("SELECT _project_citation_audited($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::ResourceDeleted => {
                sqlx::query("SELECT _project_resource_deleted($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::ResourceUpdated => {
                sqlx::query("SELECT _project_resource_updated($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::ResourceRehomed => {
                sqlx::query("SELECT _project_resource_rehomed($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::ResourceReassigned => {
                sqlx::query("SELECT _project_resource_reassigned($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::ContextReassigned => {
                sqlx::query("SELECT _project_context_reassigned($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            // The pure projector half, deliberately: `_project_context_renamed` never authorizes,
            // so replayed history is not re-adjudicated against present-day membership. The
            // authorizing half is `context_rename`, which the walk never calls.
            EventKind::ContextRenamed => {
                sqlx::query("SELECT _project_context_renamed($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            // The pure projector half, deliberately, for the identical reason `ContextRenamed`'s
            // arm gives: `_project_context_retired` never authorizes, so replayed history is not
            // re-adjudicated against present-day membership. The authorizing half is
            // `context_retire`, which the walk never calls.
            // A compile-checked macro, unlike the runtime `sqlx::query` its sibling arms use.
            // `audit-sqlx-macro-exceptions` allows this file 37 runtime calls under the
            // `dynamic-table` reason, and that reason does not cover a fixed projector call with
            // bound parameters — the script's own near-miss note is explicit that a closed
            // statement set is not `dynamic-table`. "If no reason fits, that IS the answer: it
            // converts." So it converts, and gains a `.sqlx` entry the change detector can see.
            EventKind::ContextRetired => {
                sqlx::query_scalar!("SELECT _project_context_retired($1,$2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            // A compile-checked macro, unlike the runtime `sqlx::query` its sibling arms use.
            // `audit-sqlx-macro-exceptions` allows this file 37 runtime calls under the
            // `dynamic-table` reason, and that reason does not cover a fixed projector call with
            // bound parameters — the script's own near-miss note is explicit that a closed
            // statement set is not `dynamic-table`. "If no reason fits, that IS the answer: it
            // converts." So it converts, and gains a `.sqlx` entry the change detector can see.
            EventKind::ContextRestored => {
                sqlx::query_scalar!("SELECT _project_context_restored($1,$2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            // The person act's custody closure (20261022100000, R7): the pure projector half, at
            // the event's position. The act is the only writer, and replay never re-adjudicates.
            EventKind::ContextErased => {
                sqlx::query_scalar!("SELECT _project_context_erased($1,$2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            EventKind::DelegatedLaunch => {
                sqlx::query("SELECT _project_delegated_launch($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            EventKind::InvocationClosed => {
                sqlx::query("SELECT _project_invocation_closed($1,$2)")
                    .bind(id)
                    .bind(&payload)
                    .execute(&mut *tx)
                    .await?;
            }
            // The erasure act's completion (spec 2026-08-31, D1): the one admin event the walk
            // is not silent on. THE RECONCILIATION, stated once here because two authorities
            // pull in words and only one of them survives contact with the falsifiable form:
            // the spec's Replay reader row says "the redaction pre-pass reads `principal_erased`
            // events BEFORE the walk and supplies the sentinel", while the substrate's re-commit
            // rule (20260906000010 — a struck (home, hash) slot vacates; a re-commit of
            // identical bytes mints a FRESH live row, never refused or deduplicated against the
            // struck one) and the spec's own §5 form (replay a ledger containing an erasure
            // into a clean namespace and the projection is byte-identical INCLUDING the
            // redacted rows; erase again, re-run, still passes) both require that the
            // emptiness be applied AT THE EVENT'S LEDGER POSITION — this walk is in ledger order
            // (see `replay`'s doc), so a trailing pass over the walked state would wrongly redact
            // what later events lawfully put (the post-erasure re-committed blob row beside the emptied
            // one; the formation watermark a post-erasure `region_materialized` re-set), and
            // "the ledger totally determines the projection" would rot into "the final state is
            // post-processed by a rule outside the walk". Resolved as: READ AHEAD TO KNOW THE
            // SET, APPLY AT THE EVENT'S POSITION — and the first half is free, because the set
            // rides the event itself (`redacted_hashes`, D2): the payload IS the pre-pass; no
            // separate scan exists to drift from it. The sentinel the spec speaks of is the
            // snapshot's sidecar treatment (see `snapshot`): it reads the post-erasure CAS, so
            // pre-erasure events replay with the emptied bytes this function would write —
            // which is why the content-empties below are belt-and-braces (idempotent no-ops
            // against the sidecars) while the arm's LOAD-BEARING effects are the ones nothing
            // else reproduces: the erased-content set refill (first-admit attribution,
            // `ON CONFLICT DO NOTHING` — 20260909000025's step 6, the refusal set a rebuild
            // derives) and the formation-watermark nulls, both in ledger order. It calls THE
            // ONE redaction definition — the Beat 2 migration header's demand ("the replay
            // pre-pass (Beat 3) must call the same function, never a second body"); re-implementing
            // any of it here would be two definitions of erasure that drift.
            EventKind::PrincipalErased => {
                let subject: Uuid = payload["subject_id"]
                    .as_str()
                    .context("principal_erased payload missing subject_id")?
                    .parse()
                    .context("principal_erased subject_id is not a uuid")?;
                let hashes: Vec<String> = payload["redacted_hashes"]
                    .as_array()
                    .context("principal_erased payload missing redacted_hashes")?
                    .iter()
                    .map(|h| {
                        h.as_str()
                            .map(str::to_owned)
                            .context("redacted_hashes must carry hash strings")
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                // The act's leave to rewrite its estate contexts' ledger copies (20261022100000):
                // the redaction rows, projected first as the act projects them, by the same
                // function. The rewritten payloads themselves are already in the ledger.
                sqlx::query!(
                    "SELECT _project_principal_erased_redactions($1,$2)",
                    id,
                    payload
                )
                .fetch_one(&mut *tx)
                .await?;
                // Macro form, like the ContextRetired/Restored/ResourceReblocked arms: a fixed
                // function call with bound parameters — the audit's `dynamic-table` reason does
                // not cover it, so it converts and gains a `.sqlx` entry.
                sqlx::query!(
                    "SELECT _erasure_apply_redaction($1,$2,$3)",
                    subject,
                    &hashes,
                    id
                )
                .fetch_one(&mut *tx)
                .await?;
            }
            // Admin-ledger events are NULL-anchored (the cognition firewall, spec 2026-07-16): they
            // ride kb_events but touch no _project_* cognition half, so the walk is a no-op. The
            // event rows themselves survive replay via the kb_events input table; grant STATE is
            // replayed from the kb_access_grants input table (Task 5), not rebuilt from these events.
            EventKind::AdminLedgerOpened
            | EventKind::GrantCreated
            | EventKind::GrantRevoked
            | EventKind::SlackPrincipalDisconnected
            // A Slack vault retirement: the same posture. kb_slack_grant_vault is not one of
            // replay's input tables.
            | EventKind::SlackVaultRetire
            // Principal-admission acts (spec 2026-07-20 §10): same posture as the ledger events
            // above — they ride kb_events but touch no _project_* cognition half, so the walk is a
            // no-op. Standing STATE is replayed from the kb_principal_standing / _events /
            // kb_principal_governance input tables, not rebuilt from these events.
            | EventKind::PrincipalStandingChanged
            | EventKind::PrincipalGovernanceChanged
            // A team membership change (team-role rank spec C8): the same posture. Membership
            // STATE is replayed from the kb_team_members input table, not rebuilt from these
            // events — which is also why the derived writers (personal-team genesis, auto-join)
            // can stay un-evented (R13).
            | EventKind::TeamMembershipChanged
            // A team parent link or unlink: the same posture. Link STATE is replayed from the
            // kb_teams_parents input table, not rebuilt from these events.
            | EventKind::TeamParentLinkChanged
            // A context share or a cognitive-map binding: the same posture. Reach STATE is replayed
            // from the kb_team_contexts and kb_team_cogmaps input tables.
            | EventKind::ContextShareChanged
            | EventKind::CogmapTeamBindingChanged
            // A team lifecycle act: the same posture. Team STATE (is_active, slug,
            // auto_join_role) is replayed from the kb_teams input table.
            | EventKind::TeamLifecycleChanged
            // A SAML group mapping act: the same posture. Replay rebuilds no SAML configuration;
            // kb_saml_group_mappings is not one of its input tables.
            | EventKind::SamlGroupMappingChanged
            // An OIDC connector act: the same posture. kb_oidc_idp is not one of replay's input
            // tables.
            | EventKind::OidcConnectorChanged
            // The public_within records: the same posture. Row STATE is replayed from the
            // kb_team_public_within input table; the forbid rides kb_teams, which replay does not
            // rebuild from events either.
            | EventKind::TeamPublicWithinChanged
            | EventKind::PublicWithinEffectChanged
            | EventKind::PublicWithinPolicyChanged
            // The erasure act's refusal face (spec 2026-08-31, D6): NULL-anchored, mutates
            // NOTHING by design — one reason-code event, and the refusal set must not admit
            // it. The walk stays a no-op; `PrincipalErased` graduated above.
            | EventKind::PrincipalErasureRefused
            // Resource erasure's refusal (spec 2026-09-28): a no-op by DESIGN — it mutates
            // nothing (the record's rule). `ResourceErased` (build order 2b, migration
            // 20260929040730) and `BlockHistoryScrubbed` (build order 2e) have arms below.
            | EventKind::ResourceErasureRefused
            // A departure (20261116000020) is a pointer on the home a resource left. The act it
            // belongs to (the move, the erasure) does the work, and its own event replays it.
            | EventKind::ResourceDeparted => {}
            // The act's completion (spec 2026-09-28, D2/D12/D14). The body applies at the END of
            // the act's correlated span, not at this event's position: after the last event of
            // the act's own transaction sharing its correlation id (`apply_after`, above the
            // walk), so the act's own folds are projected first wherever they fall in its
            // transaction (D14). An erasure that is already the last of its span applies here. Either way it is not a trailing pass
            // over the whole ledger, which would wrongly redact what later events lawfully wrote.
            // The set needs no read-ahead scan — the payload names the resource, and the
            // redaction body joins the projection by THAT id, so the idempotent call reproduces
            // exactly what the live act left (the step-9 sentinels are the load-bearing half
            // before cut 2; the content empties are belt-and-braces idempotent no-ops against
            // the snapshot's post-erasure sidecars). The call carries the ERASURE event's id,
            // deferred or not: its `occurred_at` stamps the husk. It calls THE ONE definition —
            // re-implement any of it here and there are two erasures that drift.
            EventKind::ResourceErased => {
                let subject_table = payload["subject_table"]
                    .as_str()
                    .context("resource_erased payload missing subject_table")?;
                anyhow::ensure!(
                    subject_table == "kb_resources",
                    "resource_erased event {id} names subject_table {subject_table:?}, not \
                     kb_resources"
                );
                let subject: Uuid = payload["subject_id"]
                    .as_str()
                    .context("resource_erased payload missing subject_id")?
                    .parse()
                    .context("resource_erased subject_id is not a uuid")?;
                // The redaction rows project at the event's own position: they read only the
                // payload, and nothing later in the act's span changes them (spec D3).
                sqlx::query!(
                    "SELECT _project_resource_erased_redactions($1, $2)",
                    id,
                    payload
                )
                .fetch_one(&mut *tx)
                .await?;
                match apply_after.get(&id) {
                    Some(after) => pending.entry(*after).or_default().push((
                        ErasureBody::Resource,
                        subject,
                        id,
                    )),
                    None => apply_erasure_body(&mut tx, ErasureBody::Resource, subject, id).await?,
                }
            }
            // The block history scrub (spec 2026-09-28, D11; migration 20261003000210). It applies
            // AT THIS EVENT'S POSITION, with no `apply_after` deferral: the erasure above waits for
            // the end of its correlated span because its own `relationship_folded` events must
            // project first, and the scrub appends no correlated events, so its position is already
            // right. The body is `_block_history_scrub_apply`, THE ONE projection of this event: it
            // reads the payload (including `cancelled_ingest`, which decides the ingest cancel) and
            // calls the narrowed redaction body. Re-implement any step here and there are two
            // scrubs that drift.
            EventKind::BlockHistoryScrubbed => {
                let subject_table = payload["subject_table"]
                    .as_str()
                    .context("block_history_scrubbed payload missing subject_table")?;
                anyhow::ensure!(
                    subject_table == "kb_content_blocks",
                    "block_history_scrubbed event {id} names subject_table {subject_table:?}, not \
                     kb_content_blocks"
                );
                anyhow::ensure!(
                    payload["subject_ids"]
                        .as_array()
                        .is_some_and(|ids| !ids.is_empty()),
                    "block_history_scrubbed event {id} names no subject_ids"
                );
                apply_block_history_scrub(&mut tx, id).await?;
            }
            // The erasure record (erasure estate-membership spec D6 *Replay*, R8; migration
            // 20261201000030_erasure_record_projectors.sql). Each kind projects at its own position
            // through the one function the live path calls after its append. Each takes what it
            // writes from its payload and its own event's `occurred_at`. Beyond that event's
            // `occurred_at`, which `erasure_batch_applied` reads from `kb_events`, the only state
            // it reads is the row it is about to change (a flag already set, an edge already
            // folded, a member no longer open), which at this position is what the live call saw.
            // `erasure_declared` also sets the bound flags of its pending members: a resource's
            // `is_active` and an edge's fold land in projected tables
            // and are diffed; a context's `is_active` lands in an input table the restore already
            // set, so D7.3 is its only detector.
            EventKind::ErasureDeclared => {
                sqlx::query!("SELECT _project_erasure_declared($1, $2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            EventKind::ErasureMemberArrived => {
                sqlx::query!("SELECT _project_erasure_member_arrived($1, $2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            EventKind::ErasureScopeSealed => {
                sqlx::query!("SELECT _project_erasure_scope_sealed($1, $2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            EventKind::ErasureReopened => {
                sqlx::query!("SELECT _project_erasure_reopened($1, $2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            EventKind::ErasureBatchApplied => {
                sqlx::query!("SELECT _project_erasure_batch_applied($1, $2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            EventKind::ErasureCompleted => {
                sqlx::query!("SELECT _project_erasure_completed($1, $2)", id, payload)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            // The field scrub (field-grain scrub spec S8; migration 20261018100020). The arm projects
            // only its redaction rows, at this event's position, through the one projector the live
            // act calls (`_project_resource_scrubbed_redactions`). It applies no body and defers
            // nothing: the events it redacted replay through their ordinary projectors from the
            // ledger as it now stands, which is what the act's projection rewrite wrote (S4 step
            // 6), and the act's own clearing events are ordinary events too, so their order inside
            // the act's transaction does not matter.
            //
            // Then it rebuilds the subject's search vector (migration 20261018100040, S8 amended),
            // as the live act does last. Renaming a `tags` / `keywords` / `descriptor` family
            // removes the rebuilds its events triggered live, so without this the walk could end
            // on an older vector than the live one. At this position the walk holds the state the
            // live act ended in, so both rebuilds compute the same vector.
            EventKind::ResourceScrubbed => {
                let subject_table = payload["subject_table"]
                    .as_str()
                    .context("resource_scrubbed payload missing subject_table")?;
                anyhow::ensure!(
                    subject_table == "kb_resources",
                    "resource_scrubbed event {id} names subject_table {subject_table:?}, not \
                     kb_resources"
                );
                let subject: Uuid = payload["subject_id"]
                    .as_str()
                    .context("resource_scrubbed payload missing subject_id")?
                    .parse()
                    .with_context(|| format!("resource_scrubbed event {id} subject_id"))?;
                sqlx::query!(
                    "SELECT _project_resource_scrubbed_redactions($1, $2)",
                    id,
                    payload
                )
                .fetch_one(&mut *tx)
                .await?;
                sqlx::query!("SELECT _rebuild_resource_search_vector($1)", subject)
                    .fetch_one(&mut *tx)
                    .await?;
            }
            // One estate edge's erasure (migration 20261202000030). The body applies at the END of
            // the record's correlated span, under the same `apply_after` rule as `ResourceErased`
            // above: the person act runs its resource and edge units in one transaction under one
            // request reference, and each body waits for the last event of that span. A record
            // that is already the last of its span applies here. The payload names the edge, and
            // the body joins the projection by THAT id and reads no payload, so the idempotent
            // call reproduces what the live unit left. The call carries the ERASURE event's id,
            // deferred or not: it stamps the edge's property rows. It calls THE ONE definition,
            // `_edge_erasure_apply_redaction`; re-implement any of it here and there are two
            // edge erasures that drift.
            EventKind::EdgeErased => {
                let record: crate::payloads::EdgeErased =
                    serde_json::from_value(payload.clone()).with_context(|| {
                        format!("edge_erased event {id} payload is not an EdgeErased")
                    })?;
                anyhow::ensure!(
                    record.subject_table == crate::payloads::AnchorTable::Edges,
                    "edge_erased event {id} names subject_table {:?}, not kb_edges",
                    record.subject_table
                );
                let subject: Uuid = record.subject_id;
                // The redaction rows project at the event's own position: they read only the
                // payload, and nothing later in the span changes them.
                sqlx::query!(
                    "SELECT _project_edge_erased_redactions($1, $2)",
                    id,
                    payload
                )
                .fetch_one(&mut *tx)
                .await?;
                match apply_after.get(&id) {
                    Some(after) => pending.entry(*after).or_default().push((
                        ErasureBody::Edge,
                        subject,
                        id,
                    )),
                    None => apply_erasure_body(&mut tx, ErasureBody::Edge, subject, id).await?,
                }
            }
            // A received webhook (S2 chunk B) touches no _project_* cognition half: intake appends
            // the event and projects delivery rows in Rust, in the same transaction. Without this
            // arm `replay()` errored with "no projector for event type webhook_received" against
            // ANY instance that had ever received a webhook — it resolves every kb_events row
            // through from_canonical_name. The typed round-trip test could not catch it because
            // webhook_received is permissive and so absent from TYPED_EVENT_NAMES; FOREIGN_EVENT_NAMES
            // now closes that hole.
            | EventKind::WebhookReceived
            // A delivery disposition (S2 chunk C) touches no _project_* cognition half either.
            // kb_subscription_deliveries is a projection written in Rust inside the acting
            // transaction — the same standing as the region tables, which replay also excludes as
            // second-order derived compute (see this module's header). Delivery STATE is not
            // rebuilt from these events, and deliberately so: the intake projection depends on
            // kb_subscriptions, which is mutable infra and not itself replayable, so a rebuild
            // would silently reproject today's declarations onto yesterday's events.
            | EventKind::SubscriptionDeliveryDisposed => {}
            // The re-block substrate: pure projector half, the `_project_block_mutated` arity
            // (payload + sidecar). Clock membership is SHAPE-dependent, not name-dependent: the
            // shipped reparent-only shape changes no region-formation input (the
            // chunk-equality witnesses pin that premise) and stays outside the gates; the
            // whole-body REPLACE shape rewrites chunks and DOES advance them — via the
            // `REPLACE_REBLOCKED` arm in the three gate queries below, never via this list.
            EventKind::ResourceReblocked => {
                let side = snap.sidecars.get(&id).context("missing sidecar")?;
                // A compile-checked macro, like the ContextRetired/ContextRestored arms: this is
                // a fixed projector call with bound parameters, and the audit's dynamic-table
                // reason does not cover those — it converts, and gains a .sqlx entry.
                sqlx::query_scalar!("SELECT _project_resource_reblocked($1,$2,$3)", id, payload, side)
                    .fetch_one(&mut *tx)
                    .await?;
            }
        }
        // An erasure deferred to this event (D14, see `apply_after`) applies now, after it.
        for (body, subject, erasure) in pending.remove(&id).unwrap_or_default() {
            apply_erasure_body(&mut tx, body, subject, erasure).await?;
        }
        tx.commit().await?;
    }
    // A map's creator (20261115000000) is recorded from its genesis self-grant by a trigger on
    // kb_access_grants, outside the projection, because genesis fires as the system actor; grants
    // restored above came back before any map existed, so that trigger did nothing here. The
    // self-grant's event is restored with kb_events, so the creator is re-derived from it, after
    // every map is projected and
    // before the bindings come back, so the projection matches the live row.
    sqlx::query!("UPDATE kb_cogmaps SET created_by_profile_id = cogmap_genesis_creator(id)")
        .execute(pool)
        .await?;
    // The bindings are input the live database already admitted, not new writes, so the one-person
    // trigger stands aside while they come back: it would judge them against a namespace that does
    // not restore every table `profile_is_person` reads (kb_connections), and could refuse a binding
    // the live trigger let through. It is back on before this returns, restore failed or not.
    sqlx::query!("ALTER TABLE kb_team_cogmaps DISABLE TRIGGER kb_team_cogmaps_one_person")
        .execute(pool)
        .await?;
    let restored = restore_table(pool, "kb_team_cogmaps", &snap.team_cogmaps).await;
    sqlx::query!("ALTER TABLE kb_team_cogmaps ENABLE TRIGGER kb_team_cogmaps_one_person")
        .execute(pool)
        .await?;
    restored?;
    // The walk is done, so the target stops being one: a database rebuilt by replay (and then
    // dumped, or branched) carries no marker onward. A replay that failed above returned before
    // this, and leaves the marker for replay_posture() to report.
    sqlx::query!("DELETE FROM kb_replay_target")
        .execute(pool)
        .await?;
    Ok(())
}

/// The resource erasure body at replay: THE ONE redaction definition, called with the
/// `resource_erased` event's id. Macro form, like the PrincipalErased arm: a fixed function call
/// with bound parameters — the audit's `dynamic-table` reason does not cover it, so it converts
/// and gains a `.sqlx` entry.
async fn apply_resource_erasure(
    conn: &mut sqlx::PgConnection,
    subject: Uuid,
    erasure: Uuid,
) -> Result<()> {
    sqlx::query!(
        "SELECT _resource_erasure_apply_redaction($1,$2)",
        subject,
        erasure
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(())
}

/// The edge erasure body at replay: THE ONE edge projection body, called with the `edge_erased`
/// event's id. Macro form, like [`apply_resource_erasure`].
async fn apply_edge_erasure(
    conn: &mut sqlx::PgConnection,
    subject: Uuid,
    erasure: Uuid,
) -> Result<()> {
    sqlx::query!(
        "SELECT _edge_erasure_apply_redaction($1,$2)",
        subject,
        erasure
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(())
}

/// Which per-item erasure body a record runs, at its position or at its span's end.
#[derive(Clone, Copy)]
enum ErasureBody {
    /// `resource_erased`: [`apply_resource_erasure`].
    Resource,
    /// `edge_erased`: [`apply_edge_erasure`].
    Edge,
}

/// Run one per-item erasure body over its subject, with the erasure record's id.
async fn apply_erasure_body(
    conn: &mut sqlx::PgConnection,
    body: ErasureBody,
    subject: Uuid,
    erasure: Uuid,
) -> Result<()> {
    match body {
        ErasureBody::Resource => apply_resource_erasure(conn, subject, erasure).await,
        ErasureBody::Edge => apply_edge_erasure(conn, subject, erasure).await,
    }
}

/// The block history scrub at replay: THE ONE projection of a `block_history_scrubbed` event,
/// called with that event's id. Macro form, like [`apply_resource_erasure`]: a fixed function call
/// with bound parameters, so it converts and gains a `.sqlx` entry.
async fn apply_block_history_scrub(conn: &mut sqlx::PgConnection, event: Uuid) -> Result<()> {
    sqlx::query!("SELECT _block_history_scrub_apply($1)", event)
        .fetch_one(&mut *conn)
        .await?;
    Ok(())
}

// ── Formation clocks: positions by event id ──────────────────────────────────────────────────
//
// Every position from here to the end of the module is an event id, compared as a uuid, not a
// walk position. Each is a formation clock's watermark: `write::current_watermark` (the newest id),
// `last_materialize_event` (the newest act), the shape and steward watermarks. Live, they are
// minted and read in id order, and the walk never reads them: no projector consults a watermark,
// and the region re-proof reads them over the restored ledger, the same rows with the same ids, so
// it answers as a live reader of that ledger would. A position here therefore cannot mean one
// thing to the walk and another to the act. What id order costs is the clock's own precision:
// within one millisecond, an event appended before a watermark can sort after it (an extra touch)
// or one appended after can sort before it (a missed touch, until the next one). Moving the clocks
// to append order would move every minter and reader of a watermark together.

/// The recorded materialization acts (last per lens, by id: the order `last_materialize_event`
/// reads them in): (anchor, lens_id, watermark_event_id, membership_fingerprint) — for the region
/// re-proof.
///
/// The anchor is read from the pair, falling back to the pre-T3 `cogmap_id` key (`kb_events` is
/// append-only, so acts written before the anchor pair existed are immortal — see
/// `last_materialize_event`, which shares the dual-read).
pub async fn recorded_materializations(
    pool: &PgPool,
) -> Result<Vec<(HomeAnchor, Uuid, Uuid, String)>> {
    let rows = sqlx::query(
        "SELECT DISTINCT ON (e.payload->>'lens_id') \
                coalesce(e.payload->>'home_anchor_table', 'kb_cogmaps'), \
                coalesce((e.payload->>'home_anchor_id')::uuid, (e.payload->>'cogmap_id')::uuid), \
                (e.payload->>'lens_id')::uuid, \
                (e.payload->>'watermark_event_id')::uuid, \
                e.payload->>'membership_fingerprint' \
           FROM kb_events e JOIN kb_event_types et ON et.id = e.event_type_id \
          WHERE et.name = 'region_materialized' \
          ORDER BY e.payload->>'lens_id', e.id DESC",
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|r| {
            let table: String = r.get(0);
            let id: Uuid = r.get(1);
            let anchor = HomeAnchor::from_parts(&table, id)
                .with_context(|| format!("region_materialized: unknown anchor table {table:?}"))?;
            Ok((anchor, r.get(2), r.get(3), r.get(4)))
        })
        .collect()
}

/// The CONTENT events: a member's prose moved (new chunk embeddings) without changing any
/// membership input — the readout-only formation inputs (drift §1). The readout-refresh gate and
/// the formation gate share this set so they can never disagree on "what is a content touch" (the
/// bug they'd otherwise drift into).
///
/// `resource_reblocked` deserves its own note: the SHIPPED op shape must never advance a content
/// clock (chunks are reparented, never rewritten — the exclusion premise pinned by the
/// chunk-equality witnesses), but the whole-body REPLACE shape rewrites chunks wholesale — new
/// prose, new embeddings — and is therefore a content touch. The discrimination cannot ride a
/// name list, so the three gate queries below carry the `REPLACE_REBLOCKED` SQL arm beside
/// `CONTENT_EVENTS`; all three use it, which is what keeps the gates agreeing.
///
/// Emittability, since this list mixes both and a stale claim here is load-bearing:
/// `block_mutated` and `block_created` **fire today** — `block_created` since
/// `20260708000012_streaming_ingest.sql` ("activate the dormant `block_created` event"), via
/// `SeedAction::BlockAppend`. Only `block_folded` is still forward-compatible, and it is named in
/// `events.rs`'s `NO_WRITE_PATH_YET`, which is the authority for that claim — prefer it over prose.
/// (This comment previously said `block_created` had no write path, seventeen days after it gained
/// one; see the auditor trigger-model register §8.2a — "is commented inert ≠ is inert".)
const CONTENT_EVENTS: &[&str] = &["block_mutated", "block_created", "block_folded"];

/// SQL arm matching exactly the replace-shaped `resource_reblocked` events — the content-clock
/// members of that event name. Kept beside `CONTENT_EVENTS` (which deliberately does NOT list
/// the name: the shipped reparent-only shape must not match) and used by ALL THREE gate queries
/// so they can never disagree on what a content touch is.
const REPLACE_REBLOCKED: &str =
    "(et.name = 'resource_reblocked' AND e.payload->>'replaces_body' = 'true')";

/// The STRUCTURAL events: they change a region-formation input that lives in the component
/// fingerprint (membership / edges / facets), so they drive re-clustering, not a readout refresh.
const STRUCTURAL_EVENTS: &[&str] = &[
    "resource_created",
    // A delete changes the producer's node set exactly as a create does — `Substrate::load` filters to
    // `is_active`, so a soft-deleted resource leaves formation. Listing it here is what makes that filter *land*:
    // without a clock tick the region never re-forms, and the stale membership/centroid/salience simply
    // sits there until some unrelated structural event happens to fire on the anchor. That is precisely
    // why the prod ghost regions were stable rather than self-healing.
    "resource_deleted",
    "cogmap_seeded",
    "relationship_asserted",
    "relationship_retyped",
    "relationship_reweighted",
    "relationship_folded",
    "relationship_decayed",
    "relationship_corrected",
    "property_asserted",
];

/// The most recent `region_materialized` act for `(anchor, lens)`, optionally bounded to events
/// strictly before `before` — the point-in-time a prior projection was computed against.
///
/// **Reads the anchor out of the payload two ways, and that is deliberate.** `kb_events` is
/// append-only: every `region_materialized` event written before T3 carries `cogmap_id` and no
/// anchor pair, and those rows are immortal. Probing only the new key would silently find no prior
/// act on the first pass after deploy — incremental would skip the moved-member readout refresh
/// exactly once, with no error. The producing anchor's table keeps the `cogmap_id` arm from ever
/// matching for a context anchor, so the dual-read is safe for both regimes.
///
/// **The producing anchor columns scope the probe; the payload predicates decide it.** The columns
/// are what `idx_kb_events_producing_anchor` leads with, so the probe reads this anchor's events,
/// never the ledger's. They narrow without changing the answer. `region_materialize` anchors each
/// act at `coalesce(home_anchor_table, 'kb_cogmaps')`, `coalesce(home_anchor_id, cogmap_id)` from
/// its payload (`20260712000040_region_anchor_functions.sql`); acts carrying only `cogmap_id` were
/// anchored at `('kb_cogmaps', cogmap_id)` by `20260624000002_canonical_functions.sql`.
/// `region_materialize`'s one production caller, `SeedAction::Materialize`, always writes both
/// anchor keys, and `cogmap_id` only for a cogmap anchor, equal to `home_anchor_id`, so whichever
/// payload key matches also names the producing anchor. `kb_events` refuses a half-set anchor
/// pair, and `kb_events_append_only` refuses any update to either column.
///
/// One body, two callers (`write::last_materialize_watermark`, `drift::touched_since_last_materialize`)
/// — the probe is load-bearing and two copies would drift. "Most recent" and "before" are id
/// order, as every formation clock is (see the section note above).
pub(crate) async fn last_materialize_event<'e, E: sqlx::PgExecutor<'e>>(
    conn: E,
    anchor: HomeAnchor,
    lens_id: Uuid,
    before: Option<Uuid>,
) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(LAST_MATERIALIZE_EVENT_SQL)
        .bind(anchor.uuid())
        .bind(lens_id)
        .bind(before)
        .bind(anchor.table())
        .fetch_optional(conn)
        .await?)
}

/// [`last_materialize_event`]'s query: `$1` anchor id, `$2` lens id, `$3` exclusive upper bound,
/// `$4` anchor table.
///
/// `idx_kb_events_producing_anchor` holds an anchor's events in id order, so walking it backwards and
/// stopping at the first act for the lens costs the events since that act, not the anchor's history.
/// The `CASE` is what makes Postgres choose that walk. Written as plain `AND`s, the conditions make it
/// expect almost no matching row, so `LIMIT 1` looks worth nothing, and it can choose to collect and
/// sort the anchor's acts, opening each one's payload (large, and stored out of line). It does not
/// estimate a `CASE` that way. The `CASE` also settles that only an act's payload is opened.
///
/// Only the cost rests on the plan: the answer is the same either way. With no act to find, every
/// event of the anchor is read and every act's payload opened. `write::incremental_materialize` asks
/// only when the lens has live components, and the act that made them is on the ledger.
pub(crate) const LAST_MATERIALIZE_EVENT_SQL: &str = "SELECT e.id FROM kb_events e \
     WHERE e.producing_anchor_table = $4 AND e.producing_anchor_id = $1 \
       AND ($3::uuid IS NULL OR e.id < $3) \
       AND CASE WHEN e.event_type_id = \
                     (SELECT id FROM kb_event_types WHERE name = 'region_materialized') \
                THEN (e.payload->>'lens_id')::uuid = $2 \
                     AND ( (e.payload->>'home_anchor_id')::uuid = $1 \
                        OR (e.payload->>'cogmap_id')::uuid = $1 ) \
                ELSE false END \
     ORDER BY e.id DESC LIMIT 1";

/// Did any event whose type is in `names` touch this anchor after `watermark`? The shared body behind
/// the formation and content gates — the anchor-scoping predicate is load-bearing and easy to get
/// wrong, so it lives in exactly one place. The `REPLACE_REBLOCKED` arm rides beside the name list:
/// the one event name whose content-touch membership is payload-shaped, not name-shaped. "After" is
/// id order, the order the watermark was minted in (see the section note above).
async fn touched_since(
    pool: &PgPool,
    anchor: HomeAnchor,
    watermark: Uuid,
    names: &[&str],
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        &("SELECT EXISTS ( \
            SELECT 1 FROM kb_events e JOIN kb_event_types et ON et.id = e.event_type_id \
             WHERE e.id > $3 \
               AND e.producing_anchor_table = $1 AND e.producing_anchor_id = $2 \
               AND (et.name = ANY($4) OR "
            .to_owned()
            + REPLACE_REBLOCKED
            + "))"),
    )
    .bind(anchor.table())
    .bind(anchor.uuid())
    .bind(watermark)
    .bind(names)
    .fetch_one(pool)
    .await?)
}

/// True iff a FORMATION-affecting event (structural ∪ content — the region-formation inputs) touched
/// the cogmap after the given watermark. A recorded fingerprint is only re-provable when this is
/// false — otherwise the recorded act is legitimately stale relative to the substrate (the
/// drift-detection concept), and re-materialization is expected to differ.
pub async fn formation_touched_since(
    pool: &PgPool,
    anchor: HomeAnchor,
    watermark: Uuid,
) -> Result<bool> {
    let names: Vec<&str> = STRUCTURAL_EVENTS
        .iter()
        .chain(CONTENT_EVENTS)
        .copied()
        .collect();
    touched_since(pool, anchor, watermark, &names).await
}

/// COUNT of formation-affecting events (structural ∪ content) that touched the cogmap after
/// `watermark` — the count twin of [`formation_touched_since`]. `watermark == None` counts from the
/// beginning (the cogmap was never materialized), mirroring the `p_watermark IS NULL` gate the
/// steward ingest count uses. Shares the same event-name sets + anchor-scoping predicate as the bool
/// gate (via the shared `touched_since` body's siblings), so the "materialize now?" threshold and the
/// "is the recorded fingerprint stale?" gate can never disagree on what a formation touch is.
///
/// Deliberately CHEAP — one scalar `count(*)` over the anchor-scoped event slice — so it can gate the
/// materialize path without itself being as expensive as the load-and-cluster it guards (T4b).
/// "After" is id order, as `touched_since`'s is.
pub async fn formation_touched_count_since(
    pool: &PgPool,
    anchor: HomeAnchor,
    watermark: Option<Uuid>,
) -> Result<i64> {
    let names: Vec<&str> = STRUCTURAL_EVENTS
        .iter()
        .chain(CONTENT_EVENTS)
        .copied()
        .collect();
    Ok(sqlx::query_scalar(
        &("SELECT count(*) \
           FROM kb_events e JOIN kb_event_types et ON et.id = e.event_type_id \
          WHERE ($3::uuid IS NULL OR e.id > $3) \
            AND e.producing_anchor_table = $1 AND e.producing_anchor_id = $2 \
            AND (et.name = ANY($4) OR "
            .to_owned()
            + REPLACE_REBLOCKED
            + ")"),
    )
    .bind(anchor.table())
    .bind(anchor.uuid())
    .bind(watermark)
    .bind(&names)
    .fetch_one(pool)
    .await?)
}

/// Whether any resource left this anchor after `watermark`, by deletion (`resource_deleted`) or by a
/// move out (`resource_departed`, which a deletion also writes since 20261117000040) — the exit gate
/// beside [`formation_touched_count_since`]'s count gate. A moved-out member is as stale in the
/// anchor's stored centroids as a deleted one, and counting both exits the same way keeps a move and
/// a deletion indistinguishable by the settle that follows them (owner ruling 2026-11-06).
///
/// A delete is not drift volume, so it must not wait for the count: the projection it invalidates is
/// a STORED AGGREGATE, and the aggregate is wrong the moment the event lands — the dead member is
/// still inside every centroid it contributed to, and unlike drift the wrongness does not dilute as
/// more events arrive, it persists. An anchor that goes quiet after one delete would otherwise keep
/// that wrong centroid indefinitely (no further events, no tick, no cron on the substrate side), which
/// is the same stability that made the prod ghost regions a finding. One EXISTS over the same
/// anchor-scoped slice the count uses — deliberately cheap, deliberately the same predicate, so the
/// two gates can never disagree on what a delete is. "After" is id order, as the count's is.
pub async fn resource_deleted_since(
    pool: &PgPool,
    anchor: HomeAnchor,
    watermark: Option<Uuid>,
) -> Result<bool> {
    // Macro-checked, unlike the count twin beside this: the query is static, so the runtime form
    // would buy nothing but invisibility to the schema/binary change detector.
    Ok(sqlx::query_scalar!(
        r#"SELECT EXISTS (
           SELECT 1 FROM kb_events e JOIN kb_event_types et ON et.id = e.event_type_id
          WHERE ($3::uuid IS NULL OR e.id > $3)
            AND e.producing_anchor_table = $1 AND e.producing_anchor_id = $2
            AND et.name IN ('resource_deleted', 'resource_departed')) AS "exists!""#,
        anchor.table(),
        anchor.uuid(),
        watermark,
    )
    .fetch_one(pool)
    .await?)
}

/// The RESOURCES whose content moved on this cogmap after `watermark` (distinct) — the members behind
/// each CONTENT event (a block-body revision / add / fold, the readout-only formation inputs), resolved
/// block → owning resource. Incremental materialization refreshes a reused region's readouts only when
/// one of THESE is among its members: a moved member shifts only its own region's centroid, so a
/// content touch that landed in one component must not re-derive another component's readouts (the
/// over-trigger the per-component decomposition removed, kept removed one layer up). Shares the
/// `CONTENT_EVENTS` set + anchor-scoping with [`formation_touched_since`] so the gates can never
/// disagree on "what is a content touch". Empty ⇒ no readout-refresh work this pass. "After" is
/// id order, as `touched_since`'s is.
pub async fn content_touched_resources_since(
    pool: &PgPool,
    anchor: HomeAnchor,
    watermark: Uuid,
) -> Result<Vec<Uuid>> {
    // Two arms, mutually exclusive, so the gates can never disagree on what a content touch is:
    // the CONTENT_EVENTS name list (block-grain events, resolved block → owning resource), and
    // the replace-shaped re-block (resolves its payload resource_id directly — the event carries
    // no top-level block_id, and every section it wrote is the resource's own content).
    Ok(sqlx::query_scalar(
        &("SELECT DISTINCT resource_id FROM ( \
            SELECT b.resource_id \
              FROM kb_events e \
              JOIN kb_event_types et ON et.id = e.event_type_id \
              JOIN kb_content_blocks b ON b.id = (e.payload->>'block_id')::uuid \
             WHERE e.id > $3 \
               AND e.producing_anchor_table = $1 AND e.producing_anchor_id = $2 \
               AND et.name = ANY($4) \
            UNION \
            SELECT (e.payload->>'resource_id')::uuid \
              FROM kb_events e \
              JOIN kb_event_types et ON et.id = e.event_type_id \
             WHERE e.id > $3 \
               AND e.producing_anchor_table = $1 AND e.producing_anchor_id = $2 \
               AND "
            .to_owned()
            + REPLACE_REBLOCKED
            + ") t"),
    )
    .bind(anchor.table())
    .bind(anchor.uuid())
    .bind(watermark)
    .bind(CONTENT_EVENTS)
    .fetch_all(pool)
    .await?)
}
