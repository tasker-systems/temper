use axum::extract::{Path, State};
use axum::Json;
use uuid::Uuid;

use crate::middleware::auth::AnyPrincipal;
use crate::middleware::surface::RequestSurface;
use temper_core::types::ids::EdgeId;
use temper_core::types::lineage::ResourceLineage;
use temper_core::types::query_params::{ConnectionsQuery, LineageQuery};
use temper_core::types::relationship_requests::{
    AssertRelationshipRequest, FoldRelationshipRequest, RelationshipAck, RetypeRelationshipRequest,
    ReweightRelationshipRequest,
};
use temper_services::backend::DbBackend;
use temper_services::commands::{
    AssertRelationship, FoldRelationship, RetypeRelationship, ReweightRelationship,
};
use temper_services::error::{ApiError, ApiResult, ErrorBody};
use temper_services::services::{edge_service, lineage_service};
use temper_services::state::AppState;
use temper_workflow::types::graph::{GraphEdgeRow, ResourceConnections};

// ─── Handlers ────────────────────────────────────────────────────────────────

/// List a resource's relationships
#[utoipa::path(
    get,
    operation_id = "list_resource_edges",
    path = "/api/resources/{id}/edges",
    tag = "Resources",
    params(("id" = Uuid, Path, description = "Resource ID")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Resource edges", body = Vec<GraphEdgeRow>),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
    )
)]
pub async fn list(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(resource_id): Path<Uuid>,
) -> ApiResult<Json<Vec<GraphEdgeRow>>> {
    edge_service::list_resource_edges(&state.pool, auth.0.profile().id, resource_id)
        .await
        .map(Json)
}

/// Trace a resource's derivation lineage
#[utoipa::path(
    get,
    operation_id = "resource_lineage",
    path = "/api/resources/{id}/lineage",
    tag = "Resources",
    params(("id" = Uuid, Path, description = "Resource ID"), LineageQuery),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Bidirectional derived_from lineage", body = ResourceLineage),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
    )
)]
pub async fn lineage(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(resource_id): Path<Uuid>,
    axum::extract::Query(q): axum::extract::Query<LineageQuery>,
) -> ApiResult<Json<ResourceLineage>> {
    let depth = q.depth.unwrap_or(16).clamp(1, 64);
    lineage_service::resource_lineage(&state.pool, auth.0.profile().id, resource_id, depth)
        .await
        .map(Json)
}

/// List a resource's relationships, bounded, with the filtered total stated
///
/// The additive sibling of [`list`] — the same gate and the same rows under a server-side
/// limit, plus the denominator the panel states. The incumbent endpoint is untouched. Pages
/// continue by keyset: pass the answer's `next` back as `after` until `next` is null.
#[utoipa::path(
    get,
    operation_id = "list_resource_connections",
    path = "/api/resources/{id}/connections",
    tag = "Resources",
    params(("id" = Uuid, Path, description = "Resource ID"), ConnectionsQuery),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Bounded resource connections", body = ResourceConnections),
        (status = 400, description = "`after` is not a position this read issued", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
    )
)]
pub async fn list_connections(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(resource_id): Path<Uuid>,
    axum::extract::Query(q): axum::extract::Query<ConnectionsQuery>,
) -> ApiResult<Json<ResourceConnections>> {
    // Default + clamp here, as `lineage` does below: the caller names a ceiling, the read
    // reports what actually ran — `limit` in the envelope echoes the applied value.
    let limit = i64::from(q.limit.unwrap_or(50).clamp(1, 200));
    edge_service::list_resource_connections(
        &state.pool,
        auth.0.profile().id,
        resource_id,
        limit,
        q.after.as_deref(),
    )
    .await
    .map(Json)
}

/// Assert a relationship between resources
#[utoipa::path(
    post,
    path = "/api/relationships",
    tag = "Relationships",
    security(("bearer_auth" = [])),
    request_body = AssertRelationshipRequest,
    responses(
        (status = 200, description = "Relationship asserted", body = RelationshipAck),
        (status = 400, description = "Invalid label or payload", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "Cannot modify source resource", body = ErrorBody),
        (status = 404, description = "Source resource not found", body = ErrorBody),
        (status = 410, description = "The source resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 403. An erased target is never a 410: it answers 404", body = ErrorBody),
    )
)]
pub async fn assert(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Json(req): Json<AssertRelationshipRequest>,
) -> ApiResult<Json<RelationshipAck>> {
    let act = req.act.into_act_context().map_err(ApiError::from)?;
    let cmd = AssertRelationship {
        source: req.source,
        target: req.target,
        target_table: req.target_table,
        edge_kind: req.edge_kind,
        polarity: req.polarity,
        label: req.label,
        weight: req.weight,
        act,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    let out = backend
        .assert_relationship(cmd)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(RelationshipAck {
        edge_handle: Uuid::from(out.value),
    }))
}

