//! A machine credential from `TEMPER_M2M_*`: what the environment must hold, what goes on the
//! wire to the token endpoint, and when the store mints again.
//!
//! The variables and their order against `TEMPER_AUTH` and `TEMPER_TOKEN` are the headless
//! contract in `docs/concepts/trust-boundary.md`, which the three SDKs read the same way.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use secrecy::ExposeSecret;
use serde_json::json;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use temper_client::auth::{AmbientAuth, TokenStore};
use temper_client::error::ClientError;
use temper_client::login::OAuthConfig;
use temper_client::m2m::{MachineCredentials, MachineTokenStore};
use temper_client::TemperClient;

const SECRET: &str = "s3cret-value-never-echoed";

/// Every variable the contract reads, unset, then `vars` over them.
fn with_env<R>(vars: &[(&str, &str)], f: impl FnOnce() -> R) -> R {
    let mut pinned: Vec<(&str, Option<&str>)> = vec![
        ("TEMPER_M2M_CLIENT_ID", None),
        ("TEMPER_M2M_CLIENT_SECRET", None),
        ("TEMPER_M2M_TOKEN_URL", None),
        ("TEMPER_M2M_AUDIENCE", None),
        ("TEMPER_TOKEN", None),
        ("TEMPER_AUTH", None),
        ("TEMPER_DEVICE_ID", None),
    ];
    for (k, v) in vars {
        pinned.retain(|(name, _)| name != k);
        pinned.push((k, Some(v)));
    }
    temp_env::with_vars(pinned, f)
}

fn full_set() -> Vec<(&'static str, &'static str)> {
    vec![
        ("TEMPER_M2M_CLIENT_ID", "tmpr_client"),
        ("TEMPER_M2M_CLIENT_SECRET", SECRET),
        (
            "TEMPER_M2M_TOKEN_URL",
            "https://issuer.example.com/oauth/token",
        ),
    ]
}

fn refusal(vars: &[(&str, &str)]) -> String {
    let err = with_env(vars, MachineCredentials::from_env).expect_err("must be refused");
    let message = err.to_string();
    assert!(
        matches!(err, ClientError::NotConfigured(_)),
        "a refused environment is a configuration error: {err:?}"
    );
    assert!(
        !message.contains(SECRET),
        "the secret is never echoed: {message}"
    );
    message
}

// --- the environment ---

#[test]
fn an_unset_set_changes_nothing() {
    assert!(with_env(&[], MachineCredentials::from_env)
        .expect("no machine variable is not an error")
        .is_none());
}

#[test]
fn empty_values_read_as_unset() {
    let empty = [
        ("TEMPER_M2M_CLIENT_ID", ""),
        ("TEMPER_M2M_CLIENT_SECRET", ""),
        ("TEMPER_M2M_TOKEN_URL", ""),
        ("TEMPER_M2M_AUDIENCE", ""),
    ];
    assert!(with_env(&empty, MachineCredentials::from_env)
        .expect("empty is unset")
        .is_none());

    let mut one_empty = full_set();
    one_empty.retain(|(k, _)| *k != "TEMPER_M2M_CLIENT_SECRET");
    one_empty.push(("TEMPER_M2M_CLIENT_SECRET", ""));
    let message = refusal(&one_empty);
    assert!(
        message.contains("TEMPER_M2M_CLIENT_SECRET is missing"),
        "{message}"
    );
}

#[test]
fn the_full_set_is_read_and_its_debug_form_carries_no_secret() {
    let mut vars = full_set();
    vars.push(("TEMPER_M2M_AUDIENCE", "https://api.example.com"));
    let credentials = with_env(&vars, MachineCredentials::from_env)
        .expect("a full set is read")
        .expect("and is some");
    let debug = format!("{credentials:?}");
    assert!(debug.contains("tmpr_client"), "{debug}");
    assert!(!debug.contains(SECRET), "{debug}");
}

