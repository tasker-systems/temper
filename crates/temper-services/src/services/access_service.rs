// crates/temper-api/src/services/access_service.rs
//! Access gate service — system access checks, join request lifecycle, entitlements.
//!
//! Admin/operational events are firewalled from the cognition ledger
//! (`kb_events`): the substrate `kb_events` is cognition-only (entity emitters,
//! context/cogmap anchors), so the join-request lifecycle is NOT ledgered there.
//! The audit trail lives on `kb_join_requests` (status / reviewed_by_profile_id /
//! timestamps) plus the `kb_team_members` row created on approval. A dedicated
//! admin-event sink is a future deliverable.

use sqlx::PgPool;
use temper_substrate::ids::EntityId;
use temper_substrate::payloads::{AnchorTable, RefTarget};
use uuid::Uuid;

use crate::auth::{HumanPrincipal, SystemAdmin};
use crate::backend::substrate_read::husk_held_by;
use crate::backend::write_floor;
// In scope so `GrantAuthority::resolve` — the grant-administration gate, which lives as this
// enum's `ScopedAuthority` impl in `authz/grant.rs` — is callable here.
use crate::authz::team_membership;
use crate::authz::{Principal, ScopedAuthority};
use crate::services::standing_service::{self, ApplyStandingParams};
use temper_principal::{Act, ActorAuthority};

use temper_core::types::access_gate::{
    AutoJoinReconcileRow, Entitlements, JoinRequest, JoinRequestStatus, JoinRequestWithProfile,
    PublicSystemSettings, ReconcileAutoJoinOutcome, ReviewRequestWithProfile, SystemSettings,
};
use temper_core::types::admin::UpdateSettingsRequest;
use temper_core::types::cognitive_maps::{
    GrantCapabilityRequest, GrantOutcome, RevokeCapabilityRequest, RevokeOutcome,
};
use temper_core::types::ids::{CogmapId, ProfileId, ResourceId};
use temper_core::types::team::{TeamMemberRow, TeamRole};

use crate::error::{ApiError, ApiResult};

// ---------------------------------------------------------------------------
// System access checks (called by middleware)
// ---------------------------------------------------------------------------

/// Check if a profile has system-level access.
///
/// Reads the SQL `has_system_access` predicate, which since Task 7's repoint answers from the
/// principal's **standing** (`approved`), not from an `access_mode`/gating-team-membership check.
pub async fn has_system_access(pool: &PgPool, profile_id: ProfileId) -> ApiResult<bool> {
    let result = sqlx::query_scalar!("SELECT has_system_access($1)", *profile_id,)
        .fetch_one(pool)
        .await?;

    Ok(result.unwrap_or(false))
}

/// Check if a profile is a system admin: it holds a `kb_principal_governance` grant AND its standing
/// is approved (`is_system_admin`, 20261205000010).
pub async fn is_system_admin(pool: &PgPool, profile_id: ProfileId) -> ApiResult<bool> {
    let result = sqlx::query_scalar!("SELECT is_system_admin($1)", *profile_id,)
        .fetch_one(pool)
        .await?;

    Ok(result.unwrap_or(false))
}

// ---------------------------------------------------------------------------
// Access-capability grants (D3b §3.C) — the surface-facing writers of
// `kb_access_grants`. Admin events (firewalled from cognition, memory
// project_admin_eventsourcing_and_operating_shape): called DIRECTLY from
// surfaces, like `cogmap_service::bind_team`, NOT via a `DbBackend` command.
// ---------------------------------------------------------------------------

/// Why a caller may administer grants on a subject — not merely *whether*. Callers need the
/// distinction: attenuation (5b.3) binds a **delegated** administrator to the capabilities they
/// themselves hold, while a system admin stays unrestricted so bootstrap and repair remain operable.
/// Carrying the reason keeps that a single authorization pass instead of re-asking `is_system_admin`
/// after the fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrantAuthority {
    /// A system admin (a `kb_principal_governance` grant). Unrestricted: may confer capabilities
    /// they do not personally hold.
    SystemAdmin,
    /// Holds `can_grant` on the subject (or owns it). Bound by attenuation.
    Delegated,
    /// May not administer grants on this subject at all.
    None,
    /// A system admin with no ordinary authority over someone else's personal space: a context, a
    /// resource homed in one, or a cognitive map that is one person's (tasks `01a191b4`,
    /// `01a1933d`). A denial, like `None`, that tells the admin what they hit
    /// (`crate::authz::personal_space`).
    AdminStoppedAtPersonalSpace(crate::authz::personal_space::PersonalSpaceStop),
}

/// Bool projection of `GrantAuthority`'s [`ScopedAuthority`] resolve, kept as the seam
/// `admin_ledger_service`'s read gate calls (spec 2026-07-16 §5) — it only needs "could you perform
/// the act", not which arm allowed it.
pub(crate) async fn can_administer_grant(
    pool: &PgPool,
    caller: Principal<'_>,
    subject: RefTarget,
) -> ApiResult<bool> {
    Ok(!GrantAuthority::resolve(pool, caller, subject)
        .await?
        .is_denial())
}

// The grant-administration gate itself — a system admin OR a holder of `can_grant` on the subject
// (the general `can(...,'grant',...)` seam) — now lives as `GrantAuthority`'s
// [`crate::authz::ScopedAuthority`] impl in `authz/grant.rs`. It is a DIFFERENT axis from authoring:
// authoring stays wholly explicit (D3b §3.E), while grant-administration admits admins so
// pre-existing maps (no seeded `can_grant` holder) and repair stay operable.
//
// The read gate in `admin_ledger_service` mirrors this WRITE gate by CALLING it through
// [`can_administer_grant`] (spec 2026-07-16 §5): if you could perform the act, you may read the
// record of it. Restating the predicate there would be a second copy of the policy that drifts from
// the gate it exists to mirror — tighten the resolve and the ledger's read gate tightens with it.
//
// Resolving answers *may you administer grants here at all*. It does NOT bound WHICH capabilities
// may be conferred — that is attenuation, and both belong to one decision:
// [`authorize_capability_grant`]. Every grant sink should call that, not the bare resolve.

/// The write-shaped capabilities a grant can carry, as `can(...)` probes them. A closed set with a
/// fixed SQL spelling — an enum rather than bare `&str` literals so a typo is a compile error and
/// the set cannot silently grow. Read is not here: attenuation asks it of the MEMBERSHIP set
/// (`can_read_by_membership`), never of `can(read)`: `public_within` reach confers no act.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccessAction {
    Write,
    Delete,
    Grant,
}

impl AccessAction {
    /// The `p_action` spelling `can(...)` dispatches on (`profile_explicit_grant`'s CASE arms).
    const fn as_sql(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Delete => "delete",
            Self::Grant => "grant",
        }
    }
}

/// Does the caller hold `action` on the subject? The general `can(...)` probe — `profile_can_grant`
/// is the `Grant` specialization, kept because it reads better at its call sites.
pub(crate) async fn profile_can(
    pool: &PgPool,
    caller: ProfileId,
    action: AccessAction,
    subject_table: &str,
    subject_id: Uuid,
) -> ApiResult<bool> {
    let ok = sqlx::query_scalar!(
        "SELECT can('kb_profiles', $1, $2, $3, $4)",
        *caller,
        action.as_sql(),
        subject_table,
        subject_id,
    )
    .fetch_one(pool)
    .await?
    .unwrap_or(false);
    Ok(ok)
}

/// `can(read)` narrowed to the caller's **membership** visibility (`can_read_by_membership`,
/// which excludes `public_within` reach): what grant attenuation checks before a delegated granter
/// confers read.
async fn profile_can_read_by_membership(
    pool: &PgPool,
    caller: ProfileId,
    subject_table: &str,
    subject_id: Uuid,
) -> ApiResult<bool> {
    let ok = sqlx::query_scalar!(
        "SELECT can_read_by_membership($1, $2, $3)",
        *caller,
        subject_table,
        subject_id,
    )
    .fetch_one(pool)
    .await?
    .unwrap_or(false);
    Ok(ok)
}

/// The capability set a grant would confer. A struct rather than four positional bools so the two
/// call sites cannot silently transpose them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RequestedCapabilities {
    pub read: bool,
    pub write: bool,
    pub delete: bool,
    pub grant: bool,
}

impl From<&GrantCapabilityRequest> for RequestedCapabilities {
    fn from(r: &GrantCapabilityRequest) -> Self {
        Self {
            read: r.can_read,
            write: r.can_write,
            delete: r.can_delete,
            grant: r.can_grant,
        }
    }
}

/// **The** authorization decision for "may `caller` confer this capability set on this subject?" —
/// authority arm plus attenuation, in one pass.
///
/// This is the single policy for EVERY grant sink, called and never restated. Two sinks exist: the
/// human path (`grant_capability`) and the machine path (`machine_authz::contain_reach` →
/// `apply_reach`). Both call this one decision, so attenuation cannot differ between them: a
/// delegated caller confers, on a person or a machine, only capabilities they already hold on that
/// subject, so a machine's write reach never exceeds a delegated provisioner's. Gating either sink
/// on `can_grant` alone would let a capability the caller lacks reach a principal they grant to or
/// command. Hence one helper.
///
/// Semantics:
/// - **SystemAdmin** — unrestricted in what it confers. Bootstrap and repair would otherwise
///   deadlock: there would be no way to mint the first holder of any capability. A `kb_contexts`
///   subject must be live: an admin grant on a retired or absent context is refused, the answer
///   `can()`'s floor already gives the delegated arm (migration `20260902000010`). The floor is
///   here rather than in `GrantAuthority::resolve` because it is the grant's alone: revocation
///   resolves the same authority without this function, so an admin can still withdraw a grant
///   from a retired context, and doing so leaves the context retired (ruled 2026-10-17).
/// - **Delegated** — attenuating: every capability conferred must be one the caller already holds
///   on this subject (`conferred ⊆ held`). Self-grant is neutralized by the same rule, since the
///   check never consults who the principal is.
/// - **None** — denied, which is also where the L0/gating-map guard lands.
///
/// Returns the **proof**, not `()`: `grant_capability` needs it to mint
/// `GrantWarrant::Administered`, and handing back the very proof this function decided on is what
/// keeps the warrant's subject and the attenuated subject the same value by construction. Callers
/// that only need the decision (`machine_authz::contain_reach`) discard it.
pub(crate) async fn authorize_capability_grant(
    pool: &PgPool,
    caller: Principal<'_>,
    subject: RefTarget,
    caps: RequestedCapabilities,
) -> ApiResult<crate::authz::Authorized<GrantAuthority>> {
    // The gate mints a proof bound to `subject`; denial is rendered by `GrantAuthority::denial()`
    // (`Forbidden`), so the refusal is the domain's, not this function's.
    let proof = crate::authz::authorize::<GrantAuthority>(pool, caller, subject).await?;

    // Read the scope from the PROOF, not from the parameter. They are the same value today —
    // and that is precisely the point: attenuation must probe the subject that was authorized,
    // so there is no second spelling for a later edit to diverge.
    let subject = proof.subject();

    match proof.authority() {
        // Unreachable: `authorize` refused it above. Enumerated rather than `_ =>` so a future
        // arm cannot land here silently permissive.
        GrantAuthority::None | GrantAuthority::AdminStoppedAtPersonalSpace(_) => {
            Err(ApiError::Forbidden)
        }
        GrantAuthority::SystemAdmin => {
            if subject.kind == AnchorTable::Contexts && !context_is_live(pool, subject.id).await? {
                return Err(ApiError::Forbidden);
            }
            Ok(proof)
        }
        GrantAuthority::Delegated => {
            // Read is conferred only on material the granter reads through membership: conferring
            // read is an act on the material, and `public_within` reach confers no act. The other
            // three are write-shaped and never consult a read set, so `can()` answers them as before.
            if caps.read
                && !profile_can_read_by_membership(
                    pool,
                    caller.profile_id(),
                    subject.kind.as_str(),
                    subject.id,
                )
                .await?
            {
                return Err(ApiError::Forbidden);
            }
            for (requested, action) in [
                (caps.write, AccessAction::Write),
                (caps.delete, AccessAction::Delete),
                (caps.grant, AccessAction::Grant),
            ] {
                if requested
                    && !profile_can(
                        pool,
                        caller.profile_id(),
                        action,
                        subject.kind.as_str(),
                        subject.id,
                    )
                    .await?
                {
                    return Err(ApiError::Forbidden);
                }
            }
            Ok(proof)
        }
    }
}

/// Is `context_id` a live (`is_active`) context? The predicate `can()`'s subject-liveness floor
/// applies to a `kb_contexts` subject, so an id with no row reads "not live" too.
async fn context_is_live(pool: &PgPool, context_id: Uuid) -> ApiResult<bool> {
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM kb_contexts WHERE id = $1 AND is_active)",
        context_id,
    )
    .fetch_one(pool)
    .await?
    .unwrap_or(false))
}

/// Raw `can_grant` capability probe (NO `is_system_admin` OR) — the reusable primitive. Callers that
/// also admit admins compose it with `is_system_admin` themselves (see `can_administer_grant`,
/// `cogmap_service::can_bind`).
pub(crate) async fn profile_can_grant(
    pool: &PgPool,
    caller: ProfileId,
    subject_table: &str,
    subject_id: Uuid,
) -> ApiResult<bool> {
    profile_can(pool, caller, AccessAction::Grant, subject_table, subject_id).await
}

/// Whether a grant subject is someone else's personal space: a personal context that is not
/// `caller`'s, a resource homed in one, or a cognitive map that is someone else's (task
/// `01a1933d`). The SQL `context_personal_owner`, `resource_personal_owner` and
/// `cogmap_personal_owner` are the one definition; `authz::personal_space::others_personal_space`
/// asks them.
pub(crate) async fn subject_is_others_personal(
    pool: &PgPool,
    subject: RefTarget,
    caller: ProfileId,
) -> ApiResult<bool> {
    Ok(
        crate::authz::personal_space::others_personal_space(pool, subject, caller)
            .await?
            .is_some(),
    )
}

/// Is `team_id` the root, `temper-system`? Every personal team descends from it, so whatever is
/// attached to it reaches every profile. Most gates want [`is_root_or_gating_team`]; this narrower
/// question is for machine reach (`machine_authz::contain_target_team`), which excludes the root but
/// deliberately not the gating team (scoped-authority spec §6.1).
pub(crate) async fn is_root_team(pool: &PgPool, team_id: Uuid) -> ApiResult<bool> {
    let ok = sqlx::query_scalar!(
        r#"SELECT EXISTS(SELECT 1 FROM kb_teams WHERE id = $1 AND slug = $2) AS "e!: bool""#,
        team_id,
        ROOT_TEAM_SLUG,
    )
    .fetch_one(pool)
    .await?;
    Ok(ok)
}

