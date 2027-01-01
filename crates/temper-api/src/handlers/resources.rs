use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use temper_telemetry::ResponseRows;
use uuid::Uuid;

use crate::middleware::auth::{AnyPrincipal, AuthUser};
use crate::middleware::surface::RequestSurface;
use temper_services::backend::DbBackend;
use temper_services::error::{ApiError, ApiResult, ErrorBody};
use temper_services::services::resource_service::{
    ResourceAnnotateRequest, ResourceCreateRequest, ResourceListParams, ResourceListResponse,
    ResourceUpdateRequest,
};
use temper_services::services::{access_service, context_service};
use temper_services::state::AppState;

use temper_core::context_ref::ContextRef;
use temper_core::types::cognitive_maps::{
    GrantCapabilityRequest, GrantOutcome, RevokeCapabilityRequest, RevokeOutcome,
};
use temper_core::types::home::HomeAnchor;
use temper_core::types::ids::{ProfileId, ResourceId};
use temper_core::types::provenance::{BlockProvenanceRow, BlockRead};
use temper_core::types::query_params::ResourceShowQuery;
use temper_core::types::resource_grant::{ResourceGrantBody, ResourceRevokeBody};
use temper_core::types::resource_view::ResourceView;
use temper_services::commands::{CreateResource, DeleteResource};
use temper_workflow::types::managed_meta::ManagedMeta;
use temper_workflow::types::resource::{ContentResponse, DeleteResponse};

// This endpoint used to answer in `oneOf<ResourceListResponse, ResourceMetaListResponse>`,
// selected by `?meta_only=true`: two envelopes over two row types, so a generated client had a
// union to discriminate and an agent had two shapes to learn. `?sections=` replaces it — the
// caller varies which *parts* of `ResourceView` are filled, never which type comes back. The
// `ListResourcesResponse` enum, its `untagged` serde impl and its hand-written `IntoResponse`
// are gone with it; `ResourceListResponse` is a plain `Json` return like every other read here.
/// List resources you can see
///
/// Answers with one response type, unconditionally. Use `sections` to vary which parts of each resource are filled — the type you receive never changes.
#[utoipa::path(
    get,
    operation_id = "list_resources",
    path = "/api/resources",
    tag = "Resources",
    params(ResourceListParams),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Paginated list of visible resources with facets and paging state", body = ResourceListResponse),
        (status = 400, description = "Unknown section name", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 429, description = "Too many list requests: this principal's budget is spent (per-principal budget configured by the operator; default unlimited)", body = ErrorBody),
    )
)]
pub async fn list(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Query(params): Query<ResourceListParams>,
) -> ApiResult<(Extension<ResponseRows>, Json<ResourceListResponse>)> {
    // `sections` is parsed inside `list_select`, not here: MCP and any other in-process caller
    // reach that function directly, and a vocabulary parsed at one door is one the others lack.
    let response = temper_services::backend::substrate_read::list_select(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        params,
    )
    .await?;
    // The root span records the row count from this extension; see `ResponseRows`.
    let rows = ResponseRows(response.rows.len() as u64);
    Ok((Extension(rows), Json(response)))
}

/// Get one resource
#[utoipa::path(
    get,
    operation_id = "get_resource",
    path = "/api/resources/{id}",
    tag = "Resources",
    params(
        ("id" = Uuid, Path, description = "Resource ID"),
        ("sections" = Option<String>, Query, description = "Comma-separated extra sections to fill on the view (kebab-case); `open-meta` is always included, `embedding-status` is the additive one"),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Resource plus both metadata tiers, and `reach`: how the caller reaches it (`membership`, or `public_within` when the caller reads it only through public_within)", body = ResourceView),
        (status = 400, description = "Unknown section name", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 410, description = "The resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 404", body = ErrorBody),
    )
)]
pub async fn get(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(resource_id): Path<Uuid>,
    Query(query): Query<ResourceShowQuery>,
) -> ApiResult<Json<ResourceView>> {
    use std::collections::BTreeSet;

    use temper_core::types::resource_view::{ResourceSection, SectionSet};

    // `open-meta` is the baseline this door has always filled (the managed tier is not a
    // section — it is always present on a view). Requested sections union onto it, so the
    // no-query case answers with the exact pre-`sections` shape — the one
    // `show_and_single_row_list_agree_when_body_excluded` holds in place — while
    // `?sections=embedding-status` (B1) carries the derived field on the row the gate
    // already admitted, replacing the standalone status route that read could not keep.
    let mut names: BTreeSet<ResourceSection> = BTreeSet::new();
    names.insert(ResourceSection::OpenMeta);
    if let Some(csv) = query.sections.as_deref() {
        // The show door parses against ITS accepted set: `edges` is not one — edges are
        // fetched alongside a view, never carried on it, so accepting the word was
        // answering 200 with less than was asked for (the accept-and-ignore shape the
        // LIST door's ruling refuses; residual SEC-4 F3).
        let extra =
            SectionSet::parse_csv_accepting(csv, &ResourceSection::SHOW).map_err(ApiError::from)?;
        for section in ResourceSection::SHOW {
            if extra.contains(section) {
                names.insert(section);
            }
        }
    }
    let sections = SectionSet::from_iter(names);

    let view = temper_services::backend::substrate_read::show_view_with_reach_select(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        ResourceId::from(resource_id),
        &sections,
    )
    .await?;
    Ok(Json(view))
}

