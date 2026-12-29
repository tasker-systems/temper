//! OAuth protected-resource metadata and dynamic client registration.
//!
//! These endpoints tell MCP clients how to authenticate: the RFC 9728
//! protected-resource metadata and a thin registration endpoint that returns
//! our pre-registered client_id. The RFC 8414 authorization-server metadata
//! (`/.well-known/oauth-authorization-server`) is served by the temper-cloud
//! AS layer instead, so a single handler can advertise either the Temper AS
//! (SAML instances) or the instance's own proxy in front of an external IdP
//! (Auth0/Okta instances) from one shared deployment. On both arms that
//! document's `issuer` must equal the `authorization_servers` entry below.

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temper_auth::config::{AuthConfig, AuthMode};

use crate::router::McpEdgeState;

/// RFC 9728 — Protected Resource Metadata.
///
/// Tells MCP clients which authorization server issues tokens for this
/// resource and how to present credentials.
#[derive(Serialize)]
struct ProtectedResourceMetadata {
    /// The resource indicator this deployment's tokens carry as `aud`. Read from the same
    /// `AuthConfig` the auth middleware matches `aud` against — see
    /// [`protected_resource_metadata`].
    resource: String,
    authorization_servers: Vec<String>,
    bearer_methods_supported: Vec<&'static str>,
    scopes_supported: Vec<&'static str>,
}

/// Build RFC 9728 protected-resource metadata for the given server base URL.
///
/// `resource` is the MCP surface's own RFC 8707 resource indicator — the boot-gated
/// `mcp_audience`, not a value derived from `MCP_BASE_URL`. It is what this document advertises,
/// what conformant MCP clients therefore request as `resource` during authorization, and what
/// the minted token must carry as `aud` for the middleware to accept it. Conformant MCP clients
/// additionally validate that this value equals the MCP server URL or its origin before starting
/// the flow, so an instance whose MCP audience is a dedicated `$INSTANCE/mcp` identifier is the
/// shape that passes; the old derivations (`base + "/"`, or the bare API audience) each failed
/// one side of that. `MCP_AUDIENCE` unset falls back to the API audience, restoring the
/// pre-split single-audience behavior.
///
/// `authorization_servers` names the one issuer of [`authorization_server`].
///
/// `offline_access` is advertised so conformant MCP clients request it
/// during the authorization code flow, prompting Auth0 to issue a refresh
/// token (avoids a full re-auth on every access token expiry).
fn protected_resource_metadata(base: &str, auth: &AuthConfig) -> ProtectedResourceMetadata {
    ProtectedResourceMetadata {
        resource: auth.mcp_audience.clone(),
        authorization_servers: vec![authorization_server(base, auth)],
        bearer_methods_supported: vec!["header"],
        scopes_supported: vec!["openid", "profile", "email", "offline_access"],
    }
}

/// The authorization server this resource names, which must equal, byte for byte, the `issuer` of
/// the RFC 8414 document a client then fetches for it (RFC 8414 §3.3).
///
/// - **AS mode:** `AS_ISSUER` verbatim, trailing slash or not. `auth.issuer` is that value:
///   `parse_auth_config` trims surrounding whitespace from both variables and then refuses an AS
///   instance whose `AUTH_ISSUER` differs from `AS_ISSUER` by a single byte. temper-cloud's
///   `buildAsMetadata` serves the same string as `issuer`, and it is the `iss` the AS mints.
///   temper-cloud trims surrounding whitespace from `AS_ISSUER` too (`requireEnv`), so the three
///   agree however the value was pasted.
/// - **External IdP:** `<MCP_BASE_URL>/`, the instance itself, because the document clients fetch
///   is the instance's own proxy, whose `issuer` is that string (`buildAuth0AsMetadata`). `base`
///   arrives with its trailing slashes trimmed, so the result is single-slashed.
fn authorization_server(base: &str, auth: &AuthConfig) -> String {
    match auth.mode {
        AuthMode::TemperAs => auth.issuer.clone(),
        AuthMode::ExternalIdp => format!("{base}/"),
    }
}

/// `GET /.well-known/oauth-protected-resource`
pub async fn oauth_protected_resource(State(state): State<Arc<McpEdgeState>>) -> impl IntoResponse {
    Json(protected_resource_metadata(
        &state.discovery.mcp_base_url,
        &state.auth,
    ))
}

// ── Dynamic Client Registration (thin proxy) ──────────────────────────

