//! JWT validation middleware for the MCP endpoint.
//!
//! Re-uses temper-api's `JwksKeyStore` for token validation. Simpler than
//! the full `require_auth` middleware — we validate the JWT and inject the
//! decoded [`RawJwtClaims`] plus the raw [`BearerToken`], which the deployed seam
//! (`crate::seam`) hands the tool layer's relay to re-issue to the API, where Level 1 + 2 classify, resolve and gate the
//! principal.

use axum::{
    body::Body,
    extract::State,
    http::{header, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::decode;
use std::sync::Arc;

use crate::seam::BearerToken;
use temper_services::auth::retired_issuer::{names_retired_issuer, RETIRED_ISSUER_MESSAGE};
use temper_services::auth::RawJwtClaims;
use temper_services::state::KeyLookupError;

use crate::router::McpEdgeState;

/// Validate the Auth0 Bearer JWT on every MCP request.
///
/// On success, injects [`RawJwtClaims`] and [`BearerToken`] into request extensions.
/// On failure, returns 401 with a `WWW-Authenticate` header that triggers
/// the MCP client's OAuth flow (per MCP 2025-03-26 auth spec).
pub async fn require_mcp_auth(
    State(state): State<Arc<McpEdgeState>>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let token = match extract_bearer(&request) {
        Some(t) => t,
        None => return refuse(&state, "missing_bearer"),
    };

    let vk = match state.jwks_store.get_decoding_key_for_token(&token).await {
        Ok(k) => k,
        // A `kid` this instance does not publish is a bad TOKEN, so it takes the same 401 +
        // `WWW-Authenticate` path as any other bad token — which is what makes an MCP client
        // re-run its OAuth flow after the signing key rotates. Reporting it as 503 would tell the
        // client to come back later and never re-authenticate, and would let anyone make this
        // surface claim it is down by naming a `kid` at random.
        //
        // A token from an issuer the instance lists as retired takes the same 401 and challenge,
        // with a body that says how to sign in again. The unverified `iss` chooses the words only.
        Err(KeyLookupError::UnknownKid(kid)) => {
            // Unverified-header value: attacker-chosen length. Bounded.
            tracing::debug!(kid = %temper_services::error::bounded(&kid), "token names an unpublished kid");
            if names_retired_issuer(&state.auth, &token) {
                return refuse_with(&state, "retired_issuer", RETIRED_ISSUER_MESSAGE);
            }
            return refuse(&state, "unknown_kid");
        }
        Err(e) => {
            // The store logs the outage once when it marks itself failing; repeated here only
            // until it has.
            if state.jwks_store.is_failing() {
                tracing::debug!("JWKS retrieval failed: {e}");
            } else {
                tracing::error!("JWKS retrieval failed: {e}");
            }
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };

    // The MCP surface validates its own RFC 8707 resource audience — `mcp_audience`, the value
    // its PRM advertises and what conformant MCP clients request — and still accepts the API
    // audience: machine tokens (`client_credentials`) and sessions minted before `MCP_AUDIENCE`
    // was introduced carry it, and both surfaces are one instance, so a token naming either
    // audience names us. The audience split exists to satisfy MCP clients' client-side PRM check
    // (resource must equal the MCP server URL or its origin), not to separate trust domains.
    // The set is `AuthConfig::accepted_audiences` — the ONE definition both doors consume, so
    // neither can drift about which tokens name this instance. With `MCP_AUDIENCE` unset the
    // two resolve to one value and this is the single-audience check it always was.
    let auth = &state.auth;
    let audiences = auth.accepted_audiences();
    let validation = state
        .jwks_store
        .validation(&auth.issuer, &audiences, vk.algorithm);

    match decode::<RawJwtClaims>(&token, &vk.key, &validation) {
        Ok(data) => {
            // The token verified, so this caller is one of ours: join its trace by link, never by
            // parenting (decision `019f95ff` rule 2). Here rather than beside `profile_id` in
            // `service.rs` because the trust event is the token verifying — and because
            // `Span::current()` is unambiguously the `mcp_request` root span in a middleware,
            // whereas inside a tool call it is whatever span the rmcp dispatch has entered.
            // MCP is the mention flow's last hop, so a link missing here loses the join the goal
            // exists to prove.
            temper_telemetry::link_trusted_caller(&tracing::Span::current(), request.headers());
            request.extensions_mut().insert(data.claims);
            request.extensions_mut().insert(BearerToken(token));
            next.run(request).await
        }
        Err(e) => {
            // Deliberately does NOT log the expected issuer/audience. Anyone can trigger this line
            // by sending a garbage bearer, and these are precisely the two config values the boot
            // gate's errors go out of their way never to print. `error` names which check failed,
            // which is what an operator debugging a 401 actually needs. `debug`, as the API's
            // own JWT-failure line is: an exported line anyone can trigger with a garbage bearer
            // under a published `kid` is a log-volume lever (the `UnknownKid` precedent above).
            tracing::debug!(error = %e, "MCP JWT validation failed");
            refuse(&state, jwt_failure(e.kind()))
        }
    }
}

/// Refuse with the 401, recording why on the `mcp_request` root span as `auth_failure`.
///
/// The reason is what an operator needs to diagnose a wave of 401s (a misconfigured audience
/// reads `invalid_audience`, a stale client `expired`), and a span field carries it at no extra
/// volume: every request already exports its root span, while a log line per failure is a lever
/// any caller can pull with a garbage bearer. The vocabulary is closed — nothing from the token
/// is recorded.
fn refuse(state: &McpEdgeState, reason: &'static str) -> Response {
    refuse_with(state, reason, "Authentication required")
}

/// [`refuse`] with a body other than the generic one. The challenge header is the same, so the
/// client re-runs its OAuth flow either way.
fn refuse_with(state: &McpEdgeState, reason: &'static str, body: &'static str) -> Response {
    tracing::Span::current().record("auth_failure", reason);
    let base = &state.discovery.mcp_base_url;
    let www_auth = format!(
        r#"Bearer realm="temper", resource_metadata="{base}/.well-known/oauth-protected-resource""#
    );
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, www_auth)],
        body,
    )
        .into_response()
}

