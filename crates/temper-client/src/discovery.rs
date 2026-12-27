//! Which sign-in server an instance uses, read from the instance itself.
//!
//! An instance answers `/.well-known/oauth-authorization-server` (RFC 8414) in one of two
//! shapes. When it issues its own tokens, the document describes Temper's own authorization
//! server, and its endpoints are where this client signs in and refreshes. When it is fronted
//! by an external identity provider, the document names the instance as issuer but the
//! credentials come from that provider, and the endpoints written in `config.toml` stay the
//! ones used.
//!
//! Only a provider that asks for this reads the document: one marked `discover = true`, or the
//! hosted instance's own configuration recognised by its exact API URL and client id together
//! (configurations written before the marker existed). Every other configuration makes no
//! request here and signs in exactly where its `config.toml` says.
//!
//! Discovered endpoints are accepted only on the instance's own origin, over https (plaintext
//! only to loopback). A document that cannot be read stops sign-in and refresh with an error
//! naming its URL; neither ever falls back to the configured endpoints in its place.

use serde::Deserialize;
use url::Url;

use crate::error::{ClientError, Result};

/// The hosted instance's API URL, as written by `temper init`'s hosted preset.
pub const HOSTED_API_URL: &str = "https://temperkb.io";

/// The hosted instance's CLI client id, as written by `temper init`'s hosted preset.
pub const HOSTED_CLIENT_ID: &str = "mWp8znLw2MUJNCiZNl8wwBv6SPJI2mfF";

/// The RFC 8414 well-known path, relative to the instance's API URL.
const WELL_KNOWN_PATH: &str = "/.well-known/oauth-authorization-server";

/// The longest the document may take to arrive.
const DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The largest document read. The real one is under 2 KiB.
const MAX_DOCUMENT_BYTES: usize = 64 * 1024;

/// How many same-origin redirects are followed before giving up.
const MAX_REDIRECTS: usize = 3;

/// Whether this provider's sign-in server is read from the instance.
///
/// True when the provider is marked `discover = true`, or when both the API URL and the client id
/// are exactly the hosted instance's (a configuration written before the marker existed).
pub fn reads_sign_in_server(discover: bool, api_url: &str, client_id: &str) -> bool {
    discover || (api_url == HOSTED_API_URL && client_id == HOSTED_CLIENT_ID)
}

/// The URL the description is read from for an instance at `api_url`.
pub fn document_url(api_url: &str) -> String {
    format!("{}{WELL_KNOWN_PATH}", api_url.trim_end_matches('/'))
}

/// What the instance's document says about where its credentials come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInServer {
    /// The instance issues its own tokens; sign in and refresh at these endpoints.
    Instance {
        issuer: String,
        authorize_url: String,
        token_url: String,
    },
    /// The instance is fronted by an external identity provider; the configured endpoints apply.
    /// `issuer` is the instance itself, as the document names it.
    External { issuer: String },
}

impl SignInServer {
    /// The issuer the document names.
    pub fn issuer(&self) -> &str {
        match self {
            Self::Instance { issuer, .. } | Self::External { issuer } => issuer,
        }
    }
}

/// The fields of the document this client reads.
#[derive(Debug, Deserialize)]
struct Document {
    issuer: Option<String>,
    authorization_endpoint: Option<String>,
    token_endpoint: Option<String>,
    jwks_uri: Option<String>,
}

/// Whether the document describes Temper's own authorization server.
///
/// The signal is `jwks_uri`. Temper's own server publishes the keys its tokens are signed with,
/// so its document carries one. The document an instance fronted by an external provider serves
/// carries none, because that instance holds no signing keys. The `issuer` cannot tell the two
/// apart: both name the instance, differing at most by a trailing slash. A test in
/// `packages/temper-cloud` pins that the externally-fronted document has no `jwks_uri`.
fn describes_temper_as(doc: &Document) -> bool {
    doc.jwks_uri.is_some()
}

