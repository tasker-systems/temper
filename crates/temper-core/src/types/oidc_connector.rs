//! Wire types for the upstream OpenID Connect sign-in connector doors
//! (`/api/admin/oidc/connectors`).
//!
//! An instance running its own authorization server signs people in through one upstream identity
//! provider. A connector row (`kb_oidc_idp`) names an OpenID Connect upstream: the issuer whose
//! `id_token`s are trusted, the client id presented to it, the provider tag its subjects resolve
//! under, and the `sub` prefixes whose email assertions are believed. At most one connector is
//! active; with none, sign-in goes to the SAML upstream. Setting and removing one are a system
//! admin's acts, each recorded as `oidc_connector_changed`. The upstream client secret is never part
//! of a connector: it is held in the deployment's environment.

use serde::{Deserialize, Serialize};

/// Request body for `PUT /api/admin/oidc/connectors/{connector_key}`. Every value is written as
/// given; a value left out is a refusal, not a default.
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetOidcConnectorRequest {
    /// The upstream issuer, exactly as its `id_token`s carry `iss` (an `https://` URL, compared
    /// byte for byte, trailing slash included). Discovery, keys and endpoints come from it.
    pub issuer: String,
    /// The client id this instance presents to the upstream.
    pub client_id: String,
    /// The provider tag the connector's subjects resolve under. It must equal this deployment's
    /// `AUTH_PROVIDER_NAME`.
    pub provider_tag: String,
    /// The `sub` prefixes whose upstream `email_verified: true` is believed (for example
    /// `google-oauth2|`). Empty believes none. No prefix may be empty.
    pub verified_email_sub_prefixes: Vec<String>,
    /// Whether the connector serves sign-in. Activating one while another is active is refused.
    pub active: bool,
}

/// One `kb_oidc_idp` row.
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OidcConnector {
    pub connector_key: String,
    pub is_active: bool,
    pub issuer: String,
    pub client_id: String,
    pub provider_tag: String,
    pub verified_email_sub_prefixes: Vec<String>,
    pub created: chrono::DateTime<chrono::Utc>,
    pub updated: chrono::DateTime<chrono::Utc>,
}

/// Response body for `PUT /api/admin/oidc/connectors/{connector_key}`.
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetOidcConnectorOutcome {
    /// The connector as it now stands.
    pub connector: OidcConnector,
    /// `false` when the connector already held exactly these values: nothing was written or
    /// recorded.
    pub changed: bool,
}

/// Response body for `DELETE /api/admin/oidc/connectors/{connector_key}`.
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveOidcConnectorOutcome {
    /// The connector as it was.
    pub removed: OidcConnector,
}

/// Response body for `GET /api/admin/oidc/connectors`: every connector, by key. Empty means sign-in
/// goes to the SAML upstream.
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OidcConnectors {
    pub connectors: Vec<OidcConnector>,
}
