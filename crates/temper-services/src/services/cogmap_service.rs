//! Cognitive-map ↔ team binding service over the substrate.
//!
//! Service-direct, NO `DbBackend` command, NO event emission — a team↔cogmap
//! binding is provisioning/infrastructure, exactly like team membership
//! (`team_service`), not knowledge-graph content (org-provisioning spec §2.6, the
//! same precedent as `context_service`). Only cogmap *genesis* got a `DbBackend`
//! command.
//!
//! Bind/unbind gate is TWO-SIDED (at the TOP of each fn, BEFORE any write): `is_system_admin`, OR
//! the caller administers the MAP (`can_grant` on it) AND may manage the TEAM (`can_manage` =
//! owner/maintainer, direct membership) AND the team is NOT the gating/root team.
//!
//! That policy is no longer written here. It is `crate::authz::TwoSidedAuthority`, shared with
//! `context_service`'s share/unshare/reassign — the two were the same gate twice, differing only in
//! how authority over the object is established. **The gating-team exclusion cuts both ways and the
//! UNBIND direction is the load-bearing one**; the reason lives on that impl's `resolve`, since
//! that is where a future reader would go to relax it.

use sqlx::PgPool;
use temper_substrate::payloads::CogmapTeamBindingAct;
use temper_workflow::operations::Surface;
use uuid::Uuid;

use crate::auth::HumanPrincipal;
use crate::authz::TwoSidedScope;
use crate::error::{ApiError, ApiResult};
use temper_core::types::cognitive_maps::{
    BindTeamOutcome, BindTeamRequest, CogmapDetail, CogmapFoundationRow, CogmapRow,
    UnbindTeamOutcome,
};
use temper_core::types::ids::ProfileId;