/// Is `team_id` an **instance team**: the root (`temper-system`) or the configured gating team? An
/// unconfigured system (`gating_team_slug` NULL) has no gating team, and only the root answers.
///
/// Both reach every profile on the instance — the root because every personal team descends from
/// it, the gating team because it is the instance's access pool — so attaching anything to either,
/// or governing either's roster, is an instance-level act and a system admin's alone. They are
/// asked separately because they are not the same team by construction: `gating_team_slug` is NULL
/// by default, and an admin may point it at any shared team (team DAG review G14).
///
/// Gates that answer this: the two-sided share/bind/reassign gate (`TwoSidedAuthority`, and its
/// plpgsql twin in `context_reassign`), the membership authority (`MembershipAuthority`), the grant
/// door's recipient bar, and the team lifecycle gates (`team_service::is_root_or_gating`).
pub(crate) async fn is_root_or_gating_team(pool: &PgPool, team_id: Uuid) -> ApiResult<bool> {
    let mut conn = pool.acquire().await?;
    is_root_or_gating_team_on(&mut conn, team_id).await
}

/// [`is_root_or_gating_team`] on a connection, for a decision made under a write transaction's
/// locks. The one predicate both spellings run.
pub(crate) async fn is_root_or_gating_team_on(
    conn: &mut sqlx::PgConnection,
    team_id: Uuid,
) -> ApiResult<bool> {
    let ok = sqlx::query_scalar!(
        r#"SELECT EXISTS(
             SELECT 1 FROM kb_teams t
              WHERE t.id = $1
                AND (t.slug = $2
                     OR t.slug = (SELECT s.gating_team_slug FROM kb_system_settings s WHERE s.id = 1)))
           AS "e!: bool""#,
        team_id,
        ROOT_TEAM_SLUG,
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(ok)
}

/// The columns of one `kb_access_grants` upsert **other than its subject**.
///
/// The subject is deliberately absent: it comes from the `GrantWarrant`, which is the only thing
/// that can authorize the row in the first place. Carrying it here too would be a second spelling,
/// and a second spelling is a transposition waiting to happen.
///
/// The `principal` fields stay — a principal is *who receives* the capability, not the scope the
/// caller had to be authorized over, so it is genuinely caller-supplied data rather than something
/// the proof knows.
#[derive(Debug, Clone)]
pub struct InsertGrantParams {
    pub principal_table: String,
    pub principal_id: Uuid,
    pub can_read: bool,
    pub can_write: bool,
    pub can_delete: bool,
    pub can_grant: bool,
    pub granted_by_profile_id: Uuid,
}

/// Upsert of one access grant, on a connection so it can join a transaction. Returns whether the row
/// was freshly inserted (`xmax = 0`) rather than updated.
///
/// **This no longer performs no authorization — it requires the proof of it.** The `warrant` is
/// constructible only by a gate that has already decided (`authz::GrantWarrant`), and the subject is
/// read from it, so there is no way to reach this function with an unauthorized subject and no
/// subject argument to get wrong. The doc comment that used to say *"every caller must gate first"*
/// was the enforcement; now the type is.
pub(crate) async fn insert_grant(
    conn: &mut sqlx::PgConnection,
    warrant: &crate::authz::GrantWarrant<'_>,
    p: &InsertGrantParams,
    emitter: EntityId,
) -> ApiResult<bool> {
    let subject = warrant.subject();
    // The upsert + `grant_created` event, one txn, via the SQL chokepoint `_admin_grant_created`
    // (migrations/20260718000010). `emitter` is the acting entity, resolved from the gated caller.
    // Correlation self-roots — there is no sibling event to fuse with in any grant path, and the
    // SQL fn's `p_correlation` defaults NULL. Returns whether the row was freshly inserted (`xmax = 0`
    // inside the fn); an upsert that only CHANGED capabilities returns false yet still fires the
    // event, carrying `previous`, so a real authority change is never silently dropped.
    Ok(sqlx::query_scalar!(
        r#"SELECT _admin_grant_created($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) AS "inserted!""#,
        emitter.uuid(),
        subject.kind.as_str(),
        subject.id,
        p.principal_table,
        p.principal_id,
        p.can_read,
        p.can_write,
        p.can_delete,
        p.can_grant,
        p.granted_by_profile_id,
    )
    .fetch_one(&mut *conn)
    .await?)
}

/// Delete one access grant by its `(subject, principal)` 4-tuple, on a connection so it can join a
/// transaction. Returns whether a row was removed (absent ⇒ `false`, idempotent no-op).
///
/// Takes a `RevokeWarrant` and reads the subject from it, for the same reason `insert_grant` takes a
/// `GrantWarrant` — but a **different** warrant type, and that difference is the point. Revocation
/// is deliberately weaker-gated than granting on both of its paths (spec §2.5); one warrant spanning
/// both axes would let an insertion proof authorize a deletion and, worse, invite a later
/// "consistency" pass to tighten revocation into unwithdrawability.
pub(crate) async fn delete_grant(
    conn: &mut sqlx::PgConnection,
    warrant: &crate::authz::RevokeWarrant<'_>,
    principal_table: &str,
    principal_id: Uuid,
    revoker: ProfileId,
    emitter: EntityId,
) -> ApiResult<bool> {
    let subject = warrant.subject();
    // The DELETE + `grant_revoked` event, one txn, via the SQL chokepoint `_admin_grant_revoked`.
    // Emits ONLY when a row was actually removed — a no-op revoke is not an admin act, and the ledger
    // is append-only so a spurious event is immortal. `revoker` is the acting profile; `emitter` its
    // entity. Correlation self-roots (SQL `p_correlation` defaults NULL). Returns whether a row was
    // removed (absent ⇒ false, idempotent no-op).
    Ok(sqlx::query_scalar!(
        r#"SELECT _admin_grant_revoked($1,$2,$3,$4,$5,$6) AS "deleted!""#,
        emitter.uuid(),
        subject.kind.as_str(),
        subject.id,
        principal_table,
        principal_id,
        revoker.uuid(),
    )
    .fetch_one(&mut *conn)
    .await?)
}

/// The grant doors' refusal on a `kb_resources` subject, classified as every resource write door's
/// is (resource erasure plan 2c, ruling 1): [`ApiError::ResourceErased`] (`410 RESOURCE_ERASED`)
/// when the subject is an erased husk `caller` holds standing on (`resource_husk_held_by`,
/// migration `20260930000060`, through the one probe `substrate_read::husk_held_by`), else the
/// refusal unchanged. Only the uniform `Forbidden` is classified — a husk is refused on every
/// authority arm (the delegated arm by `can()`: its explicit branch's subject-liveness floor,
/// migration `20260902000010`, and the owner's derived `grant` arm's, migration
/// `20261002000010`; the admin arm by `GrantAuthority::resolve`'s), so that is the answer a husk
/// arrives as. Any other subject kind, and any other refusal, passes through. Runs on the deny path
/// only, so an admitted grant pays nothing.
async fn erased_or_refused(
    pool: &PgPool,
    caller: ProfileId,
    subject: RefTarget,
    refusal: ApiError,
) -> ApiError {
    if subject.kind != AnchorTable::Resources || !matches!(refusal, ApiError::Forbidden) {
        return refusal;
    }
    let id = ResourceId::from(subject.id);
    match husk_held_by(pool, caller, id).await {
        Ok(true) => ApiError::ResourceErased(id),
        Ok(false) => refusal,
        Err(e) => ApiError::from(e),
    }
}

/// The grant doors' subject floor, inside the grant write's own transaction (resource erasure
/// spec D13: a write that races the erasure act lands before it or refuses after it). A
/// `kb_resources` subject is locked `FOR KEY SHARE` and must be live, through the write floor's
/// liveness check ([`write_floor::liveness_floor_in_tx`]), which classifies a refusal exactly as
/// [`erased_or_refused`] does: `410 RESOURCE_ERASED` to a holder of an erased husk, else `403`.
/// The authority gate ran before this on the pool and refuses a dead subject on every arm; this
/// floor is what holds the subject live until the grant row commits, so an act that commits
/// while the door waits on the lock refuses the grant rather than leaving it on the husk. Every
/// other subject kind passes unlocked.
async fn grant_subject_floor_in_tx(
    conn: &mut sqlx::PgConnection,
    caller: ProfileId,
    subject: RefTarget,
) -> ApiResult<()> {
    if subject.kind != AnchorTable::Resources {
        return Ok(());
    }
    write_floor::liveness_floor_in_tx(conn, caller, ResourceId::from(subject.id))
        .await
        .map_err(ApiError::from)
}

/// The grant door's admin re-check, first on the grant or revoke transaction. A proof resolved on
/// [`GrantAuthority::SystemAdmin`] was decided by a pool read of governance; a grant outlives the
/// demotion of the admin who made it, so the arm is asked again under the governance lock
/// (`auth::admin_arm_holds`) before the subject floor and any write. A demotion committed since
/// refuses with `Forbidden`, the denial a caller with no authority gets (and, like it, `410` to a
/// husk holder); one in flight makes this wait, then refuses. A demoted admin who also holds a
/// delegated grant right is admitted by a retry on that arm.
///
/// Lock order: governance `KEY SHARE`, then the subject floor's `kb_resources` row, then the grant
/// row a delegate may change. A demotion locks none of those.
async fn admin_arm_still_grants(
    tx: &mut sqlx::PgConnection,
    proof: &crate::authz::Authorized<GrantAuthority>,
    caller: ProfileId,
) -> ApiResult<()> {
    let on_admin_arm = proof.authority() == GrantAuthority::SystemAdmin;
    if crate::auth::admin_arm_holds(tx, caller, on_admin_arm).await? {
        Ok(())
    } else {
        Err(ApiError::Forbidden)
    }
}

/// The first half of the grant door's delegated re-check: lock the teams the caller's grant right
/// on the subject is held through, and keep the ones they still manage. `None` off the delegated
/// arm, where there is nothing to ask again here.
///
/// A team-held grant right is a `can_grant` row anchored on a team where the caller holds a direct,
/// active owner or maintainer row (`profile_authoring_teams`' grant arm, which never inherits). The
/// pool decided it, and the grant it admits outlives the caller's removal from that team, so each
/// such team is locked here with [`team_membership::role_under_lock`], one at a time in ascending
/// id order, before any other row the door takes. Every membership writer takes its team's row
/// lock first, so a removal or demotion in flight makes this wait, and the role read afterwards is
/// the one it committed. A team the caller no longer manages, or one soft-deleted, is dropped.
///
/// The candidate teams are read plainly first. A removal committed before that read leaves the
/// team out, which is the answer the lock would give; one still in flight is not yet visible as a
/// removal, so its team is a candidate and is locked.
///
/// `recipient_team` is the team the grant is TO, when it is one. It is locked in the same
/// ascending pass, and [`recipient_bar`]'s manage bar on it (a direct owner or maintainer row,
/// `team_service::require_manage_on_team`) is asked again under that lock: a caller removed or
/// demoted on it since the pool check is refused with `Forbidden`, the bar's own refusal. Locking
/// it is also what keeps the door free of a wait cycle. A delegate who share-locks a grant row
/// anchored on a team holds that team's lock first, so a writer of that row must hold the same
/// lock. Without it, a delegate whose recipient bar went stale could take the row `FOR UPDATE`
/// while holding a team another delegate waits on, and the two would deadlock.
async fn lock_delegated_grant_teams(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    proof: &crate::authz::Authorized<GrantAuthority>,
    caller: ProfileId,
    recipient_team: Option<Uuid>,
) -> ApiResult<Option<Vec<Uuid>>> {
    if proof.authority() != GrantAuthority::Delegated {
        return Ok(None);
    }
    let subject = proof.subject();
    let candidates = sqlx::query_scalar!(
        r#"SELECT DISTINCT g.principal_id FROM kb_access_grants g
            WHERE g.subject_table = $2 AND g.subject_id = $3
              AND g.principal_table = 'kb_teams' AND g.can_grant
              AND EXISTS (SELECT 1 FROM kb_team_members tm
                           WHERE tm.team_id = g.principal_id AND tm.profile_id = $1
                             AND tm.role IN ('owner', 'maintainer'))
            ORDER BY g.principal_id"#,
        *caller,
        subject.kind.as_str(),
        subject.id,
    )
    .fetch_all(&mut **tx)
    .await?;
    let mut teams = candidates.clone();
    teams.extend(recipient_team);
    teams.sort();
    teams.dedup();
    let mut managed = Vec::with_capacity(candidates.len());
    for team in teams {
        let role = team_membership::role_under_lock(tx, team, caller, &[]).await?;
        let manages = matches!(role, Some(role) if crate::services::team_service::can_manage(role));
        if Some(team) == recipient_team && !manages {
            return Err(ApiError::Forbidden);
        }
        if manages && candidates.contains(&team) {
            managed.push(team);
        }
    }
    Ok(Some(managed))
}

