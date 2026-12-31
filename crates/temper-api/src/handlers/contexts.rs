use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use uuid::Uuid;

use crate::middleware::auth::{AnyPrincipal, AuthUser};
use crate::middleware::surface::RequestSurface;
use temper_core::context_ref::parse_context_ref;
use temper_core::types::cognitive_maps::{AnchorShape, CogmapRegionMetricsRow, CogmapStaleness};
use temper_core::types::context::ContextResolution;
use temper_core::types::home::HomeAnchor;
use temper_core::types::ids::{ContextId, ProfileId};
use temper_core::types::materialize::{MaterializeAck, MaterializeDelta, MaterializeRequest};
use temper_core::types::query_params::{
    ContextMaterializeDeltaQuery, ContextShapeQuery, ListContextsQuery, ResolveContextQuery,
};
use temper_services::backend::DbBackend;
use temper_services::commands::MaterializeOnThreshold;
use temper_services::error::{ApiError, ApiResult, ErrorBody};
use temper_services::services::context_service::{
    self, ContextCreateRequest, ContextRow, ContextRowWithCounts, ContextTeamShare,
    ReassignContextOutcome, ReassignContextRequest, RenameContextOutcome, RenameContextRequest,
    RestoreContextOutcome, RetireContextOutcome, ShareContextOutcome, ShareContextRequest,
    UnshareContextOutcome,
};
use temper_services::services::materialize_service;
use temper_services::state::AppState;

/// List contexts you can see
#[utoipa::path(
    get,
    operation_id = "list_contexts",
    path = "/api/contexts",
    tag = "Contexts",
    params(ListContextsQuery),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "List of visible contexts with resource counts", body = Vec<ContextRowWithCounts>),
    )
)]
pub async fn list(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Query(q): Query<ListContextsQuery>,
) -> ApiResult<Json<Vec<ContextRowWithCounts>>> {
    let profile_id = ProfileId::from(auth.0.profile().id);
    if q.retired == Some(true) {
        context_service::list_retired_administered(&state.pool, &auth.0)
            .await
            .map(Json)
    } else {
        context_service::list_visible(&state.pool, profile_id)
            .await
            .map(Json)
    }
}

/// Create a context
#[utoipa::path(
    post,
    operation_id = "create_context",
    path = "/api/contexts",
    tag = "Contexts",
    security(("bearer_auth" = [])),
    request_body = ContextCreateRequest,
    responses(
        (status = 201, description = "Context created", body = ContextRow),
        (status = 409, description = "Context name already exists"),
    )
)]
pub async fn create(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Json(body): Json<ContextCreateRequest>,
) -> ApiResult<(StatusCode, Json<ContextRow>)> {
    let caller = ProfileId::from(auth.0.profile().id);
    let (owner_table, owner_id) =
        context_service::resolve_create_owner(&state.pool, caller, body.owner.as_ref()).await?;
    let row =
        context_service::create(&state.pool, caller, &owner_table, owner_id, &body.name).await?;
    Ok((StatusCode::CREATED, Json(row)))
}

/// Resolve a context ref to its id
///
/// The caller's own visibility bounds the answer: a context the caller cannot read answers
/// exactly as one that does not exist (uniform 404, no existence oracle; for a `+team` ref from a
/// caller who is not a member of the team, one uniform 403). A `+team/slug` ref resolves for any
/// caller who reads that context, member or not. The resolution is
/// [`context_service::resolve_context_ref`] — the same one every ref-accepting route uses — so
/// each ref form keeps the refusal it has everywhere else.
#[utoipa::path(
    get,
    operation_id = "resolve_context",
    path = "/api/contexts/resolve",
    tag = "Contexts",
    params(ResolveContextQuery),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The ref resolved to a context the caller can read", body = ContextResolution),
        (status = 400, description = "Malformed context ref (the parser's sentence)", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "A `+<team>/<slug>` ref whose team exists, from a caller who is not a member of it and does not read a context of that team by that slug. One answer whether the slug is real, missing, retired or unreadable. A non-member who does read the context (a member of a descendant team, a person reading the team through public_within, a share or read grant) resolves it", body = ErrorBody),
        (status = 404, description = "Context not found or not readable (uniform — no existence oracle)", body = ErrorBody),
    )
)]
pub async fn resolve(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Query(q): Query<ResolveContextQuery>,
) -> ApiResult<Json<ContextResolution>> {
    let cref =
        parse_context_ref(&q.context_ref).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let principal = ProfileId::from(auth.0.profile().id);
    let context_id = context_service::resolve_context_ref(&state.pool, principal, &cref).await?;
    Ok(Json(ContextResolution { context_id }))
}