/// Change a relationship's type
#[utoipa::path(
    post,
    path = "/api/relationships/{edge_handle}/retype",
    tag = "Relationships",
    params(("edge_handle" = Uuid, Path, description = "Relationship edge handle")),
    security(("bearer_auth" = [])),
    request_body = RetypeRelationshipRequest,
    responses(
        (status = 200, description = "Relationship retyped", body = RelationshipAck),
        (status = 400, description = "Invalid payload", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "You can see the relationship but cannot modify its source resource or author into its home", body = ErrorBody),
        (status = 404, description = "Relationship not found, folded, or not visible to you: one answer for all three", body = ErrorBody),
        (status = 410, description = "The relationship's source resource was erased while this request was in flight (code RESOURCE_ERASED), answered to a caller who held standing on it. Reachable only when an erasure commits during the request: the erasure folds every relationship touching the resource, so a later request answers 404, as does any request from a caller who cannot see the relationship", body = ErrorBody),
    )
)]
pub async fn retype(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Path(edge_handle): Path<Uuid>,
    Json(req): Json<RetypeRelationshipRequest>,
) -> ApiResult<Json<RelationshipAck>> {
    let act = req.act.into_act_context().map_err(ApiError::from)?;
    let cmd = RetypeRelationship {
        edge_handle: EdgeId::from(edge_handle),
        edge_kind: req.edge_kind,
        polarity: req.polarity,
        act,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    let out = backend
        .retype_relationship(cmd)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(RelationshipAck {
        edge_handle: Uuid::from(out.value),
    }))
}

/// Change a relationship's weight
#[utoipa::path(
    post,
    path = "/api/relationships/{edge_handle}/reweight",
    tag = "Relationships",
    params(("edge_handle" = Uuid, Path, description = "Relationship edge handle")),
    security(("bearer_auth" = [])),
    request_body = ReweightRelationshipRequest,
    responses(
        (status = 200, description = "Relationship reweighted", body = RelationshipAck),
        (status = 400, description = "Invalid payload", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "You can see the relationship but cannot modify its source resource or author into its home", body = ErrorBody),
        (status = 404, description = "Relationship not found, folded, or not visible to you: one answer for all three", body = ErrorBody),
        (status = 410, description = "The relationship's source resource was erased while this request was in flight (code RESOURCE_ERASED), answered to a caller who held standing on it. Reachable only when an erasure commits during the request: the erasure folds every relationship touching the resource, so a later request answers 404, as does any request from a caller who cannot see the relationship", body = ErrorBody),
    )
)]
pub async fn reweight(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Path(edge_handle): Path<Uuid>,
    Json(req): Json<ReweightRelationshipRequest>,
) -> ApiResult<Json<RelationshipAck>> {
    let act = req.act.into_act_context().map_err(ApiError::from)?;
    let cmd = ReweightRelationship {
        edge_handle: EdgeId::from(edge_handle),
        weight: req.weight,
        act,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    let out = backend
        .reweight_relationship(cmd)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(RelationshipAck {
        edge_handle: Uuid::from(out.value),
    }))
}

/// Fold a relationship
#[utoipa::path(
    post,
    path = "/api/relationships/{edge_handle}/fold",
    tag = "Relationships",
    params(("edge_handle" = Uuid, Path, description = "Relationship edge handle")),
    security(("bearer_auth" = [])),
    request_body = FoldRelationshipRequest,
    responses(
        (status = 200, description = "Relationship folded", body = RelationshipAck),
        (status = 400, description = "Invalid payload", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "You can see the relationship but cannot modify its source resource or author into its home", body = ErrorBody),
        (status = 404, description = "Relationship not found, folded, or not visible to you: one answer for all three", body = ErrorBody),
        (status = 410, description = "The relationship's source resource was erased while this request was in flight (code RESOURCE_ERASED), answered to a caller who held standing on it. Reachable only when an erasure commits during the request: the erasure folds every relationship touching the resource, so a later request answers 404, as does any request from a caller who cannot see the relationship", body = ErrorBody),
    )
)]
pub async fn fold(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Path(edge_handle): Path<Uuid>,
    Json(req): Json<FoldRelationshipRequest>,
) -> ApiResult<Json<RelationshipAck>> {
    let act = req.act.into_act_context().map_err(ApiError::from)?;
    let cmd = FoldRelationship {
        edge_handle: EdgeId::from(edge_handle),
        reason: req.reason,
        act,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    let out = backend
        .fold_relationship(cmd)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(RelationshipAck {
        edge_handle: Uuid::from(out.value),
    }))
}
