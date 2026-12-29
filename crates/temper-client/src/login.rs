//! OAuth2 Authorization Code + PKCE login flow with local callback server.
//!
//! 1. Generate PKCE code_verifier and code_challenge
//! 2. Open browser to provider's /authorize endpoint with
//!    redirect_uri pointing to the callback relay and state={port}
//! 3. Provider redirects to temperkb.io, which relays ?code= to localhost:{port}
//! 4. Exchange authorization code for tokens at /oauth/token
//! 5. Persist tokens to ~/.config/temper/auth.json

use chrono::Utc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use temper_auth::{build_authorize_url, generate_pkce_pair, AuthorizeParams, TokenResponse};

use crate::auth::{self, StoredAuth};
use crate::error::{ClientError, Result};

/// Provider-agnostic OAuth2 PKCE configuration.
#[derive(Debug, Clone)]
pub struct OAuthConfig {
    /// Authorization endpoint (e.g., `https://temperkb.us.auth0.com/authorize`)
    pub authorize_url: String,
    /// Token endpoint (e.g., `https://temperkb.us.auth0.com/oauth/token`)
    pub token_url: String,
    /// OAuth2 client ID
    pub client_id: String,
    /// API audience (sent as `audience` parameter)
    pub audience: Option<String>,
    /// Callback relay URL that forwards the authorization code to the CLI's localhost server.
    /// The CLI port is passed via the OAuth2 `state` parameter.
    pub callback_url: String,
    /// OAuth2 scopes (e.g., `["openid", "profile", "email", "offline_access"]`)
    pub scopes: Vec<String>,
    /// The instance's API URL when this provider's sign-in server is read from the instance
    /// ([`crate::discovery`]); `None` signs in and refreshes at the endpoints above, unread.
    pub instance_url: Option<String>,
}