/// Read a resource's reconstituted content
#[utoipa::path(
    get,
    path = "/api/resources/{id}/content",
    tag = "Resources",
    params(("id" = Uuid, Path, description = "Resource ID")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The body as markdown, and its `body_token`. Byte-exact when the resource's `body_storage` is `verbatim`; a reconstruction from chunks when it is `derived`. Answers `Cache-Control: private`. An `If-None-Match` is ignored; this read never answers `304`.", body = ContentResponse,
            headers(("ETag" = String, description = "The `body_token` of `markdown`, quoted: a strong entity-tag"))),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 410, description = "The resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 404", body = ErrorBody),
    )
)]
pub async fn get_content(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(resource_id): Path<Uuid>,
) -> ApiResult<impl axum::response::IntoResponse> {
    let content = temper_services::backend::substrate_read::get_content_select(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        ResourceId::from(resource_id),
    )
    .await?;
    Ok((content_etag(&content), Json(content)))
}

/// The `ETag` of a `/content` answer: its `body_token`, quoted, strong. The one read that answers
/// an `ETag`; it is a convenience beside the field, which is authoritative. Valid as a strong tag
/// because every field of [`ContentResponse`] is a function of `markdown` and the URL. A refusal
/// answers no `ETag`, and this read never answers `304`: an `If-None-Match` is ignored.
fn content_etag(content: &ContentResponse) -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    if let Some(token) = content.body_token.as_deref() {
        // A token is `bt1.` and base64url, always a valid header value; never panic on one.
        if let Ok(value) = axum::http::HeaderValue::from_str(&format!("\"{token}\"")) {
            headers.insert(axum::http::header::ETAG, value);
        }
    }
    // The answer is the caller's own read of a body it may read: never a shared cache's to keep.
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private"),
    );
    headers
}

/// Read a resource's block provenance
#[utoipa::path(
    get,
    path = "/api/resources/{id}/provenance",
    tag = "Resources",
    params(("id" = Uuid, Path, description = "Resource ID")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Itemized per-block provenance", body = Vec<BlockProvenanceRow>),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
    )
)]
pub async fn provenance(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path(resource_id): Path<Uuid>,
) -> ApiResult<Json<Vec<BlockProvenanceRow>>> {
    temper_services::backend::substrate_read::resource_block_provenance_select(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        resource_id,
    )
    .await
    .map(Json)
}