#[test]
fn a_partial_set_names_every_missing_variable() {
    let message = refusal(&[("TEMPER_M2M_CLIENT_ID", "tmpr_client")]);
    assert!(
        message.contains("TEMPER_M2M_CLIENT_SECRET, TEMPER_M2M_TOKEN_URL are missing"),
        "{message}"
    );

    // The audience alone is a partial set too: it says a machine credential was meant.
    let message = refusal(&[("TEMPER_M2M_AUDIENCE", "https://api.example.com")]);
    for name in [
        "TEMPER_M2M_CLIENT_ID",
        "TEMPER_M2M_CLIENT_SECRET",
        "TEMPER_M2M_TOKEN_URL",
    ] {
        assert!(message.contains(name), "{name} unnamed: {message}");
    }

    let message = refusal(&[
        ("TEMPER_M2M_CLIENT_ID", "tmpr_client"),
        ("TEMPER_M2M_CLIENT_SECRET", SECRET),
    ]);
    assert!(
        message.contains("TEMPER_M2M_TOKEN_URL is missing"),
        "{message}"
    );
}

#[test]
fn the_set_beside_temper_token_is_refused() {
    let mut vars = full_set();
    vars.push(("TEMPER_TOKEN", "a.b.c"));
    let message = refusal(&vars);
    assert!(message.contains("TEMPER_TOKEN"), "{message}");
}

#[test]
fn the_set_beside_temper_auth_is_refused_from_either_side() {
    let mut vars = full_set();
    vars.push(("TEMPER_AUTH", "ambient"));
    let message = refusal(&vars);
    assert!(message.contains("TEMPER_AUTH"), "{message}");

    // The ambient reader refuses it too, so neither custody wins by being read first. One
    // machine variable is enough.
    let err = with_env(
        &[
            ("TEMPER_AUTH", "ambient"),
            ("TEMPER_M2M_CLIENT_ID", "tmpr_client"),
        ],
        AmbientAuth::from_env,
    )
    .expect_err("ambient beside a machine variable is two custody claims");
    assert!(
        err.to_string().contains("TEMPER_M2M_CLIENT_ID is also set"),
        "{err}"
    );
}

#[test]
fn a_plaintext_token_url_off_loopback_is_refused() {
    let mut vars = full_set();
    vars.retain(|(k, _)| *k != "TEMPER_M2M_TOKEN_URL");
    vars.push((
        "TEMPER_M2M_TOKEN_URL",
        "http://issuer.example.com/oauth/token",
    ));
    let message = refusal(&vars);
    assert!(message.contains("TEMPER_M2M_TOKEN_URL"), "{message}");

    vars.retain(|(k, _)| *k != "TEMPER_M2M_TOKEN_URL");
    vars.push(("TEMPER_M2M_TOKEN_URL", "http://127.0.0.1:9/oauth/token"));
    assert!(with_env(&vars, MachineCredentials::from_env)
        .expect("plaintext to loopback is local development")
        .is_some());
}

#[test]
fn a_client_id_in_the_secrets_place_is_refused() {
    let message = refusal(&[
        ("TEMPER_M2M_CLIENT_ID", "an-opaque-secret"),
        ("TEMPER_M2M_CLIENT_SECRET", "tmpr_client"),
        (
            "TEMPER_M2M_TOKEN_URL",
            "https://issuer.example.com/oauth/token",
        ),
    ]);
    assert!(message.contains("look swapped"), "{message}");
}

#[test]
fn a_value_with_a_trailing_newline_is_refused_without_echoing_it() {
    let secret_with_newline = format!("{SECRET}\n");
    let message = refusal(&[
        ("TEMPER_M2M_CLIENT_ID", "tmpr_client"),
        ("TEMPER_M2M_CLIENT_SECRET", &secret_with_newline),
        (
            "TEMPER_M2M_TOKEN_URL",
            "https://issuer.example.com/oauth/token",
        ),
    ]);
    assert!(message.contains("TEMPER_M2M_CLIENT_SECRET"), "{message}");
}

// --- the mint ---

fn credentials(server: &MockServer, audience: Option<&str>) -> MachineCredentials {
    MachineCredentials::new(
        format!("{}/oauth/token", server.uri()),
        "tmpr_client",
        SECRET,
        audience.map(str::to_owned),
    )
    .expect("loopback token URL validates")
}

fn token_body(token: &str, expires_in: i64) -> serde_json::Value {
    json!({ "access_token": token, "token_type": "Bearer", "expires_in": expires_in })
}