impl OAuthConfig {
    /// The endpoints to sign in at: the instance's own when its document describes Temper's own
    /// authorization server, otherwise the configured ones.
    async fn sign_in_endpoints(&self) -> Result<OAuthConfig> {
        let Some(instance_url) = self.instance_url.as_deref() else {
            return Ok(self.clone());
        };
        Ok(match crate::discovery::discover(instance_url).await? {
            crate::discovery::SignInServer::Instance {
                authorize_url,
                token_url,
                ..
            } => OAuthConfig {
                authorize_url,
                token_url,
                ..self.clone()
            },
            crate::discovery::SignInServer::External { .. } => self.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// Token exchange
// ---------------------------------------------------------------------------

/// Exchange an authorization code for tokens at the token endpoint.
async fn exchange_code(
    config: &OAuthConfig,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse> {
    // The authorization code and verifier go on the wire to this URL, so the
    // scheme is checked before any network attempt — the same rule
    // `HttpClient::new` applies to the base URL.
    crate::endpoint::validate_endpoint(&config.token_url, "token_url")?;

    // No redirects: a 307/308 would resend this form, code and verifier included, to wherever it
    // points — `validate_endpoint` vetted only `token_url`.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let resp = client
        .post(&config.token_url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", code_verifier),
            ("redirect_uri", redirect_uri),
            ("client_id", &config.client_id),
        ])
        .send()
        .await?;

    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(ClientError::Other(format!("Token exchange failed: {body}")));
    }

    let tokens: TokenResponse = resp.json().await?;
    Ok(tokens)
}

// ---------------------------------------------------------------------------
// Login flow
// ---------------------------------------------------------------------------

pub async fn login(config: &OAuthConfig, store: &dyn auth::TokenStore) -> Result<StoredAuth> {
    // An empty callback URL produces an empty `redirect_uri` in the authorize
    // request, which Auth0 rejects with an opaque "Oops, something went wrong"
    // page. Catch it before opening a browser so the user gets an actionable
    // message. This is the unconfigured-cloud regression: the callback default
    // is empty until `temper init` derives one from the instance URL.
    if config.callback_url.is_empty() {
        return Err(ClientError::NotConfigured(
            "OAuth callback URL is not configured — run `temper init`".to_string(),
        ));
    }

    // Read before the browser opens, so a document that cannot be read stops the login with its
    // URL named rather than sending the person to a sign-in server this instance may not use.
    let config = &config.sign_in_endpoints().await?;

    let (code_verifier, code_challenge) = generate_pkce_pair();

    // Bind to a random port on localhost.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    debug!(port, "Callback server listening");

    // Build authorization URL and open browser.
    // The redirect_uri points to temperkb.io which relays the code to localhost.
    //
    // The authorize leg is deliberately NOT scheme-checked, unlike the token
    // leg below: no secret travels on it. It carries the client id, the
    // audience, the state and the PKCE *challenge* — never the verifier — so
    // even a plaintext authorize endpoint cannot yield a token; the code it
    // returns is bound to this client's verifier and only becomes a credential
    // at the (validated) token endpoint. A tampered authorize leg costs the
    // login attempt, not the credential.
    let auth_url = build_authorize_url(&AuthorizeParams {
        authorize_url: config.authorize_url.clone(),
        client_id: config.client_id.clone(),
        audience: config.audience.clone(),
        redirect_uri: config.callback_url.clone(),
        scopes: config.scopes.clone(),
        // The relay on temperkb.io reads the loopback port back out of `state`.
        state: port.to_string(),
        code_challenge: code_challenge.clone(),
    })
    .map_err(|e| crate::error::ClientError::NotConfigured(e.to_string()))?;

    info!("Opening browser for authentication...");
    open::that(&auth_url)
        .map_err(|e| ClientError::Other(format!("failed to open browser: {e}")))?;

    // Wait for the callback with the authorization code.
    let code = wait_for_code(&listener).await?;

    debug!("Authorization code received, exchanging for tokens...");

    // Exchange code for tokens. The redirect_uri must match what was sent to /authorize.
    let tokens = exchange_code(config, &code, &code_verifier, &config.callback_url).await?;

    // Decode claims from the access token.
    let claims = auth::parse_jwt_claims(&tokens.access_token)?;

    let expires_at = if let Some(exp) = tokens.expires_in {
        Utc::now() + chrono::Duration::seconds(exp as i64)
    } else {
        claims.expires_at
    };

    // The device id resolves from the store the caller handed in — never
    // from the global auth path — and `store.save` below persists it.
    let device_id = auth::load_or_create_device_id_from(store);

    let stored = StoredAuth {
        provider: auth::Provider::auth0(auth::default_auth0_domain()),
        access_token: tokens.access_token.into(),
        refresh_token: tokens.refresh_token.map(Into::into),
        expires_at,
        profile_id: claims.profile_id,
        device_id: Some(device_id),
    };

    auth::replace_grant(store, &stored)?;
    info!("Authentication successful — token saved");

    Ok(stored)
}

/// The most of a callback's `error` and `error_description` that is shown. The callback relay
/// (`packages/temper-cloud/src/cli-callback.ts`) passes on no more than these either.
const MAX_ERROR_CHARS: usize = 128;
const MAX_DESCRIPTION_CHARS: usize = 512;

/// Callback text as it may be shown in a terminal: without control characters or invisible and
/// bidirectional format characters, and at most `max` characters. Any page the browser opens can
/// call the callback server, so its text is untrusted.
fn displayable(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !is_invisible_format(*c))
        .take(max)
        .collect()
}

/// Characters that show nothing themselves, or change the order the text around them is shown in.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// Parsed outcome of an OAuth2 callback request's query string.
enum CallbackOutcome {
    /// Authorization code present — login can proceed.
    Code(String),
    /// Provider returned an error (`error` + optional `error_description`).
    Error { error: String, description: String },
    /// Neither code nor error — a stray request (favicon etc.); keep waiting.
    Pending,
}

/// Wait for the OAuth2 callback with an authorization code.
///
/// Orchestrates the per-connection phases: accept (bounded by the login
/// deadline), read + parse the request line, then route the callback to a
/// code, an error, or a keep-waiting outcome — writing a browser-facing
/// response on each path.
async fn wait_for_code(listener: &TcpListener) -> Result<String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);

