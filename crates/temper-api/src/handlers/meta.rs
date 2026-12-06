use axum::extract::{Path, State};
use axum::Json;
use uuid::Uuid;

use crate::middleware::auth::AnyPrincipal;
use crate::middleware::surface::RequestSurface;
use temper_services::backend::DbBackend;
use temper_services::error::{ApiError, ApiResult, ErrorBody};
use temper_services::state::AppState;

use temper_core::types::ids::{ProfileId, ResourceId};
use temper_core::types::resource_view::ResourceView;
use temper_services::commands::UpdateResource;
use temper_workflow::types::managed_meta::MetaUpdatePayload;

/// Read a resource's frontmatter
#[utoipa::path(
    get,
    path = "/api/resources/{id}/meta",
    tag = "Meta",
    params(("id" = Uuid, Path, description = "Resource ID")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The resource with both metadata tiers filled", body = ResourceView),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 410, description = "The resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 404", body = ErrorBody),
    )
)]
pub async fn get_meta(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(resource_id): Path<Uuid>,
) -> ApiResult<Json<ResourceView>> {
    temper_services::backend::substrate_read::get_meta_select(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        ResourceId::from(resource_id),
    )
    .await
    .map(Json)
}

/// Replace a resource's frontmatter
#[utoipa::path(
    put,
    path = "/api/resources/{id}/meta",
    tag = "Meta",
    params(("id" = Uuid, Path, description = "Resource ID")),
    security(("bearer_auth" = [])),
    request_body = MetaUpdatePayload,
    responses(
        (status = 200, description = "Updated resource", body = ResourceView),
        (status = 400, description = "Bad request, including a malformed `expect` (code BAD_REQUEST) or a precondition header this route does not honour (code PRECONDITION_NOT_HONOURED)", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "Forbidden", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 410, description = "The resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 403", body = ErrorBody),
        (status = 412, description = "An `expect` did not hold (code PRECONDITION_FAILED); nothing was written, and `error.precondition` lists each failed key with its current value", body = ErrorBody),
        (status = 429, description = "Too many resource write requests: this principal's budget is spent (per-principal budget configured by the operator; default unlimited)", body = ErrorBody),
    )
)]
pub async fn update_meta(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Path(resource_id): Path<Uuid>,
    Json(payload): Json<MetaUpdatePayload>,
) -> ApiResult<Json<ResourceView>> {
    let act = payload.act.into_act_context().map_err(ApiError::from)?;
    let cmd = UpdateResource {
        // `PUT /meta`'s expectation has no `body` member (an unknown member is a `422`), and
        // this route honours no `If-Match`: the layer refuses it before the handler runs.
        expect: payload.expect.map(Into::into),
        if_match: None,
        resource: ResourceId::from(resource_id),
        // Meta-only path is Property-only (Fork 2): identity changes go through
        // the full update path, never the /meta endpoint.
        title: None,
        slug: None,
        body: None,
        managed_meta: Some(payload.managed_meta),
        open_meta: Some(payload.open_meta),
        // PUT /meta writes only the keys it names, in either tier (an open key set to `null`
        // unsets it); it never replaces a tier wholesale. What distinguishes it from PATCH is
        // that it carries meta and nothing else, so the additive channel belongs on PATCH.
        open_meta_add: None,
        // Meta-only path is Property-only (Fork 2); the goal edge (relationship-fated) is not a
        // property and travels via the full update path, never the /meta endpoint.
        goal: None,
        move_to: None,
        context_ref: None,
        act,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    let out = backend.update_resource(cmd).await.map_err(ApiError::from)?;
    // The trait's `ResourceView` IS this endpoint's response — no narrowing, and the same shape
    // `GET /api/resources/{id}/meta` above answers in.
    Ok(Json(out.value))
}
