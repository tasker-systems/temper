//! Context types — API request/response types for context CRUD.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use super::ids::ContextId;
use super::reach::Reach;
use crate::context_ref::ContextOwnerRef;

/// Response row for context endpoints.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ContextRow {
    pub id: ContextId,
    pub name: String,
    pub kb_owner_table: String,
    pub kb_owner_id: Uuid,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    /// The context's per-owner-unique slug (the natural-key half of `@owner/slug`).
    pub slug: String,
    /// The already-sigil'd owner addressable: `@<handle>` for profiles, `+<team-slug>` for teams.
    /// Together with `slug`, forms the full decorated context ref `{owner_ref}/{slug}`.
    pub owner_ref: String,
    /// Whether the reading principal may **author into** this context —
    /// `context_authorable_by_profile`, which is also the container-write cascade arm of
    /// `can_modify_resource`. Because that arm keys on the **home**, not the resource, this one
    /// boolean answers the cascade for every resource homed here, which is why authority is
    /// carried on the container read rather than on every response that carries a resource.
    ///
    /// **Read is strictly broader than this.** A `watcher`, and a read-only grant, reach the
    /// context and do not author it, so this must never be derived from visibility. See migration
    /// `20260712000010`'s `COMMENT ON FUNCTION`.
    ///
    /// **Not the whole write gate.** `can_modify_resource` also admits the resource's home owner
    /// and explicit per-resource grants. A surface deriving offerability from this must union it
    /// with the owner check (`ResourceView.owner_profile_id`) under the `is_active` floor, and
    /// accepts that a reader whose only authority is a per-resource grant is not covered.
    pub can_write: bool,
    /// Whether this context is retired — invisible to every read path and unwriteable, with
    /// every row it homes preserved.
    ///
    /// **Polarity is inverted from the column on purpose.** The database stores `is_active`,
    /// mirroring `kb_teams`; the wire says `retired`, which is the word the product uses. The
    /// inversion is written as the identical SQL literal `NOT c.is_active AS "retired!"` in
    /// every query that selects this column — the two read-axis queries (`list_visible`,
    /// `get_visible`, always `false` there by construction) and the two admin-axis queries
    /// (`list_retired_administered`, `get_retired_administered`) — and is never re-derived any
    /// other way, e.g. never inverted in Rust after the fact.
    pub retired: bool,
    /// How the reader reaches this context: `public_within` when it reads the context only
    /// because its owning team opened it to the reader's part of the team tree, `membership` for
    /// every other route (owner, member of a team that reaches it, share, grant).
    ///
    /// Present on `GET /api/contexts/{id}` only; absent on create, on the list, and on the
    /// admin-axis read of a retired context. Settled in the same statement as the read's own gate,
    /// so it is never answered for a context the reader cannot read, and it names no team or
    /// person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<Reach>,
}

/// Context with resource count — used by the list endpoint.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ContextRowWithCounts {
    pub id: ContextId,
    pub name: String,
    pub kb_owner_table: String,
    pub kb_owner_id: Uuid,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    pub resource_count: i64,
    /// The context's per-owner-unique slug (the natural-key half of `@owner/slug`).
    pub slug: String,
    /// The already-sigil'd owner addressable: `@<handle>` for profiles, `+<team-slug>` for teams.
    /// Together with `slug`, forms the full decorated context ref `{owner_ref}/{slug}`.
    pub owner_ref: String,
    /// Whether the reading principal may **author into** this context —
    /// `context_authorable_by_profile`, which is also the container-write cascade arm of
    /// `can_modify_resource`. Because that arm keys on the **home**, not the resource, this one
    /// boolean answers the cascade for every resource homed here, which is why authority is
    /// carried on the container read rather than on every response that carries a resource.
    ///
    /// **Read is strictly broader than this.** A `watcher`, and a read-only grant, reach the
    /// context and do not author it, so this must never be derived from visibility. See migration
    /// `20260712000010`'s `COMMENT ON FUNCTION`.
    ///
    /// **Not the whole write gate.** `can_modify_resource` also admits the resource's home owner
    /// and explicit per-resource grants. A surface deriving offerability from this must union it
    /// with the owner check (`ResourceView.owner_profile_id`) under the `is_active` floor, and
    /// accepts that a reader whose only authority is a per-resource grant is not covered.
    pub can_write: bool,
    /// Whether this context is retired — invisible to every read path and unwriteable, with
    /// every row it homes preserved.
    ///
    /// **Polarity is inverted from the column on purpose.** The database stores `is_active`,
    /// mirroring `kb_teams`; the wire says `retired`, which is the word the product uses. The
    /// inversion is written as the identical SQL literal `NOT c.is_active AS "retired!"` in
    /// every query that selects this column — the two read-axis queries (`list_visible`,
    /// `get_visible`, always `false` there by construction) and the two admin-axis queries
    /// (`list_retired_administered`, `get_retired_administered`) — and is never re-derived any
    /// other way, e.g. never inverted in Rust after the fact.
    pub retired: bool,
}