/// RFC 7591 — Client registration request (subset).
/// We accept whatever the MCP client sends but only use a few fields
/// for the response. The actual Auth0 application is pre-registered.
#[derive(Debug, Deserialize)]
pub struct ClientRegistrationRequest {
    pub client_name: Option<String>,
    pub redirect_uris: Option<Vec<String>>,
    // Accept and ignore any other fields the client sends.
}

/// RFC 7591 §3.2.2 — Client registration error response.
#[derive(Serialize)]
struct OAuthErrorResponse {
    error: &'static str,
    error_description: &'static str,
}

/// RFC 7591 — Client registration response.
#[derive(Serialize)]
struct ClientRegistrationResponse {
    client_id: String,
    client_name: String,
    redirect_uris: Vec<String>,
    grant_types: Vec<&'static str>,
    response_types: Vec<&'static str>,
    token_endpoint_auth_method: &'static str,
}

/// `POST /oauth/register` — Dynamic Client Registration endpoint.
///
/// Returns the pre-registered Auth0 application's `client_id` to any
/// MCP client that requests registration. This gives clients like
/// Claude Desktop the seamless connector experience (no manual
/// client_id entry) without opening Auth0's native DCR endpoint.
///
/// Only redirect URIs listed in `mcp-server.toml` are echoed back.
/// Returns 503 if `MCP_CLIENT_ID` is not configured.
pub async fn register_client(
    State(state): State<Arc<McpEdgeState>>,
    Json(request): Json<ClientRegistrationRequest>,
) -> impl IntoResponse {
    let Some(ref client_id) = state.discovery.mcp_client_id else {
        tracing::warn!("DCR request received but MCP_CLIENT_ID is not configured");
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(OAuthErrorResponse {
                error: "temporarily_unavailable",
                error_description: "Dynamic client registration is not configured",
            }),
        ));
    };

    let client_name = request
        .client_name
        .unwrap_or_else(|| "MCP Client".to_string());

    // Only echo back redirect URIs that are in our allowed list
    // (or localhost URIs when allow_localhost is enabled).
    let oauth = &state.discovery.oauth;
    let redirect_uris: Vec<String> = request
        .redirect_uris
        .unwrap_or_default()
        .into_iter()
        .filter(|uri| {
            oauth.redirect_uris.contains(uri) || (oauth.allow_localhost && is_localhost_uri(uri))
        })
        .collect();

    // Requester-supplied content on a public, unauthenticated route: `info` here is a
    // log-volume lever anyone can pull — the repo's `UnknownKid` precedent
    // (temper-api/src/middleware/auth.rs) demotes exactly this class to `debug`.
    tracing::debug!(
        client_name = %client_name,
        redirect_uris = ?redirect_uris,
        "MCP dynamic client registration (returning static client_id)"
    );

    Ok((
        StatusCode::CREATED,
        Json(ClientRegistrationResponse {
            client_id: client_id.clone(),
            client_name,
            redirect_uris,
            grant_types: vec!["authorization_code", "refresh_token"],
            response_types: vec!["code"],
            token_endpoint_auth_method: "none",
        }),
    ))
}