/// Whether two issuer strings name the same issuer, ignoring a trailing slash.
pub fn same_issuer(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// Read and check the instance's description of its sign-in server.
pub(crate) async fn discover(api_url: &str) -> Result<SignInServer> {
    let url = document_url(api_url);
    let unreadable = |reason: &str| ClientError::SignInServerUnreadable {
        url: url.clone(),
        reason: reason.to_string(),
    };
    let origin = Url::parse(api_url)
        .map_err(|_| unreadable("the API URL is not a parseable URL"))?
        .origin();

    let redirect_origin = origin.clone();
    let client = reqwest::Client::builder()
        .timeout(DISCOVERY_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            // `previous` includes the URL first requested.
            if attempt.previous().len() > MAX_REDIRECTS || attempt.url().origin() != redirect_origin
            {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|_| unreadable("the HTTP client could not be built"))?;

    let mut response = client
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| unreadable("the request failed"))?;
    if !response.status().is_success() {
        return Err(unreadable(&format!(
            "the instance answered {}",
            response.status().as_u16()
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| unreadable("the response could not be read"))?
    {
        if body.len() + chunk.len() > MAX_DOCUMENT_BYTES {
            return Err(unreadable("the document is too large"));
        }
        body.extend_from_slice(&chunk);
    }
    let doc: Document =
        serde_json::from_slice(&body).map_err(|_| unreadable("the document is not valid JSON"))?;

    let issuer = doc
        .issuer
        .clone()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| unreadable("the document names no issuer"))?;

    if !describes_temper_as(&doc) {
        return Ok(SignInServer::External { issuer });
    }

    let on_instance = |value: Option<&String>, field: &str| -> Result<String> {
        let value = value.ok_or_else(|| unreadable(&format!("the document has no {field}")))?;
        if is_on_instance(value, &origin) {
            Ok(value.clone())
        } else {
            Err(unreadable(&format!(
                "its {field} is not on the instance's own origin over https"
            )))
        }
    };
    let issuer = on_instance(Some(&issuer), "issuer")?;
    let authorize_url = on_instance(
        doc.authorization_endpoint.as_ref(),
        "authorization_endpoint",
    )?;
    let token_url = on_instance(doc.token_endpoint.as_ref(), "token_endpoint")?;
    on_instance(doc.jwks_uri.as_ref(), "jwks_uri")?;

    Ok(SignInServer::Instance {
        issuer,
        authorize_url,
        token_url,
    })
}

/// Whether `value` is an https URL (plaintext only to loopback) on `origin`.
fn is_on_instance(value: &str, origin: &url::Origin) -> bool {
    let Ok(parsed) = Url::parse(value) else {
        return false;
    };
    let secure = match parsed.scheme() {
        "https" => true,
        "http" => parsed.host_str().is_some_and(crate::endpoint::is_loopback),
        _ => false,
    };
    secure && parsed.origin() == *origin
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn temper_as_doc(base: &str) -> serde_json::Value {
        serde_json::json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "jwks_uri": format!("{base}/oauth/jwks"),
        })
    }

    async fn serving(doc: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(WELL_KNOWN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(doc))
            .mount(&server)
            .await;
        server
    }

    #[test]
    fn only_the_marker_or_the_exact_hosted_pair_reads_the_instance() {
        assert!(reads_sign_in_server(
            true,
            "https://temper.example.com",
            "any"
        ));
        assert!(reads_sign_in_server(
            false,
            HOSTED_API_URL,
            HOSTED_CLIENT_ID
        ));
        assert!(!reads_sign_in_server(
            false,
            HOSTED_API_URL,
            "another-client"
        ));
        assert!(!reads_sign_in_server(
            false,
            "https://temper.example.com",
            HOSTED_CLIENT_ID
        ));
        assert!(!reads_sign_in_server(
            false,
            "https://temperkb.io/",
            HOSTED_CLIENT_ID
        ));
    }

    #[tokio::test]
    async fn a_document_with_keys_names_the_instances_own_endpoints() {
        let server = MockServer::start().await;
        let base = server.uri();
        Mock::given(method("GET"))
            .and(path(WELL_KNOWN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(temper_as_doc(&base)))
            .mount(&server)
            .await;

        let found = discover(&base).await.expect("discovered");

        assert_eq!(
            found,
            SignInServer::Instance {
                issuer: base.clone(),
                authorize_url: format!("{base}/oauth/authorize"),
                token_url: format!("{base}/oauth/token"),
            }
        );
    }

    #[tokio::test]
    async fn a_document_without_keys_leaves_the_configured_endpoints() {
        let server = MockServer::start().await;
        let base = server.uri();
        Mock::given(method("GET"))
            .and(path(WELL_KNOWN_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": format!("{base}/"),
                "authorization_endpoint": format!("{base}/oauth/authorize"),
                "token_endpoint": format!("{base}/oauth/token"),
            })))
            .mount(&server)
            .await;

        let found = discover(&base).await.expect("discovered");

        assert_eq!(
            found,
            SignInServer::External {
                issuer: format!("{base}/")
            }
        );
    }

    #[tokio::test]
    async fn endpoints_off_the_instances_origin_are_refused() {
        let elsewhere = "https://sign-in.example.net";
        for field in [
            "issuer",
            "authorization_endpoint",
            "token_endpoint",
            "jwks_uri",
        ] {
            let server = MockServer::start().await;
            let base = server.uri();
            let mut doc = temper_as_doc(&base);
            doc[field] = serde_json::Value::String(format!("{elsewhere}/x"));
            Mock::given(method("GET"))
                .and(path(WELL_KNOWN_PATH))
                .respond_with(ResponseTemplate::new(200).set_body_json(doc))
                .mount(&server)
                .await;

            let err = discover(&base).await.expect_err(field);

            match err {
                ClientError::SignInServerUnreadable { url, reason } => {
                    assert_eq!(url, document_url(&base));
                    assert!(reason.contains(field), "{field}: {reason}");
                }
                other => panic!("{field}: expected SignInServerUnreadable, got {other:?}"),
            }
        }
    }

    #[test]
    fn plaintext_is_on_the_instance_only_for_loopback() {
        let loopback = Url::parse("http://127.0.0.1:9000").unwrap().origin();
        assert!(is_on_instance(
            "http://127.0.0.1:9000/oauth/token",
            &loopback
        ));
        let remote = Url::parse("http://temper.example.com").unwrap().origin();
        assert!(!is_on_instance(
            "http://temper.example.com/oauth/token",
            &remote
        ));
        let https = Url::parse("https://temper.example.com").unwrap().origin();
        assert!(is_on_instance(
            "https://temper.example.com/oauth/token",
            &https
        ));
        assert!(!is_on_instance("https://temper.example.com:8443/t", &https));
    }

    #[tokio::test]
    async fn a_redirect_to_another_origin_is_not_followed() {
        let elsewhere = serving(temper_as_doc("http://127.0.0.1:1")).await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(WELL_KNOWN_PATH))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", document_url(&elsewhere.uri())),
            )
            .mount(&server)
            .await;

        let err = discover(&server.uri()).await.expect_err("not followed");

        assert!(
            matches!(err, ClientError::SignInServerUnreadable { .. }),
            "{err:?}"
        );
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn same_origin_redirects_are_followed_up_to_the_limit() {
        let server = MockServer::start().await;
        let base = server.uri();
        for hop in 0..MAX_REDIRECTS {
            let from = if hop == 0 {
                WELL_KNOWN_PATH.to_string()
            } else {
                format!("/hop/{hop}")
            };
            Mock::given(method("GET"))
                .and(path(from))
                .respond_with(
                    ResponseTemplate::new(302)
                        .insert_header("location", format!("{base}/hop/{}", hop + 1)),
                )
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(format!("/hop/{MAX_REDIRECTS}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(temper_as_doc(&base)))
            .mount(&server)
            .await;
        assert!(discover(&base).await.is_ok(), "{MAX_REDIRECTS} redirects");

        let one_more = MockServer::start().await;
        let base = one_more.uri();
        for hop in 0..=MAX_REDIRECTS {
            let from = if hop == 0 {
                WELL_KNOWN_PATH.to_string()
            } else {
                format!("/hop/{hop}")
            };
            Mock::given(method("GET"))
                .and(path(from))
                .respond_with(
                    ResponseTemplate::new(302)
                        .insert_header("location", format!("{base}/hop/{}", hop + 1)),
                )
                .mount(&one_more)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(format!("/hop/{}", MAX_REDIRECTS + 1)))
            .respond_with(ResponseTemplate::new(200).set_body_json(temper_as_doc(&base)))
            .mount(&one_more)
            .await;
        assert!(discover(&base).await.is_err(), "one redirect too many");
    }

    #[tokio::test]
    async fn a_failed_or_unreadable_document_names_its_url() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let err = discover(&server.uri()).await.expect_err("503");
        assert!(
            err.to_string().contains(&document_url(&server.uri())),
            "{err}"
        );

        let garbage = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .mount(&garbage)
            .await;
        let err = discover(&garbage.uri()).await.expect_err("not json");
        assert!(matches!(err, ClientError::SignInServerUnreadable { .. }));

        let no_issuer = serving(serde_json::json!({"jwks_uri": "x"})).await;
        let err = discover(&no_issuer.uri()).await.expect_err("no issuer");
        assert!(matches!(err, ClientError::SignInServerUnreadable { .. }));

        let oversized = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("x".repeat(MAX_DOCUMENT_BYTES + 1)),
            )
            .mount(&oversized)
            .await;
        let err = discover(&oversized.uri()).await.expect_err("too large");
        assert!(err.to_string().contains("too large"), "{err}");
    }
}