    loop {
        let Some(mut stream) = accept_connection(listener, deadline).await? else {
            continue;
        };

        let mut buf = vec![0u8; 8192];
        let n = stream.read(&mut buf).await?;
        let request = String::from_utf8_lossy(&buf[..n]);

        let (method, path) = parse_request_line(&request);
        // The callback path carries the OAuth `code` and the PKCE `state` —
        // bearer-equivalent short-lived credentials. The log names the route only;
        // the query string is never written to stderr.
        let path_without_query = path.split('?').next().unwrap_or(path);
        debug!(method, path = path_without_query, "Received request");

        let is_callback = method == "GET"
            && (path.starts_with("/callback") || path.starts_with("/?") || path == "/");
        if !is_callback {
            let response =
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(response.as_bytes()).await;
            continue;
        }

        match extract_oauth_code(path)? {
            CallbackOutcome::Error { error, description } => {
                let error = displayable(&error, MAX_ERROR_CHARS);
                let description = displayable(&description, MAX_DESCRIPTION_CHARS);
                let html = crate::login_page::failure(&error, &description);
                write_html_response(&mut stream, &html).await;
                return Err(ClientError::Other(format!(
                    "OAuth error: {error} — {description}"
                )));
            }
            CallbackOutcome::Code(code) => {
                write_html_response(&mut stream, &crate::login_page::success()).await;
                return Ok(code);
            }
            CallbackOutcome::Pending => {
                // No code in callback — keep waiting (might be favicon request etc.)
                write_html_response(&mut stream, &crate::login_page::success()).await;
            }
        }
    }
}

/// Accept the next inbound connection, honoring the overall login deadline.
///
/// Returns `Ok(Some(stream))` on a fresh connection, `Ok(None)` on a
/// recoverable accept error (caller should retry), or `Err` once the deadline
/// passes.
async fn accept_connection(
    listener: &TcpListener,
    deadline: tokio::time::Instant,
) -> Result<Option<TcpStream>> {
    match tokio::time::timeout_at(deadline, listener.accept()).await {
        Ok(Ok((stream, _))) => Ok(Some(stream)),
        Ok(Err(e)) => {
            warn!("accept error: {e}");
            Ok(None)
        }
        Err(_) => Err(ClientError::Other("authentication timed out (120s)".into())),
    }
}

/// Split the HTTP request line (`GET /path HTTP/1.1`) into method and path.
fn parse_request_line(request: &str) -> (&str, &str) {
    let first_line = request.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    (method, path)
}

/// Parse the callback `path`'s query string into a [`CallbackOutcome`].
///
/// An `error` parameter takes precedence over a `code`, matching the provider
/// contract (a callback never carries both meaningfully).
fn extract_oauth_code(path: &str) -> Result<CallbackOutcome> {
    let url = url::Url::parse(&format!("http://localhost{path}"))
        .map_err(|e| ClientError::Other(format!("parse error: {e}")))?;

    let find = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    };

    if let Some(error) = find("error") {
        let description = find("error_description").unwrap_or_default();
        return Ok(CallbackOutcome::Error { error, description });
    }

    Ok(match find("code") {
        Some(code) => CallbackOutcome::Code(code),
        None => CallbackOutcome::Pending,
    })
}