/// Read one content block by address (the three-state resolution)
///
/// The defined-dangling-state design: `200` the block is live (identity, chunk identities,
/// provenance), `410 Gone` the block is folded (the envelope carries its attribution history
/// and its gated successor dispositions), `404` absent. A home resource that was erased
/// answers `410` under the error envelope (`RESOURCE_ERASED`) to a caller who held it, and
/// `404` to everyone else. No redirect — successor names ride as
/// data inside the gated envelope, never as a Location the caller may not be authorized to
/// follow.
#[utoipa::path(
    get,
    operation_id = "read_block",
    path = "/api/resources/{id}/blocks/{block_id}",
    tag = "Resources",
    params(
        ("id" = Uuid, Path, description = "Resource ID"),
        ("block_id" = Uuid, Path, description = "Content block ID"),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The block resolves and is live", body = BlockRead),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 404, description = "No such block (or its home resource is not visible, or was erased and the caller never held it — indistinguishable, denying existence)", body = ErrorBody),
        // One 410, two bodies. utoipa keys responses by status, so the second body cannot be a
        // second entry; and a `oneOf` wrapper would move this response's schema off the pinned
        // `BlockRead` ref, which the openapi pin gate reads as a non-additive change. The folded
        // envelope stays the declared body; the erased-home case is named in the description.
        (status = 410, description = "The block is folded: state envelope with disposition and successors (body: BlockRead). Also answered when the block's home resource was erased (code RESOURCE_ERASED, body: ErrorBody) — only to a caller who held standing on that resource; everyone else gets 404", body = BlockRead),
    )
)]
pub async fn read_block(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    Path((resource_id, block_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<axum::response::Response> {
    let read = temper_services::backend::substrate_read::block_read_select(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        resource_id,
        block_id,
    )
    .await?;
    // The tri-state keeps its status contract (D-D3): `absent` never serializes here — it
    // renders the ordinary 404 face, the same dialect not-visible already arrived through.
    match read {
        BlockRead::Folded { .. } => {
            let mut response = axum::Json(read).into_response();
            *response.status_mut() = axum::http::StatusCode::GONE;
            Ok(response)
        }
        BlockRead::Absent { .. } => Err(ApiError::NotFound(format!(
            "content block {block_id} not found"
        ))),
        BlockRead::Live { .. } => Ok(axum::Json(read).into_response()),
    }
}

/// Attach provenance sources to a resource
#[utoipa::path(
    post,
    operation_id = "annotate_resource",
    path = "/api/resources/{id}/provenance",
    tag = "Resources",
    params(("id" = Uuid, Path, description = "Resource ID")),
    request_body = ResourceAnnotateRequest,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Annotated resource (unchanged body; new provenance rows recorded)", body = ResourceView),
        (status = 400, description = "No sources, or an invalid content_block", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "Forbidden", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 410, description = "The resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 403", body = ErrorBody),
    )
)]
pub async fn annotate(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Path(resource_id): Path<Uuid>,
    Json(req): Json<ResourceAnnotateRequest>,
) -> ApiResult<Json<ResourceView>> {
    use temper_services::commands::AnnotateResource;

    let act = req.act.into_act_context().map_err(ApiError::from)?;
    let cmd = AnnotateResource {
        resource: ResourceId::from(resource_id),
        sources: req.sources,
        content_block: req.content_block,
        act,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    let out = backend
        .annotate_resource(cmd)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(out.value))
}

/// The wire body of `POST /api/resources`: the request DTO plus a top-level `tags` shorthand.
///
/// `ResourceCreateRequest` ignores unknown keys. Clients send a top-level `tags`, so it is accepted
/// as shorthand for `open_meta.tags`: it is moved there before the create, and meets the same
/// open-tier gates (a misshapen value is a 400). A `null` reads as absent, as `Option` reads it,
/// so the create proceeds as if no `tags` were sent. Sending tags through both channels at once is
/// a 400, since neither could be chosen silently. Kept out of the DTO so
/// the OpenAPI document advertises one channel, `open_meta.tags`.
#[derive(serde::Deserialize)]
pub struct CreateBody {
    #[serde(flatten)]
    request: ResourceCreateRequest,
    #[serde(default)]
    tags: Option<serde_json::Value>,
}

impl CreateBody {
    fn into_request(self) -> Result<ResourceCreateRequest, ApiError> {
        let mut request = self.request;
        let Some(tags) = self.tags else {
            return Ok(request);
        };
        match request
            .open_meta
            .get_or_insert_with(|| serde_json::json!({}))
        {
            serde_json::Value::Object(open) if open.contains_key("tags") => {
                return Err(ApiError::BadRequest(
                    "`tags` was sent both top-level and as `open_meta.tags`; send it once"
                        .to_owned(),
                ));
            }
            serde_json::Value::Object(open) => {
                open.insert("tags".to_owned(), tags);
            }
            // A non-object `open_meta` is refused by the open-tier gate the create meets.
            _ => {}
        }
        Ok(request)
    }
}

