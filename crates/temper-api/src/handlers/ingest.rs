use axum::extract::{Path, State};
use axum::Json;
use uuid::Uuid;

use crate::middleware::auth::AnyPrincipal;
use crate::middleware::surface::RequestSurface;
use temper_services::backend::DbBackend;
use temper_services::error::{ApiError, ApiResult, ErrorBody};
use temper_services::state::AppState;

use temper_core::context_ref::parse_context_ref;
use temper_core::types::home::HomeAnchor;
use temper_core::types::ids::{CogmapId, ProfileId, ResourceId};
use temper_core::types::ingest::IngestCreateResponse;
use temper_core::types::ingest::IngestPayload;
use temper_core::types::resource_view::ResourceView;
use temper_services::commands::{BodyUpdate, CreateResource, UpdateResource};
use temper_workflow::types::managed_meta::ManagedMeta;

/// Begin a segmented ingest
#[utoipa::path(
    post,
    operation_id = "create_ingest",
    path = "/api/ingest",
    tag = "Ingest",
    security(("bearer_auth" = [])),
    request_body = IngestPayload,
    responses(
        (status = 200, description = "Resource created (or existing on dedup); a SegmentedBeginResponse when the payload set `segmented`", body = IngestCreateResponse),
        (status = 400, description = "Invalid payload"),
        (status = 403, description = "Caller cannot author into the home context or cognitive map; or a segmented idempotent replay names a resource the caller can no longer modify (e.g. since deleted)", body = ErrorBody),
        (status = 404, description = "Context not found; or a one-shot idempotent replay names a resource that has since been deleted (or erased, to a caller who never held it)"),
        (status = 410, description = "An idempotent replay names a resource that has since been erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 404 (one-shot) or 403 (segmented)", body = ErrorBody),
        (status = 429, description = "Too many ingest requests: this principal's budget is spent (per-principal budget configured by the operator; default unlimited)", body = ErrorBody),
    )
)]
pub async fn create(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Json(payload): Json<IngestPayload>,
) -> ApiResult<Json<IngestCreateResponse>> {
    let profile_id = ProfileId::from(auth.0.profile().id);
    temper_services::backend::write_request::check_ingest_payload(&payload)?;
    // Segmented-begin metadata is consumed AFTER create lands block 0 (below); take it now so the
    // rest of the function can move `payload` field-by-field into the CreateResource command.
    let segmented = payload.segmented.clone();

    // Resolve the home anchor — exactly one of a cognitive map or a context. A payload naming
    // both was refused above; with `home_cogmap_id` set, `context_ref` is empty.
    let home = match payload.home_cogmap_id {
        Some(map) => {
            // Auth before writes still runs, one layer down: `DbBackend::create_resource`'s F1 gate
            // (`check_cogmap_authorable`) is the ENFORCING copy on the shared write path and denies
            // before any home row is written. The redundant fast-fail pre-check that used to sit
            // here was removed with its MCP twin — holding only a `bool`, it could render nothing
            // but a message-less `403`, which shadowed the gate's own refusal on the most-used path
            // into a map. See `db_backend::cogmap_authorship_refusal` for what it was shadowing.
            HomeAnchor::Cogmap(CogmapId::from(map))
        }
        None => {
            // Parse the context ref string (UUID or @owner/slug). Bare names are rejected with 400.
            let cref = parse_context_ref(&payload.context_ref)
                .map_err(|e| ApiError::BadRequest(e.to_string()))?;
            // Resolve to a ContextId, visibility-gated to the calling principal.
            let context = temper_services::services::context_service::resolve_context_ref(
                &state.pool,
                profile_id,
                &cref,
            )
            .await?;
            HomeAnchor::Context(context)
        }
    };

    // Convert IngestPayload's Option<Value> managed_meta to typed ManagedMeta.
    // Parse failures (malformed JSON for ManagedMeta shape) surface as BadRequest.
    let managed_meta: ManagedMeta = match payload.managed_meta {
        Some(v) => serde_json::from_value(v).map_err(|e| {
            ApiError::BadRequest(format!(
                "invalid managed_meta: {e}. managed_meta is a closed vocabulary; \
                 caller-defined keys belong in open_meta"
            ))
        })?,
        None => ManagedMeta::default(),
    };

    let body = if payload.content.is_empty() {
        None
    } else {
        Some(BodyUpdate {
            content: payload.content,
            // Create passes chunks/hash separately on CreateResource (below), so the
            // BodyUpdate carries only content + provenance sources here.
            content_hash: None,
            chunks_packed: None,
            sources: payload.sources,
            // Ingest create writes a single body block; per-block addressing is the PATCH surface.
            content_block: None,
        })
    };

    let act = payload.act.into_act_context().map_err(ApiError::from)?;

    let cmd = CreateResource {
        idempotency_key: payload.idempotency_key,
        home,
        doctype: payload.doc_type_name,
        // Slug is §7-dissolved (never stored; addressing is trailing-UUID-only), so it is
        // NOT a caller input — always derived from the title. (issue #307 Bug 2)
        slug: temper_workflow::operations::sluggify(&payload.title),
        title: payload.title,
        body,
        managed_meta,
        open_meta: payload.open_meta,
        // First-class goal link: the CLI/MCP resolved `--goal <ref>` to this id client-side; the
        // backend projects the live `advances`→goal edge after create.
        goal: payload.goal.map(ResourceId::from),
        origin_uri: Some(payload.origin_uri),
        chunks_packed: payload.chunks_packed,
        content_hash: payload.content_hash,
        act,
        origin: surface,
    };

    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);

    let Some(seg) = segmented else {
        // Unchanged one-shot path — no new round-trips, no regression (design §5/§13).
        let out = backend.create_resource(cmd).await.map_err(ApiError::from)?;
        // The trait's `ResourceView` IS this endpoint's response — no narrowing.
        return Ok(Json(IngestCreateResponse::OneShot(Box::new(out.value))));
    };

    // Segmented begin is ONE command: create block 0, record the source row, read the landed set.
    // The handler dispatches; it does not compose.
    let out = backend
        .begin_segmented_ingest(cmd, seg)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(IngestCreateResponse::Segmented(out.value)))
}

