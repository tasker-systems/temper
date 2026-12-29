//! Wording the refusal of a token from an issuer this instance has retired.
//!
//! A token whose `kid` names no published key is refused on both surfaces. When the instance is
//! configured with retired issuers (`AuthConfig::retired_issuers`) and the token names one, the
//! refusal says how to sign in again instead of the bare "authentication required": on the MCP
//! edge where its gate refuses the token, and on the API in the service outside routing, for
//! every pre-identity refusal alike (`anonymous_surface`).
//!
//! **This decides wording, never access.** It is consulted only for a request already refused, it
//! reads claims nobody has verified, and its only output is which message the refusal carries.
//! Nothing here can turn a refusal into an admission.

use crate::auth_config::AuthConfig;
use base64::Engine as _;
use serde::Deserialize;

/// The message a token from a retired issuer is refused with, on every surface. It names the way
/// back for each kind of client, because the caller could be any of them. The `Unauthorized: `
/// prefix matches the API's other 401 bodies, which the MCP relay strips to read the cause. The
/// cause itself is [`temper_core::error::RETIRED_ISSUER_CAUSE`], which `temper-client` matches.
pub const RETIRED_ISSUER_MESSAGE: &str = "Unauthorized: this credential was issued by a sign-in \
    service this instance no longer uses. Sign in again: the web app and MCP clients ask you to \
    sign in on your next request; for the temper CLI, install its current release and run \
    `temper auth login`; a machine credential must be replaced with one this instance accepts.";

/// The most bytes of one encoded JWT segment this will decode. The segments are caller-chosen; a
/// real header or claims set is a few hundred bytes, so anything past this is not worth reading
/// to choose a message.
const MAX_SEGMENT_BYTES: usize = 8 * 1024;

/// The one claim read, from either the protected header (RFC 7519 §5.3 lets a JWT replicate
/// `iss` there) or the claims set.
#[derive(Deserialize)]
struct IssOnly {
    iss: Option<String>,
}

/// Whether `token`'s unverified header or claims name an issuer `auth` lists as retired.
///
/// The answer chooses a refusal's message and nothing else; a caller also checks that the token's
/// `kid` is unpublished. Any token that cannot be read is simply not a match.
pub fn names_retired_issuer(auth: &AuthConfig, token: &str) -> bool {
    if auth.retired_issuers.is_empty() {
        return false;
    }
    let mut segments = token.split('.');
    [segments.next(), segments.next()]
        .into_iter()
        .flatten()
        .filter_map(unverified_iss)
        .any(|iss| auth.is_retired_issuer(&iss))
}

fn unverified_iss(segment: &str) -> Option<String> {
    if segment.len() > MAX_SEGMENT_BYTES {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(segment)
        .ok()?;
    serde_json::from_slice::<IssOnly>(&bytes).ok()?.iss
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_config::AuthMode;

    // FAILS IF: the refusal stops opening with the cause `temper-client` matches, so a machine
    // credential would be minted again and told to log in.
    #[test]
    fn the_message_opens_with_the_cause_the_client_reads() {
        let cause = RETIRED_ISSUER_MESSAGE
            .strip_prefix("Unauthorized: ")
            .expect("the API's 401 prefix");
        assert!(cause.starts_with(temper_core::error::RETIRED_ISSUER_CAUSE));
    }

    fn auth(retired: &[&str]) -> AuthConfig {
        AuthConfig {
            issuer: "https://instance.example/".into(),
            jwks_url: "https://instance.example/oauth/jwks".into(),
            audience: "https://instance.example/api".into(),
            mcp_audience: "https://instance.example/api".into(),
            mode: AuthMode::TemperAs,
            retired_issuers: retired.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn seg(json: &str) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
    }

    fn token(header: &str, claims: &str) -> String {
        format!("{}.{}.c2ln", seg(header), seg(claims))
    }

    const OLD: &str = "https://old-tenant.example/";

    /// FAILS IF: a retired issuer in the claims set or the replicated header stops being
    /// recognised.
    #[test]
    fn a_retired_iss_in_the_claims_or_the_header_matches() {
        let a = auth(&[OLD]);
        let in_claims = token(
            r#"{"alg":"RS256","kid":"k1"}"#,
            &format!(r#"{{"iss":"{OLD}"}}"#),
        );
        let in_header = token(
            r#"{"alg":"RS256","kid":"k1","iss":"https://old-tenant.example"}"#,
            r#"{"sub":"x"}"#,
        );
        assert!(names_retired_issuer(&a, &in_claims));
        assert!(names_retired_issuer(&a, &in_header));
    }

    /// FAILS IF: an unconfigured instance, another issuer, the current issuer, or an unreadable
    /// token is worded as retired.
    #[test]
    fn nothing_else_matches() {
        let claims_old = token(r#"{"alg":"RS256"}"#, &format!(r#"{{"iss":"{OLD}"}}"#));
        assert!(!names_retired_issuer(&auth(&[]), &claims_old));

        let a = auth(&[OLD]);
        for t in [
            token(
                r#"{"alg":"EdDSA"}"#,
                r#"{"iss":"https://instance.example/"}"#,
            ),
            token(r#"{"alg":"EdDSA"}"#, r#"{"iss":"https://other.example/"}"#),
            token(r#"{"alg":"EdDSA"}"#, r#"{"iss":42}"#),
            "not-a-jwt".to_string(),
            "%%%.%%%.%%%".to_string(),
            String::new(),
        ] {
            assert!(!names_retired_issuer(&a, &t), "{t}");
        }
    }

    /// FAILS IF: an oversized segment is decoded rather than skipped.
    #[test]
    fn an_oversized_segment_is_not_read() {
        let padding = "x".repeat(MAX_SEGMENT_BYTES);
        let big = token(
            r#"{"alg":"RS256"}"#,
            &format!(r#"{{"iss":"{OLD}","pad":"{padding}"}}"#),
        );
        assert!(!names_retired_issuer(&auth(&[OLD]), &big));
    }
}