/// Create a resource
#[utoipa::path(
    post,
    operation_id = "create_resource",
    path = "/api/resources",
    tag = "Resources",
    request_body = ResourceCreateRequest,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Created resource", body = ResourceView),
        (status = 400, description = "Unknown context or doc_type ID; an `open_meta` that is not an object, carries a recognized key with the wrong shape, or carries a `null` value; or `tags` sent both top-level (a shorthand for `open_meta.tags`) and inside `open_meta`", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "Caller can read the context but cannot author into it", body = ErrorBody),
        (status = 404, description = "Context not visible to profile; or an idempotent replay names a resource that has since been deleted (or erased, to a caller who never held it)", body = ErrorBody),
        (status = 409, description = "Conflict", body = ErrorBody),
        (status = 410, description = "An idempotent replay names a resource that has since been erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 404", body = ErrorBody),
    )
)]
pub async fn create(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Json(body): Json<CreateBody>,
) -> ApiResult<Json<ResourceView>> {
    let req = body.into_request()?;
    // Resolve the context UUID from the request — visibility-gated to the principal.
    // `ContextRef::Id` does the profile-visibility check without needing a name lookup.
    let context = context_service::resolve_context_ref(
        &state.pool,
        ProfileId::from(auth.0.profile().id),
        &ContextRef::Id(req.kb_context_id),
    )
    .await?;

    // Slug is §7-dissolved (never stored; addressing is trailing-UUID-only), so it is NOT a
    // caller input — always derived from the title (satisfies the temper-slug schema pattern
    // ^[a-z0-9][a-z0-9-]*$). (issue #307 Bug 2)
    let slug = temper_substrate::text::slugify(&req.title);

    let act = req.act.into_act_context().map_err(ApiError::from)?;

    let cmd = CreateResource {
        idempotency_key: req.idempotency_key,
        home: HomeAnchor::Context(context),
        doctype: req.doc_type,
        slug,
        title: req.title,
        body: None,
        managed_meta: ManagedMeta::default(),
        open_meta: req.open_meta,
        // POST /api/resources is a metadata-only create; ResourceCreateRequest carries no goal.
        // Goal-bearing creates go through POST /api/ingest.
        goal: None,
        origin_uri: Some(req.origin_uri),
        // POST /api/resources is a metadata-only create: ResourceCreateRequest carries no
        // body, so there are no client chunks to honor here. The body-bearing (client-chunked)
        // create path is POST /api/ingest, which threads payload.chunks_packed through.
        chunks_packed: None,
        content_hash: None,
        act,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    let out = backend.create_resource(cmd).await.map_err(ApiError::from)?;
    Ok(Json(out.value))
}

/// Update a resource
#[utoipa::path(
    patch,
    operation_id = "update_resource",
    path = "/api/resources/{id}",
    tag = "Resources",
    params(
        ("id" = Uuid, Path, description = "Resource ID"),
        ("If-Match" = Option<String>, Header, description = "A synonym for `expect.body`: the quoted `body_token` the save expects to replace (a list matches on any member). Guards the body only.")
    ),
    request_body = ResourceUpdateRequest,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Updated resource", body = ResourceView),
        (status = 400, description = "Bad request (e.g. unknown open_meta key, content sent without server-side pipeline, a malformed `expect`, a `body_append` that is blank, would leave a body of headings alone, or is sent beside `content`, `content_hash`, `chunks_packed` or `content_block`, an `idempotency_key` without `body_append`, an `If-Match` that is `*`, unparseable or disagreeing with `expect.body`, a malformed `expect.body`, or, for a caller who reads the resource, a weak `If-Match` tag naming its current body, code BAD_REQUEST), or a precondition header this route does not honour (code PRECONDITION_NOT_HONOURED: `If-None-Match`, `If-Unmodified-Since`)", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "Forbidden", body = ErrorBody),
        (status = 404, description = "Not found; also the answer to a caller who cannot read the resource for any well-formed `expect` or `If-Match`, matching or not. A malformed one (`If-Match: *`, unparseable, disagreeing with `expect.body`, or a malformed `expect.body`) is the 400 above, decided from the request alone", body = ErrorBody),
        (status = 409, description = "The `idempotency_key` was already used on this resource for a different request, or before its block history or a field of it was scrubbed; or `body_append` was sent for a body still uploading, or one saved before its exact text was kept. Nothing was written", body = ErrorBody),
        (status = 410, description = "The resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 403", body = ErrorBody),
        (status = 412, description = "An `expect` or `If-Match` did not hold (code PRECONDITION_FAILED); nothing was written, and `error.precondition` lists each failed expectation with what is there now (a `body` entry's `current` is the current body's token)", body = ErrorBody),
        (status = 429, description = "Too many resource write requests: this principal's budget is spent (per-principal budget configured by the operator; default unlimited)", body = ErrorBody),
    )
)]
pub async fn update(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Path(resource_id): Path<Uuid>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ResourceUpdateRequest>,
) -> ApiResult<Json<ResourceView>> {
    use temper_core::context_ref::parse_context_ref;
    use temper_core::types::ids::ResourceId;
    use temper_services::commands::{BodyUpdate, GoalPatch, MoveSpec, UpdateResource};

    temper_services::backend::write_request::check_update_request(&req)?;

    // Client-supplied chunks_packed (+ content_hash) are HONORED: the client did the
    // extract→chunk→embed locally, so the server carries them verbatim and only embeds
    // server-side as a fallback when they are absent. (Reverses PR#71's discard contract.)
    // `check_update_request` refused a request that both replaces and appends.
    let body = match (req.content, req.body_append) {
        (Some(content), _) => Some(BodyUpdate {
            content,
            content_hash: req.content_hash,
            chunks_packed: req.chunks_packed,
            sources: req.sources,
            content_block: req.content_block,
            append: None,
        }),
        (None, Some(text)) => Some(BodyUpdate {
            sources: req.sources,
            ..BodyUpdate::appending(text, req.idempotency_key)
        }),
        (None, None) => None,
    };

    // Identity (title) travels first-class on the cmd; managed_meta is Property-only and
    // passes through untouched. Slug is §7-dissolved and not a caller input — the backend
    // derives it from the effective title, so the command carries `slug: None`. (issue #307)
    let title_top = req.title;
    let managed_meta = req.managed_meta;

    // A move is a context re-home (`context_to`) and/or a type conversion (`type_to`),
    // both now first-class wire fields. Resolve context_to (visibility-gated;
    // parse_context_ref rejects bare names → 400, Decision 1); pass type_to through.
    let context_to = if let Some(ref ctx_ref) = req.context_to {
        let r = parse_context_ref(ctx_ref).map_err(|e| ApiError::BadRequest(e.to_string()))?;
        Some(
            context_service::resolve_context_ref(
                &state.pool,
                ProfileId::from(auth.0.profile().id),
                &r,
            )
            .await?,
        )
    } else {
        None
    };
    let move_to = if context_to.is_some() || req.type_to.is_some() {
        Some(MoveSpec {
            context_to,
            type_to: req.type_to.clone(),
        })
    } else {
        None
    };

    let act = req.act.into_act_context().map_err(ApiError::from)?;

    // Goal patch is tri-state on the wire: `goal` (set/replace) wins over `clear_goal` (retract);
    // absent leaves the goal edge untouched. The CLI enforces mutual exclusion, but decode
    // defensively (goal takes precedence) rather than trust the caller.
    let goal = match (req.goal, req.clear_goal) {
        (Some(goal_id), _) => Some(GoalPatch::Set(ResourceId::from(goal_id))),
        (None, Some(true)) => Some(GoalPatch::Clear),
        _ => None,
    };

    // `If-Match` is honoured on this route only, as a synonym for `expect.body`. It is carried
    // to the backend unparsed, so it is refused or judged in the order every other precondition
    // is: a malformed one after the modify floor (a 400 that reads no state), a well-formed one
    // under the resource's lock after the read gate. Several field lines are one list.
    let if_match = {
        let lines: Vec<String> = headers
            .get_all(axum::http::header::IF_MATCH)
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .collect();
        (!lines.is_empty()).then(|| lines.join(", "))
    };

    let cmd = UpdateResource {
        expect: req.expect,
        if_match,
        resource: ResourceId::from(resource_id),
        title: title_top,
        slug: None,
        body,
        managed_meta,
        open_meta: req.open_meta,
        open_meta_add: req.open_meta_add,
        goal,
        move_to,
        context_ref: None,
        act,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    let out = backend.update_resource(cmd).await.map_err(ApiError::from)?;
    Ok(Json(out.value))
}

/// Soft-delete a resource
#[utoipa::path(
    delete,
    operation_id = "delete_resource",
    path = "/api/resources/{id}",
    tag = "Resources",
    params(
        ("id" = Uuid, Path, description = "Resource ID"),
        temper_core::types::authorship::ActInput
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Resource deleted", body = DeleteResponse),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "Forbidden", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 410, description = "The resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 403", body = ErrorBody),
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    auth: AnyPrincipal,
    RequestSurface(surface): RequestSurface,
    Path(resource_id): Path<Uuid>,
    Query(act_in): Query<temper_core::types::authorship::ActInput>,
) -> ApiResult<Json<DeleteResponse>> {
    // DELETE carries no body — authorship rides query params
    // (`?invocation_id=…&reasoning=…&confidence=…`), deserialized flat via serde_urlencoded.
    let act = act_in.into_act_context().map_err(ApiError::from)?;
    let cmd = DeleteResource {
        resource: ResourceId::from(resource_id),
        force: false,
        act,
        origin: surface,
    };
    let backend = DbBackend::with_proof(state.pool.clone(), &auth.0);
    backend.delete_resource(cmd).await.map_err(ApiError::from)?;
    Ok(Json(DeleteResponse { deleted: true }))
}

/// Grant access to a resource
#[utoipa::path(
    post,
    operation_id = "grant_resource_access",
    path = "/api/resources/{id}/grants",
    tag = "Resources",
    params(("id" = Uuid, Path, description = "Resource ID")),
    request_body = ResourceGrantBody,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Grant minted (or updated in place)", body = GrantOutcome),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "Caller may not administer grants on this resource (a system admin on a resource homed in someone else's personal space is told so: `FORBIDDEN_DETAIL`, this resource is homed in @handle's personal space; the admin arm does not reach it); or the caller is a machine principal (`FORBIDDEN_DETAIL`: this action is not available to a machine principal)", body = ErrorBody),
        (status = 410, description = "The resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 403", body = ErrorBody),
    )
)]
pub async fn grant(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(resource_id): Path<Uuid>,
    Json(body): Json<ResourceGrantBody>,
) -> ApiResult<Json<GrantOutcome>> {
    // Auth-before-writes lives in the service (`is_system_admin OR can(...,'grant',...)`, and
    // — via the owner-grant seam — the resource owner). Widen the resource-scoped body into
    // the polymorphic request by injecting subject_table + the path id.
    let req = GrantCapabilityRequest {
        subject_table: "kb_resources".to_string(),
        subject_id: resource_id,
        principal_table: body.principal_table,
        principal_id: body.principal_id,
        can_read: body.can_read,
        can_write: body.can_write,
        can_delete: body.can_delete,
        can_grant: body.can_grant,
    };
    let outcome = access_service::grant_capability(&state.pool, &auth.0, &req).await?;
    Ok(Json(outcome))
}