/// Returns true if the URI is an `http://localhost`, `http://127.0.0.1`, or
/// `http://[::1]` callback. These are used by desktop/CLI MCP clients that run local
/// OAuth servers.
///
/// The host is COMPARED, never prefix-matched: `starts_with("http://localhost")` also
/// matches `http://localhost.evil.com/…` and `http://127.0.0.1.evil.com/…` — echoing a
/// non-loopback URI back as blessed is the first link of the redirect-to-code-capture
/// chain this filter exists to refuse. The AS's own allowlist
/// (`packages/temper-cloud/src/oauth/clients.ts` LOOPBACK_HOSTS) already parses hosts
/// this way; the two doors must apply the SAME rule or the drift is the hole.
fn is_localhost_uri(uri: &str) -> bool {
    let Ok(url) = url::Url::parse(uri) else {
        return false;
    };
    url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use temper_auth::config::parse_auth_config;

    /// MCP clients only request scopes the server advertises. Without
    /// `offline_access` here, Auth0 never issues a refresh token and every
    /// access token expiry forces a full re-auth.
    #[test]
    fn protected_resource_metadata_advertises_offline_access() {
        let meta =
            protected_resource_metadata("https://temperkb.io", &temper_as("https://temperkb.io"));
        assert!(
            meta.scopes_supported.contains(&"offline_access"),
            "offline_access must be advertised: {:?}",
            meta.scopes_supported
        );
    }

    /// The PRM's `resource` is the MCP surface's own RFC 8707 resource indicator — the value
    /// conformant MCP clients request and validate against the MCP server URL/origin — not a
    /// value derived from `MCP_BASE_URL` and not the API audience. The dedicated-MCP-resource
    /// instance shape is the witness: base is the apex, the API audience is `$INSTANCE/api`, and
    /// the advertised resource is `$INSTANCE/mcp` — equal to neither derivation.
    #[test]
    fn the_prm_advertises_the_mcp_resource_audience_not_a_derivation() {
        let auth = auth_config(&[
            ("AUTH_ISSUER", "https://tenant.auth0.com/"),
            ("JWKS_URL", "https://tenant.auth0.com/.well-known/jwks.json"),
            ("AUTH_AUDIENCE", "https://temperkb.io/api"),
            ("MCP_AUDIENCE", "https://temperkb.io/mcp"),
        ]);
        let meta = protected_resource_metadata("https://temperkb.io", &auth);
        assert_eq!(
            meta.resource, "https://temperkb.io/mcp",
            "the PRM must advertise the MCP resource audience, not the server base URL or the API audience"
        );
    }

    /// Parse an instance's auth identity the way boot does, from these variables only.
    fn auth_config(pairs: &[(&str, &str)]) -> AuthConfig {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        parse_auth_config(|k: &str| map.get(k).cloned()).expect("a valid instance boots")
    }

    /// An AS-mode instance whose `AS_ISSUER` (and so `AUTH_ISSUER`) is `issuer`.
    fn temper_as(issuer: &str) -> AuthConfig {
        let jwks = format!("{}/oauth/jwks", issuer.trim_end_matches('/'));
        auth_config(&[
            ("AS_ISSUER", issuer),
            ("AUTH_ISSUER", issuer),
            ("JWKS_URL", &jwks),
            ("AS_AUDIENCE", "https://temper.acme.com/api"),
            ("AUTH_AUDIENCE", "https://temper.acme.com/api"),
        ])
    }

    /// On an AS-mode instance the PRM names `AS_ISSUER` verbatim as its authorization server,
    /// with or without a trailing slash. temper-cloud's AS metadata serves the same string as its
    /// `issuer` (`buildAsMetadata`), and RFC 8414 §3.3 has a client compare the two exactly.
    ///
    /// The MCP base URL is a different host here, so the entry can only have come from the
    /// issuer, never from a derivation of the base.
    #[test]
    fn an_as_instance_advertises_as_issuer_verbatim() {
        for issuer in ["https://temper.acme.com", "https://temper.acme.com/"] {
            let meta =
                protected_resource_metadata("https://mcp.temper.acme.com", &temper_as(issuer));
            assert_eq!(
                meta.authorization_servers,
                vec![issuer.to_string()],
                "the PRM must name AS_ISSUER byte for byte, the issuer the AS metadata serves"
            );
        }
    }

    /// An external-IdP instance names itself, `<MCP_BASE_URL>/`: its AS metadata is the instance's
    /// own proxy document, whose `issuer` is that same string (`buildAuth0AsMetadata`).
    #[test]
    fn an_external_idp_instance_advertises_its_own_base() {
        let auth = auth_config(&[
            ("AUTH_ISSUER", "https://tenant.auth0.com/"),
            ("JWKS_URL", "https://tenant.auth0.com/.well-known/jwks.json"),
            ("AUTH_AUDIENCE", "https://temperkb.io/api"),
        ]);
        let meta = protected_resource_metadata("https://temperkb.io", &auth);
        assert_eq!(meta.authorization_servers, vec!["https://temperkb.io/"]);
    }

    #[test]
    fn is_localhost_uri_accepts_loopback_callbacks() {
        assert!(is_localhost_uri("http://localhost:8080/callback"));
        assert!(is_localhost_uri("http://127.0.0.1:53682/callback"));
    }

    #[test]
    fn is_localhost_uri_rejects_remote_uris() {
        assert!(!is_localhost_uri("https://temperkb.io/callback"));
        assert!(!is_localhost_uri("https://localhost.evil.com/callback"));
        // The shapes the prefix match USED to bless: scheme is http, the host is not
        // loopback. Blessed echo turns a "loopback" redirect into a code-capture target.
        assert!(!is_localhost_uri("http://localhost.evil.com/callback"));
        assert!(!is_localhost_uri("http://127.0.0.1.evil.com/callback"));
        // Sibling bypass shapes across the same door.
        assert!(!is_localhost_uri("localhost/callback"), "scheme absent");
        assert!(!is_localhost_uri("http://localhost%2f.evil.com/"));
    }
}