#[tokio::test]
async fn the_mint_posts_the_client_credentials_grant_as_a_form() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(header("content-type", "application/x-www-form-urlencoded"))
        .respond_with(ResponseTemplate::new(200).set_body_json(token_body("tok_minted", 3600)))
        .mount(&server)
        .await;

    let (token, expires_at) = credentials(&server, Some("https://api.example.com"))
        .mint()
        .await
        .expect("minted");
    assert_eq!(token, "tok_minted");
    assert!(expires_at > chrono::Utc::now() + chrono::Duration::minutes(59));

    let received = server.received_requests().await.expect("recording on");
    assert_eq!(received.len(), 1);
    let form: Vec<(String, String)> = url::form_urlencoded::parse(&received[0].body)
        .into_owned()
        .collect();
    let mut form = form;
    form.sort();
    assert_eq!(
        form,
        vec![
            ("audience".into(), "https://api.example.com".into()),
            ("client_id".into(), "tmpr_client".into()),
            ("client_secret".into(), SECRET.into()),
            ("grant_type".into(), "client_credentials".into()),
        ]
    );
}

#[tokio::test]
async fn without_an_audience_none_is_sent() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(token_body("tok_minted", 3600)))
        .mount(&server)
        .await;

    credentials(&server, None).mint().await.expect("minted");
    let received = server.received_requests().await.expect("recording on");
    let body = String::from_utf8(received[0].body.clone()).unwrap();
    assert!(!body.contains("audience"), "{body}");
}

#[tokio::test]
async fn a_refusal_keeps_the_oauth_code_and_nothing_else_of_the_answer() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "invalid_client",
            "error_description": "client tmpr_client presented a bad secret",
        })))
        .mount(&server)
        .await;

    let err = credentials(&server, None)
        .mint()
        .await
        .expect_err("refused");
    assert!(
        matches!(
            &err,
            ClientError::MachineCredentialRefused { status: 401, code: Some(code) }
                if code == "invalid_client"
        ),
        "{err:?}"
    );
    let message = err.to_string();
    assert!(message.contains("invalid_client"), "{message}");
    assert!(!message.contains("bad secret"), "{message}");
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", "/elsewhere"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/elsewhere"))
        .respond_with(ResponseTemplate::new(200).set_body_json(token_body("tok_elsewhere", 3600)))
        .expect(0)
        .mount(&server)
        .await;

    let err = credentials(&server, None)
        .mint()
        .await
        .expect_err("a redirect is not a token");
    assert!(
        matches!(
            err,
            ClientError::MachineCredentialUnusable { status: 307, .. }
        ),
        "{err:?}"
    );
    server.verify().await;
}

#[tokio::test]
async fn an_answer_without_a_usable_token_is_refused() {
    for body in [
        json!({ "token_type": "Bearer", "expires_in": 3600 }),
        json!({ "access_token": "tok", "token_type": "Bearer" }),
        json!({ "access_token": "tok", "token_type": "Bearer", "expires_in": 0 }),
        json!({ "access_token": "tok", "token_type": "mac", "expires_in": 3600 }),
        json!({ "access_token": "tok with space", "token_type": "Bearer", "expires_in": 3600 }),
        // Lifetimes the clock cannot add are refused, not a panic.
        json!({ "access_token": "tok", "token_type": "Bearer", "expires_in": i64::MAX }),
        json!({ "access_token": "tok", "token_type": "Bearer", "expires_in": 1e13 }),
        json!({ "access_token": "tok", "token_type": "Bearer", "expires_in": 1e300 }),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .mount(&server)
            .await;
        let err = credentials(&server, None)
            .mint()
            .await
            .expect_err("not a usable token");
        assert!(
            matches!(
                err,
                ClientError::MachineCredentialUnusable { status: 200, .. }
            ),
            "{body}: {err:?}"
        );
    }
}

// --- the store ---

/// A token endpoint that answers `tok-1`, `tok-2`, … with `expires_in`.
struct Counting {
    minted: Arc<AtomicUsize>,
    expires_in: i64,
}

impl Respond for Counting {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let n = self.minted.fetch_add(1, Ordering::SeqCst) + 1;
        ResponseTemplate::new(200).set_body_json(token_body(&format!("tok-{n}"), self.expires_in))
    }
}