/// When the reading principal last changed something in one context — themselves, or an agent
/// writing under their profile. One row per context they changed something in and can still read;
/// `GET /api/me/context-activity`.
///
/// Their own authored changes only: a teammate's, a machine client's, and an event the system
/// computes (a region materialization stamped with a writer's emitter) never set it. A row's absence
/// says nothing about the context: the caller cannot read it, or never changed anything there.
/// A profile-scoped read of its own rather than a field of the contexts list, so the list every page
/// loads does not pay for a scan of the caller's whole history.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ContextActivity {
    pub context_id: ContextId,
    /// The time of the caller's latest authored change produced in this context.
    pub last_changed_at: DateTime<Utc>,
}

/// Request body for POST /api/contexts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
pub struct ContextCreateRequest {
    pub name: String,
    /// Who owns the new context. `None` (the default) creates a context owned by
    /// the calling profile, preserving pre-Chunk-3 behavior. `Team(slug)` creates
    /// a team-owned context (role-gated server-side to `owner`/`maintainer`).
    #[serde(default)]
    pub owner: Option<ContextOwnerRef>,
}

/// Request body for `POST /api/contexts/{id}/teams` — share a context into a team's read-reach.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareContextRequest {
    /// The team whose members (and DAG descendants) gain read-reach into the context.
    pub team_id: Uuid,
}

/// Result of sharing a context into a team. `shared` is `false` when the share already
/// existed (idempotent no-op).
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareContextOutcome {
    pub context_id: Uuid,
    pub team_id: Uuid,
    /// `true` when this call inserted the share; `false` when it already existed.
    pub shared: bool,
}

/// Result of unsharing a context from a team. `unshared` is `false` when no share existed.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnshareContextOutcome {
    pub context_id: Uuid,
    pub team_id: Uuid,
    /// `true` when this call deleted a share; `false` when none existed.
    pub unshared: bool,
}

/// One team a context is shared into (a `kb_team_contexts` row). While the team is live, its
/// members, and the members of the live teams beneath it, read the context. A share into a deleted
/// team is still listed, because the row survives the delete: it confers no read while the team is
/// deleted, confers again if the team is restored, and cannot be unshared until then. An element of
/// the `GET /api/contexts/{id}/teams` answer, which is given only to the context's administrators
/// (its personal owner, or a manager of its owning team) and to system admins outside someone
/// else's personal context, and names every team the context is shared into, including teams the
/// caller cannot read.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextTeamShare {
    pub team_id: Uuid,
    /// The team's slug, undecorated (`+` prefixes it in a ref).
    pub team_slug: String,
}

/// Request body for `POST /api/contexts/{id}/reassign` — transfer a context's ownership to
/// a team. Binding a context to a team is the single path to shared authorship (read-only
/// sharing stays `share_context`; writing into a context requires team ownership).
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReassignContextRequest {
    /// The team that will own the context. Members with an authoring role can then write
    /// into it via the container-write cascade.
    pub to_team_id: Uuid,
}

/// A team the context is shared to (read-reach) at transfer time — reach the new owner inherits.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InheritedShare {
    pub team_id: Uuid,
    /// Decorated `+team-slug` ref.
    pub team_ref: String,
}

/// An explicit context read-grant that survives the ownership flip — inherited residual reach.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InheritedReadGrant {
    /// `kb_profiles` or `kb_teams`.
    pub principal_table: String,
    pub principal_id: Uuid,
    /// Decorated ref: `@handle` for a profile, `+slug` for a team.
    pub principal_ref: String,
}

/// A `public_within` row the context's new owning team holds: while the row confers, the people
/// under `anchor_ref` read the context. `teams` and `principals` count them (the anchor's live
/// subtree, and the people on it), as on the team's detail.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InheritedPublicWithin {
    pub anchor_id: Uuid,
    /// Decorated ref: `+slug`.
    pub anchor_ref: String,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    pub teams: i64,
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    pub principals: i64,
}

/// Result of a context ownership transfer. `reassigned` is `false` when the context was
/// already owned by the target team (idempotent no-op).
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReassignContextOutcome {
    pub context_id: Uuid,
    /// The new `+team-slug` decorated owner ref.
    pub owner_ref: String,
    /// `true` when this call transferred ownership; `false` when it was already team-owned.
    pub reassigned: bool,
    /// Read-reach the new owner inherits: teams this context was shared to (kb_team_contexts).
    /// Surfaced, not swept — the new owner prunes deliberately.
    #[serde(default)]
    pub inherited_shares: Vec<InheritedShare>,
    /// Read-reach the new owner inherits: explicit context read-grants (kb_access_grants).
    #[serde(default)]
    pub inherited_read_grants: Vec<InheritedReadGrant>,
    /// Read-reach the context gains from its new owner: each effective `public_within` row the
    /// team holds opens the context to the people under that row's anchor.
    #[serde(default)]
    pub inherited_public_within: Vec<InheritedPublicWithin>,
}