/// The second half of the grant door's delegated re-check, after the subject floor: the grant
/// right and the attenuation [`authorize_capability_grant`] decided on the pool, asked again on
/// the grant's transaction. A right withdrawn since refuses with `Forbidden`, what a caller who
/// never held one is told.
///
/// The grant rows that carry the right (anchored on the caller's profile, or on a team
/// [`lock_delegated_grant_teams`] kept) are taken `FOR SHARE` in ascending id order, as
/// [`callers_machine_grant_holds_on`] takes them. A withdrawal in flight (`grant_capability`
/// setting `can_grant = false`, `revoke_capability`) holds its row and makes this wait; the row is
/// re-read once it commits, and a row that no longer carries `can_grant` does not count.
///
/// [`delegated_may_change_row`] then takes the written row `FOR UPDATE`. When that row is also one
/// taken here, it is anchored on a team this transaction already holds locked (a row on the
/// caller's own profile is refused earlier, by [`recipient_bar`]), so every other delegate who
/// could share-lock it waits on that team row first, and the upgrade cannot deadlock.
///
/// Where the recipient is a machine the caller controls, [`callers_machine_grant_bar`] is asked
/// again over the same locked rows: only a right held in the caller's own name (their profile,
/// their live personal team) or the structural floor admits it.
///
/// Asked plainly on the transaction, as `callers_machine_grant_holds_on` asks them: the structural
/// floor (`derived_access_profile`, a resource home's owner, which no team confers) and the
/// attenuation reads (`can_read_by_membership`, `can(write)`, `can(delete)`). Those read committed
/// state and take no lock: a read or write right that reaches the caller only through a team whose
/// membership change is still in flight is decided as it stood before that change. Only the grant
/// right is serialized here.
async fn delegated_arm_still_grants(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    teams: &[Uuid],
    caller: ProfileId,
    subject: RefTarget,
    caps: RequestedCapabilities,
    req: &GrantCapabilityRequest,
) -> ApiResult<()> {
    // The rows that still carry the right once locked, as (principal_table, principal_id). A row
    // whose `can_grant` was withdrawn while this waited is re-read and filtered out.
    let held: Vec<(String, Uuid)> = sqlx::query!(
        r#"SELECT g.principal_table, g.principal_id FROM kb_access_grants g
            WHERE g.subject_table = $2 AND g.subject_id = $3 AND g.can_grant
              AND ( (g.principal_table = 'kb_profiles' AND g.principal_id = $1)
                 OR (g.principal_table = 'kb_teams' AND g.principal_id = ANY($4)) )
            ORDER BY g.id
              FOR SHARE OF g"#,
        *caller,
        subject.kind.as_str(),
        subject.id,
        teams,
    )
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|r| (r.principal_table, r.principal_id))
    .collect();

    let floor = sqlx::query!(
        r#"SELECT COALESCE(derived_access_profile($1, 'grant', $2, $3), false) AS "derived!: bool",
                  (NOT $4 OR COALESCE(can_read_by_membership($1, $2, $3), false))
                  AND (NOT $5 OR COALESCE(can('kb_profiles', $1, 'write', $2, $3), false))
                  AND (NOT $6 OR COALESCE(can('kb_profiles', $1, 'delete', $2, $3), false))
                      AS "attenuated!: bool",
                  (SELECT t.id FROM kb_teams t WHERE t.personal_of = $1 AND t.is_active)
                      AS personal_team"#,
        *caller,
        subject.kind.as_str(),
        subject.id,
        caps.read,
        caps.write,
        caps.delete,
    )
    .fetch_one(&mut **tx)
    .await?;
    if !(floor.derived || !held.is_empty()) || !floor.attenuated {
        return Err(ApiError::Forbidden);
    }
    if req.principal_table == "kb_profiles"
        && is_machine_controlled_by(&mut **tx, req.principal_id, caller).await?
    {
        let in_person = floor.derived
            || held.iter().any(|(table, id)| {
                (table == "kb_profiles" && *id == *caller)
                    || (table == "kb_teams" && Some(*id) == floor.personal_team)
            });
        if !in_person {
            return Err(ApiError::Forbidden);
        }
    }
    Ok(())
}

/// Mint/update one access grant. Auth before write: `can_administer_grant`. The DB coherence CHECK
/// (`write|delete|grant ⇒ read`) is the integrity backstop. Idempotent upsert — `granted=false` when
/// the row already existed and was updated in place.
///
/// Both authority arms are asked again on the write's transaction before the write: the admin arm
/// under the governance lock (`admin_arm_still_grants`), the delegated arm under the locks of
/// the teams and grant rows its right is held through (`lock_delegated_grant_teams`,
/// `delegated_arm_still_grants`). A grant outlives the right that made it, so a grant right
/// withdrawn while the door is in flight refuses the grant. The delegated arm's attenuation is
/// re-read on the transaction but not under a lock.
///
/// Lock order: team rows ascending (delegated arm: the teams the right is held through and the
/// recipient team, in one pass) or the governance row (admin arm), then the
/// subject floor's `kb_resources` row, then grant rows ascending. A membership writer takes its
/// team row first and no grant or resource row; a demotion takes standing and governance rows and
/// none of these; the gating advisory lock is not taken here.
pub async fn grant_capability(
    pool: &PgPool,
    authed: &HumanPrincipal,
    req: &GrantCapabilityRequest,
) -> ApiResult<GrantOutcome> {
    let caller = ProfileId::from(authed.profile().id);
    // Auth before writes. The one shared decision — authority arm + attenuation — also called by
    // the machine path (`machine_authz::contain_reach`), so the two sinks cannot drift. Revocation
    // is deliberately NOT attenuated: de-escalation must never be harder than escalation, or a
    // grant becomes unwithdrawable.
    let subject = crate::authz::wire_subject(&req.subject_table, req.subject_id)
        .ok_or(ApiError::Forbidden)?;
    let proof =
        match authorize_capability_grant(pool, Principal::Human(authed), subject, req.into()).await
        {
            Ok(proof) => proof,
            Err(refusal) => return Err(erased_or_refused(pool, caller, subject, refusal).await),
        };
    // Who the grant is TO (team-authority fixes D2). Authority over the subject says nothing about
    // the recipient; without this bar the grant door was a way around the two-sided share gate.
    recipient_bar(pool, &proof, caller, &req.principal_table, req.principal_id).await?;
    // The subject floor at the head of the grant write's own transaction; its lock holds until
    // the grant row commits, and a refusal rolls the transaction back before it is answered. The
    // emitter is resolved only after it admits, on the same transaction — never the pool, which a
    // transaction already holding a connection would wait on for a second.
    let mut tx = pool.begin().await?;
    if let Err(refusal) = admin_arm_still_grants(&mut tx, &proof, caller).await {
        drop(tx);
        return Err(erased_or_refused(pool, caller, subject, refusal).await);
    }
    // The delegated arm's re-check, in two halves around the subject floor so the door keeps one
    // lock order: the teams the grant right is held through and the recipient team first, then the
    // floor's resource row, then the grant rows.
    let recipient_team = (req.principal_table == "kb_teams").then_some(req.principal_id);
    let delegated_teams =
        match lock_delegated_grant_teams(&mut tx, &proof, caller, recipient_team).await {
            Ok(teams) => teams,
            Err(refusal) => return Err(write_floor::rollback_with(tx, refusal).await),
        };
    if let Err(refusal) = grant_subject_floor_in_tx(&mut tx, caller, subject).await {
        return Err(write_floor::rollback_with(tx, refusal).await);
    }
    if let Some(teams) = &delegated_teams {
        if let Err(refusal) =
            delegated_arm_still_grants(&mut tx, teams, caller, subject, req.into(), req).await
        {
            return Err(write_floor::rollback_with(tx, refusal).await);
        }
    }
    // An upsert over an existing row is an overwrite of someone's grant: a delegate may do that
    // only to a row that is theirs to change.
    if let Err(refusal) = delegated_may_change_row(
        &mut tx,
        &proof,
        caller,
        subject,
        &req.principal_table,
        req.principal_id,
    )
    .await
    {
        return Err(write_floor::rollback_with(tx, refusal).await);
    }
    let emitter = temper_substrate::writes::resolve_emitter(&mut *tx, caller, "web")
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let granted = insert_grant(
        &mut tx,
        // The subject travels in the warrant. `req.subject_table`/`req.subject_id` are NOT passed
        // alongside it — they are what `wire_subject` typed into `subject` above, which is what the
        // proof was minted over.
        &crate::authz::GrantWarrant::Administered(&proof),
        &InsertGrantParams {
            principal_table: req.principal_table.clone(),
            principal_id: req.principal_id,
            can_read: req.can_read,
            can_write: req.can_write,
            can_delete: req.can_delete,
            can_grant: req.can_grant,
            granted_by_profile_id: *caller,
        },
        emitter,
    )
    .await?;
    tx.commit().await?;
    Ok(GrantOutcome { granted })
}

/// The grant door's bar on the RECIPIENT of a grant (team-authority fixes D2).
///
/// Decided on the pool. A delegated grant's manage bar on a recipient team is asked again under that
/// team's lock on the write transaction (`lock_delegated_grant_teams`); the rest of this bar is not.
///
/// Authority over the subject (`GrantAuthority`) decides what may be conferred; it does not look at
/// who receives it. This bar does, so the grant door holds the same line as the two-sided share
/// gate: a delegate names only a recipient team that gate would admit, never an arbitrary team id —
/// `temper-system`, which every profile reaches, the gating team, a team they have nothing to do
/// with, or a soft-deleted or nonexistent one (`principal_id` has no foreign key). It applies that
/// gate's bar to the recipient:
///
/// - **team, delegated:** the caller manages it directly (`require_manage_on_team`, which also
///   refuses a team that does not exist, without saying so); it is active; it is not `temper-system`
///   or the gating team; it is no personal team, the caller's own included (a grant to it is a grant
///   to the caller). `Forbidden` throughout, so the refusal discloses nothing about the team.
///   **A shared team the delegate created and manages is admitted, by design** (S3 residual route 1,
///   ruled by Pete 2026-11-01, decision `01a19843-b86b-766f-b06e-65560b0f6f6f`). Sharing with a team
///   you manage is what delegation is for. The row is listed on the subject, and the subject's owner
///   can revoke it (`delegated_may_change_row`). Whether the team has anyone but the delegate on it
///   is not asked. A one-member shared team is an accepted residual (ruled 2026-11-01, task
///   `01a198dc-5c1d-709c-94b5-b9e60e7457fc`): with the delegate's own machine on it, the grant
///   reaches the machine without this door's machine bar. Its members keep the grant after the delegate leaves the team the right came from. That
///   is delegation's ordinary residue, accepted. Refusing it would end delegated sharing between
///   teams. A personal team and the caller's own machine stay refused: each is the caller under
///   another name.
/// - **team, admin:** exists and is active (`NotFound` otherwise) — an admin may grant to any team,
///   but never mint a dangling row.
/// - **profile:** exists (`NotFound` to an admin, `Forbidden` to a delegate, who learns nothing about
///   which ids exist); a delegate may not grant to themselves, so an inherited `can_grant` never
///   becomes a personal row that outlives the team. A machine the delegate controls
///   (registered it, rotated its secret, or owns a team that owns it and so could rotate it) is held to
///   [`callers_machine_grant_bar`]: admitted only on a grant right held in their own name.
async fn recipient_bar(
    pool: &PgPool,
    proof: &crate::authz::Authorized<GrantAuthority>,
    caller: ProfileId,
    principal_table: &str,
    principal_id: Uuid,
) -> ApiResult<()> {
    let delegated = matches!(proof.authority(), GrantAuthority::Delegated);
    match principal_table {
        "kb_teams" => {
            if delegated {
                crate::services::team_service::require_manage_on_team(pool, principal_id, caller)
                    .await?;
            }
            let team = sqlx::query!(
                r#"SELECT is_active, personal_of FROM kb_teams WHERE id = $1"#,
                principal_id,
            )
            .fetch_optional(pool)
            .await?;
            let Some(team) = team.filter(|t| t.is_active) else {
                return Err(if delegated {
                    ApiError::Forbidden
                } else {
                    ApiError::NotFound("team not found or not readable".to_string())
                });
            };
            if !delegated {
                return Ok(());
            }
            let root_or_gating = is_root_or_gating_team(pool, principal_id).await?;
            // Any personal team, the caller's own included: a delegate's personal team is a second
            // spelling of a grant to themselves, which outlives their removal from the source team.
            let personal = team.personal_of.is_some();
            if root_or_gating || personal {
                return Err(ApiError::Forbidden);
            }
            Ok(())
        }
        "kb_profiles" => {
            let exists = sqlx::query_scalar!(
                r#"SELECT EXISTS(SELECT 1 FROM kb_profiles WHERE id = $1) AS "e!: bool""#,
                principal_id,
            )
            .fetch_one(pool)
            .await?;
            // A delegate learns nothing about which profile ids exist: absent is the same refusal.
            if !exists {
                return Err(if delegated {
                    ApiError::Forbidden
                } else {
                    ApiError::NotFound("profile not found".to_string())
                });
            }
            if delegated && principal_id == *caller {
                return Err(ApiError::Forbidden);
            }
            // A machine the caller controls (registered, or could rotate as an owner of its owning
            // team) is the caller's own proxy: the grant is held to `callers_machine_grant_bar`, the
            // rule the registration door applies too (S3 route 3, decision
            // `01a19843-b86b-766f-b06e-65560b0f6f6f`).
            if delegated && is_machine_controlled_by(pool, principal_id, caller).await? {
                callers_machine_grant_bar(pool, caller, proof.subject()).await?;
            }
            Ok(())
        }
        _ => Err(ApiError::BadRequest(format!(
            "unknown principal_table `{principal_table}`"
        ))),
    }
}

/// Is `profile_id` a machine `caller` controls? `caller` registered one of its clients
/// (`kb_machine_clients.registered_by_profile_id`), or minted its current secret by rotation
/// (`secret_rotated_by_profile_id`), or is an owner of a team that owns one of its clients, which is
/// who may rotate or reissue its credential (`authz::MachineClientControlAuthority`). The rotator
/// counts after they step down from the owning team, because they still hold the key. Any client row counts, revoked or not: a revoked
/// credential can be reissued to the same profile, and the profile is still the caller's.
///
/// This is the grant door's half of "a machine you control is you". The registration half is
/// structural: the machine being registered is the caller's by construction. Rotation counts as
/// control because a rotator holds the credential: anyone who has rotated the secret, and any
/// owner of the owning team (who can rotate it), is held to the same bar as the registrant, so a
/// right they hold only through a team does not pass to the machine (S3 route 3, ruled 2026-11-01, decision
/// `01a19843-b86b-766f-b06e-65560b0f6f6f`). The owning team's liveness is deliberately not asked:
/// a soft-deleted team's owner holding the bar is the stricter answer, never a looser one.
async fn is_machine_controlled_by<'e, E>(
    executor: E,
    profile_id: Uuid,
    caller: ProfileId,
) -> ApiResult<bool>
where
    E: sqlx::PgExecutor<'e>,
{
    Ok(sqlx::query_scalar!(
        r#"SELECT EXISTS (
             SELECT 1 FROM kb_machine_clients mc
              WHERE mc.profile_id = $1
                AND ( mc.registered_by_profile_id = $2
                   OR mc.secret_rotated_by_profile_id = $2
                   OR EXISTS (SELECT 1 FROM kb_team_members tm
                               WHERE tm.team_id = mc.team_id AND tm.profile_id = $2
                                 AND tm.role = 'owner'::team_role))) AS "e!: bool""#,
        profile_id,
        *caller,
    )
    .fetch_one(executor)
    .await?)
}