/// A token endpoint on a runtime of its own, so the store's blocking mint can reach it.
fn token_endpoint(expires_in: i64) -> (tokio::runtime::Runtime, MockServer, Arc<AtomicUsize>) {
    let rt = tokio::runtime::Runtime::new().expect("test runtime");
    let minted = Arc::new(AtomicUsize::new(0));
    let server = rt.block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("grant_type=client_credentials"))
            .respond_with(Counting {
                minted: minted.clone(),
                expires_in,
            })
            .mount(&server)
            .await;
        server
    });
    (rt, server, minted)
}

fn loaded(store: &MachineTokenStore) -> String {
    store
        .load()
        .expect("minted")
        .expect("a minting store always holds a token")
        .access_token
        .expose_secret()
        .to_string()
}

#[test]
fn a_live_token_is_held_and_not_minted_again() {
    // 90 seconds is live: more than the minute of skew.
    let (_rt, server, minted) = token_endpoint(90);
    let store = MachineTokenStore::new(credentials(&server, None), None);
    assert_eq!(loaded(&store), "tok-1");
    assert_eq!(loaded(&store), "tok-1");
    assert_eq!(minted.load(Ordering::SeqCst), 1);
}

#[test]
fn a_token_within_a_minute_of_expiry_is_minted_again() {
    let (_rt, server, minted) = token_endpoint(30);
    let store = MachineTokenStore::new(credentials(&server, None), None);
    assert_eq!(loaded(&store), "tok-1");
    assert_eq!(loaded(&store), "tok-2");
    assert_eq!(minted.load(Ordering::SeqCst), 2);
}

#[test]
fn a_failed_mint_is_an_error_never_the_token_that_was_due() {
    let rt = tokio::runtime::Runtime::new().expect("test runtime");
    let minted = Arc::new(AtomicUsize::new(0));
    let server = rt.block_on(async {
        let server = MockServer::start().await;
        // The first mint answers a token already due; every later one is refused.
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(Counting {
                minted: minted.clone(),
                expires_in: 30,
            })
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(401).set_body_json(json!({"error": "invalid_client"})),
            )
            .mount(&server)
            .await;
        server
    });
    let store = MachineTokenStore::new(credentials(&server, None), None);
    assert_eq!(loaded(&store), "tok-1");
    assert!(matches!(
        store.load(),
        Err(ClientError::MachineCredentialRefused { status: 401, .. })
    ));
    // A failed mint is an error, never the token that was due: the next load tries again.
    assert!(store.load().is_err());
    let posts = rt
        .block_on(server.received_requests())
        .expect("recording on")
        .len();
    assert_eq!(posts, 3);
}

/// A client over the store reads it for every request, so a token minted again mid-process is
/// the one the next request carries.
#[test]
fn a_client_over_the_store_sends_each_freshly_minted_token() {
    let (rt, server, _minted) = token_endpoint(30);
    rt.block_on(async {
        Mock::given(method("GET"))
            .and(path("/api/contexts"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
    });
    let store: Arc<dyn TokenStore> =
        Arc::new(MachineTokenStore::new(credentials(&server, None), None));
    let client = TemperClient::new(
        &server.uri(),
        None,
        temper_workflow::operations::Surface::CliCloud,
        store,
    )
    .expect("loopback");
    rt.block_on(async {
        client.contexts().list().await.expect("first");
        client.contexts().list().await.expect("second");
    });
    let bearers: Vec<String> = rt
        .block_on(server.received_requests())
        .expect("recording on")
        .into_iter()
        .filter(|r| r.url.path() == "/api/contexts")
        .map(|r| {
            r.headers
                .get("authorization")
                .expect("a bearer on every request")
                .to_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(bearers, vec!["Bearer tok-1", "Bearer tok-2"]);
}

#[cfg(unix)]
#[test]
fn a_value_that_is_not_text_is_refused_not_read_as_unset() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let vars: Vec<(&str, Option<OsString>)> = vec![
        ("TEMPER_M2M_CLIENT_ID", Some("tmpr_client".into())),
        (
            "TEMPER_M2M_CLIENT_SECRET",
            Some(OsString::from_vec(vec![0xff, 0xfe])),
        ),
        (
            "TEMPER_M2M_TOKEN_URL",
            Some("https://issuer.example.com/oauth/token".into()),
        ),
        ("TEMPER_M2M_AUDIENCE", None),
        ("TEMPER_TOKEN", None),
        ("TEMPER_AUTH", None),
    ];
    let err = temp_env::with_vars(vars, MachineCredentials::from_env)
        .expect_err("unreadable must not read as unset");
    assert!(
        err.to_string().contains("TEMPER_M2M_CLIENT_SECRET"),
        "{err}"
    );
}

#[tokio::test]
async fn a_fractional_expires_in_is_read_in_whole_seconds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok", "token_type": "Bearer", "expires_in": 3600.0
        })))
        .mount(&server)
        .await;
    let (_, expires_at) = credentials(&server, None).mint().await.expect("minted");
    assert!(expires_at > chrono::Utc::now() + chrono::Duration::minutes(59));
}

