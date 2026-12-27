//! An access token the API refuses before it expires, as after a change of signing key: the stored
//! grant is renewed once and the refused request sent again.
//!
//! One local server stands in for the instance, serving its API, its own token endpoint and the
//! document that names it. The stored token is hours from expiry in every test, so nothing here
//! is the refresh that expiry calls for.

use std::sync::Arc;

use base64::Engine;
use chrono::{Duration, Utc};
use secrecy::ExposeSecret;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use temper_client::auth::{DiskTokenStore, MemoryTokenStore, Provider, StoredAuth, TokenStore};
use temper_client::config::{build_client_from, load_cloud_config_from};
use temper_client::error::ClientError;
use temper_client::TemperClient;
use temper_workflow::operations::Surface;

const READ: &str = "/api/contexts";
const WRITE: &str = "/api/auth/slack/link/me";
const TOKEN: &str = "/oauth/token";

/// An unsigned access token whose payload names `iss`.
fn access_token(iss: &str) -> String {
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let claims = serde_json::json!({ "iss": iss });
    format!(
        "{}.{}.sig",
        engine.encode(br#"{"alg":"none"}"#),
        engine.encode(claims.to_string())
    )
}

fn grant(access: String, refresh: Option<&str>) -> StoredAuth {
    StoredAuth {
        provider: Provider::auth0("configured.example"),
        access_token: access.into(),
        refresh_token: refresh.map(|r| r.to_string().into()),
        expires_at: Utc::now() + Duration::hours(20),
        profile_id: None,
        device_id: None,
    }
}

struct Instance(MockServer);

impl Instance {
    /// An instance that issues its own tokens and accepts only the bearer `accepted`.
    async fn accepting(accepted: &str) -> Self {
        let server = MockServer::start().await;
        let base = server.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/oauth-authorization-server"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": base,
                "authorization_endpoint": format!("{base}/oauth/authorize"),
                "token_endpoint": format!("{base}{TOKEN}"),
                "jwks_uri": format!("{base}/oauth/jwks"),
            })))
            .mount(&server)
            .await;
        let bearer = format!("Bearer {accepted}");
        Mock::given(path(READ))
            .and(header("authorization", bearer.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(path(WRITE))
            .and(header("authorization", bearer.as_str()))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "disconnected": [] })),
            )
            .mount(&server)
            .await;
        for route in [READ, WRITE] {
            Mock::given(path(route))
                .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                    "error": {
                        "code": "UNAUTHORIZED",
                        "message": "Unauthorized: authentication required",
                    }
                })))
                .with_priority(10)
                .mount(&server)
                .await;
        }
        Self(server)
    }

    /// The token endpoint answers a refresh with `renewed`.
    async fn renewing(self) -> Self {
        Mock::given(method("POST"))
            .and(path(TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "renewed",
                "refresh_token": "rotated",
                "expires_in": 86400,
            })))
            .mount(&self.0)
            .await;
        self
    }

    fn own_grant(&self) -> StoredAuth {
        grant(access_token(&self.0.uri()), Some("original"))
    }

    fn client(&self, store: Arc<dyn TokenStore>) -> TemperClient {
        let base = self.0.uri();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let text = format!(
            r#"
[vault]
path = "/unused"

[cloud]
api_url = "{base}"

[auth]
provider = "instance"

[[auth.providers]]
name = "instance"
authorize_url = "https://configured.example/authorize"
token_url = "https://configured.example/oauth/token"
client_id = "cli-client"
audience = "https://configured.example/api"
discover = true
"#
        );
        std::fs::write(&file, text).unwrap();
        let config = load_cloud_config_from(&file).unwrap();
        temp_env::with_vars_unset(["TEMPER_API_URL"], || {
            build_client_from(&config, store, Surface::CliCloud).unwrap()
        })
    }

    async fn hits(&self, route: &str) -> usize {
        self.0
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == route)
            .count()
    }
}

fn held(store: &dyn TokenStore) -> (String, String) {
    let auth = store.load().unwrap().unwrap();
    (
        auth.access_token.expose_secret().to_string(),
        auth.refresh_token.unwrap().expose_secret().to_string(),
    )
}

#[tokio::test]
async fn a_refused_read_renews_and_is_sent_again() {
    let instance = Instance::accepting("renewed").await.renewing().await;
    let store = Arc::new(MemoryTokenStore::with_auth(instance.own_grant()));
    let client = instance.client(store.clone());

    client.contexts().list().await.unwrap();

    assert_eq!(instance.hits(TOKEN).await, 1);
    assert_eq!(instance.hits(READ).await, 2);
    assert_eq!(held(&*store), ("renewed".into(), "rotated".into()));

    // The next request starts from the renewed token.
    client.contexts().list().await.unwrap();
    assert_eq!(instance.hits(TOKEN).await, 1);
    assert_eq!(instance.hits(READ).await, 3);
}