/// List every cognitive map visible to the profile, with identity + charter statement.
///
/// No entry gate: the read is self-scoped inside `cogmap_list_rows` via `cogmap_visible_maps`
/// (up-expanded team membership ∪ explicit read grant), so it returns exactly the maps the caller
/// may see — deny is an empty list, never an error. The charter statement rides the same
/// member-gated `resource_blocks` projection the charter read uses. Mirrors `context_service::
/// list_visible` in shape.
pub async fn list_visible(pool: &PgPool, profile_id: ProfileId) -> ApiResult<Vec<CogmapRow>> {
    let rows = sqlx::query_as!(
        CogmapRow,
        r#"
        SELECT cogmap_id            AS "id!",
               name                 AS "name!",
               owner_ref            AS "owner_ref!",
               team_ids             AS "team_ids!",
               region_count         AS "region_count!",
               resource_count       AS "resource_count!",
               telos_resource_id    AS "telos_resource_id!",
               charter_statement
          FROM cogmap_list_rows($1, NULL::uuid)
        "#,
        profile_id.uuid()
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// One map's full orientation in a single read: identity + charter blocks + foundational resources.
///
/// Map-read gated: the identity query passes the map id into `cogmap_list_rows`, which is scoped by
/// `cogmap_visible_maps` — an unreadable map yields zero rows, surfaced here as `NotFound` (never a
/// partial leak). The charter reuses `cogmap_charter_select` (member-gated blocks), and the
/// foundations are the map's visible homed resources with the telos flagged (`cogmap_foundations`).
pub async fn show_visible(
    pool: &PgPool,
    profile_id: ProfileId,
    cogmap_id: Uuid,
) -> ApiResult<CogmapDetail> {
    let cogmap = sqlx::query_as!(
        CogmapRow,
        r#"
        SELECT cogmap_id            AS "id!",
               name                 AS "name!",
               owner_ref            AS "owner_ref!",
               team_ids             AS "team_ids!",
               region_count         AS "region_count!",
               resource_count       AS "resource_count!",
               telos_resource_id    AS "telos_resource_id!",
               charter_statement
          FROM cogmap_list_rows($1, $2)
        "#,
        profile_id.uuid(),
        cogmap_id
    )
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| ApiError::NotFound("cognitive map not found or not readable".to_string()))?;

    let charter =
        crate::backend::substrate_read::cogmap_charter_select(pool, profile_id, cogmap_id).await?;

    let foundations = sqlx::query_as!(
        CogmapFoundationRow,
        r#"
        SELECT resource_id  AS "resource_id!",
               title        AS "title!",
               doc_type     AS "doc_type!",
               is_telos     AS "is_telos!"
          FROM cogmap_foundations($1, $2)
        "#,
        profile_id.uuid(),
        cogmap_id
    )
    .fetch_all(pool)
    .await?;

    Ok(CogmapDetail {
        cogmap,
        charter,
        foundations,
    })
}

/// Bind a cognitive map to a team (write a `kb_team_cogmaps` row).
///
/// Auth before writes: system-admin, OR a team manager (owner/maintainer) who administers the
/// map, on a team that is neither temper-system nor the gating team. The system-admin arm stops at
/// personal space: a personal team, or a map that is someone else's (task `01a1933d`). Then the
/// one-person rule, for every caller. Idempotent: `bound: false` when the binding already existed,
/// and then nothing is recorded. The row and its `cogmap_team_binding_changed` record (#1522) are
/// one write.
pub async fn bind_team(
    pool: &PgPool,
    authed: &HumanPrincipal,
    cogmap_id: Uuid,
    req: &BindTeamRequest,
    surface: Surface,
) -> ApiResult<BindTeamOutcome> {
    // Auth before writes: system-admin, OR a team manager who administers the map (non-root team).
    // The gate consumes the typed principal (Class F, PR 2 of the single-ingress refactor): the
    // conditional shape is unchanged — the gate itself decides, the proof only identifies.
    // The admin arm is asked again on the binding's transaction, under the governance lock
    // (`context_service::two_sided_write_tx`), before the row is written.
    let scope = TwoSidedScope::cogmap(cogmap_id, req.team_id);
    let on_admin_arm =
        crate::services::context_service::two_sided_admin_arm(pool, authed, scope).await?;

    // One person per map (task `01a1933d`), for every caller: a map is bound to a person's personal
    // team only when that person created it, and a map with no person as creator to one person's at
    // most. The SQL `cogmap_personal_bind_refusal` is the one statement of the rule, read here for
    // the refusal; the `kb_team_cogmaps` trigger applies the same function to every writer, and
    // holds the map row so two concurrent binds decide one after the other.
    if let Some(refusal) = sqlx::query_scalar!(
        r#"SELECT cogmap_personal_bind_refusal($1, $2) AS "refusal""#,
        cogmap_id,
        req.team_id,
    )
    .fetch_one(pool)
    .await?
    {
        return Err(ApiError::ForbiddenDetail(refusal));
    }

    let mut tx =
        crate::services::context_service::two_sided_write_tx(pool, authed, scope, on_admin_arm)
            .await?;
    let bound = binding_write(
        &mut tx,
        authed,
        surface,
        CogmapTeamBindingAct::Bound,
        cogmap_id,
        req.team_id,
    )
    .await?;
    tx.commit().await?;

    Ok(BindTeamOutcome {
        cogmap_id,
        team_id: req.team_id,
        bound,
    })
}

// `authorable_by_profile` stood here — the named service seam for `cogmap_authorable_by_profile`,
// called by exactly two surfaces (HTTP ingest, MCP create) as a fast-fail pre-check ahead of the
// gate that actually enforces it (`DbBackend::create_resource`'s F1 `check_cogmap_authorable`).
//
// Both call sites went away when that gate learned to name the capability it withholds: a seam
// returning a bare `bool` cannot carry a refusal, so each caller had to invent its own message, and
// those messages shadowed the gate's on the most-used path into a map. Removing the last caller
// orphaned this function, and a `pub` orphan raises no warning — so it is deleted rather than left
// as a seam with nothing on either side of it. The predicate itself is untouched and still enforced;
// see `db_backend::cogmap_authorship_refusal`.

/// The `kb_team_cogmaps` trigger's refusal (`42501`, a bind that lost a race to another), rendered
/// as the same `403` the pre-check above gives; any other database error passes through.
fn one_person_refusal(e: sqlx::Error) -> ApiError {
    if let Some(db) = e.as_database_error() {
        if db.code().as_deref() == Some("42501") {
            if let Some(reason) = db.message().strip_prefix("kb_team_cogmaps: ") {
                return ApiError::ForbiddenDetail(reason.to_string());
            }
        }
    }
    ApiError::from(e)
}

/// Unbind a cognitive map from a team (delete the `kb_team_cogmaps` row).
///
/// Auth before writes: the same two-sided gate as [`bind_team`] — system-admin, OR a team manager
/// (owner/maintainer) who administers the map, on a team that is neither temper-system nor the
/// gating team; the system-admin arm stops at personal space. No-op safe: `unbound: false` when no
/// binding existed, and then nothing is recorded.
pub async fn unbind_team(
    pool: &PgPool,
    authed: &HumanPrincipal,
    cogmap_id: Uuid,
    team_id: Uuid,
    surface: Surface,
) -> ApiResult<UnbindTeamOutcome> {
    // Auth before writes: symmetric with bind — a principal who could bind may unbind. That
    // symmetry is exactly why the shared gate excludes the gating team (see `TwoSidedAuthority`):
    // it is unbinding a gating-team-joined map, not binding one, that would be an escalation.
    // The gate consumes the typed principal (Class F, PR 2 of the single-ingress refactor).
    let scope = TwoSidedScope::cogmap(cogmap_id, team_id);
    let on_admin_arm =
        crate::services::context_service::two_sided_admin_arm(pool, authed, scope).await?;
    let mut tx =
        crate::services::context_service::two_sided_write_tx(pool, authed, scope, on_admin_arm)
            .await?;
    let unbound = binding_write(
        &mut tx,
        authed,
        surface,
        CogmapTeamBindingAct::Unbound,
        cogmap_id,
        team_id,
    )
    .await?;
    tx.commit().await?;

    Ok(UnbindTeamOutcome {
        cogmap_id,
        team_id,
        unbound,
    })
}

/// Write or delete one `kb_team_cogmaps` row together with its `cogmap_team_binding_changed` record
/// (`_admin_cogmap_team_binding_write`). Answers whether a row changed. Ungated; both callers gate
/// first.
async fn binding_write(
    conn: &mut sqlx::PgConnection,
    authed: &HumanPrincipal,
    surface: Surface,
    act: CogmapTeamBindingAct,
    cogmap_id: Uuid,
    team_id: Uuid,
) -> ApiResult<bool> {
    let actor = authed.profile_id();
    let emitter = temper_substrate::writes::resolve_emitter(&mut *conn, actor, surface.marker())
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let act = match act {
        CogmapTeamBindingAct::Bound => "bound",
        CogmapTeamBindingAct::Unbound => "unbound",
    };
    sqlx::query_scalar!(
        r#"SELECT _admin_cogmap_team_binding_write($1, $2, $3, $4, $5) AS "changed!""#,
        emitter.uuid(),
        *actor,
        act,
        cogmap_id,
        team_id,
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(one_person_refusal)
}