/// The closed `auth_failure` value for a token that did not verify.
fn jwt_failure(kind: &jsonwebtoken::errors::ErrorKind) -> &'static str {
    use jsonwebtoken::errors::ErrorKind;
    match kind {
        ErrorKind::ExpiredSignature => "expired",
        ErrorKind::ImmatureSignature => "not_yet_valid",
        ErrorKind::InvalidAudience => "invalid_audience",
        ErrorKind::InvalidIssuer => "invalid_issuer",
        ErrorKind::InvalidSignature => "invalid_signature",
        ErrorKind::InvalidAlgorithm => "invalid_algorithm",
        ErrorKind::MissingRequiredClaim(_) => "missing_claim",
        _ => "malformed",
    }
}

fn extract_bearer(request: &Request<Body>) -> Option<String> {
    let h = request.headers().get(header::AUTHORIZATION)?;
    let v = h.to_str().ok()?;
    v.strip_prefix("Bearer ").map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::errors::{Error, ErrorKind};

    /// The reasons an operator acts on each get their own value; everything else is
    /// `malformed`, never text from the token.
    /// FAILS IF: an expired or wrong-audience token stops reading as itself.
    #[test]
    fn each_actionable_jwt_failure_names_itself() {
        let cases = [
            (ErrorKind::ExpiredSignature, "expired"),
            (ErrorKind::InvalidAudience, "invalid_audience"),
            (ErrorKind::InvalidIssuer, "invalid_issuer"),
            (ErrorKind::InvalidSignature, "invalid_signature"),
            (ErrorKind::InvalidToken, "malformed"),
        ];
        for (kind, want) in cases {
            assert_eq!(jwt_failure(Error::from(kind).kind()), want);
        }
    }
}
