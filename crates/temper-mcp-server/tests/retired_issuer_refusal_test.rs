//! The MCP edge refuses a token from a retired issuer with the way back.
//!
//! A bearer whose `kid` names no published key and whose unverified `iss` is listed in
//! `AUTH_RETIRED_ISSUERS` keeps the edge's `401` and its `WWW-Authenticate` challenge (which is what
//! sends an MCP client back through sign-in), and its body says how to sign in again. Without the
//! configuration, or for any other issuer, the body is the edge's usual one.

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use jsonwebtoken::{encode, EncodingKey, Header};
use serde_json::json;
use temper_services::auth::retired_issuer::RETIRED_ISSUER_MESSAGE;
use temper_services::state::JwksKeyStore;
use tokio::net::TcpListener;
use tower::ServiceExt;

mod common;

const RETIRED: &str = "https://retired-tenant.example/";

/// A loopback JWKS publishing one named key, so any other `kid` is unpublished.
async fn jwks_url() -> String {
    // RFC 8037 §A.2's Ed25519 public key; it is only ever looked up, never used to verify.
    let jwks = json!({ "keys": [{
        "kty": "OKP", "crv": "Ed25519", "kid": "current",
        "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo",
    }]});
    let app = axum::Router::new().route(
        "/jwks",
        axum::routing::get(move || {
            let jwks = jwks.clone();
            async move { axum::Json(jwks) }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    format!("http://{addr}/jwks")
}

fn router(jwks_url: String, retired_issuers: Vec<String>) -> axum::Router {
    let mut edge = common::state_with_cors_origins(vec![]);
    edge.config.auth.retired_issuers = retired_issuers;
    edge.jwks_store = JwksKeyStore::new(jwks_url);
    common::build_router(edge, common::discovery_config())
}

fn bearer(iss: &str) -> String {
    let mut header = Header::new(jsonwebtoken::Algorithm::HS256);
    header.kid = Some("retired-key".to_string());
    let claims = json!({ "iss": iss, "sub": "auth0|someone", "exp": 9_999_999_999u64 });
    let key = EncodingKey::from_secret(b"unrelated").expect("key");
    encode(&header, &claims, &key).expect("encode")
}

/// `(status, has a WWW-Authenticate challenge, body)` for `POST /mcp` carrying `token`.
async fn refusal(router: axum::Router, token: &str) -> (StatusCode, bool, String) {
    let response = router
        .oneshot(
            Request::post("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await
        .expect("router answers");
    let status = response.status();
    let challenged = response.headers().contains_key(header::WWW_AUTHENTICATE);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        challenged,
        String::from_utf8(body.to_vec()).expect("utf-8"),
    )
}

/// FAILS IF: a retired issuer's token stops being refused with the challenge and the way back.
#[tokio::test]
async fn a_retired_issuers_token_is_refused_with_the_way_back() {
    let got = refusal(
        router(jwks_url().await, vec![RETIRED.into()]),
        &bearer(RETIRED),
    )
    .await;
    assert_eq!(
        got,
        (
            StatusCode::UNAUTHORIZED,
            true,
            RETIRED_ISSUER_MESSAGE.to_string()
        )
    );
}

/// FAILS IF: an unconfigured edge, or a token naming an unlisted issuer, answers anything but the
/// edge's usual refusal.
#[tokio::test]
async fn without_a_match_the_refusal_is_unchanged() {
    let usual = (
        StatusCode::UNAUTHORIZED,
        true,
        "Authentication required".to_string(),
    );
    let url = jwks_url().await;
    assert_eq!(
        refusal(router(url.clone(), vec![]), &bearer(RETIRED)).await,
        usual
    );
    assert_eq!(
        refusal(
            router(url, vec![RETIRED.into()]),
            &bearer("https://someone-else.example/")
        )
        .await,
        usual
    );
}