/// The one rule for a DELEGATED caller's grant on `subject` to a machine they control (v0.6.3
/// review S3; ruled 2026-10-31, task `01a19370-dc05-76c1-bdf3-ea2280a4be6c`). Both grant-writing doors
/// call it: the grant door when the recipient is the caller's machine (`recipient_bar`), and machine
/// registration for each cogmap grant in the reach (`machine_authz::contain_reach`), where the new
/// machine is the caller's by construction. A system admin acting as one is never asked.
///
/// The grant is admitted only when the caller holds the grant right on the subject **in their own
/// name**. That means a `kb_access_grants` row carrying `can_grant` anchored on the caller's own
/// profile or on their own live personal team, or the structural grant floor (`derived_access_profile`: the owner of a resource's
/// home). A map's creator holds the first, minted at genesis, so a person can still give their own
/// machine reach onto a map they made. A grant right that reaches the caller only through a team
/// grant is refused with the self-grant's `Forbidden`. Removing the caller from that team would end
/// their right, and the machine's row would outlive it. The machine is a second spelling of the
/// caller, as a personal team is in `recipient_bar`'s team arm.
///
/// A row on the caller's own personal team counts as in person (route 5, relaxed by Pete's ruling of
/// 2026-11-01, decision `01a19843-b86b-766f-b06e-65560b0f6f6f`). A person can never be removed from
/// their own personal team, so the row cannot outlive their right. A soft-deleted personal team
/// confers nothing (#1274), so it is not counted.
///
/// Only the grant right is asked. Attenuation (`authorize_capability_grant`) already bounds what
/// may be conferred.
pub(crate) async fn callers_machine_grant_bar(
    pool: &PgPool,
    caller: ProfileId,
    subject: RefTarget,
) -> ApiResult<()> {
    let in_person = sqlx::query_scalar!(
        r#"SELECT (EXISTS (SELECT 1 FROM kb_access_grants g
                            WHERE g.subject_table = $2 AND g.subject_id = $3
                              AND g.principal_table = 'kb_profiles' AND g.principal_id = $1
                              AND g.can_grant)
                   OR EXISTS (SELECT 1 FROM kb_access_grants g
                                JOIN kb_teams t ON t.id = g.principal_id
                                               AND t.personal_of = $1 AND t.is_active
                               WHERE g.subject_table = $2 AND g.subject_id = $3
                                 AND g.principal_table = 'kb_teams'
                                 AND g.can_grant)
                   OR derived_access_profile($1, 'grant', $2, $3)) AS "e!: bool""#,
        *caller,
        subject.kind.as_str(),
        subject.id,
    )
    .fetch_one(pool)
    .await?;
    if in_person {
        Ok(())
    } else {
        Err(ApiError::Forbidden)
    }
}

/// [`callers_machine_grant_bar`] and the attenuation of [`authorize_capability_grant`]'s delegated
/// arm, asked again on a registration's transaction for one cogmap grant of an owner-arm reach
/// (`machine_authz::AuthorizedReach::recheck_owner_arm`). The pool check decided both; the grant
/// lands on a machine whose secret the registrar holds, so a right withdrawn since must refuse it.
///
/// The registrar's own grant-right rows on the map (profile-anchored, or on their live personal
/// team) are taken `FOR SHARE`. A revocation or a downgrade of one in flight
/// (`revoke_capability`, `grant_capability`) holds that row and makes this wait; once it commits,
/// the row is re-read and no longer counts. The registration takes these rows after its team
/// locks, in ascending id order. `revoke_capability` takes no team row; `grant_capability`'s
/// delegated arm takes its team rows ascending first and its grant rows ascending after them
/// (`delegated_arm_still_grants`), the same order as here, so the share lock adds no cycle. A
/// [`sqlx::Transaction`] rather than a bare connection, so the share lock cannot be taken in
/// autocommit and released before the registration writes. The
/// structural floor (`derived_access_profile`) and the attenuation reads (`can_read_by_membership`,
/// `can(write)`) are asked plainly on the transaction: they read committed state, and nothing in
/// them is a right a single revocation withdraws.
pub(crate) async fn callers_machine_grant_holds_on(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    caller: ProfileId,
    cogmap: Uuid,
    write: bool,
) -> ApiResult<bool> {
    // Fetched for the share lock and the count only: any row left after a withdrawal commits is a
    // right still held in person.
    let rows = sqlx::query_scalar!(
        r#"SELECT g.id FROM kb_access_grants g
            WHERE g.subject_table = 'kb_cogmaps' AND g.subject_id = $2 AND g.can_grant
              AND ( (g.principal_table = 'kb_profiles' AND g.principal_id = $1)
                 OR (g.principal_table = 'kb_teams'
                     AND EXISTS (SELECT 1 FROM kb_teams t
                                  WHERE t.id = g.principal_id
                                    AND t.personal_of = $1 AND t.is_active)) )
            ORDER BY g.id
              FOR SHARE OF g"#,
        *caller,
        cogmap,
    )
    .fetch_all(&mut **tx)
    .await?;
    let held = sqlx::query_scalar!(
        r#"SELECT ($3 OR COALESCE(derived_access_profile($1, 'grant', 'kb_cogmaps', $2), false))
                  AND COALESCE(can_read_by_membership($1, 'kb_cogmaps', $2), false)
                  AND (NOT $4 OR COALESCE(can('kb_profiles', $1, 'write', 'kb_cogmaps', $2), false))
               AS "held!: bool""#,
        *caller,
        cogmap,
        !rows.is_empty(),
        write,
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(held)
}

/// May a DELEGATED caller overwrite or revoke the existing grant row for `(subject, principal)`?
/// (team-authority fixes D2.) Admitted when there is no row (an insert, or a no-op revoke), when
/// the caller granted it, when it is anchored on a live team the caller manages directly (never the
/// root or the gating team), or when the caller owns the subject (a resource's home owner; a
/// context's owner or a manager of its live owning team; for a cogmap, which has no owner, a holder
/// of a direct profile-anchored grant right on it). A system admin is not asked. Locks the row `FOR UPDATE`, so the answer
/// holds until the write commits.
///
/// Before this, the upsert and the delete took the principal from the request and touched any row:
/// a delegate could downgrade or evict the very team grant their own authority came from.
async fn delegated_may_change_row(
    conn: &mut sqlx::PgConnection,
    proof: &crate::authz::Authorized<GrantAuthority>,
    caller: ProfileId,
    subject: RefTarget,
    principal_table: &str,
    principal_id: Uuid,
) -> ApiResult<()> {
    if !matches!(proof.authority(), GrantAuthority::Delegated) {
        return Ok(());
    }
    let granted_by = sqlx::query_scalar!(
        r#"SELECT granted_by_profile_id FROM kb_access_grants
            WHERE subject_table = $1 AND subject_id = $2
              AND principal_table = $3 AND principal_id = $4
              FOR UPDATE"#,
        subject.kind.as_str(),
        subject.id,
        principal_table,
        principal_id,
    )
    .fetch_optional(&mut *conn)
    .await?;
    let Some(granted_by) = granted_by else {
        return Ok(());
    };
    if granted_by == *caller {
        return Ok(());
    }
    // A manager of the row's team, if that team is live and is neither the root nor the gating team
    // (a leftover managing row there — a demoted admin's — confers nothing).
    if principal_table == "kb_teams" {
        let governable = sqlx::query_scalar!(
            r#"SELECT EXISTS (
                 SELECT 1 FROM kb_teams t
                  WHERE t.id = $1 AND t.is_active AND t.slug <> 'temper-system'
                    AND t.slug IS DISTINCT FROM
                        (SELECT s.gating_team_slug FROM kb_system_settings s WHERE s.id = 1))
               AS "e!: bool""#,
            principal_id,
        )
        .fetch_one(&mut *conn)
        .await?;
        if governable
            && matches!(
                crate::services::team_service::role_on_team_on(conn, principal_id, caller).await?,
                Some(role) if crate::services::team_service::can_manage(role)
            )
        {
            return Ok(());
        }
    }
    let owns_subject = match subject.kind {
        AnchorTable::Resources => {
            sqlx::query_scalar!(
                r#"SELECT EXISTS(SELECT 1 FROM kb_resource_homes
                              WHERE resource_id = $1 AND owner_profile_id = $2) AS "e!: bool""#,
                subject.id,
                *caller,
            )
            .fetch_one(&mut *conn)
            .await?
        }
        AnchorTable::Contexts => {
            sqlx::query_scalar!(
                r#"SELECT EXISTS(
                 SELECT 1 FROM kb_contexts c
                  WHERE c.id = $1
                    AND ( (c.owner_table = 'kb_profiles' AND c.owner_id = $2)
                       OR (c.owner_table = 'kb_teams' AND EXISTS (
                             SELECT 1 FROM kb_team_members tm
                              WHERE tm.team_id = c.owner_id AND tm.profile_id = $2
                                AND tm.role IN ('owner', 'maintainer')
                                AND EXISTS (SELECT 1 FROM kb_teams t
                                             WHERE t.id = c.owner_id AND t.is_active))))) AS "e!: bool""#,
                subject.id,
                *caller,
            )
            .fetch_one(&mut *conn)
            .await?
        }
        // A cogmap has no owner column. The closest thing is a DIRECT, profile-anchored grant right
        // on the map — a person someone chose to administer it, not one who reached it through a team.
        AnchorTable::Cogmaps => sqlx::query_scalar!(
            r#"SELECT EXISTS(SELECT 1 FROM kb_access_grants
                              WHERE subject_table = 'kb_cogmaps' AND subject_id = $1
                                AND principal_table = 'kb_profiles' AND principal_id = $2
                                AND can_grant) AS "e!: bool""#,
            subject.id,
            *caller,
        )
        .fetch_one(&mut *conn)
        .await?,
        _ => false,
    };
    if owns_subject {
        Ok(())
    } else {
        Err(ApiError::Forbidden)
    }
}

/// The root team's slug: every personal team descends from it, so a grant to it reaches every
/// profile. Only a system admin grants to it.
pub(crate) const ROOT_TEAM_SLUG: &str = "temper-system";

/// Delete one access grant. Auth before write: `can_administer_grant`. Absent row ⇒ no-op success
/// (idempotent, mirrors `bind_team`/`unbind_team`).
pub async fn revoke_capability(
    pool: &PgPool,
    authed: &HumanPrincipal,
    req: &RevokeCapabilityRequest,
) -> ApiResult<RevokeOutcome> {
    let caller = ProfileId::from(authed.profile().id);
    let subject = crate::authz::wire_subject(&req.subject_table, req.subject_id)
        .ok_or(ApiError::Forbidden)?;
    // The proof, where this used to take the `can_administer_grant` bool. Same decision — that
    // function IS a bool projection of this resolve — but revocation needs the proof itself to mint
    // its warrant. Deliberately NOT `authorize_capability_grant`: that adds attenuation, and
    // attenuating a revocation is what would make a grant unwithdrawable.
    let proof =
        match crate::authz::authorize::<GrantAuthority>(pool, Principal::Human(authed), subject)
            .await
        {
            Ok(proof) => proof,
            Err(refusal) => return Err(erased_or_refused(pool, caller, subject, refusal).await),
        };
    // The subject floor at the head of the revoke's own transaction (see `grant_capability`), after
    // the admin arm's re-check. The delegated arm is NOT asked again here, by design: a revocation
    // only removes a grant, so a delegate whose right was withdrawn while it waited leaves nothing
    // behind that reaches them or a proxy of theirs. A locked re-check is worth its locks only where
    // a stale act leaves the actor with access, and this one cannot.
    let mut tx = pool.begin().await?;
    if let Err(refusal) = admin_arm_still_grants(&mut tx, &proof, caller).await {
        drop(tx);
        return Err(erased_or_refused(pool, caller, subject, refusal).await);
    }
    if let Err(refusal) = grant_subject_floor_in_tx(&mut tx, caller, subject).await {
        return Err(write_floor::rollback_with(tx, refusal).await);
    }
    // Not attenuated, but not free either: a delegate withdraws only a row that is theirs to
    // change (team-authority fixes D2) — never the grant their own authority came from.
    if let Err(refusal) = delegated_may_change_row(
        &mut tx,
        &proof,
        caller,
        subject,
        &req.principal_table,
        req.principal_id,
    )
    .await
    {
        return Err(write_floor::rollback_with(tx, refusal).await);
    }
    let emitter = temper_substrate::writes::resolve_emitter(&mut *tx, caller, "web")
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let revoked = delete_grant(
        &mut tx,
        &crate::authz::RevokeWarrant::Administered(&proof),
        &req.principal_table,
        req.principal_id,
        caller,
        emitter,
    )
    .await?;
    tx.commit().await?;
    Ok(RevokeOutcome { revoked })
}

/// Caller-independent: does this cogmap sit in the admin-only regime at all? It does when it is the
/// reserved L0 kernel (unconditionally, so the kernel is immutable until an operator configures
/// gating and promotes an admin), or when it is bound to an instance team: temper-system or the
/// gating team (see [`is_root_or_gating_team`]).
///
/// The SQL function of the same name (`20261113000010`) is the one definition, and this asks it
/// rather than restating it. `cogmap_authorable_by_profile` reads it too, so a regime map is
/// authored by a system admin only, on every path that authors into a map. Reconcile's authority
/// (`DbBackend::authorize_reconcile`) and the grant door (`GrantAuthority`) consult this spelling.
///
/// `Result`-returning on purpose: a genuine DB error must surface, never read as a denial.
pub(crate) async fn cogmap_write_requires_admin(
    pool: &PgPool,
    cogmap_id: CogmapId,
) -> ApiResult<bool> {
    let mut conn = pool.acquire().await?;
    cogmap_write_requires_admin_on(&mut conn, cogmap_id).await
}

/// [`cogmap_write_requires_admin`] on a caller-supplied connection, for a gate that decides inside
/// its own transaction. The one query both spellings run.
pub(crate) async fn cogmap_write_requires_admin_on(
    conn: &mut sqlx::PgConnection,
    cogmap_id: CogmapId,
) -> ApiResult<bool> {
    let requires: Option<bool> =
        sqlx::query_scalar!("SELECT cogmap_write_requires_admin($1)", *cogmap_id)
            .fetch_one(&mut *conn)
            .await?;
    Ok(requires.unwrap_or(true)) // a NULL is not an answer: fail-closed
}

// ---------------------------------------------------------------------------
// System settings
// ---------------------------------------------------------------------------

/// Read the singleton system settings row.
pub async fn get_system_settings(pool: &PgPool) -> ApiResult<SystemSettings> {
    let row = sqlx::query_as!(
        SettingsRow,
        "SELECT id, gating_team_slug, terms_version, terms_resource_uri, instance_name, updated FROM kb_system_settings LIMIT 1",
    )
    .fetch_one(pool)
    .await?;

    Ok(row.into())
}

/// The `kb_system_settings` columns. [`SystemSettings`] adds `gating_pool_ancestors`, which no
/// column holds: only a slug repoint answers it.
struct SettingsRow {
    id: i32,
    gating_team_slug: Option<String>,
    terms_version: Option<String>,
    terms_resource_uri: Option<String>,
    instance_name: Option<String>,
    updated: chrono::DateTime<chrono::Utc>,
}

impl From<SettingsRow> for SystemSettings {
    fn from(r: SettingsRow) -> Self {
        Self {
            id: r.id,
            gating_team_slug: r.gating_team_slug,
            terms_version: r.terms_version,
            terms_resource_uri: r.terms_resource_uri,
            instance_name: r.instance_name,
            updated: r.updated,
            gating_pool_ancestors: None,
            elevated_mappings: Vec::new(),
            clamped_mappings: Vec::new(),
            unclamped_mappings: Vec::new(),
        }
    }
}