/// Revoke access to a resource
#[utoipa::path(
    delete,
    operation_id = "revoke_resource_access",
    path = "/api/resources/{id}/grants",
    tag = "Resources",
    params(("id" = Uuid, Path, description = "Resource ID")),
    request_body = ResourceRevokeBody,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Grant revoked (no-op safe)", body = RevokeOutcome),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 403, description = "Caller may not administer grants on this resource (a system admin on a resource homed in someone else's personal space is told so: `FORBIDDEN_DETAIL`, this resource is homed in @handle's personal space; the admin arm does not reach it); or the caller is a machine principal (`FORBIDDEN_DETAIL`: this action is not available to a machine principal)", body = ErrorBody),
        (status = 410, description = "The resource was erased (code RESOURCE_ERASED); answered only to a caller who held standing on it, everyone else gets 403", body = ErrorBody),
    )
)]
pub async fn revoke(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(resource_id): Path<Uuid>,
    Json(body): Json<ResourceRevokeBody>,
) -> ApiResult<Json<RevokeOutcome>> {
    let req = RevokeCapabilityRequest {
        subject_table: "kb_resources".to_string(),
        subject_id: resource_id,
        principal_table: body.principal_table,
        principal_id: body.principal_id,
    };
    let outcome = access_service::revoke_capability(&state.pool, &auth.0, &req).await?;
    Ok(Json(outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use temper_workflow::types::resource::{ResourceSortField, SortOrder};

    /// The list route reads its parameters through `Query<ResourceListParams>`, which is
    /// `serde_urlencoded` underneath: the new filter and sort arrive by these exact spellings.
    #[test]
    fn the_changes_filter_and_sort_arrive_through_the_query_string() {
        let params: ResourceListParams =
            serde_urlencoded::from_str("changed_by=%40me&sort=changed_by_me&order=asc")
                .expect("the route's Query reads it");
        assert_eq!(params.changed_by.as_deref(), Some("@me"));
        assert!(matches!(params.sort, Some(ResourceSortField::ChangedByMe)));
        assert_eq!(params.order, Some(SortOrder::Asc));

        let without: ResourceListParams = serde_urlencoded::from_str("").expect("empty");
        assert!(without.changed_by.is_none());
    }
}