/// Update an in-progress ingest
#[utoipa::path(
    put,
    operation_id = "update_ingest",
    path = "/api/ingest/{id}",
    tag = "Ingest",
    params(("id" = Uuid, Path, description = "Resource ID")),
    security(("bearer_auth" = [])),
    request_body = IngestPayload,
    responses(
        (status = 200, description = "Resource updated", body = ResourceView),
        (status = 400, description = "Invalid payload"),
        (status = 403, description = "Caller cannot modify this resource", body = ErrorBody),
        (status = 404, description = "Resource not found"),
        (status = 410, description = "The resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 403", body = ErrorBody),
        (status = 429, description = "Too many ingest requests: this principal's budget is spent (per-principal budget configured by the operator; default unlimited)", body = ErrorBody),
    )
)]
pub async fn update(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Path(resource_id): Path<Uuid>,
    Json(payload): Json<IngestPayload>,
) -> ApiResult<Json<ResourceView>> {
    // Convert IngestPayload's Option<Value> managed_meta to typed ManagedMeta.
    let managed_meta: Option<ManagedMeta> = match payload.managed_meta {
        Some(v) => Some(serde_json::from_value(v).map_err(|e| {
            ApiError::BadRequest(format!(
                "invalid managed_meta: {e}. managed_meta is a closed vocabulary; \
                 caller-defined keys belong in open_meta"
            ))
        })?),
        None => None,
    };

    let body = if payload.content.is_empty() {
        None
    } else {
        Some(BodyUpdate {
            content: payload.content,
            // Forward caller-supplied pre-computed chunks so the translator
            // skips prepare_body_trio (and the ONNX pipeline) when they are
            // present. Matches the short-circuit in ingest_service::update.
            content_hash: payload.content_hash,
            chunks_packed: payload.chunks_packed,
            sources: payload.sources,
            // Ingest update revises the resource's sole body block; per-block addressing is the PATCH surface.
            content_block: None,
        })
    };

    let act = payload.act.into_act_context().map_err(ApiError::from)?;
    let cmd = UpdateResource {
        expect: None,
        if_match: None,
        resource: ResourceId::from(resource_id),
        title: None,
        slug: None,
        body,
        managed_meta,
        open_meta: payload.open_meta,
        // Ingest carries no additive open-tier channel: it is a whole-document write, and the
        // add semantics exist for the incremental PATCH surface (`--tags`) where "keep what is
        // already there" is the caller's intent. Re-ingesting a document states it in full.
        open_meta_add: None,
        // The ingest update path revises body/chunks only; goal links travel via the PATCH
        // (`/api/resources/{id}`) surface, so nothing to project here.
        goal: None,
        move_to: None,
        context_ref: None,
        act,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    let out = backend.update_resource(cmd).await.map_err(ApiError::from)?;
    Ok(Json(out.value))
}