/// Return the public-safe subset of system settings (no gating_team_slug).
pub async fn get_public_settings(pool: &PgPool) -> ApiResult<PublicSystemSettings> {
    get_system_settings(pool)
        .await
        .map(PublicSystemSettings::from)
}

/// Admin-authority read of the FULL settings (admin-authz enclosure, spec §3.4). The proof goes on
/// this admin *act*, never on the shared `get_system_settings` reader — that reader also backs the
/// public route and internal callers (`promote_admin`, `update_system_settings`), so gating it would
/// deny the public path. The `_admin` param is the capability; the body just delegates.
pub async fn admin_get_settings(pool: &PgPool, _admin: &SystemAdmin) -> ApiResult<SystemSettings> {
    get_system_settings(pool).await
}

/// Admin-only partial update of the singleton `kb_system_settings` row.
///
/// COALESCE semantics: each `Some` field overwrites its column; each `None`
/// leaves the column unchanged. `access_mode` is no longer writable — it was
/// retired as a control (spec §14 / D18); the column survives read-only until
/// Phase 2 drops it, so this function never touches it.
///
/// Three guards on a `gating_team_slug` being set: the team must exist, be live, and not be
/// someone's personal team. The gating team is the conventional
/// home for the side-effect `owner` row `promote_admin` writes, so pointing the
/// slug at a nonexistent team would orphan that row. This is *not* the old
/// lockout guard — under Task 7's repoint `has_system_access` reads standing, so
/// a null slug can no longer lock anyone out of the instance.
pub async fn update_system_settings(
    pool: &PgPool,
    admin: &SystemAdmin,
    req: &UpdateSettingsRequest,
) -> ApiResult<SystemSettings> {
    // If a gating team is being set, it must name a real team, and never a personal one: person
    // erasure erases everything in the subject's personal team, so a personal gating team would let
    // one erasure take the org's content with it. The database refuses it too
    // (20261025100000); this check is what renders the reason.
    if let Some(ref slug) = req.gating_team_slug {
        let team = sqlx::query!(
            r#"SELECT personal_of IS NOT NULL AS "personal!", is_active FROM kb_teams WHERE slug = $1"#,
            slug
        )
        .fetch_optional(pool)
        .await?;
        match team {
            None => return Err(gating_slug_names_no_team(slug)),
            Some(t) if t.personal => {
                return Err(ApiError::BadRequest(format!(
                    "gating_team_slug '{slug}' is a personal team — the gating team holds \
                     org-wide content, and erasing the person would erase it; choose a shared team"
                )));
            }
            Some(t) if !t.is_active => return Err(gating_slug_names_a_dead_team(slug)),
            Some(_) => {}
        }
    }

    // Repointing the gating team can change whether public_within rows confer (the gating team is
    // a pool under every anchor above it, and is never a row's team), so it is written with the
    // record of every row it flips (`_admin_gating_team_slug_write`); the other fields keep their
    // one-statement write. Both run in one transaction, which first asks the acting admin again
    // ([`still_admin`]), ahead of the exclusive gating lock: a demotion committed since the proof
    // was minted refuses the change, and one in flight makes it wait, then refuses.
    let mut tx = pool.begin().await?;
    still_admin(&mut tx, admin, None).await?;
    let mut repointed = None;
    let mut elevation = None;
    let mut old_gating: Option<Uuid> = None;
    if let Some(ref slug) = req.gating_team_slug {
        // The SAML mappings over a pool before the repoint, read under the exclusive gating lock
        // the writer takes next (re-entrant, and in the writer's own order: after the admin
        // re-check, before the settings row), so no slug change lands between the read and the
        // write. The new gating team is a pool beneath every team above it.
        sqlx::query_scalar!(r#"SELECT 1 AS "one!" FROM (SELECT _gating_team_lock(true)) g"#)
            .fetch_one(&mut *tx)
            .await?;
        let target: Vec<Uuid> =
            sqlx::query_scalar!("SELECT id FROM kb_teams WHERE slug = $1", slug)
                .fetch_all(&mut *tx)
                .await?;
        elevation = Some(super::saml_mapping_service::elevation_before(&mut tx, &target).await?);
        // The gating team before the repoint, under the same lock: if the slug moves, it is an
        // ordinary team again (unless it is the root, which stays an instance team).
        old_gating = sqlx::query_scalar!(
            r#"SELECT t.id AS "id!" FROM kb_teams t
                 JOIN kb_system_settings s ON s.id = 1 AND t.slug = s.gating_team_slug
                WHERE t.slug <> 'temper-system'"#,
        )
        .fetch_optional(&mut *tx)
        .await?;
        let written = sqlx::query_scalar!(
            r#"SELECT _admin_gating_team_slug_write($1, NULL) AS "w!""#,
            slug
        )
        .fetch_one(&mut *tx)
        .await?;
        // Re-checked under the exclusive gating lock, which a rename and a delete's gating check also
        // take: a rename committed since the check above may have taken the slug away, and a delete
        // the team's life. The instance is never without a live gating team (20261124000050).
        match written.get("outcome").and_then(|o| o.as_str()) {
            Some("no_team") => return Err(gating_slug_names_no_team(slug)),
            Some("dead_team") => return Err(gating_slug_names_a_dead_team(slug)),
            Some("changed") => {
                repointed = written
                    .get("correlation_id")
                    .and_then(|c| c.as_str())
                    .and_then(|c| Uuid::parse_str(c).ok());
                if repointed.is_none() {
                    return Err(ApiError::Internal(
                        "_admin_gating_team_slug_write changed without a correlation id"
                            .to_string(),
                    ));
                }
            }
            _ => {}
        }
    }
    let mut row = update_settings_fields(&mut tx, req).await?;
    // A repoint answers the reach it opened: the new gating team is a pool every approved profile
    // reads, so the whole instance now reads its live ancestor chain (team DAG R9: the act names
    // it to the admin the door admits). Read on this transaction, after the write. A write that
    // leaves the slug alone, or names the one it holds (`noop`), opened nothing and answers none.
    if let Some(correlation) = repointed {
        let emitter = temper_substrate::writes::resolve_emitter(&mut *tx, admin.actor(), "web")
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        // The old gating team's own mappings are recorded as unclamped below, not as elevated.
        let unclamping: Vec<Uuid> = old_gating.into_iter().collect();
        row.elevated_mappings = super::saml_mapping_service::record_elevations_excluding(
            &mut tx,
            elevation,
            emitter.uuid(),
            admin.actor(),
            Some(correlation),
            &unclamping,
        )
        .await?;
        let gating_id = sqlx::query_scalar!(
            "SELECT id FROM kb_teams WHERE slug = $1",
            req.gating_team_slug.as_deref(),
        )
        .fetch_one(&mut *tx)
        .await?;
        row.gating_pool_ancestors =
            Some(super::team_service::live_ancestors(&mut tx, gating_id).await?);
        // Mappings above watcher onto the new gating team now confer watcher (the reconcile's
        // clamp); each is recorded as clamped and answered.
        row.clamped_mappings = super::saml_mapping_service::record_clamps(
            &mut tx,
            &[gating_id],
            emitter.uuid(),
            admin.actor(),
            Some(correlation),
            super::saml_mapping_service::ClampAct::Clamped,
        )
        .await?;
        // Mappings above watcher onto the old gating team confer their own role again from each
        // member's next login; each is recorded as unclamped and answered.
        row.unclamped_mappings = super::saml_mapping_service::record_clamps(
            &mut tx,
            &unclamping,
            emitter.uuid(),
            admin.actor(),
            Some(correlation),
            super::saml_mapping_service::ClampAct::Unclamped,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(row)
}

/// The refusal of a gating slug that no team holds.
fn gating_slug_names_no_team(slug: &str) -> ApiError {
    ApiError::BadRequest(format!(
        "gating_team_slug '{slug}' does not exist — create the team first"
    ))
}

/// The refusal of a gating slug whose team is soft-deleted: the instance is never without a live
/// gating team.
fn gating_slug_names_a_dead_team(slug: &str) -> ApiError {
    ApiError::BadRequest(format!(
        "gating_team_slug '{slug}' is a deleted team — the gating team must be live; restore it \
         or choose another live team"
    ))
}

/// The settings row's one-statement write. `gating_team_slug` is coalesced like the rest; when it is
/// set, `update_system_settings` has already written it through `_admin_gating_team_slug_write` in
/// this transaction, so here it changes nothing.
async fn update_settings_fields(
    conn: &mut sqlx::PgConnection,
    req: &UpdateSettingsRequest,
) -> ApiResult<SystemSettings> {
    let row = sqlx::query_as!(
        SettingsRow,
        r#"
        UPDATE kb_system_settings
           SET gating_team_slug   = COALESCE($1, gating_team_slug),
               instance_name      = COALESCE($2, instance_name),
               terms_version      = COALESCE($3, terms_version),
               terms_resource_uri = COALESCE($4, terms_resource_uri),
               updated            = now()
         WHERE id = 1
        RETURNING id, gating_team_slug, terms_version,
                  terms_resource_uri, instance_name, updated
        "#,
        req.gating_team_slug,
        req.instance_name,
        req.terms_version,
        req.terms_resource_uri,
    )
    .fetch_one(&mut *conn)
    .await?;

    Ok(row.into())
}

/// Admin-only: grant `profile_id` the `owner` role on a team (idempotent).
///
/// `team_id == None` resolves to the configured gating team — the side-effect
/// `owner` row is retained for backwards compatibility, but since D11
/// `is_system_admin` reads `kb_principal_governance` (not gating-team ownership),
/// the actual admin-ness comes from the governance grant + `approved` standing
/// this function writes. Auth is the `&SystemAdmin` proof (admin-authz enclosure, spec §3); the promoting
/// admin (`admin.actor()`) is recorded as the actor on the governance grant and standing transition.
pub async fn promote_admin(
    pool: &PgPool,
    admin: &SystemAdmin,
    profile_id: Uuid,
    team_id: Option<Uuid>,
) -> ApiResult<TeamMemberRow> {
    // Resolve the target team: explicit, else the configured gating team.
    let target_team = match team_id {
        Some(id) => {
            let exists: bool =
                // Live only: nothing is written onto a soft-deleted team (soft-delete design D4).
                sqlx::query_scalar!(
                    "SELECT EXISTS(SELECT 1 FROM kb_teams WHERE id = $1 AND is_active)",
                    id
                )
                .fetch_one(pool)
                .await?
                .unwrap_or(false);
            if !exists {
                return Err(ApiError::BadRequest(format!("team '{id}' does not exist")));
            }
            id
        }
        None => {
            let settings = get_system_settings(pool).await?;
            let Some(slug) = settings.gating_team_slug else {
                return Err(ApiError::BadRequest(
                    "no gating team configured; pass --team to promote on a specific team"
                        .to_string(),
                ));
            };
            // `AND is_active` per `20260703000001_team_metadata_soft_delete.sql`'s header
            // invariant — *"membership in a soft-deleted team confers nothing anywhere"* — so a
            // promotion cannot mint an `owner` row on a dead team. Same shape as
            // `context_service::resolve_context_ref`'s team arm, which carries the argument in
            // full. A soft-deleted gating team refuses as the incumbent `BadRequest`, identical to
            // a slug naming no team at all: the settings row dangles either way.
            sqlx::query_scalar!(
                "SELECT id FROM kb_teams WHERE slug = $1 AND is_active",
                slug
            )
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| ApiError::BadRequest(format!("gating team '{slug}' does not exist")))?
        }
    };

    // Validate the target profile exists before writing.
    let profile_exists: bool = sqlx::query_scalar!(
        "SELECT EXISTS(SELECT 1 FROM kb_profiles WHERE id = $1)",
        profile_id
    )
    .fetch_one(pool)
    .await?
    .unwrap_or(false);
    if !profile_exists {
        return Err(ApiError::BadRequest(format!(
            "profile '{profile_id}' does not exist"
        )));
    }

    // A machine principal never governs (ruled 2026-10-09): promotion writes a team `owner` row
    // and a governance grant, and the database refuses both for a machine
    // (20261019100000_machines_never_govern.sql). Refuse here first, readably.
    if crate::services::machine_client_service::is_machine_profile(
        pool,
        ProfileId::from(profile_id),
    )
    .await?
    {
        return Err(ApiError::BadRequest(
            "a machine principal cannot be made a system admin".to_string(),
        ));
    }

    let mut tx = pool
        .begin()
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to begin transaction: {e}")))?;

    // D11: admin-ness IS a governance grant, and the invariant "admin implies Approved" is
    // maintained here, at promotion (is_system_admin never ANDs standing in at read time). So a
    // promotion writes the governance grant that makes `is_system_admin` true and — unless the
    // profile is already `approved` — the standing that makes `has_system_access` true, atomically
    // with the team row. Without the standing half a promoted admin would pass the admin predicate
    // yet fail the front door.
    //
    // The standing half is judged FIRST, before any write, and through the transition table on
    // the person's locked current standing: a promotion is not a way round it. From Deactivated
    // it refuses and names `Reactivate`, the only act that lifts a deactivation — promoting a
    // deactivated person used to approve them silently (task 01a19967 recommends refusing). A
    // refusal returns before the first write, so the team row and the grant are never written.
    let profile = ProfileId::from(profile_id);
    let current = standing_service::lock_conn(&mut tx, profile).await?;
    // The promoting admin's own standing, asked again under the subject's lock and before any
    // write: a demoted admin holding a proof minted before the demotion grants nothing, themselves
    // included.
    still_admin(&mut tx, admin, None).await?;
    if current != Some(temper_principal::Standing::Approved) {
        let judged = standing_service::judge_and_apply_conn(
            &mut tx,
            ApplyStandingParams {
                subject: profile,
                act: Act::Approve,
                actor: Some(admin.actor()),
                authority: ActorAuthority::Admin,
            },
            Some("system admin promotion".to_string()),
        )
        .await?;
        if let standing_service::Judged::Refused { current, refusal } = judged {
            return Err(promotion_refused(current, &refusal));
        }
    }

    let row = sqlx::query_as!(
        TeamMemberRow,
        r#"
        INSERT INTO kb_team_members (team_id, profile_id, role)
        VALUES ($1, $2, 'owner')
        ON CONFLICT (team_id, profile_id) DO UPDATE SET role = EXCLUDED.role
        RETURNING team_id, profile_id, role AS "role: TeamRole", created
        "#,
        target_team,
        profile_id,
    )
    .fetch_one(&mut *tx)
    .await?;

    // The governance half of the promotion (the standing half was judged and written above).
    sqlx::query_scalar!(
        "SELECT principal_governance_set($1, true, $2, 'system admin promotion')",
        profile_id,
        Some(*admin.actor()),
    )
    .fetch_one(&mut *tx)
    .await?;

    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to commit transaction: {e}")))?;

    Ok(row)
}

/// The refusal for promoting a person whose standing no approval may move. Names the standing they
/// are in and, for a deactivation, the act that lifts it.
fn promotion_refused(
    current: Option<temper_principal::Standing>,
    refusal: &temper_principal::Refusal,
) -> ApiError {
    match current {
        Some(temper_principal::Standing::Deactivated) => ApiError::Conflict(format!(
            "this person is deactivated, and promotion does not lift a deactivation ({}) — \
             reactivate them first with `temper admin access reactivate`, then promote. Nothing \
             was written.",
            refusal.reason()
        )),
        _ => ApiError::Conflict(format!(
            "this person's standing cannot be approved, so they cannot be promoted ({}). Nothing \
             was written.",
            refusal.reason()
        )),
    }
}

// ---------------------------------------------------------------------------
// The admin standing acts (Task 13)
//
// The five admin-authority acts of the machine, one thin service wrapper each. Every one routes
// through `apply_as_admin_on` and so `standing_service::apply_conn`, so it inherits the transition
// table (a refused act — Revoke on a never-approved principal, Reactivate on a live one — is
// rejected there with a reason, never here) and, once they land, Task 15's demotion hook and Task
// 17's typed refusal. Reject is not among them:
// it is a join-request decision, handled atomically inside `review_request` (D14).
//
// The gate is the `&SystemAdmin` proof each act requires (admin-authz enclosure, spec §3.2): its
// presence in the signature IS the authorization requirement, minted once by `require_system_admin`
// at the surface and read via `admin.actor()`. The old private
// `require_system_admin(pool, actor) -> ApiResult<()>` per-act gate is gone — an ungated call path is
// now a compile error, not a forgotten `.await?`. Both surfaces (temper-api today, temper-mcp when
// parity lands) inherit the gate by construction, and a service caller can never reach
// `ActorAuthority::Admin` without holding the proof. That is the F-3 posture the
// `audit-handler-authz-drift` tripwire pins: authorization the service itself enforces. The proof
// is minted on the pool, so each act asks again on its own transaction before any write
// ([`still_admin`]): holding a proof does not outlast a demotion.
// ---------------------------------------------------------------------------

/// The admin re-check of a standing act, on its transaction, before any write. Each act's
/// `&SystemAdmin` proof was minted on the pool; a demotion committed since refuses the act with the
/// answer a non-admin gets at the mint (403), and one still in flight makes it wait, then refuses.
///
/// `demotes` names the subject when the act deletes the subject's governance row (Revoke,
/// Deactivate, demote). Then both governance rows are locked in ascending profile id order (the
/// subject's `FOR UPDATE`, the acting admin's `FOR KEY SHARE`) before the actor is read: two admins
/// demoting each other at once would otherwise each hold their own row and wait on the other's.
/// Every standing act takes the subject's standing row before any governance row, and no door
/// takes a governance row in a mode that conflicts with another's except a demotion's delete, so
/// this order closes the only cycle. A door may take its `KEY SHARE` before or after its own rows:
/// a demotion locks none of them (`auth::is_system_admin_locked` states the argument).
pub(crate) async fn still_admin(
    tx: &mut sqlx::PgConnection,
    admin: &SystemAdmin,
    demotes: Option<ProfileId>,
) -> ApiResult<()> {
    let actor = admin.actor();
    if let Some(subject) = demotes {
        let mut ids = vec![actor, subject];
        ids.sort();
        ids.dedup();
        for id in ids {
            if id == subject {
                sqlx::query_scalar!(
                    "SELECT profile_id FROM kb_principal_governance WHERE profile_id = $1 \
                     FOR UPDATE",
                    *id,
                )
                .fetch_optional(&mut *tx)
                .await?;
            } else {
                sqlx::query_scalar!(
                    "SELECT profile_id FROM kb_principal_governance WHERE profile_id = $1 \
                     FOR KEY SHARE",
                    *id,
                )
                .fetch_optional(&mut *tx)
                .await?;
            }
        }
    }
    if crate::auth::is_system_admin_locked(tx, actor).await? {
        Ok(())
    } else {
        Err(ApiError::Forbidden)
    }
}

/// One admin standing act on the caller's transaction: the subject's standing row first (the lock
/// every standing act takes first), then [`still_admin`], then the act, all before the caller's
/// commit. A caller that already took those locks simply holds them already.
async fn apply_as_admin_on(
    tx: &mut sqlx::PgConnection,
    admin: &SystemAdmin,
    subject: ProfileId,
    act: Act,
) -> ApiResult<()> {
    let demotes = matches!(act, Act::Revoke { .. } | Act::Deactivate).then_some(subject);
    standing_service::lock_conn(&mut *tx, subject).await?;
    still_admin(&mut *tx, admin, demotes).await?;
    standing_service::apply_conn(
        &mut *tx,
        ApplyStandingParams {
            subject,
            act,
            actor: Some(admin.actor()),
            authority: ActorAuthority::Admin,
        },
    )
    .await?;
    Ok(())
}

/// [`apply_as_admin_on`] in its own transaction.
async fn apply_as_admin(
    pool: &PgPool,
    admin: &SystemAdmin,
    subject: ProfileId,
    act: Act,
) -> ApiResult<()> {
    let mut tx = pool.begin().await?;
    apply_as_admin_on(&mut tx, admin, subject, act).await?;
    tx.commit().await?;
    Ok(())
}

/// [`admin_revoke`] on the caller's transaction, for a door whose own write must commit with the
/// revoke (a machine credential's revocation).
pub(crate) async fn admin_revoke_on(
    tx: &mut sqlx::PgConnection,
    admin: &SystemAdmin,
    subject: ProfileId,
    reason: String,
) -> ApiResult<()> {
    apply_as_admin_on(tx, admin, subject, Act::Revoke { reason }).await
}

/// Approve a principal directly — the machine/direct-grant door, legal from `Denied` (D14) and
/// `Revoked` (D16) as well as `Requested`. Distinct from `review_request`'s approval, which decides
/// a join-request record. A direct grant from `Requested` closes the person's pending gating-team
/// request too, as approved, in the same transaction (`standing_service::judge_and_apply_conn`), so
/// the queue never keeps a row its decision has already answered. Both doors confer the
/// same standing, and the auto-join pool enrollment both imply is materialized by the standing
/// committer itself (`20260923000010`) — it is never this function's or review_request's job.
pub async fn admin_approve(
    pool: &PgPool,
    admin: &SystemAdmin,
    subject: ProfileId,
) -> ApiResult<()> {
    let mut tx = pool.begin().await?;
    apply_as_admin_on(&mut tx, admin, subject, Act::Approve).await?;

    // Readmission ANSWERS an open reconsideration, so the marker stops claiming otherwise.
    //
    // The direction is what keeps this inside D15. The review is never an admission INPUT —
    // nothing here reads it to decide anything, which is the conjunction D2 forbids. This is the
    // opposite arrow: the decision was already taken, on the standing log where admission decisions
    // belong, and the marker is reconciled to it afterwards.
    //
    // Without this, the guard released only for an admin who went to `temper admin reviews` — and
    // the path actually taken is `temper admin access approve`, after which the row stayed open
    // forever, permanently barring a second appeal and inflating every admin's queue.
    //
    // In the approval's transaction, after its re-check of the acting admin: the readmission and
    // the marker it answers commit together, or neither does.
    close_open_reviews_for(&mut tx, admin, subject).await?;
    tx.commit().await?;

    Ok(())
}

/// Close every open reconsideration held by `subject`. A no-op for the overwhelmingly common case
/// of a principal who never filed one — zero rows affected is success, not a `NotFound`, because the
/// caller asked to readmit someone, not to close a review.
async fn close_open_reviews_for(
    tx: &mut sqlx::PgConnection,
    admin: &SystemAdmin,
    subject: ProfileId,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        UPDATE kb_principal_review_requests
           SET decided_at = now(), decided_by = $2, decision_note = $3
         WHERE profile_id = $1
           AND decided_at IS NULL
        "#,
        *subject,
        *admin.actor(),
        REVIEW_CLOSED_BY_READMISSION,
    )
    .execute(&mut *tx)
    .await?;

    Ok(())
}

/// Revoke a principal's admission. Legal only from `Approved` (§6). `reason` rides the log and the
/// ledger, and a later `RequestReview`'s reviewer needs it (D15) — which is why it is required.
pub async fn admin_revoke(
    pool: &PgPool,
    admin: &SystemAdmin,
    subject: ProfileId,
    reason: String,
) -> ApiResult<()> {
    apply_as_admin(pool, admin, subject, Act::Revoke { reason }).await?;
    Ok(())
}

/// Deactivate a principal from any live state (§6).
pub async fn admin_deactivate(
    pool: &PgPool,
    admin: &SystemAdmin,
    subject: ProfileId,
) -> ApiResult<()> {
    apply_as_admin(pool, admin, subject, Act::Deactivate).await?;
    Ok(())
}

/// Reactivate a deactivated principal, restoring its prior standing (§5). `prior: None` — the seam
/// reads the prior state from the log and refuses rather than guesses.
pub async fn admin_reactivate(
    pool: &PgPool,
    admin: &SystemAdmin,
    subject: ProfileId,
) -> ApiResult<()> {
    apply_as_admin(pool, admin, subject, Act::Reactivate { prior: None }).await?;
    Ok(())
}

/// Demote a system admin — revoke the governance grant (D10 / §9). The manual twin of `promote`, and
/// the deliberate counterpart to demotion-by-transition (Revoke/Deactivate demote automatically in
/// `standing_service::apply`). Unlike `promote` it is **not** team-scoped: governance is keyed on the
/// profile alone, so it takes no team. Idempotent — a no-op on a profile that holds no grant.
///
/// Governance-only: it never touches standing. A demoted admin keeps its access; it just may no
/// longer change the rules. The `&SystemAdmin` proof is the gate (F-3), so both surfaces enforce it
/// identically.
pub async fn demote_admin(pool: &PgPool, admin: &SystemAdmin, subject: ProfileId) -> ApiResult<()> {
    let mut tx = pool.begin().await?;
    still_admin(&mut tx, admin, Some(subject)).await?;
    sqlx::query_scalar!(
        "SELECT principal_governance_set($1, false, $2, 'system admin demotion')",
        *subject,
        *admin.actor(),
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Converge every auto-join team to the standing-approved humans (machines are never enrolled), reporting each
/// (team, profile) pair added plus the touched teams that also carry SAML group mappings.
///
/// The operator repair for instances that drifted while enrollment lived only on the
/// request-review door: profiles approved out-of-band (`admin access approve`, promotion,
/// reactivation) were absent from the `everyone` pool with no signal anywhere, and diffing
/// `team show +everyone` against `admin profiles list --standing all` by hand was the only
/// way to see it. This is the one verb that closes such a gap without hand-adding members.
///
/// Enrollment itself needs no verb — since `20260923000010` the standing committer
/// (`principal_standing_apply`) materializes the mirror atomically on every transition, so
/// this only repairs history. The SQL (`auto_join_reconcile`, same migration) is idempotent
/// — a converged instance reconciles to zero rows — and never rewrites an explicit role.
/// The `&SystemAdmin` proof is the gate (F-3), matching the sibling verbs above.
///
/// The SAML interplay is surfaced, not silent: a touched team that also carries
/// `kb_saml_group_mappings` rows has just had NATIVE rows written for its pairs, and
/// `reconcile_idp_memberships` skips any (team, profile) pair the profile holds natively —
/// so the IdP's role assertions for those pairs are pre-empted from here on. The outcome
/// names those teams (native-wins-skip), and the server log warns alongside.
pub async fn reconcile_auto_join(
    pool: &PgPool,
    admin: &SystemAdmin,
) -> ApiResult<ReconcileAutoJoinOutcome> {
    let mut tx = pool.begin().await?;
    still_admin(&mut tx, admin, None).await?;
    let rows = sqlx::query_as!(
        AutoJoinReconcileRow,
        // `!` overrides: a set-returning function's columns are untyped-nullable to the
        // introspection, but the function's INSERT..RETURNING provenance makes both NOT NULL.
        "SELECT team_slug AS \"team_slug!\", profile_handle AS \"profile_handle!\" \
         FROM auto_join_reconcile()"
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let saml_mapped_teams: Vec<String> = if rows.is_empty() {
        Vec::new()
    } else {
        let slugs: Vec<String> = rows.iter().map(|r| r.team_slug.clone()).collect();
        sqlx::query_scalar!(
            "SELECT DISTINCT t.slug FROM kb_teams t \
             JOIN kb_saml_group_mappings g ON g.team_id = t.id \
             WHERE t.slug = ANY($1) \
             ORDER BY t.slug",
            &slugs
        )
        .fetch_all(pool)
        .await?
    };
    // The verb mutates rosters across every auto-join team; its only record must not be the
    // HTTP response body a lost terminal scrollback erases. Same discipline as the SAML
    // reconcile channel (internal_saml::reconcile) — structured fields, one line.
    if saml_mapped_teams.is_empty() {
        tracing::info!(
            pairs_added = rows.len(),
            "auto-join reconcile complete (operator verb)"
        );
    } else {
        tracing::warn!(
            pairs_added = rows.len(),
            saml_mapped_teams = %saml_mapped_teams.join(", "),
            "auto-join reconcile wrote native rows on SAML-mapped teams — IdP role assertions are pre-empted for those pairs (native-wins-skip)"
        );
    }
    Ok(ReconcileAutoJoinOutcome {
        added: rows,
        saml_mapped_teams,
    })
}

// ---------------------------------------------------------------------------
// Join request lifecycle
// ---------------------------------------------------------------------------

/// The decided-history cap on re-Request cycling — the state-machine constraint the
/// rate-limit seam must not impersonate (spec 2026-08-31 axis A3).
///
/// `Withdraw` and rejection leave their rows behind, and `idx_join_requests_one_pending`
/// bounds only *pending* rows, so the Request/Withdraw pair would otherwise pump this
/// audit table without bound: any window × any rate still admits unbounded growth over
/// time, which is why the seam (pressure) cannot be this bound (growth). A cooldown
/// would re-derive the seam's window×rate shape and slow the pump without bounding it,
/// so the shape here is a cap on *decided* history — a principal's lifetime contribution
/// to `kb_join_requests` is at most `MAX_DECIDED_JOIN_REQUESTS + 1` rows, the +1 being
/// the one pending row the partial unique index already bounds.
///
/// Always on, and never operator-configured: the seam is the operator's pressure knob
/// and ships default-off by design, while this is admission policy, so the number is
/// chosen here rather than delegated. 25 — reaching it means twenty-five decided
/// requests, each a completed self-service cycle or a human review decision, which no
/// genuine applicant is expected to reach, while one principal's share of the audit
/// table stays small. The rows the cap counts are neither deleted nor reaped by this
/// bound; shrinking decided history is a retention decision, and nobody has taken it.
pub const MAX_DECIDED_JOIN_REQUESTS: i64 = 25;

/// Parameters for creating a join request.
pub struct CreateJoinRequestParams {
    pub message: Option<String>,
    pub source: String,
    pub accepted_terms_version: Option<String>,
}

/// Submit a join request for the gating team.
///
/// Fires `Act::Request` (Denied → Requested) before writing the request row, so an illegal request
/// (from Revoked or Approved) is refused first. `requested` standing is now the duplicate guard
/// (D12); the old open-mode rejection is gone — under D11 a request is legitimate in any mode.
///
/// `request_rate` is the rate-limit seam's per-principal bound on this door
/// (`crate::rate_limit`), with the mode it runs in; `None` is the shipped default-off posture and skips the guard
/// entirely. The guard is *the requirement in the service signature* — a caller cannot
/// reach the standing write or the INSERT without stating whether the door is limited —
/// the same enclosure posture the admin acts use for authorization. Keyed on the
/// verified principal (spec A1: a controlled input), counted from this table's own rows
/// (spec A2: count the canonical artifact), and evaluated before any read or write: a
/// rate-limited caller is refused before `get_system_settings`, so pressure costs the
/// instance one indexed count and nothing else.
///
/// Beside the seam sits the standing machine's own admission bound
/// ([`MAX_DECIDED_JOIN_REQUESTS`]), which is never off: even on an unlimited door, a
/// principal at the decided-history cap is refused before any write.
pub async fn create_join_request(
    pool: &PgPool,
    requester: &HumanPrincipal,
    params: CreateJoinRequestParams,
    request_rate: Option<(
        crate::rate_limit::WindowLimit,
        crate::rate_limit::RateLimitMode,
    )>,
) -> ApiResult<JoinRequest> {
    let profile_id = requester.profile_id();
    // Pressure before standing: the guard reads a windowed COUNT over this table's own
    // rows — no new table, no second bookkeeping (spec A2's "count the canonical
    // artifact"). Refused here, the caller never triggers the standing transition below,
    // which is a write.
    crate::rate_limit::guard_join_request(pool, *profile_id, request_rate).await?;

    // Admission before standing, same position, same reason — one indexed count, refused
    // before any read or write. This one is never off (see MAX_DECIDED_JOIN_REQUESTS):
    // it is the growth bound the pressure guard above cannot be.
    guard_join_request_history(pool, profile_id).await?;

    // Resolve the request's target FIRST. These are READS, so doing them before any standing write
    // keeps auth-before-writes honest: an unconfigured gating team must fail BEFORE standing moves,
    // or a Denied principal would land in `Requested` with no request row and no legal retry
    // (Request from Requested is illegal). Under D11/D18 the request is legitimate in any mode — the
    // old open-mode rejection made an `open` instance a dead end; `access_mode` is not consulted.
    let settings = get_system_settings(pool).await?;
    let gating_slug = settings
        .gating_team_slug
        .ok_or_else(|| ApiError::Internal("System has no gating team configured".to_string()))?;
    // Resolve team ID from slug. `AND is_active` per
    // `20260703000001_team_metadata_soft_delete.sql`'s header invariant — *"membership in a
    // soft-deleted team confers nothing anywhere"* — so a request cannot be filed against, and
    // later approved into, a dead team. (The comment this replaced said `kb_teams` has no
    // `is_active`; that migration gave it one.) A soft-deleted gating team refuses as the
    // incumbent `Internal`, identical to a slug naming no team at all — both are the settings row
    // pointing at nothing, not anything the requester did. Still a read, so it still refuses
    // BEFORE the standing write below, which is the ordering that keeps a retry legal.
    let team_id = sqlx::query_scalar!(
        "SELECT id FROM kb_teams WHERE slug = $1 AND is_active",
        gating_slug,
    )
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| ApiError::Internal(format!("Gating team '{gating_slug}' not found")))?;

    // Now the standing transition — the first write. An illegal Request (from Revoked, from
    // Approved) refuses here, before the request row exists (auth before writes). The refusal rides
    // `standing_service::apply`'s interim `BadRequest` (Task 17 upgrades it to a typed 403).
    standing_service::apply(
        pool,
        ApplyStandingParams {
            subject: profile_id,
            act: Act::Request,
            actor: Some(profile_id),
            authority: ActorAuthority::SelfPrincipal,
        },
    )
    .await?;

    let request_id = Uuid::now_v7();
    let accepted_terms_at = params
        .accepted_terms_version
        .as_ref()
        .map(|_| chrono::Utc::now());

    let row = sqlx::query_as!(
        JoinRequest,
        r#"
        INSERT INTO kb_join_requests
            (id, team_id, requesting_profile_id, status, message, source,
             accepted_terms_version, accepted_terms_at, created, updated)
        VALUES ($1, $2, $3, 'pending', $4, $5, $6, $7, now(), now())
        RETURNING id, team_id, requesting_profile_id,
                  status as "status: JoinRequestStatus",
                  message, source, accepted_terms_version, accepted_terms_at,
                  reviewed_by_profile_id, reviewed_at, decision_note,
                  created, updated
        "#,
        request_id,
        team_id,
        *profile_id,
        params.message,
        params.source,
        params.accepted_terms_version,
        accepted_terms_at,
    )
    .fetch_one(pool)
    .await?;

    Ok(row)
}

/// The decided-history guard behind [`MAX_DECIDED_JOIN_REQUESTS`]. A principal at the
/// cap is refused *before any write* — no standing transition, no row — and the refusal
/// rides the standing machine's own vocabulary: the interim shape an illegal transition
/// maps to (`BadRequest`, a 4xx naming why), not the seam's 429. Bounding growth is an
/// admission statement about this principal, not pressure on a door.
///
/// The predicate counts every decided row — `withdrawn`, `rejected`, `approved` — so it
/// states one fact with no status enumeration to drift, and it deletes nothing: the cap
/// refuses, it never reaps.
async fn guard_join_request_history(pool: &PgPool, profile_id: ProfileId) -> ApiResult<()> {
    let decided: i64 = sqlx::query_scalar!(
        r#"
        SELECT count(*) AS "count!"
          FROM kb_join_requests
         WHERE requesting_profile_id = $1
           AND status <> 'pending'
        "#,
        *profile_id,
    )
    .fetch_one(pool)
    .await?;

    if decided >= MAX_DECIDED_JOIN_REQUESTS {
        tracing::info!(
            decided,
            cap = MAX_DECIDED_JOIN_REQUESTS,
            "join-request decided-history cap reached"
        );
        return Err(ApiError::BadRequest(
            "too many decided access requests are on record to file another".to_string(),
        ));
    }

    Ok(())
}

/// Get the most recent join request for this profile against the gating team.
pub async fn get_own_request(
    pool: &PgPool,
    profile_id: ProfileId,
) -> ApiResult<Option<JoinRequest>> {
    let settings = get_system_settings(pool).await?;

    let Some(gating_slug) = settings.gating_team_slug else {
        return Ok(None);
    };

    // `vw_join_requests` (migration 20260709000003) carries the one shared projection +
    // team/profile joins; view columns infer nullable, so the non-null columns take `!`
    // overrides matching the JoinRequest shape.
    let row = sqlx::query_as!(
        JoinRequest,
        r#"
        SELECT id as "id!", team_id as "team_id!",
               requesting_profile_id as "requesting_profile_id!",
               status as "status!: JoinRequestStatus",
               message, source as "source!", accepted_terms_version, accepted_terms_at,
               reviewed_by_profile_id, reviewed_at, decision_note,
               created as "created!", updated as "updated!"
          FROM vw_join_requests
         WHERE requesting_profile_id = $1
           AND team_slug = $2
         ORDER BY created DESC
         LIMIT 1
        "#,
        *profile_id,
        gating_slug,
    )
    .fetch_optional(pool)
    .await?;

    Ok(row)
}

/// Withdraw the pending join request for this profile.
/// Both of `withdraw_request`'s not-found exits. One string, because to the caller they are one
/// fact — nothing of theirs is pending — and two would answer a question about the *instance*
/// (is a gating team configured?) that the public settings endpoint withholds.
const NOTHING_TO_WITHDRAW: &str = "no pending join request to withdraw";

pub async fn withdraw_request(pool: &PgPool, requester: &HumanPrincipal) -> ApiResult<()> {
    let profile_id = requester.profile_id();
    // Standing first (auth before writes): Withdraw is legal only from `Requested` (§6), so a
    // principal with nothing pending is refused here rather than reaching the row UPDATE.
    standing_service::apply(
        pool,
        ApplyStandingParams {
            subject: profile_id,
            act: Act::Withdraw,
            actor: Some(profile_id),
            authority: ActorAuthority::SelfPrincipal,
        },
    )
    .await?;

    let settings = get_system_settings(pool).await?;

    let Some(gating_slug) = settings.gating_team_slug else {
        // Same refusal as "no matching request" below. To the caller the two are one fact —
        // there is nothing of theirs to withdraw — and distinguishing them would disclose
        // whether a gating team is configured, which `handlers/access.rs` deliberately withholds
        // from the public settings read.
        return Err(ApiError::NotFound(NOTHING_TO_WITHDRAW.to_string()));
    };

    let result = sqlx::query_scalar!(
        r#"
        UPDATE kb_join_requests jr
           SET status = 'withdrawn', updated = now()
          FROM kb_teams t
         WHERE jr.team_id = t.id
           AND jr.requesting_profile_id = $1
           AND t.slug = $2
           AND jr.status = 'pending'
        RETURNING jr.id
        "#,
        *profile_id,
        gating_slug,
    )
    .fetch_optional(pool)
    .await?;

    match result {
        Some(_request_id) => Ok(()),
        None => Err(ApiError::NotFound(NOTHING_TO_WITHDRAW.to_string())),
    }
}

/// What a principal is told when they already have an undecided reconsideration on file.
///
/// Reachable only while a review is open — closing one releases `idx_principal_review_one_open`,
/// which is what [`close_review_request`] exists to do.
pub const REVIEW_ALREADY_OPEN: &str =
    "you already have an open reconsideration request — an admin has not decided it yet";

/// Recorded on a review that readmission answered, rather than an admin closing it by hand.
pub const REVIEW_CLOSED_BY_READMISSION: &str = "closed by readmission — the principal was approved";

/// Parameters for a review request (spec D15 — a revoked principal asking for reconsideration).
pub struct CreateReviewRequestParams {
    pub message: Option<String>,
}

/// Ask an admin to reconsider a revocation (spec D15). Fires `Act::RequestReview`, which validates
/// the principal is `Revoked` and MOVES NOTHING, then records the review as an inbox signal in
/// `kb_principal_review_requests`. The review is NEVER read by the admission decision — a revoked
/// principal is refused whether or not one is pending. Its own partial unique index
/// (`idx_principal_review_one_open`) guards against duplicate open reviews (D15 obligation 2).
pub async fn create_review_request(
    pool: &PgPool,
    requester: &HumanPrincipal,
    params: CreateReviewRequestParams,
) -> ApiResult<()> {
    let profile_id = requester.profile_id();
    // Standing gate first (auth before writes): RequestReview is legal only from `Revoked` (§6).
    // It moves nothing — the marker's whole point is that reconsideration cannot launder a
    // revocation (D15). An illegal call refuses before any review row exists.
    standing_service::apply(
        pool,
        ApplyStandingParams {
            subject: profile_id,
            act: Act::RequestReview,
            actor: Some(profile_id),
            authority: ActorAuthority::SelfPrincipal,
        },
    )
    .await?;

    sqlx::query!(
        "INSERT INTO kb_principal_review_requests (profile_id, message) VALUES ($1, $2)",
        *profile_id,
        params.message,
    )
    .execute(pool)
    .await
    // `idx_principal_review_one_open` is the refusal, and the blanket `23505` mapping renders it as
    // "Resource already exists" — which names neither the thing that exists nor anything to do
    // about it. This refusal is one of the very few surfaces a revoked principal can still reach,
    // so it is worth a sentence they can act on.
    .map_err(|e| match &e {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => {
            ApiError::Conflict(REVIEW_ALREADY_OPEN.to_string())
        }
        _ => ApiError::from(e),
    })?;

    Ok(())
}

/// List the reconsiderations nobody has decided yet (spec D15 — the inbox this signal always
/// implied and never had). The `_admin` proof is the capability (admin-authz enclosure, spec §3.2).
///
/// Ordered **oldest first**, which is a deliberate divergence from [`list_pending_requests`]'s
/// `created DESC`. A join request queue is a stream an operator skims; a reconsideration queue is a
/// waiting-time queue, and the principal who has been locked out longest is the one whose request
/// has been ignored longest.
///
/// Reads `kb_principal_review_requests` and nothing else. It is emphatically **not** consulted by
/// the admission decision — see the table's own `COMMENT`, and `a_pending_review_does_not_change_admission`.
///
/// **Unpaginated, and structurally bounded rather than carelessly unbounded.**
/// `idx_principal_review_one_open` is `UNIQUE (profile_id) WHERE decided_at IS NULL`, so this queue
/// holds at most one row per profile and its size is capped by the number of principals *currently
/// revoked with an unanswered appeal* — a population an operator is already expected to work
/// through by hand. `admin_approve` closes the review it answers, so the set drains rather than
/// accumulating. If revocations ever become bulk or automated, that premise dies and this needs a
/// page.
///
/// **The audit trail is the row, not a ledger entry.** `decided_at` / `decided_by` /
/// `decision_note` record who answered and when, exactly as `kb_join_requests` keeps its own
/// decision history on the row (see this module's header: admin/operational events are firewalled
/// from the cognition ledger).
pub async fn list_open_review_requests(
    pool: &PgPool,
    _admin: &SystemAdmin,
) -> ApiResult<Vec<ReviewRequestWithProfile>> {
    let rows = sqlx::query_as!(
        ReviewRequestWithProfile,
        r#"
        SELECT r.id as "id!", r.profile_id as "profile_id!", r.message,
               r.created as "created!",
               p.handle as "handle!", p.display_name as "display_name!", p.email
          FROM kb_principal_review_requests r
          JOIN kb_profiles p ON p.id = r.profile_id
         WHERE r.decided_at IS NULL
         ORDER BY r.created ASC
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// How many reconsiderations are open — [`list_open_review_requests`] without the rows.
///
/// `decided_at IS NULL` is the same open-ness test the list applies, and the same one
/// `idx_principal_review_one_open` enforces. Open-ness is not restated here as a second
/// predicate; it is the one the index and the list already agree on.
///
/// Same `SystemAdmin` proof as its list sibling, so a refusal stays a `403` and never a `0`.
pub async fn count_open_review_requests(pool: &PgPool, _admin: &SystemAdmin) -> ApiResult<i32> {
    let count = sqlx::query_scalar!(
        r#"
        SELECT COUNT(*)::int4 as "count!"
          FROM kb_principal_review_requests
         WHERE decided_at IS NULL
        "#,
    )
    .fetch_one(pool)
    .await?;

    Ok(count)
}

/// Parameters for closing a review request.
pub struct CloseReviewRequestParams {
    pub request_id: Uuid,
    pub decision_note: Option<String>,
}

/// Close an open reconsideration — record that an admin handled it, and **move nothing** (D15).
///
/// This is the write that `idx_principal_review_one_open` was always waiting for. That index is
/// `UNIQUE (profile_id) WHERE decided_at IS NULL`, so until something could set `decided_at` the
/// duplicate guard never released: a principal who filed one review could never file another, for
/// the life of the profile. `closing_a_review_releases_the_one_open_guard` is the witness.
///
/// **Closing grants nothing.** The temptation this function must keep refusing is to let "resolve
/// the reconsideration" mean "readmit the principal" — which would make a revocation launderable by
/// its own subject's request, the exact conjunction D2 forbids and the table's `COMMENT ON TABLE`
/// warns about. The admin's actual answer is a separate [`admin_approve`], recorded on the standing
/// log where admission decisions belong. `closing_a_review_moves_no_standing` pins it.
///
/// A close that matches no **open** row is [`ApiError::NotFound`], not a silent success: two admins
/// working one queue is ordinary, and the one who lost the race should learn their click did
/// nothing rather than believe they decided it.
pub async fn close_review_request(
    pool: &PgPool,
    admin: &SystemAdmin,
    params: CloseReviewRequestParams,
) -> ApiResult<()> {
    let mut tx = pool.begin().await?;
    still_admin(&mut tx, admin, None).await?;
    let closed = sqlx::query!(
        r#"
        UPDATE kb_principal_review_requests
           SET decided_at = now(), decided_by = $2, decision_note = $3
         WHERE id = $1
           AND decided_at IS NULL
        "#,
        params.request_id,
        *admin.actor(),
        params.decision_note,
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;

    if closed == 0 {
        return Err(ApiError::NotFound(
            "no open review request with that id".to_string(),
        ));
    }

    Ok(())
}

/// List pending join requests with profile info (admin view). The `_admin` proof is the capability
/// (admin-authz enclosure, spec §3.2).
pub async fn list_pending_requests(
    pool: &PgPool,
    _admin: &SystemAdmin,
) -> ApiResult<Vec<JoinRequestWithProfile>> {
    let settings = get_system_settings(pool).await?;

    let Some(gating_slug) = settings.gating_team_slug else {
        return Ok(vec![]);
    };

    // Same `vw_join_requests` projection as `get_own_request`, plus the view's joined
    // requester columns (`display_name`/`email`) for the admin queue shape.
    let rows = sqlx::query_as!(
        JoinRequestWithProfile,
        r#"
        SELECT id as "id!", team_id as "team_id!",
               requesting_profile_id as "requesting_profile_id!",
               status as "status!: JoinRequestStatus",
               message, source as "source!", accepted_terms_version, accepted_terms_at,
               reviewed_by_profile_id, reviewed_at, decision_note,
               created as "created!", updated as "updated!",
               display_name as "display_name!", email
          FROM vw_join_requests
         WHERE team_slug = $1
           AND status = 'pending'
         ORDER BY created DESC
        "#,
        gating_slug,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// How many join requests are outstanding — [`list_pending_requests`] without the rows.
///
/// Same `SystemAdmin` proof, so the gate is unchanged: a caller who may not read the queue is
/// refused here exactly as they are refused there. **The refusal is the `403` the gate already
/// raises — never a `0`.** A count that answered a non-admin with zero would report an empty
/// queue to someone who is not permitted to know whether it is empty, and `temper warmup` would
/// print that zero as a fact it had read.
///
/// The gating-team absence is carried the same way too: no gating team means no queue, which is
/// a true `0` rather than a refusal.
pub async fn count_pending_requests(pool: &PgPool, _admin: &SystemAdmin) -> ApiResult<i32> {
    let settings = get_system_settings(pool).await?;

    let Some(gating_slug) = settings.gating_team_slug else {
        return Ok(0);
    };

    let count = sqlx::query_scalar!(
        r#"
        SELECT COUNT(*)::int4 as "count!"
          FROM vw_join_requests
         WHERE team_slug = $1
           AND status = 'pending'
        "#,
        gating_slug,
    )
    .fetch_one(pool)
    .await?;

    Ok(count)
}

/// Parameters for reviewing (approving/rejecting) a join request. The reviewer is no longer carried
/// here: it is the authorizing admin (`admin.actor()` on [`review_request`]), so a caller can no
/// longer supply a reviewer id that disagrees with who actually authorized the decision.
pub struct ReviewRequestParams {
    pub request_id: Uuid,
    pub decision: JoinRequestStatus,
    pub decision_note: Option<String>,
}

/// Approve or reject a join request. On approval, atomically insert the
/// substrate-shaped team membership row (no `id`/`joined_at`/`invited_by_profile_id`;
/// reviewer attribution survives on `kb_join_requests.reviewed_by_profile_id`).
///
/// Auth is the `&SystemAdmin` proof (admin-authz enclosure, spec §3.2); the reviewer recorded on the
/// decision and the standing transition is `admin.actor()`.
pub async fn review_request(
    pool: &PgPool,
    admin: &SystemAdmin,
    params: ReviewRequestParams,
) -> ApiResult<JoinRequest> {
    if params.decision != JoinRequestStatus::Approved
        && params.decision != JoinRequestStatus::Rejected
    {
        return Err(ApiError::BadRequest(
            "Decision must be 'approved' or 'rejected'".to_string(),
        ));
    }

    let mut tx = pool
        .begin()
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to begin transaction: {e}")))?;

    // WHO THE DECISION IS ABOUT, then THEIR STANDING LOCK, before any row of the request's is
    // taken. Every standing act locks the subject's standing row first (`standing_service::apply`),
    // and a direct approval then closes this person's pending request — so taking the request row
    // first here would invert that order and let the two deadlock. An unlocked read is enough to
    // learn the requester: the `UPDATE … AND status = 'pending'` below re-checks the row under its
    // own lock, so a request decided concurrently still answers 404.
    let requester = sqlx::query_scalar!(
        "SELECT requesting_profile_id FROM kb_join_requests WHERE id = $1 AND status = 'pending'",
        params.request_id,
    )
    .fetch_optional(&mut *tx)
    .await?
    .map(ProfileId::from)
    .ok_or_else(|| ApiError::NotFound("join request not found".to_string()))?;
    let standing_now = standing_service::lock_conn(&mut tx, requester).await?;

    let row = sqlx::query_as!(
        JoinRequest,
        r#"
        UPDATE kb_join_requests
           SET status = $2,
               reviewed_by_profile_id = $3,
               reviewed_at = now(),
               decision_note = $4,
               updated = now()
         WHERE id = $1
           AND status = 'pending'
        RETURNING id, team_id, requesting_profile_id,
                  status as "status: JoinRequestStatus",
                  message, source, accepted_terms_version, accepted_terms_at,
                  reviewed_by_profile_id, reviewed_at, decision_note,
                  created, updated
        "#,
        params.request_id,
        params.decision as JoinRequestStatus,
        *admin.actor(),
        params.decision_note,
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::NotFound("join request not found".to_string()))?;

    // THE TEAM LOCK BEFORE ANY STANDING WRITE (plan C3): the standing write below runs
    // `principal_standing_apply`, whose `ensure_auto_join_memberships` inserts member rows.
    // Taking the team row lock first — the same lock a member act holds — means this transaction
    // cannot deadlock with a concurrent `add_member` holding the team lock and waiting on those
    // uncommitted rows. The lock order is standing row → request row → team row → member row.
    // `locked` also reads the requester's row and machine-ness: the act's target, and the machine
    // skip.
    let target = team_membership::locked(&mut tx, row.team_id, requester).await?;
    // `admin` was minted on the pool; the reviewer's standing is asked again here, under these
    // locks and before any standing or member write, so a demotion committed since refuses the
    // decision and one in flight waits for it. After the standing row, never before it: a Revoke
    // or Deactivate takes the subject's standing row and then deletes their governance row, so the
    // reverse order here would be the opposite of theirs.
    if !crate::auth::is_system_admin_locked(&mut tx, admin.actor()).await? {
        return Err(ApiError::Forbidden);
    }

    // THE DECISION MOVES STANDING ONLY BY A LEGAL TRANSITION. A join request can outlive the
    // standing it was filed under — the person was revoked, deactivated or approved directly while
    // it sat pending — and deciding such a row must not do what the admin did not mean: reject a
    // Revoked person into Denied (the laundering D15 forbids, after which they may file afresh),
    // lift a deactivation that only `Reactivate` may lift, or write a no-op approval. So the write
    // goes through the transition table on the requester's locked current standing, and an
    // illegal move refuses the WHOLE decision: returning drops `tx`, the request row stays
    // pending, and no standing row or event is written.
    //
    // Under D11 access IS an `approved` `kb_principal_standing` row (`has_system_access` reads
    // nothing else), so the decision and the standing it confers are one transaction. On approval
    // the committer's enrollment arm materializes the auto-join mirror in this same transaction
    // (`20260923000010`). Rejection returns standing to `Denied` so the principal may re-request
    // (spec §5; `join_request_rejection_allows_resubmit` pins this) — rejection is deliberately not
    // a standing state of its own; the request record keeps the `decision_note`.
    //
    // One cell is legal in the table and still refused here: approving the request of a person
    // who is now Revoked. `Approve` from Revoked is readmission (D16), a deliberate act with its
    // own door (`temper admin access approve`). Arriving at it by working through an old queue
    // row is exactly the mistake this guard exists for, so the join-request door does not readmit.
    if params.decision == JoinRequestStatus::Approved
        && standing_now == Some(temper_principal::Standing::Revoked)
    {
        return Err(stale_join_decision(params.decision, standing_now, None));
    }
    let act = if params.decision == JoinRequestStatus::Approved {
        Act::Approve
    } else {
        Act::Reject
    };
    let judged = standing_service::judge_and_apply_conn(
        &mut tx,
        ApplyStandingParams {
            subject: requester,
            act,
            actor: Some(admin.actor()),
            authority: ActorAuthority::Admin,
        },
        params.decision_note.clone(),
    )
    .await?;
    if let standing_service::Judged::Refused { current, refusal } = judged {
        return Err(stale_join_decision(
            params.decision,
            current,
            Some(refusal.reason()),
        ));
    }

    if params.decision == JoinRequestStatus::Approved && !target.is_machine() {
        // Retain the gating-team membership the pre-D11 model wrote (harmless team-role churn now
        // that access rides standing, not this row) so team-scoped visibility is unchanged. Never
        // for a machine principal: a machine joins no team nobody chose for it (ruled 2026-10-09).
        // The human's `watcher` row is a recorded act (plan C3): `access_approval`, admin as
        // actor, idempotent through the writer's noop.
        let change = team_membership::AuthorizedMembershipChange::from_system_admin(
            admin,
            row.team_id,
            requester,
        );
        team_membership::membership_write(&mut tx, None, change).await?;
    }

    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to commit transaction: {e}")))?;

    Ok(row)
}

/// The refusal an admin gets for deciding a join request whose requester has since moved. A `409`
/// that names the standing the person is in NOW and the act that actually moves them from it, so
/// the admin learns what they hit rather than only that the decision failed. Insulation from a
/// mistaken act (a stale row, an old queue), not a defence against the admin.
fn stale_join_decision(
    decision: JoinRequestStatus,
    current: Option<temper_principal::Standing>,
    table_reason: Option<String>,
) -> ApiError {
    use temper_principal::Standing;
    let verb = if decision == JoinRequestStatus::Approved {
        "approved"
    } else {
        "rejected"
    };
    let (now, instead) = match current {
        Some(Standing::Revoked) => (
            "revoked",
            "a revocation is reconsidered with `temper admin reviews`, and a deliberate \
             readmission is `temper admin access approve`",
        ),
        Some(Standing::Deactivated) => (
            "deactivated",
            "only `temper admin access reactivate` lifts a deactivation; decide the request after \
             reactivating them",
        ),
        Some(Standing::Approved) => (
            "already approved",
            "there is nothing left for this request to decide",
        ),
        Some(Standing::Denied) => (
            "denied with no request in force",
            "a rejection has nothing to move; approve the request to admit them",
        ),
        Some(Standing::Requested) | None => ("not in a state this decision can move", ""),
    };
    let mut msg = format!(
        "this join request cannot be {verb}: the person is now {now}, and a pending join request \
         cannot change that"
    );
    if let Some(reason) = table_reason {
        msg.push_str(&format!(" ({reason})"));
    }
    if !instead.is_empty() {
        msg.push_str(" — ");
        msg.push_str(instead);
    }
    msg.push_str(". Nothing was written; the request is still pending.");
    ApiError::Conflict(msg)
}

// ---------------------------------------------------------------------------
// Entitlements
// ---------------------------------------------------------------------------

/// Build the entitlements object for a profile.
///
/// `GET /api/profile` is deliberately **not** behind the system-access gate (`routes.rs`:
/// "Authenticated but NOT system-access-gated — profile and self-service access") — a denied
/// principal must reach it to ask for access. So what this returns is readable by every
/// population, denied ones included.
///
/// **`join_request_status` is reported as stored, including for a revoked principal**, whose row
/// stays `approved` forever: both queries that move a row are guarded `WHERE status = 'pending'`
/// and the standing transitions never touch `kb_join_requests`. Suppressing it was tried and
/// reverted — see [`Entitlements`] for why the non-disclosure premise is not this system's
/// posture, and note the suppression also hid genuine rejections, which a rejected principal is
/// owed (the web surface renders the decision note to them).
pub async fn get_entitlements(pool: &PgPool, profile_id: ProfileId) -> ApiResult<Entitlements> {
    let system_access = has_system_access(pool, profile_id).await?;
    let is_admin = is_system_admin(pool, profile_id).await?;
    let request = get_own_request(pool, profile_id).await?;
    // Absence denies (`kb_principal_standing`'s table comment), and it is reported as `Denied`
    // rather than as an absent field — `None` on the wire is reserved for "this server predates
    // the field", which is a fact about the deployment, not about the principal.
    //
    // Deliberately NOT derived from `system_access`: that boolean is the SQL `has_system_access`
    // predicate, the one owner of the access question (D2), and collapsing the two reads into one
    // would quietly delete that ownership. The cost is that the two are separate reads and a
    // concurrent revoke between them can emit a stale pair.
    let standing = standing_service::load(pool, profile_id)
        .await?
        .unwrap_or(temper_principal::Standing::Denied);

    Ok(Entitlements {
        system_access,
        is_admin,
        standing: Some(standing),
        join_request_status: request.map(|r| r.status),
    })
}