/// Get one context
#[utoipa::path(
    get,
    operation_id = "get_context",
    path = "/api/contexts/{id}",
    tag = "Contexts",
    params(("id" = Uuid, Path, description = "Context ID")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Context details, with `reach`: how the caller reaches it (`membership`, or `public_within` when the caller reads it only through public_within). A retired context an administrator reads on the admin axis carries no `reach`", body = ContextRow),
        (status = 404, description = "Not found"),
    )
)]
pub async fn get(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(context_id): Path<Uuid>,
) -> ApiResult<Json<ContextRow>> {
    let profile_id = ProfileId::from(auth.0.profile().id);
    let ctx_id = ContextId::from(context_id);
    // A retired context is invisible on the read axis by construction, so the read-axis lookup
    // renders `NotFound` for it — indistinguishable at this point from a context that never
    // existed at all. Falling back to the admin axis is what makes `restore` reachable: an
    // administrator who cannot read a context they just retired can still ask for it here.
    match context_service::get_visible(&state.pool, profile_id, ctx_id).await {
        Err(ApiError::NotFound(_)) => {
            context_service::get_retired_administered(&state.pool, &auth.0, ctx_id)
                .await
                .map(Json)
        }
        other => other.map(Json),
    }
}

/// Retire a context
#[utoipa::path(
    delete,
    operation_id = "delete_context",
    path = "/api/contexts/{id}",
    tag = "Contexts",
    params(("id" = Uuid, Path, description = "Context ID")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Context retired (soft-deleted, and its slug freed for reuse)", body = RetireContextOutcome),
        (status = 403, description = "Caller may read but not administer this context; or a system admin on someone else's personal context (`FORBIDDEN_DETAIL`: this context is @handle's personal space; the admin arm does not reach it)", body = ErrorBody),
        (status = 404, description = "Context not found (uniform — no existence oracle)"),
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(context_id): Path<Uuid>,
) -> ApiResult<Json<RetireContextOutcome>> {
    let outcome = context_service::retire(&state.pool, &auth.0, context_id).await?;
    Ok(Json(outcome))
}

/// Restore a retired context
#[utoipa::path(
    post,
    operation_id = "restore_context",
    path = "/api/contexts/{id}/restore",
    tag = "Contexts",
    params(("id" = Uuid, Path, description = "Context ID")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Context restored", body = RestoreContextOutcome),
        (status = 403, description = "Caller may read but not administer this context; or a system admin on someone else's personal context (`FORBIDDEN_DETAIL`: this context is @handle's personal space; the admin arm does not reach it)", body = ErrorBody),
        (status = 404, description = "Context not found, or not retired (uniform — no existence oracle)"),
        (status = 409, description = "The restored address collided under a concurrent write"),
        (status = 410, description = "The context was erased with its owner and cannot be restored"),
    )
)]
pub async fn restore(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(context_id): Path<Uuid>,
) -> ApiResult<Json<RestoreContextOutcome>> {
    context_service::restore(&state.pool, &auth.0, context_id)
        .await
        .map(Json)
}

