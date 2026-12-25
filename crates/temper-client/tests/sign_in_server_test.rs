//! Where a login and a refresh go when the provider's sign-in server is read from the instance.
//!
//! Each test stands up a local instance that serves one of the two documents an instance can
//! answer `/.well-known/oauth-authorization-server` with, plus a separate stand-in for the
//! configured (external) sign-in server, and records which token endpoint, if any, received the
//! refresh token.

use base64::Engine;
use chrono::{Duration, Utc};
use secrecy::ExposeSecret;
use temper_client::auth::{
    get_valid_token_for, MemoryTokenStore, Provider, StoredAuth, TokenStore,
};
use temper_client::error::ClientError;
use temper_client::login::OAuthConfig;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const WELL_KNOWN: &str = "/.well-known/oauth-authorization-server";

/// A local instance plus the configured sign-in server it may be fronted by.
struct Fixture {
    instance: MockServer,
    configured: MockServer,
}

impl Fixture {
    async fn start() -> Self {
        Self {
            instance: MockServer::start().await,
            configured: MockServer::start().await,
        }
    }

    /// The instance issues its own tokens: its document carries `jwks_uri`.
    async fn switched(&self) {
        let base = self.instance.uri();
        self.serve_document(serde_json::json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "jwks_uri": format!("{base}/oauth/jwks"),
        }))
        .await;
    }

    /// The instance is fronted by the configured sign-in server: no `jwks_uri`, and the issuer is
    /// the instance with a trailing slash.
    async fn fronted(&self) {
        let base = self.instance.uri();
        self.serve_document(serde_json::json!({
            "issuer": format!("{base}/"),
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
        }))
        .await;
    }

    async fn serve_document(&self, doc: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(WELL_KNOWN))
            .respond_with(ResponseTemplate::new(200).set_body_json(doc))
            .mount(&self.instance)
            .await;
    }

    /// Both token endpoints answer a refresh; the tests count which one was asked.
    async fn token_endpoints(&self) {
        for server in [&self.instance, &self.configured] {
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "refreshed",
                    "refresh_token": "rotated",
                    "expires_in": 3600,
                })))
                .mount(server)
                .await;
        }
    }

    fn configured_issuer(&self) -> String {
        format!("{}/", self.configured.uri())
    }

    fn oauth(&self, read_from_instance: bool) -> OAuthConfig {
        let configured = self.configured.uri();
        OAuthConfig {
            authorize_url: format!("{configured}/authorize"),
            token_url: format!("{configured}/oauth/token"),
            client_id: "cli-client".into(),
            audience: None,
            callback_url: "http://127.0.0.1:1/callback".into(),
            scopes: vec![],
            instance_url: read_from_instance.then(|| self.instance.uri()),
        }
    }

    async fn token_posts(&self, server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .count()
    }

    async fn posts(&self) -> (usize, usize) {
        (
            self.token_posts(&self.instance).await,
            self.token_posts(&self.configured).await,
        )
    }
}