/// Write a `200 OK` HTML response to the callback stream.
///
/// Write errors are ignored: the browser tab is cosmetic, and the
/// authorization outcome is already decided by the time we respond.
async fn write_html_response(stream: &mut TcpStream, html: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        html.len(),
        html
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A token endpoint answering 307 must not move the code exchange: following it would resend
    /// the authorization code and PKCE verifier to a host `validate_endpoint` never saw.
    #[test]
    fn code_exchange_follows_no_redirect() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        rt.block_on(async {
            let elsewhere = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&elsewhere)
                .await;
            let redirector = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(307)
                        .insert_header("location", format!("{}/oauth/token", elsewhere.uri())),
                )
                .mount(&redirector)
                .await;
            let config = OAuthConfig {
                authorize_url: format!("{}/authorize", redirector.uri()),
                token_url: format!("{}/oauth/token", redirector.uri()),
                client_id: "test-client".into(),
                audience: None,
                callback_url: "http://127.0.0.1:1/callback".into(),
                scopes: vec![],
                instance_url: None,
            };

            let result = exchange_code(&config, "code", "verifier", "http://127.0.0.1:1/cb").await;

            assert!(result.is_err(), "a 307 is not a successful exchange");
            elsewhere.verify().await;
        });
    }

    /// The endpoints a login uses, against an instance serving `doc` at its well-known path.
    async fn sign_in_against(doc: serde_json::Value) -> (String, OAuthConfig) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let instance = MockServer::start().await;
        let base = instance.uri();
        let doc = serde_json::from_str(&doc.to_string().replace("{base}", &base)).unwrap();
        Mock::given(method("GET"))
            .and(path("/.well-known/oauth-authorization-server"))
            .respond_with(ResponseTemplate::new(200).set_body_json::<serde_json::Value>(doc))
            .mount(&instance)
            .await;
        let config = OAuthConfig {
            authorize_url: "https://configured.example/authorize".into(),
            token_url: "https://configured.example/oauth/token".into(),
            client_id: "cli".into(),
            audience: None,
            callback_url: "https://configured.example/callback".into(),
            scopes: vec![],
            instance_url: Some(base.clone()),
        };
        let endpoints = config.sign_in_endpoints().await.expect("discovered");
        (base, endpoints)
    }

    #[tokio::test]
    async fn after_the_switch_login_uses_the_instances_own_endpoints() {
        let (base, endpoints) = sign_in_against(serde_json::json!({
            "issuer": "{base}",
            "authorization_endpoint": "{base}/oauth/authorize",
            "token_endpoint": "{base}/oauth/token",
            "jwks_uri": "{base}/oauth/jwks",
        }))
        .await;

        assert_eq!(endpoints.authorize_url, format!("{base}/oauth/authorize"));
        assert_eq!(endpoints.token_url, format!("{base}/oauth/token"));
        assert_eq!(endpoints.client_id, "cli");
    }

    #[tokio::test]
    async fn before_the_switch_login_uses_the_configured_endpoints() {
        let (_, endpoints) = sign_in_against(serde_json::json!({
            "issuer": "{base}/",
            "authorization_endpoint": "{base}/oauth/authorize",
            "token_endpoint": "{base}/oauth/token",
        }))
        .await;

        assert_eq!(
            endpoints.authorize_url,
            "https://configured.example/authorize"
        );
        assert_eq!(
            endpoints.token_url,
            "https://configured.example/oauth/token"
        );
    }

    /// The error `wait_for_code` returns for one callback request with this query string.
    async fn callback_error(query: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let request = format!("GET /?{query} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let browser = async {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream.write_all(request.as_bytes()).await.expect("send");
            let mut page = String::new();
            stream.read_to_string(&mut page).await.expect("page");
        };
        let (result, ()) = tokio::join!(wait_for_code(&listener), browser);
        result
            .expect_err("an error callback ends the login")
            .to_string()
    }

    #[tokio::test]
    async fn a_callback_error_is_shown_without_control_characters() {
        let shown = callback_error(
            "error=access%1B%5B2J_denied%07&error_description=caf%C3%A9%0D%0A%C2%9B31mclosed%7F",
        )
        .await;
        assert!(!shown.contains(char::is_control), "{shown:?}");
        assert!(
            shown.ends_with("OAuth error: access[2J_denied — café31mclosed"),
            "{shown:?}"
        );
    }

    #[tokio::test]
    async fn a_callback_error_is_shown_without_invisible_or_bidirectional_characters() {
        let hidden = [
            '\u{ad}',
            '\u{61c}',
            '\u{180e}',
            '\u{200b}',
            '\u{200f}',
            '\u{2028}',
            '\u{202e}',
            '\u{2060}',
            '\u{206f}',
            '\u{feff}',
            '\u{e0000}',
            '\u{e007f}',
        ];
        for c in hidden {
            // More of them than the limit, so they are dropped before the text is cut.
            let run = c.to_string().repeat(MAX_ERROR_CHARS + 1);
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("error", &format!("{run}access_denied"))
                .append_pair("error_description", &format!("clo{c}sed"))
                .finish();
            let shown = callback_error(&query).await;
            assert!(
                shown.ends_with("OAuth error: access_denied — closed"),
                "{shown:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_callback_error_is_shown_at_a_bounded_length() {
        let shown = callback_error(&format!(
            "error={}&error_description={}",
            "e".repeat(3000),
            "%C3%A9".repeat(800)
        ))
        .await;
        assert_eq!(shown.matches('é').count(), MAX_DESCRIPTION_CHARS);
        assert!(shown.contains(&format!(": {} — ", "e".repeat(MAX_ERROR_CHARS))));
    }

    #[test]
    fn pkce_challenge_is_valid_s256() {
        let (verifier, challenge) = generate_pkce_pair();
        assert!(verifier.len() >= 43 && verifier.len() <= 128);
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        use sha2::{Digest, Sha256};
        let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, expected);
    }

    #[test]
    fn authorize_url_contains_required_params() {
        let (_verifier, challenge) = generate_pkce_pair();
        let params = AuthorizeParams {
            authorize_url: "https://temperkb.us.auth0.com/authorize".to_string(),
            client_id: "test-client-id".to_string(),
            audience: Some("https://temperkb.io/api".to_string()),
            redirect_uri: "https://temperkb.io/api/auth/cli-callback".to_string(),
            scopes: vec![
                "openid".to_string(),
                "profile".to_string(),
                "email".to_string(),
            ],
            state: 12345u16.to_string(),
            code_challenge: challenge.clone(),
        };
        let url = build_authorize_url(&params).unwrap();
        assert!(url.contains("response_type=code"));
        assert!(url.contains("client_id=test-client-id"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains(&format!("code_challenge={challenge}")));
        assert!(url.contains("audience="));
        // redirect_uri goes to temperkb.io, port is in state
        assert!(url.contains("redirect_uri=https%3A%2F%2Ftemperkb.io%2Fapi%2Fauth%2Fcli-callback"));
        assert!(url.contains("state=12345"));
    }

    #[test]
    fn authorize_url_without_audience() {
        let (_verifier, challenge) = generate_pkce_pair();
        let params = AuthorizeParams {
            authorize_url: "https://example.com/authorize".to_string(),
            client_id: "test".to_string(),
            audience: None,
            redirect_uri: "https://example.com/callback".to_string(),
            scopes: vec!["openid".to_string()],
            state: 9999u16.to_string(),
            code_challenge: challenge,
        };
        let url = build_authorize_url(&params).unwrap();
        assert!(!url.contains("audience="));
    }

    #[tokio::test]
    async fn login_with_empty_callback_returns_not_configured() {
        // Regression: an unconfigured callback URL must fail fast with an
        // actionable message rather than opening a browser to a broken Auth0
        // authorize URL (empty redirect_uri → Auth0 "Oops" page).
        let config = OAuthConfig {
            authorize_url: "https://example.com/authorize".to_string(),
            token_url: "https://example.com/token".to_string(),
            client_id: "test".to_string(),
            audience: None,
            callback_url: String::new(),
            scopes: vec!["openid".to_string()],
            instance_url: None,
        };
        let store = auth::MemoryTokenStore::empty();
        let err = login(&config, &store)
            .await
            .expect_err("empty callback URL must error before opening a browser");
        match err {
            ClientError::NotConfigured(msg) => {
                assert!(msg.contains("temper init"), "got: {msg}");
            }
            other => panic!("expected NotConfigured, got {other:?}"),
        }
    }
}
