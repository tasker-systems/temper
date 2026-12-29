//! A token from an issuer the instance lists as retired is refused with the way back.
//!
//! The witness for `AUTH_RETIRED_ISSUERS` on the API: a bearer whose `kid` names no published key,
//! and whose unverified `iss` is a configured retired issuer, is refused `401` with
//! [`RETIRED_ISSUER_MESSAGE`] on every path that refuses it — bearer routes, signature and cron
//! doors, the intake, unmatched paths and the refused prefix alike, so the crafted token cannot
//! tell one kind of path from another. The same bearer on an instance without the configuration,
//! a bearer naming any other issuer, and any bearer while the key store is unavailable keep the
//! answers they had. Each request is refused before identity, so nothing here touches a database:
//! the pool is lazy and never connects.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::Method;
use axum::http::{header, Request, StatusCode};
use axum::response::IntoResponse;
use jsonwebtoken::{encode, EncodingKey, Header};
use serde_json::{json, Value};
use temper_core::internal_sig::{
    MAX_BODY_BYTES, NONCE_HEADER, SIGNATURE_V2_HEADER, TIMESTAMP_HEADER,
};
use temper_services::auth::retired_issuer::RETIRED_ISSUER_MESSAGE;
use temper_services::error::UNAVAILABLE_MESSAGE;
use temper_services::{
    auth_config::{AuthConfig, AuthMode},
    config::ApiConfig,
    state::{AppState, JwksKeyStore},
};
use tokio::net::TcpListener;
use tower::ServiceExt;

const RETIRED: &str = "https://retired-tenant.example/";
const UNIFORM: &str = "Unauthorized: authentication required";

/// A JWKS endpoint on loopback publishing one named key, so a token naming any other `kid` is
/// refused as unpublished — the shape of every token minted before an issuer change.
async fn jwks_url() -> String {
    switchable_jwks_url(Arc::new(AtomicBool::new(true))).await
}