/// An unsigned access token whose payload names `iss` (or none), due for refresh.
fn access_token(iss: Option<&str>) -> String {
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let mut claims = serde_json::json!({ "exp": (Utc::now() + Duration::minutes(1)).timestamp() });
    if let Some(iss) = iss {
        claims["iss"] = serde_json::Value::String(iss.to_string());
    }
    format!(
        "{}.{}.sig",
        engine.encode(br#"{"alg":"none"}"#),
        engine.encode(claims.to_string())
    )
}

fn store_holding(access: String) -> MemoryTokenStore {
    MemoryTokenStore::with_auth(StoredAuth {
        provider: Provider::auth0("configured.example"),
        access_token: access.into(),
        refresh_token: Some("original".to_string().into()),
        expires_at: Utc::now() + Duration::minutes(1),
        profile_id: None,
        device_id: None,
    })
}

fn refresh_token_held(store: &MemoryTokenStore) -> String {
    store
        .load()
        .unwrap()
        .unwrap()
        .refresh_token
        .unwrap()
        .expose_secret()
        .to_string()
}

#[tokio::test]
async fn before_the_switch_a_credential_refreshes_at_the_configured_endpoint() {
    let f = Fixture::start().await;
    f.fronted().await;
    f.token_endpoints().await;
    let store = store_holding(access_token(Some(&f.configured_issuer())));

    let token = get_valid_token_for(&store, &f.oauth(true)).await.unwrap();

    assert_eq!(token, "refreshed");
    assert_eq!(f.posts().await, (0, 1));
}

#[tokio::test]
async fn before_the_switch_an_unreadable_issuer_still_refreshes() {
    let f = Fixture::start().await;
    f.fronted().await;
    f.token_endpoints().await;
    let store = store_holding(access_token(None));

    let token = get_valid_token_for(&store, &f.oauth(true)).await.unwrap();

    assert_eq!(token, "refreshed");
    assert_eq!(f.posts().await, (0, 1));
}

#[tokio::test]
async fn after_the_switch_a_credential_from_the_old_server_is_not_sent() {
    let f = Fixture::start().await;
    f.switched().await;
    f.token_endpoints().await;
    let store = store_holding(access_token(Some(&f.configured_issuer())));

    let err = get_valid_token_for(&store, &f.oauth(true))
        .await
        .unwrap_err();

    assert!(matches!(err, ClientError::SignInServerChanged), "{err:?}");
    assert!(err.to_string().contains("temper auth login"), "{err}");
    assert_eq!(f.posts().await, (0, 0));
    assert_eq!(refresh_token_held(&store), "original");
}

#[tokio::test]
async fn after_the_switch_an_unreadable_issuer_is_not_sent() {
    let f = Fixture::start().await;
    f.switched().await;
    f.token_endpoints().await;
    let store = store_holding(access_token(None));

    let err = get_valid_token_for(&store, &f.oauth(true))
        .await
        .unwrap_err();

    assert!(matches!(err, ClientError::SignInServerChanged), "{err:?}");
    assert_eq!(f.posts().await, (0, 0));
}

#[tokio::test]
async fn after_the_switch_the_instances_own_credential_refreshes_at_the_instance() {
    let f = Fixture::start().await;
    f.switched().await;
    f.token_endpoints().await;
    let store = store_holding(access_token(Some(&f.instance.uri())));

    let token = get_valid_token_for(&store, &f.oauth(true)).await.unwrap();

    assert_eq!(token, "refreshed");
    assert_eq!(f.posts().await, (1, 0));
    assert_eq!(refresh_token_held(&store), "rotated");
}

#[tokio::test]
async fn after_a_rollback_the_instances_own_credential_is_not_sent_to_the_configured_server() {
    let f = Fixture::start().await;
    f.fronted().await;
    f.token_endpoints().await;
    let store = store_holding(access_token(Some(&f.instance.uri())));

    let err = get_valid_token_for(&store, &f.oauth(true))
        .await
        .unwrap_err();

    assert!(matches!(err, ClientError::SignInServerChanged), "{err:?}");
    assert_eq!(f.posts().await, (0, 0));
    assert_eq!(refresh_token_held(&store), "original");
}

#[tokio::test]
async fn a_failed_fetch_at_refresh_sends_nothing_and_keeps_the_credential() {
    let f = Fixture::start().await;
    Mock::given(method("GET"))
        .and(path(WELL_KNOWN))
        .respond_with(ResponseTemplate::new(503))
        .mount(&f.instance)
        .await;
    f.token_endpoints().await;
    let store = store_holding(access_token(Some(&f.configured_issuer())));

    let err = get_valid_token_for(&store, &f.oauth(true))
        .await
        .unwrap_err();

    match &err {
        ClientError::SignInServerUnreadable { url, .. } => {
            assert_eq!(url, &format!("{}{WELL_KNOWN}", f.instance.uri()));
        }
        other => panic!("expected SignInServerUnreadable, got {other:?}"),
    }
    assert_eq!(f.posts().await, (0, 0));
    assert_eq!(refresh_token_held(&store), "original");
}

#[tokio::test]
async fn a_provider_not_read_from_the_instance_makes_no_discovery_request() {
    let f = Fixture::start().await;
    f.switched().await;
    f.token_endpoints().await;
    let store = store_holding(access_token(Some(&f.configured_issuer())));

    let token = get_valid_token_for(&store, &f.oauth(false)).await.unwrap();

    assert_eq!(token, "refreshed");
    assert_eq!(f.posts().await, (0, 1));
    let gets = f.instance.received_requests().await.unwrap_or_default();
    assert!(gets.is_empty(), "no request reaches the instance: {gets:?}");
}

#[tokio::test]
async fn a_grant_with_no_refresh_token_reads_nothing_and_sends_nothing() {
    let f = Fixture::start().await;
    f.switched().await;
    f.token_endpoints().await;
    let store = MemoryTokenStore::with_auth(StoredAuth {
        refresh_token: None,
        ..store_holding(access_token(Some(&f.configured_issuer())))
            .load()
            .unwrap()
            .unwrap()
    });

    let err = get_valid_token_for(&store, &f.oauth(true))
        .await
        .unwrap_err();

    assert!(matches!(err, ClientError::TokenExpired), "{err:?}");
    let requests = f.instance.received_requests().await.unwrap_or_default();
    assert!(
        requests.is_empty(),
        "nothing reaches the instance: {requests:?}"
    );
    assert_eq!(f.posts().await, (0, 0));
}

#[tokio::test]
async fn a_failed_fetch_at_login_stops_before_the_browser_opens() {
    let f = Fixture::start().await;
    Mock::given(method("GET"))
        .and(path(WELL_KNOWN))
        .respond_with(ResponseTemplate::new(404))
        .mount(&f.instance)
        .await;
    let store = MemoryTokenStore::empty();

    let err = temper_client::login::login(&f.oauth(true), &store)
        .await
        .unwrap_err();

    assert!(
        err.to_string()
            .contains(&format!("{}{WELL_KNOWN}", f.instance.uri())),
        "names the URL: {err}"
    );
    assert!(store.load().unwrap().is_none());
}
