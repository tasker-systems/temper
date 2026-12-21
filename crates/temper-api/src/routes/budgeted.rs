//! The budgeted doors other than the blob writes: each group here is one route-table row whose
//! `rate_limit` names the `temper_services::rate_limit::PrincipalDoor` its routes spend. They sit
//! at the gated tier exactly as `gated_routes` does; they are their own groups only so the budget
//! binds to them and to nothing else.
//!
//! Where a budgeted route shares its path with an unbudgeted one (`GET /api/resources` beside
//! create, `PATCH /api/resources/{id}` beside the single read and delete, `PUT
//! /api/resources/{id}/meta` beside the meta read), the unbudgeted method stays in `gated_routes`
//! and the routers merge by method, so the cheap door spends nothing.
//!
//! `/api/query` is its own group too, in `query.rs`, beside its body limit.

use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::handlers;
use temper_services::state::AppState;

/// `POST /api/search` — `PrincipalDoor::Search`.
pub(super) fn search_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(handlers::search::search))
}

/// `POST /api/ingest` and `PUT /api/ingest/{id}` — `PrincipalDoor::Ingest`. The segmented
/// ingest doors (`/api/resources/{id}/blocks`, `/finalize`) are not budgeted and stay in
/// `gated_routes`.
pub(super) fn ingest_routes() -> OpenApiRouter<AppState> {
    // One `.routes()` per handler: distinct paths in one call mangle the mounted patterns.
    OpenApiRouter::new()
        .routes(routes!(handlers::ingest::create))
        .routes(routes!(handlers::ingest::update))
}

/// Every graph read — `PrincipalDoor::Graph`: every `/api/graph/*` route (the element event trail
/// and the batch position read among them) and the cognitive map slice, one budget across the family. `audit-route-auth.sh`
/// fails a `/api/graph/` route mounted in any other group.
pub(super) fn graph_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(handlers::graph::cogmap_neighborhood_slice))
        .routes(routes!(handlers::graph::region_composition))
        .routes(routes!(handlers::graph::context_panorama))
        .routes(routes!(handlers::graph::context_composition))
        .routes(routes!(handlers::graph::entry))
        .routes(routes!(handlers::graph::traverse))
        .routes(routes!(handlers::graph::atlas_home))
        .routes(routes!(handlers::graph::cogmap_panorama))
        .routes(routes!(handlers::events::element_trail))
        .routes(routes!(handlers::events::element_positions))
}

/// `GET /api/resources` — `PrincipalDoor::List`. Create shares the path and stays in
/// `gated_routes`.
pub(super) fn list_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(handlers::resources::list))
}

/// `PATCH /api/resources/{id}` and `PUT /api/resources/{id}/meta` — `PrincipalDoor::ResourceWrite`,
/// the conditional-write doors. The single read, delete and the meta read share the paths and stay
/// in `gated_routes`.
pub(super) fn resource_write_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(handlers::resources::update))
        .routes(routes!(handlers::meta::update_meta))
}