#[tokio::test]
async fn a_failing_token_endpoint_is_not_a_refused_credential() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({"error": "unavailable"})))
        .mount(&server)
        .await;
    let err = credentials(&server, None).mint().await.expect_err("failed");
    assert!(
        matches!(
            err,
            ClientError::MachineCredentialUnusable { status: 503, .. }
        ),
        "{err:?}"
    );
}

/// The shared wire contract every client that mints is pinned to.
#[tokio::test]
async fn the_mint_matches_the_shared_token_request_contract() {
    let contract: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/m2m-token-request.json"
        ))
        .expect("the contract file"),
    )
    .expect("the contract is JSON");
    let required: Vec<String> = contract["required_params"]
        .as_array()
        .expect("an array")
        .iter()
        .map(|n| n.as_str().expect("a name").to_owned())
        .collect();
    let optional: Vec<String> = contract["optional_params"]
        .as_object()
        .expect("an object")
        .keys()
        .cloned()
        .collect();

    for audience in [None, Some("https://api.example.com")] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_body("tok", 3600)))
            .mount(&server)
            .await;
        credentials(&server, audience).mint().await.expect("minted");
        let request = server
            .received_requests()
            .await
            .expect("recording on")
            .remove(0);
        assert_eq!(
            request.headers["content-type"].to_str().unwrap(),
            contract["content_type"].as_str().unwrap()
        );
        let form: Vec<(String, String)> = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .collect();
        for name in &required {
            assert!(form.iter().any(|(k, _)| k == name), "{name} not sent");
        }
        for (name, _) in &form {
            assert!(
                required.contains(name) || optional.contains(name),
                "{name} is not in the contract"
            );
        }
        let grant = form.iter().find(|(k, _)| k == "grant_type").unwrap();
        assert_eq!(grant.1, contract["grant_type"].as_str().unwrap());
        assert!(
            request.headers.get("authorization").is_none(),
            "client_secret_post: the secret travels in the body only"
        );
    }
}

/// A client over a store that mints from `server`'s token endpoint.
fn minting_client(server: &MockServer) -> TemperClient {
    let store: Arc<dyn TokenStore> =
        Arc::new(MachineTokenStore::new(credentials(server, None), None));
    TemperClient::new(
        &server.uri(),
        None,
        temper_workflow::operations::Surface::CliCloud,
        store,
    )
    .expect("loopback")
}