/// List the teams a context is shared with
///
/// Answered to whoever may share or unshare the context: its owner, a manager (owner/maintainer)
/// of its owning team, or a system admin outside someone else's personal space. It names every team
/// the context is shared into, including teams the caller cannot read and soft-deleted teams.
/// Ordered by team slug.
///
/// A system admin who does not administer someone else's personal context is refused with the
/// personal-space 403 share and unshare give there, which names the context's person. Every other
/// person gets the not-found a missing context gets. A machine principal is refused at the route,
/// as on share and unshare.
#[utoipa::path(
    get,
    operation_id = "list_context_shares",
    path = "/api/contexts/{id}/teams",
    tag = "Contexts",
    params(("id" = Uuid, Path, description = "Context ID")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The teams the context is shared with (empty when none)", body = Vec<ContextTeamShare>),
        (status = 403, description = "`FORBIDDEN_DETAIL`: the caller is a machine principal, or a system admin stopped at someone else's personal context (the sentence share and unshare give there, naming the context's person)", body = ErrorBody),
        (status = 404, description = "Context not found, or the caller may not share it (uniform: no existence oracle)", body = ErrorBody),
    )
)]
pub async fn list_shares(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(context_id): Path<Uuid>,
) -> ApiResult<Json<Vec<ContextTeamShare>>> {
    context_service::list_shares(&state.pool, &auth.0, context_id)
        .await
        .map(Json)
}

/// Share a context with a team
#[utoipa::path(
    post,
    path = "/api/contexts/{id}/teams",
    tag = "Contexts",
    params(("id" = Uuid, Path, description = "Context ID")),
    security(("bearer_auth" = [])),
    request_body = ShareContextRequest,
    responses(
        (status = 200, description = "Context shared (or idempotent no-op)", body = ShareContextOutcome),
        (status = 403, description = "Caller may not share this context into this team (a system admin refused because the context or the team is someone else's personal space is told so: `FORBIDDEN_DETAIL`, naming it and its person's handle); or the caller is a machine principal (`FORBIDDEN_DETAIL`: this action is not available to a machine principal)", body = ErrorBody),
    )
)]
pub async fn share_team(
    State(state): State<AppState>,
    auth: AuthUser,
    RequestSurface(surface): RequestSurface,
    Path(context_id): Path<Uuid>,
    Json(body): Json<ShareContextRequest>,
) -> ApiResult<Json<ShareContextOutcome>> {
    let outcome = context_service::share(&state.pool, &auth.0, context_id, &body, surface).await?;
    Ok(Json(outcome))
}

/// Stop sharing a context with a team
#[utoipa::path(
    delete,
    path = "/api/contexts/{id}/teams/{team_id}",
    tag = "Contexts",
    params(
        ("id" = Uuid, Path, description = "Context ID"),
        ("team_id" = Uuid, Path, description = "Team ID to unshare"),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Context unshared (or no-op)", body = UnshareContextOutcome),
        (status = 403, description = "Caller may not unshare this context from this team (a system admin refused because the context or the team is someone else's personal space is told so: `FORBIDDEN_DETAIL`, naming it and its person's handle); or the caller is a machine principal (`FORBIDDEN_DETAIL`: this action is not available to a machine principal)", body = ErrorBody),
    )
)]
pub async fn unshare_team(
    State(state): State<AppState>,
    auth: AuthUser,
    RequestSurface(surface): RequestSurface,
    Path((context_id, team_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<UnshareContextOutcome>> {
    let outcome =
        context_service::unshare(&state.pool, &auth.0, context_id, team_id, surface).await?;
    Ok(Json(outcome))
}

/// Reassign a context to another owner
#[utoipa::path(
    post,
    path = "/api/contexts/{id}/reassign",
    tag = "Contexts",
    params(("id" = Uuid, Path, description = "Context ID")),
    security(("bearer_auth" = [])),
    request_body = ReassignContextRequest,
    responses(
        (status = 200, description = "Context ownership transferred (or idempotent no-op)", body = ReassignContextOutcome),
        (status = 403, description = "Caller may not transfer this context to this team (a system admin refused because the context or the team is someone else's personal space is told so: `FORBIDDEN_DETAIL`, naming it and its person's handle); or the caller is a machine principal (`FORBIDDEN_DETAIL`: this action is not available to a machine principal)", body = ErrorBody),
        (status = 404, description = "Context or team not found"),
        (status = 409, description = "Target team already owns a context with this slug"),
    )
)]
pub async fn reassign(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(context_id): Path<Uuid>,
    Json(body): Json<ReassignContextRequest>,
) -> ApiResult<Json<ReassignContextOutcome>> {
    let outcome =
        context_service::reassign(&state.pool, &auth.0, context_id, body.to_team_id).await?;
    Ok(Json(outcome))
}

/// Rename a context
#[utoipa::path(
    post,
    path = "/api/contexts/{id}/rename",
    tag = "Contexts",
    params(("id" = Uuid, Path, description = "Context ID")),
    security(("bearer_auth" = [])),
    request_body = RenameContextRequest,
    responses(
        (status = 200, description = "Context renamed (or idempotent no-op when the canonical name already matched)", body = RenameContextOutcome),
        (status = 400, description = "The name derives an empty slug (empty, whitespace-only, or no sluggifiable characters)"),
        (status = 403, description = "Caller may read but not administer this context; or a system admin on someone else's personal context (`FORBIDDEN_DETAIL`: this context is @handle's personal space; the admin arm does not reach it)", body = ErrorBody),
        (status = 404, description = "Context not found (uniform — no existence oracle for a caller who cannot see it)"),
        (status = 409, description = "Another context under the same owner already holds the derived slug"),
    )
)]
pub async fn rename(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(context_id): Path<Uuid>,
    Json(body): Json<RenameContextRequest>,
) -> ApiResult<Json<RenameContextOutcome>> {
    let outcome = context_service::rename(&state.pool, &auth.0, context_id, &body.name).await?;
    Ok(Json(outcome))
}

