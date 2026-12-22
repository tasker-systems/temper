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

use axum::extract::DefaultBodyLimit;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::handlers;
use temper_core::types::element_trail::MAX_ELEMENT_POSITIONS;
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

/// Every graph read, `PrincipalDoor::Graph`: every `/api/graph/*` route (the element event trail
/// and the batch position read among them) and the cognitive map slice, one budget across the
/// family. `audit-route-auth.sh` fails a `/api/graph/` route mounted in any other group.
///
/// The batch position read is mounted first, under its own body limit
/// ([`ELEMENT_POSITIONS_MAX_BODY_BYTES`]): axum applies a `layer` only to the routes already
/// added, so the limit binds that one route and no other graph read inherits it. It is the
/// innermost `DefaultBodyLimit` on the route, so it wins over the gated tier's 25 MiB.
pub(super) fn graph_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(handlers::events::element_positions))
        .layer(DefaultBodyLimit::max(ELEMENT_POSITIONS_MAX_BODY_BYTES))
        .routes(routes!(handlers::graph::cogmap_neighborhood_slice))
        .routes(routes!(handlers::graph::region_composition))
        .routes(routes!(handlers::graph::context_panorama))
        .routes(routes!(handlers::graph::context_composition))
        .routes(routes!(handlers::graph::entry))
        .routes(routes!(handlers::graph::traverse))
        .routes(routes!(handlers::graph::atlas_home))
        .routes(routes!(handlers::graph::cogmap_panorama))
        .routes(routes!(handlers::events::element_trail))
}

/// The body limit of `POST /api/graph/elements/positions`, sized from the element cap.
///
/// The arithmetic assumes the hyphenated uuid form every client sends. One element so written
/// compactly is 60 bytes: `{"kind":"node","id":"` (21), the uuid (36), `"}` (2) and a separating
/// comma (1), so 200 × 60 = 12,000 bytes inside a 15-byte `{"elements":[]}` envelope. The other
/// forms the uuid parser accepts are longer: a `urn:uuid:` uuid makes the element 69 bytes. The
/// limit is four times the hyphenated element plus 1 KiB, 200 × 240 + 1,024 = 49,024 bytes: room
/// for the `urn:uuid:` form, for braces, and for indented JSON (a two-space pretty print is under
/// 90 bytes an element).
///
/// It is not room for every legal body. JSON that is legal but unusual, such as heavy `\u`
/// escaping, unbounded whitespace or extra fields the parser would ignore, can carry 200 elements
/// past it, and such a body is refused `413` before it is parsed, like any body past the limit.
pub const ELEMENT_POSITIONS_MAX_BODY_BYTES: usize = MAX_ELEMENT_POSITIONS * 60 * 4 + 1024;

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

#[cfg(test)]
mod tests {
    use temper_core::types::element_trail::MAX_ELEMENT_POSITIONS;

    /// FAILS IF the published `maxItems` of the batch position request drifts from the cap the
    /// service enforces: `schema(max_items = ...)` takes a literal, so this ties the two.
    #[test]
    fn the_published_element_cap_is_the_enforced_one() {
        let spec = serde_json::to_value(crate::routes::openapi_spec()).expect("spec as JSON");
        let max_items = &spec["components"]["schemas"]["ElementPositionsRequest"]["properties"]
            ["elements"]["maxItems"];
        assert_eq!(
            max_items.as_u64(),
            Some(MAX_ELEMENT_POSITIONS as u64),
            "ElementPositionsRequest.elements maxItems: {max_items}"
        );
    }
}