#[tokio::test]
async fn a_refused_write_renews_and_is_sent_again() {
    let instance = Instance::accepting("renewed").await.renewing().await;
    let store = Arc::new(MemoryTokenStore::with_auth(instance.own_grant()));

    instance
        .client(store)
        .slack()
        .disconnect_me()
        .await
        .unwrap();

    assert_eq!(instance.hits(TOKEN).await, 1);
    assert_eq!(instance.hits(WRITE).await, 2);
}

#[tokio::test]
async fn a_renewed_token_refused_in_turn_is_not_renewed_again() {
    let instance = Instance::accepting("nothing").await.renewing().await;
    let store = Arc::new(MemoryTokenStore::with_auth(instance.own_grant()));
    let client = instance.client(store);

    for _ in 0..2 {
        let err = client.contexts().list().await.unwrap_err();
        assert!(
            matches!(err, ClientError::UnauthorizedDetails { .. }),
            "{err:?}"
        );
    }

    assert_eq!(instance.hits(TOKEN).await, 1);
    assert_eq!(instance.hits(READ).await, 3);
}

#[tokio::test]
async fn a_refused_renewal_leaves_the_apis_refusal_and_the_grant() {
    let instance = Instance::accepting("renewed").await;
    Mock::given(path(TOKEN))
        .respond_with(ResponseTemplate::new(400))
        .mount(&instance.0)
        .await;
    let before = instance.own_grant();
    let access = before.access_token.expose_secret().to_string();
    let store = Arc::new(MemoryTokenStore::with_auth(before));

    let err = instance
        .client(store.clone())
        .contexts()
        .list()
        .await
        .unwrap_err();

    assert!(err.to_string().contains("temper auth login"), "{err}");
    assert_eq!(instance.hits(READ).await, 1);
    assert_eq!(held(&*store), (access, "original".into()));
}

#[tokio::test]
async fn a_grant_with_no_refresh_token_stands_refused() {
    let instance = Instance::accepting("renewed").await.renewing().await;
    let auth = grant(access_token(&instance.0.uri()), None);
    let store = Arc::new(MemoryTokenStore::with_auth(auth));

    let err = instance.client(store).contexts().list().await.unwrap_err();

    assert!(
        matches!(err, ClientError::UnauthorizedDetails { .. }),
        "{err:?}"
    );
    assert_eq!(instance.hits(TOKEN).await, 0);
}

#[tokio::test]
async fn a_grant_another_command_renewed_is_used_without_spending_the_refresh_token() {
    let instance = Instance::accepting("theirs").await.renewing().await;
    let store = Arc::new(MemoryTokenStore::with_auth(instance.own_grant()));
    let client = instance.client(store.clone());
    store
        .save(&grant("theirs".into(), Some("their-refresh")))
        .unwrap();

    client.contexts().list().await.unwrap();

    assert_eq!(instance.hits(TOKEN).await, 0);
    assert_eq!(held(&*store), ("theirs".into(), "their-refresh".into()));
}

#[tokio::test]
async fn a_credential_from_another_sign_in_server_is_not_sent_and_names_the_change() {
    let instance = Instance::accepting("renewed").await.renewing().await;
    let auth = grant(
        access_token("https://configured.example/"),
        Some("original"),
    );
    let store = Arc::new(MemoryTokenStore::with_auth(auth));

    let err = instance
        .client(store.clone())
        .contexts()
        .list()
        .await
        .unwrap_err();

    assert!(matches!(err, ClientError::SignInServerChanged), "{err:?}");
    assert_eq!(instance.hits(TOKEN).await, 0);
    assert_eq!(held(&*store).1, "original");
}

/// On one runtime thread, over the store whose refresh lock blocks: a second task waiting on that
/// lock would stop the first from finishing.
#[tokio::test(flavor = "current_thread")]
async fn requests_refused_together_renew_once_between_them() {
    let instance = Instance::accepting("renewed").await.renewing().await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DiskTokenStore::at(dir.path().join("auth.json")));
    store.save(&instance.own_grant()).unwrap();
    let client = instance.client(store.clone());

    let (contexts, write) = (client.contexts(), client.slack());
    let (a, b, c) = tokio::join!(contexts.list(), contexts.list(), write.disconnect_me());

    a.unwrap();
    b.unwrap();
    c.unwrap();
    assert_eq!(instance.hits(TOKEN).await, 1);
    assert_eq!(held(&*store), ("renewed".into(), "rotated".into()));
}