// ─────────────────────────────────────────────────────────────────────────────
// Context orientation reads (spec §3.7, T8) — the region-level view of a context.
//
// The peer of the cognitive-map orientation reads —
// `/api/cognitive-maps/{id}/{shape,region-metrics,materialize,materialize-delta,analytics}` — and
// deliberately the SAME wire types: a region row carries nothing cogmap-specific, so
// `CogmapRegionRow` describes a context's region exactly as well (the `cogmap_*` naming goes away at
// M3, not the shape).
//
// Every gate lives in the SQL (`anchor_readable_by_profile` → `context_readable_by_profile`), so a
// caller who cannot read the context gets `emptiness: unreadable_or_absent` rather than a 403 — an
// arm that collapses "denied" and "does not exist" and discloses neither the population nor the
// clock, so it is still no existence oracle.

/// Read a context's shape
#[utoipa::path(
    get,
    operation_id = "context_shape",
    path = "/api/contexts/{id}/shape",
    tag = "Contexts",
    params(
        ("id" = Uuid, Path, description = "Context ID"),
        ("lens" = Option<Uuid>, Query, description = "Optional lens filter; omit for all lenses"),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The context's materialized regions (surface tier), most salient first, wrapped in an envelope whose `emptiness` names why an empty answer is empty", body = AnchorShape),
        (status = 401, description = "Unauthorized", body = temper_services::error::ErrorBody),
    )
)]
pub async fn shape(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(context_id): Path<Uuid>,
    Query(q): Query<ContextShapeQuery>,
) -> ApiResult<Json<AnchorShape>> {
    temper_services::backend::substrate_read::anchor_shape_select(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        HomeAnchor::Context(ContextId::from(context_id)),
        q.lens,
    )
    .await
    .map(Json)
}

/// Read per-region metrics for a context
#[utoipa::path(
    get,
    operation_id = "context_region_metrics",
    path = "/api/contexts/{id}/region-metrics",
    tag = "Contexts",
    params(
        ("id" = Uuid, Path, description = "Context ID"),
        ("lens" = Option<Uuid>, Query, description = "Optional lens filter; omit for all lenses"),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Per-region analytics-tier scalar metrics for the context", body = Vec<CogmapRegionMetricsRow>),
        (status = 401, description = "Unauthorized", body = temper_services::error::ErrorBody),
    )
)]
pub async fn region_metrics(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(context_id): Path<Uuid>,
    Query(q): Query<ContextShapeQuery>,
) -> ApiResult<Json<Vec<CogmapRegionMetricsRow>>> {
    temper_services::backend::substrate_read::anchor_region_metrics_select(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        HomeAnchor::Context(ContextId::from(context_id)),
        q.lens,
    )
    .await
    .map(Json)
}