/// [`jwks_url`], answering `500` while `serving` is false.
async fn switchable_jwks_url(serving: Arc<AtomicBool>) -> String {
    // RFC 8037 §A.2's Ed25519 public key; it is only ever looked up, never used to verify.
    let jwks = json!({ "keys": [{
        "kty": "OKP", "crv": "Ed25519", "kid": "current",
        "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo",
    }]});
    let app = axum::Router::new().route(
        "/jwks",
        axum::routing::get(move || {
            let jwks = jwks.clone();
            let serving = serving.load(Ordering::SeqCst);
            async move {
                if serving {
                    axum::Json(jwks).into_response()
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    format!("http://{addr}/jwks")
}

fn app(jwks_url: String, retired_issuers: Vec<String>) -> axum::Router {
    let config = ApiConfig {
        database_url: "unused".to_string(),
        auth: AuthConfig {
            issuer: "https://instance.example/".to_string(),
            jwks_url: jwks_url.clone(),
            audience: "https://instance.example/api".to_string(),
            mcp_audience: "https://instance.example/api".to_string(),
            mode: AuthMode::TemperAs,
            retired_issuers,
        },
        auth_provider_name: "test-provider".to_string(),
        cors_origins: vec![],
        port: 0,
        enable_swagger: false,
        internal_reconcile_secret: None,
        embed_dispatch_secret: None,
        cron_host: None,
        sensitivity_sweep_salt: None,
        sensitivity_sweep_enabled: false,
        mcp_service_secret: None,
        vercel_connect: None,
        github_webhook_secret: None,
        slack_link: None,
        slack_mint_secret: None,
        rate_limit: None,
        blob: None,
        blob_disabled_by_policy: false,
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .expect("lazy pool");
    temper_api::create_app(AppState::new(pool, JwksKeyStore::new(jwks_url), config))
}

/// A bearer naming an unpublished `kid` and the given `iss`. Its signature is never checked: the
/// key lookup refuses it first.
fn bearer(iss: &str) -> String {
    bearer_naming("retired-key", iss)
}

/// A bearer naming `kid` and `iss`, signed with a key nothing publishes.
fn bearer_naming(kid: &str, iss: &str) -> String {
    let mut header = Header::new(jsonwebtoken::Algorithm::HS256);
    header.kid = Some(kid.to_string());
    let claims = json!({
        "iss": iss, "sub": "auth0|someone", "aud": "https://instance.example/api",
        "exp": 9_999_999_999u64,
    });
    encode(
        &header,
        &claims,
        &EncodingKey::from_secret(b"unrelated").expect("key"),
    )
    .expect("encode")
}

/// One path of each kind that refuses an unauthenticated caller: a bearer route, an unmatched
/// path, a cron door, the webhook intake, and the refused `/internal/` prefix.
const PATHS: [(Method, &str); 5] = [
    (Method::GET, "/api/contexts"),
    (Method::GET, "/api/no-such-route"),
    (Method::GET, "/api/embed/dispatch"),
    (Method::POST, "/api/intake/webhook"),
    (Method::GET, "/internal/anything"),
];

/// A whole answer: status, every header but `x-request-id` (minted per request) sorted by name,
/// and body bytes.
type Answer = (StatusCode, Vec<(String, String)>, Vec<u8>);

/// The answer to `method path` carrying `token`, and, when `signed_body` is set, the three
/// signature headers with a body of that many bytes.
async fn answer(
    app: axum::Router,
    method: Method,
    path: &str,
    token: &str,
    signed_body: Option<usize>,
) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let body = match signed_body {
        Some(len) => {
            request = request
                .header(TIMESTAMP_HEADER, "1")
                .header(NONCE_HEADER, "0".repeat(32))
                .header(SIGNATURE_V2_HEADER, "00".repeat(32))
                .header(header::CONTENT_LENGTH, len);
            Body::from(vec![b'x'; len])
        }
        None => Body::empty(),
    };
    let response = app
        .oneshot(request.body(body).expect("request"))
        .await
        .expect("router answers");
    let status = response.status();
    let mut headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter(|(name, _)| name.as_str() != "x-request-id")
        .map(|(name, value)| {
            (
                name.to_string(),
                value.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    headers.sort();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body")
        .to_vec();
    (status, headers, body)
}

/// The `error.message` of an answer's envelope.
fn message(answer: &Answer) -> String {
    let body: Value = serde_json::from_slice(&answer.2).expect("json envelope");
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// `(status, error.message)` for a GET carrying `token`.
async fn refusal(app: axum::Router, path: &str, token: &str) -> (StatusCode, String) {
    refusal_on(app, Method::GET, path, token).await
}

/// `(status, error.message)` for `method path` carrying `token`.
async fn refusal_on(
    app: axum::Router,
    method: Method,
    path: &str,
    token: &str,
) -> (StatusCode, String) {
    let got = answer(app, method, path, token, None).await;
    (got.0, message(&got))
}

/// FAILS IF: a retired issuer's token stops being refused with the way back on any kind of path,
/// or the answer differs in any byte or header between kinds — either would let the crafted token
/// tell one kind from the others — or it is admitted at all. A signed request whose body is over
/// the signature gates' read is refused before routing, so it is its own kind.
#[tokio::test]
async fn a_retired_issuers_token_is_refused_with_the_way_back_on_every_path() {
    let url = jwks_url().await;
    let mut answers = Vec::new();
    for (method, path) in PATHS {
        let app = app(url.clone(), vec![RETIRED.into()]);
        answers.push((
            path,
            answer(app, method, path, &bearer(RETIRED), None).await,
        ));
    }
    for path in ["/api/contexts", "/internal/anything"] {
        let app = app(url.clone(), vec![RETIRED.into()]);
        let oversized = Some(MAX_BODY_BYTES + 1);
        let got = answer(app, Method::POST, path, &bearer(RETIRED), oversized).await;
        answers.push((path, got));
    }
    let (_, first) = &answers[0];
    assert_eq!(first.0, StatusCode::UNAUTHORIZED);
    assert_eq!(message(first), RETIRED_ISSUER_MESSAGE);
    for (path, got) in &answers {
        assert_eq!(got, first, "{path}");
    }

    // Only the body changes: the security headers and everything else the uniform refusal carries
    // are kept.
    let (method, path) = PATHS[0].clone();
    let uniform = answer(app(url, vec![]), method, path, &bearer(RETIRED), None).await;
    let headers = |a: &Answer| {
        let mut h = a.1.clone();
        h.retain(|(name, _)| name != "content-length");
        h
    };
    assert_eq!(message(&uniform), UNIFORM);
    assert_eq!(headers(first), headers(&uniform));
}

/// FAILS IF: the way back displaces the "unavailable" answer while the key store cannot be read:
/// an unpublished `kid` cannot be told from a store that failed to load.
#[tokio::test]
async fn an_unavailable_key_store_still_answers_unavailable() {
    let app = app("http://127.0.0.1:1/jwks".to_string(), vec![RETIRED.into()]);
    let got = refusal(app, "/api/contexts", &bearer(RETIRED)).await;
    assert_eq!(
        got,
        (StatusCode::UNAUTHORIZED, UNAVAILABLE_MESSAGE.to_string())
    );
}

/// FAILS IF: the way back is chosen before "unavailable". The request that arrives while the store
/// is failing runs the refresh that recovers it, so by the time its answer is chosen the key lookup
/// can name the `kid` unpublished; it still answers "unavailable", as every door's first request
/// after an outage does. The next request gets the way back.
#[tokio::test]
async fn the_request_that_sees_the_store_recover_still_answers_unavailable() {
    let serving = Arc::new(AtomicBool::new(false));
    let app = app(
        switchable_jwks_url(serving.clone()).await,
        vec![RETIRED.into()],
    );
    let unavailable = (StatusCode::UNAUTHORIZED, UNAVAILABLE_MESSAGE.to_string());
    let got = refusal(app.clone(), "/api/contexts", &bearer(RETIRED)).await;
    assert_eq!(got, unavailable, "during the outage");

    serving.store(true, Ordering::SeqCst);
    // The store's failed-refresh backoff.
    tokio::time::sleep(std::time::Duration::from_millis(5500)).await;

    let got = refusal(app.clone(), "/api/contexts", &bearer(RETIRED)).await;
    assert_eq!(got, unavailable, "the recovering request");
    let got = refusal(app, "/api/contexts", &bearer(RETIRED)).await;
    assert_eq!(
        got,
        (StatusCode::UNAUTHORIZED, RETIRED_ISSUER_MESSAGE.to_string()),
        "after recovery"
    );
}

/// FAILS IF: an instance without `AUTH_RETIRED_ISSUERS`, a token naming an issuer it does not
/// list, or a retired `iss` under a published `kid`, answers anything but the uniform refusal.
#[tokio::test]
async fn without_a_match_the_refusal_is_unchanged() {
    let url = jwks_url().await;
    let uniform = (StatusCode::UNAUTHORIZED, UNIFORM.to_string());
    for (method, path) in PATHS {
        let unconfigured = app(url.clone(), vec![]);
        let got = refusal_on(unconfigured, method.clone(), path, &bearer(RETIRED)).await;
        assert_eq!(got, uniform, "unconfigured {path}");

        let other = bearer("https://someone-else.example/");
        let got = refusal_on(
            app(url.clone(), vec![RETIRED.into()]),
            method.clone(),
            path,
            &other,
        )
        .await;
        assert_eq!(got, uniform, "other issuer {path}");

        // A retired `iss` under a published `kid` is a forgery, not an old sign-in.
        let published = bearer_naming("current", RETIRED);
        let got = refusal_on(
            app(url.clone(), vec![RETIRED.into()]),
            method,
            path,
            &published,
        )
        .await;
        assert_eq!(got, uniform, "published kid {path}");
    }
}