/// Request body for `POST /api/contexts/{id}/rename` — change a context's display name.
/// The addressable slug is **derived** from the name server-side; there is deliberately no
/// independent slug parameter. Rename is one field.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameContextRequest {
    /// The new display name. Canonicalized (trimmed, internal whitespace collapsed) before it
    /// is stored, and sluggified to derive the new addressable slug.
    pub name: String,
}

/// Result of a context rename. `renamed` is `false` when the canonical name already equalled
/// the stored one (idempotent no-op).
///
/// Carries the **composed** `context_ref` as well as the `owner_ref` + `slug` halves it is built
/// from: the caller has just had their address changed out from under them, so making them
/// reconstruct the new one from parts is the wrong place to save a field.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameContextOutcome {
    pub context_id: Uuid,
    /// The stored (canonical) name after the call — on a no-op, the name it already had.
    pub name: String,
    /// The per-owner-unique slug after the call, derived from `name`.
    pub slug: String,
    /// The already-sigil'd owner addressable, unchanged by a rename: `@<handle>` for profiles,
    /// `+<team-slug>` for teams.
    pub owner_ref: String,
    /// The full decorated context ref after the call — `{owner_ref}/{slug}`, the address the
    /// caller should use from now on.
    ///
    /// Composed **once**, server-side, by the service that produces this outcome; no surface
    /// reassembles it. Note the trap: `owner_ref` is already sigil-decorated, whereas
    /// `context_ref::decorated_context_ref`'s `owner_addressable` parameter is the *bare*
    /// handle/team-slug. The two spellings must never be mixed, or the ref reads `@@handle/slug`.
    pub context_ref: String,
    /// `true` when this call changed the stored name; `false` when the canonical name was
    /// already the stored one (no event emitted, nothing written).
    pub renamed: bool,
}

/// What retire hands back. The caller needs BOTH halves to undo it: the read floor hides the
/// context and the slug moved, so the ref they arrived with no longer names the row (spec §2.4.1).
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetireContextOutcome {
    pub context_id: ContextId,
    /// The address after mangling — `<slug>-retired`, suffixed if that was taken.
    pub slug: String,
    /// The full decorated ref, `{owner_ref}/{slug}`, which is what `restore` accepts.
    pub context_ref: String,
    /// Unchanged by retirement. The display label is not an address.
    pub name: String,
}

/// What restore hands back — the reverse of [`RetireContextOutcome`], and the same four
/// fields, plus `slug_changed`. Restore re-derives the address from the untouched `name`
/// rather than trying to recover whatever retire mangled the slug to, so the returned slug
/// can differ from the one the caller retired under (spec §2.4).
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreContextOutcome {
    pub context_id: ContextId,
    /// The address after restore — the name's canonical slug, suffixed only if something else
    /// has since taken it.
    pub slug: String,
    /// The full decorated ref, `{owner_ref}/{slug}`.
    pub context_ref: String,
    /// Unchanged by restore. The display label was never touched by retire either.
    pub name: String,
    /// True when the address this restore hands back differs from the address the context
    /// was retired under. That includes the case where the original address had been freed
    /// meanwhile and restore landed on it — the caller still moves off the ref they retired
    /// with, so it is still a change to report.
    ///
    /// Reported rather than applied silently: handing back a different address without
    /// saying so is the failure mode `rename` explicitly refuses. The baseline is the
    /// `from_slug` recorded on the `context_retired` event; a context retired before that
    /// event existed has no recorded baseline and reports `true`, because nothing proves the
    /// address was preserved. Witness:
    /// `restore_reports_a_change_when_it_lands_on_a_freed_sibling_address`.
    pub slug_changed: bool,
}

/// Response of `GET /api/contexts/resolve` — a context ref resolved to its id, for the caller.
///
/// Deliberately just the id: a caller that holds a ref (`@me/<slug>`, `@<handle>/<slug>`,
/// `+<team>/<slug>`, or a bare UUID) and needs to address one of the id-keyed
/// `/api/contexts/{id}/…` routes resolves once here, then calls the route it wanted. Anything
/// more about the context is `GET /api/contexts/{id}`'s to answer.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(export, export_to = "context.ts"))]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "mcp", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextResolution {
    pub context_id: ContextId,
}