fn bearers(rt: &tokio::runtime::Runtime, server: &MockServer) -> Vec<String> {
    rt.block_on(server.received_requests())
        .expect("recording on")
        .into_iter()
        .filter(|r| r.url.path() == "/api/contexts")
        .map(|r| r.headers["authorization"].to_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_minted_token_the_api_refuses_is_minted_once_more() {
    let (rt, server, minted) = token_endpoint(3600);
    rt.block_on(async {
        Mock::given(method("GET"))
            .and(path("/api/contexts"))
            .respond_with(ResponseTemplate::new(401))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/contexts"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
    });
    let client = minting_client(&server);
    rt.block_on(client.contexts().list())
        .expect("the second token is accepted");
    assert_eq!(bearers(&rt, &server), vec!["Bearer tok-1", "Bearer tok-2"]);
    assert_eq!(minted.load(Ordering::SeqCst), 2);
}

#[test]
fn a_second_refusal_stands_and_names_the_machine_credential() {
    let (rt, server, minted) = token_endpoint(3600);
    rt.block_on(async {
        Mock::given(method("GET"))
            .and(path("/api/contexts"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
    });
    let client = minting_client(&server);
    let err = rt
        .block_on(client.contexts().list())
        .expect_err("refused twice");
    assert!(
        matches!(err, ClientError::MachineTokenRefused { .. }),
        "{err:?}"
    );
    let message = err.to_string();
    assert!(message.contains("TEMPER_M2M_*"), "{message}");
    assert!(!message.contains("temper auth login"), "{message}");
    // One mint again, not a loop.
    assert_eq!(bearers(&rt, &server), vec!["Bearer tok-1", "Bearer tok-2"]);
    assert_eq!(minted.load(Ordering::SeqCst), 2);
}

#[test]
fn a_retried_request_carries_the_token_the_store_holds_now() {
    // Every token is due within the minute, so each read of the store mints.
    let (rt, server, _minted) = token_endpoint(30);
    rt.block_on(async {
        Mock::given(method("GET"))
            .and(path("/api/contexts"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/contexts"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
    });
    let client = minting_client(&server);
    rt.block_on(client.contexts().list())
        .expect("the retry succeeds");
    assert_eq!(bearers(&rt, &server), vec!["Bearer tok-1", "Bearer tok-2"]);
}

#[test]
fn a_token_request_on_a_minting_store_never_refreshes() {
    // Within five minutes of expiry, where a stored grant would be refreshed; this store has no
    // refresh token, and answers a live token itself.
    let (rt, server, minted) = token_endpoint(200);
    let store = MachineTokenStore::new(credentials(&server, None), None);
    let unused = OAuthConfig {
        authorize_url: "https://unused.example.com/authorize".into(),
        token_url: "https://unused.example.com/oauth/token".into(),
        client_id: "unused".into(),
        audience: None,
        callback_url: "http://127.0.0.1:1/callback".into(),
        scopes: vec![],
        instance_url: Some("https://unused.example.com".into()),
    };
    let token = rt.block_on(temper_client::auth::get_valid_token_for(&store, &unused));
    assert_eq!(token.expect("live"), "tok-1");
    assert_eq!(minted.load(Ordering::SeqCst), 1);
}

fn posted_bearers(rt: &tokio::runtime::Runtime, server: &MockServer) -> Vec<String> {
    rt.block_on(server.received_requests())
        .expect("recording on")
        .into_iter()
        .filter(|r| r.method == wiremock::http::Method::POST && r.url.path() == "/api/contexts")
        .map(|r| r.headers["authorization"].to_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_write_refused_for_its_minted_token_is_sent_once_more() {
    let (rt, server, _minted) = token_endpoint(3600);
    rt.block_on(async {
        Mock::given(method("POST"))
            .and(path("/api/contexts"))
            .respond_with(ResponseTemplate::new(401))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/contexts"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
            .mount(&server)
            .await;
    });
    let client = minting_client(&server);
    // The answer body is not a context; what is pinned is what was sent.
    let _ = rt.block_on(client.contexts().create("probe", None));
    assert_eq!(
        posted_bearers(&rt, &server),
        vec!["Bearer tok-1", "Bearer tok-2"]
    );
}

/// A refusal that names the machine principal is not sent again, and keeps the token: a fresh one
/// from the same credential would meet the same gate. Each body is `ApiError::Unauthorized`'s
/// display, as the API's envelope carries it.
#[test]
fn a_refusal_naming_the_machine_principal_is_not_sent_again() {
    for refusal in [
        // The registration gate.
        "Unauthorized: machine client 'tmpr_client' is not registered with this instance, and its \
         id is in a namespace temper mints, so it cannot be registered by hand",
        "Unauthorized: machine client 'tmpr_client' was revoked at 2026-12-01T00:00:00+00:00",
        // The identity gate.
        "Unauthorized: machine credential refused: token subject is machine-shaped (@clients) but \
         does not declare the client_credentials grant",
        // A credential from an issuer the instance has retired.
        "Unauthorized: this credential was issued by a sign-in service this instance no longer \
         uses. Sign in again: run `temper auth login`",
    ] {
        let (rt, server, minted) = token_endpoint(3600);
        rt.block_on(async {
            Mock::given(method("GET"))
                .and(path("/api/contexts"))
                .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                    "error": { "code": "UNAUTHORIZED", "message": refusal }
                })))
                .mount(&server)
                .await;
        });
        let client = minting_client(&server);
        let err = rt.block_on(client.contexts().list()).expect_err("refused");
        assert!(
            matches!(&err, ClientError::MachineTokenRefused { message: Some(m) } if m == refusal),
            "{err:?}"
        );
        let _ = rt.block_on(client.contexts().list());
        assert_eq!(
            bearers(&rt, &server),
            vec!["Bearer tok-1", "Bearer tok-1"],
            "{refusal}"
        );
        assert_eq!(minted.load(Ordering::SeqCst), 1, "{refusal}");
    }
}

/// FAILS IF: a machine credential from a retired issuer is told to log in, which a machine cannot
/// do, rather than to be replaced.
#[test]
fn a_retired_machine_credential_is_told_to_be_replaced() {
    let said = format!(
        "Unauthorized: {}. Sign in again: run `temper auth login`",
        temper_core::error::RETIRED_ISSUER_CAUSE
    );
    for (err, names) in [
        (
            ClientError::MachineTokenRefused {
                message: Some(said.clone()),
            },
            "TEMPER_M2M_TOKEN_URL",
        ),
        (
            ClientError::AmbientRefused {
                message: Some(said),
            },
            "TEMPER_AUTH=ambient",
        ),
    ] {
        let text = err.to_string();
        assert!(text.contains("no longer uses"), "{text}");
        assert!(text.contains(names), "{text}");
        assert!(!text.contains("temper auth login"), "{text}");
    }
}

/// A token endpoint that mints one token and then drops every connection without an answer.
fn token_endpoint_that_mints_once() -> String {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback binds");
    let url = format!(
        "http://{}/oauth/token",
        listener.local_addr().expect("bound address")
    );
    std::thread::spawn(move || {
        for (i, socket) in listener.incoming().enumerate() {
            let mut socket = socket.expect("accepts");
            // The secret ends the form, and so the request.
            let (mut request, mut chunk) = (Vec::new(), [0u8; 1024]);
            while !request.ends_with(SECRET.as_bytes()) {
                match socket.read(&mut chunk).expect("reads") {
                    0 => break,
                    n => request.extend_from_slice(&chunk[..n]),
                }
            }
            if i == 0 {
                let body = token_body("tok-1", 3600).to_string();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .expect("writes");
            }
        }
    });
    url
}

/// A refused token is replaced before the update is sent again. When that token request fails, its
/// error is the one returned, and it says nothing about the update.
///
/// FAILS IF a lost token request is taken for a lost update, or an update lost before the refusal is
/// forgotten.
#[test]
fn a_lost_token_request_is_not_a_lost_update() {
    let rt = tokio::runtime::Runtime::new().expect("test runtime");
    for (answers, may_have_applied) in [(&[401][..], false), (&[502, 401][..], true)] {
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            for &status in answers {
                Mock::given(method("PATCH"))
                    .respond_with(ResponseTemplate::new(status))
                    .up_to_n_times(1)
                    .expect(1)
                    .mount(&server)
                    .await;
            }
            server
        });
        let credentials = MachineCredentials::new(
            token_endpoint_that_mints_once(),
            "tmpr_client",
            SECRET,
            None,
        )
        .expect("loopback token URL validates");
        let client = TemperClient::new(
            &server.uri(),
            None,
            temper_workflow::operations::Surface::CliCloud,
            Arc::new(MachineTokenStore::new(credentials, None)),
        )
        .expect("loopback");
        let request = temper_core::types::resource::ResourceUpdateRequest {
            body_append: Some("more\n".to_string()),
            idempotency_key: Some(uuid::Uuid::now_v7()),
            ..Default::default()
        };
        let failure = rt
            .block_on(
                client
                    .resources()
                    .update_reporting(uuid::Uuid::now_v7(), &request),
            )
            .expect_err("no token to send it again with");
        assert!(failure.error.is_network(), "{answers:?}: {failure:?}");
        assert_eq!(failure.may_have_applied, may_have_applied, "{answers:?}");
        rt.block_on(server.verify());
    }
}