/// Read formation drift since a context's last materialize
///
/// The read peer of `POST /api/contexts/{id}/materialize`: T8 gave a context the ability to
/// materialize but not the ability to be asked when that last happened.
///
/// Deny is 404 here, not an empty envelope — the posture of `/shape` next door does NOT travel to
/// this route. Absent and unreadable are collapsed, so it is still no existence oracle.
#[utoipa::path(
    get,
    operation_id = "context_materialize_delta",
    path = "/api/contexts/{id}/materialize-delta",
    tag = "Contexts",
    params(
        ("id" = Uuid, Path, description = "Context ID"),
        ("threshold" = Option<i64>, Query, description = "Materialize threshold to gate on (default applies when omitted)"),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The materialize delta since the context's last materialize", body = MaterializeDelta),
        (status = 404, description = "Context not found, or not readable by the caller (uniform — no existence oracle)"),
    )
)]
pub async fn materialize_delta(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(context_id): Path<Uuid>,
    Query(q): Query<ContextMaterializeDeltaQuery>,
) -> ApiResult<Json<MaterializeDelta>> {
    let delta = materialize_service::materialize_delta(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        HomeAnchor::Context(ContextId::from(context_id)),
        q.threshold,
    )
    .await?;
    Ok(Json(delta))
}

/// Materialize a context's regions
#[utoipa::path(
    post,
    operation_id = "context_materialize",
    path = "/api/contexts/{id}/materialize",
    tag = "Contexts",
    params(("id" = Uuid, Path, description = "Context ID")),
    security(("bearer_auth" = [])),
    request_body = MaterializeRequest,
    responses(
        (status = 200, description = "Materialize ran (over threshold) or was a no-op (below)", body = MaterializeAck),
        (status = 403, description = "Caller cannot author (write) this context"),
        (status = 404, description = "Context not found (uniform — no existence oracle)"),
    )
)]
pub async fn materialize(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Path(context_id): Path<Uuid>,
    Json(req): Json<MaterializeRequest>,
) -> ApiResult<Json<MaterializeAck>> {
    // Auth-before-write + the threshold gate live inside DbBackend::materialize_on_threshold, which is
    // anchor-generic — the context arm gates on `context_authorable_by_profile` and materializes under
    // `workflow-default`. Just dispatch.
    let cmd = MaterializeOnThreshold {
        anchor: HomeAnchor::Context(ContextId::from(context_id)),
        threshold: req.threshold,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    let out = backend
        .materialize_on_threshold(cmd)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(out.value))
}

/// Read a context's analytics
///
/// The last asymmetric row of the anchor read surface: `shape`, `region-metrics`,
/// `materialize-delta` and `materialize` were already symmetric across the two anchor kinds and
/// `analytics` was cogmap-only.
///
/// **Three fields, not the five of `/api/cognitive-maps/{id}/analytics`.** A context has no charter
/// resource and no regulation set, so `telos_resource_id` and `regulation` would be null peer fields
/// reporting "nothing found" about two things that cannot exist. The shape difference is the answer,
/// not a gap in it.
///
/// Deny is 404 here, matching the cogmap peer and `materialize-delta` next door — NOT the 200-with-
/// `emptiness` posture of `/shape`. Absent and unreadable are collapsed (the SQL yields zero rows for
/// both), so it is still no existence oracle.
#[utoipa::path(
    get,
    operation_id = "context_analytics",
    path = "/api/contexts/{id}/analytics",
    tag = "Contexts",
    params(("id" = Uuid, Path, description = "Context ID")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Context-level staleness: when the shape was last materialized, the latest readable touch, and whether the read is stale", body = CogmapStaleness),
        (status = 404, description = "Context not found, or not readable by the caller (uniform — no existence oracle)"),
        (status = 401, description = "Unauthorized", body = temper_services::error::ErrorBody),
    )
)]
pub async fn analytics(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(context_id): Path<Uuid>,
) -> ApiResult<Json<CogmapStaleness>> {
    temper_services::backend::substrate_read::context_analytics_select(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        context_id,
    )
    .await?
    .map(Json)
    .ok_or_else(|| ApiError::NotFound("context not found or not readable".to_string()))
}
