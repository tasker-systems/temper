//! `/api/admin/oidc/connectors` — list, set and remove the upstream OpenID Connect sign-in
//! connector, each write a system admin's recorded act (`oidc_connector_service`). Admin group: a
//! machine is refused at the tier, and the handler mints the `SystemAdmin` proof before the service
//! runs.

use axum::extract::{Path, State};
use axum::Json;

use temper_core::types::oidc_connector::{
    OidcConnectors, RemoveOidcConnectorOutcome, SetOidcConnectorOutcome, SetOidcConnectorRequest,
};
use temper_services::error::{ApiResult, ErrorBody};
use temper_services::services::oidc_connector_service;
use temper_services::state::AppState;

use crate::middleware::auth::AuthUser;
use crate::middleware::surface::RequestSurface;

/// `GET /api/admin/oidc/connectors` — every OIDC sign-in connector.
#[utoipa::path(
    get,
    operation_id = "admin_list_oidc_connectors",
    summary = "List the OIDC sign-in connectors",
    description = "Lists the upstream OpenID Connect sign-in connectors, by key. At most one is active; with none, an instance running its own authorization server signs people in through its SAML upstream. A connector holds no secret. Requires a system admin.",
    path = "/api/admin/oidc/connectors",
    tag = "Admin",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The connectors", body = OidcConnectors),
        (status = 401, description = "Authentication required", body = ErrorBody),
        (status = 403, description = "Caller is not a system admin, or lacks system access (`SYSTEM_ACCESS_REQUIRED`); or the caller is a machine principal (`FORBIDDEN_DETAIL`: this action is not available to a machine principal)", body = ErrorBody),
    )
)]
pub async fn list(
    State(state): State<AppState>,
    auth: AuthUser,
) -> ApiResult<Json<OidcConnectors>> {
    let admin = temper_services::auth::require_system_admin(&state.pool, &auth.0).await?;
    oidc_connector_service::list(&state.pool, &admin)
        .await
        .map(Json)
}

/// `PUT /api/admin/oidc/connectors/{connector_key}` — create or replace one connector.
#[utoipa::path(
    put,
    operation_id = "admin_set_oidc_connector",
    summary = "Set an OIDC sign-in connector",
    description = "Creates or replaces the connector `connector_key`: the upstream issuer whose id_tokens are trusted (byte for byte), the client id presented to it, the provider tag its subjects resolve under, and the `sub` prefixes whose upstream `email_verified` is believed. The provider tag must equal this deployment's `AUTH_PROVIDER_NAME`. Activating a connector while another is active is refused. The upstream client secret is never sent here: it is set in the deployment's environment. Recorded as `oidc_connector_changed`; the same values again record nothing and answer `changed: false`. Requires a system admin.",
    path = "/api/admin/oidc/connectors/{connector_key}",
    tag = "Admin",
    params(("connector_key" = String, Path, description = "The connector's key: lowercase letters, digits and hyphens")),
    request_body = SetOidcConnectorRequest,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Set, or already so", body = SetOidcConnectorOutcome),
        (status = 400, description = "A malformed key, issuer, client id, provider tag or prefix, or a provider tag other than this deployment's `AUTH_PROVIDER_NAME`. Nothing is written", body = ErrorBody),
        (status = 401, description = "Authentication required", body = ErrorBody),
        (status = 403, description = "Caller is not a system admin, or lacks system access (`SYSTEM_ACCESS_REQUIRED`); or the caller is a machine principal (`FORBIDDEN_DETAIL`: this action is not available to a machine principal)", body = ErrorBody),
        (status = 409, description = "Another connector is active; deactivate or remove it first. Nothing is written", body = ErrorBody),
        (status = 422, description = "The body is JSON but not the expected shape (a plain-text rejection, not an ErrorBody)"),
    )
)]
pub async fn set(
    State(state): State<AppState>,
    auth: AuthUser,
    RequestSurface(surface): RequestSurface,
    Path(connector_key): Path<String>,
    Json(body): Json<SetOidcConnectorRequest>,
) -> ApiResult<Json<SetOidcConnectorOutcome>> {
    let admin = temper_services::auth::require_system_admin(&state.pool, &auth.0).await?;
    oidc_connector_service::set(
        &state.pool,
        &admin,
        surface,
        &connector_key,
        &body,
        &state.config.auth_provider_name,
    )
    .await
    .map(Json)
}

/// `DELETE /api/admin/oidc/connectors/{connector_key}` — remove one connector.
#[utoipa::path(
    delete,
    operation_id = "admin_remove_oidc_connector",
    summary = "Remove an OIDC sign-in connector",
    description = "Removes the connector `connector_key`. Removing the active connector returns sign-in to the SAML upstream at the next authorize request. Recorded as `oidc_connector_changed`. Requires a system admin.",
    path = "/api/admin/oidc/connectors/{connector_key}",
    tag = "Admin",
    params(("connector_key" = String, Path, description = "The connector's key")),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Removed", body = RemoveOidcConnectorOutcome),
        (status = 400, description = "A malformed key", body = ErrorBody),
        (status = 401, description = "Authentication required", body = ErrorBody),
        (status = 403, description = "Caller is not a system admin, or lacks system access (`SYSTEM_ACCESS_REQUIRED`); or the caller is a machine principal (`FORBIDDEN_DETAIL`: this action is not available to a machine principal)", body = ErrorBody),
        (status = 404, description = "No connector has this key", body = ErrorBody),
    )
)]
pub async fn remove(
    State(state): State<AppState>,
    auth: AuthUser,
    RequestSurface(surface): RequestSurface,
    Path(connector_key): Path<String>,
) -> ApiResult<Json<RemoveOidcConnectorOutcome>> {
    let admin = temper_services::auth::require_system_admin(&state.pool, &auth.0).await?;
    oidc_connector_service::remove(&state.pool, &admin, surface, &connector_key)
        .await
        .map(Json)
}
