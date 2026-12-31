//! An append whose answer was lost may be in the body. `update_resource` says so, tells the caller to
//! read the end first, and names the key that makes sending it again safe, as the CLI does. The API is
//! a stand-in on a loopback listener. (A router is assembled here, outside `src/`, where
//! `audit-mcp-route-auth.sh` forbids one.)

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::{json, Value};
use temper_mcp::{BlobDoor, IdentitySeam, OutgoingIdentity, RelayConfig, TemperMcpService};
use temper_workflow::operations::Surface;
use uuid::Uuid;

struct Bearer;

impl IdentitySeam for Bearer {
    fn outgoing_identity(&self, _parts: &http::request::Parts) -> Option<OutgoingIdentity> {
        Some(OutgoingIdentity::new("tok", Surface::CliCloud))
    }
}

/// What `update_resource` answers `input` when every request to the API is answered `status`, and the
/// bodies the API was sent.
async fn refused(status: StatusCode, input: Value) -> (String, Vec<Value>) {
    refused_after(None, status, input).await
}

/// The same, but a `PATCH` is answered `200` with `written` when there is one.
async fn refused_after(
    written: Option<Value>,
    status: StatusCode,
    input: Value,
) -> (String, Vec<Value>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let app = axum::Router::new().fallback({
        let seen = seen.clone();
        move |method: axum::http::Method, body: String| async move {
            seen.lock()
                .expect("lock")
                .push(serde_json::from_str(&body).unwrap_or_default());
            match written {
                Some(view) if method == "PATCH" => axum::Json(view).into_response(),
                _ => (status, "upstream gave up").into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback binds");
    let base = format!("http://{}", listener.local_addr().expect("bound address"));
    tokio::spawn(async move { axum::serve(listener, app).await.expect("stand-in serves") });
    let svc = TemperMcpService::new(
        BlobDoor::Open {
            single_request_max_bytes: 1 << 20,
        },
        RelayConfig::new(&base, std::time::Duration::from_secs(10)),
        Arc::new(Bearer),
    );
    let err = temper_mcp::tools::resources::update_resource(
        &svc,
        &http::Request::new(()).into_parts().0,
        serde_json::from_value(input).expect("the tool input deserializes"),
    )
    .await
    .expect_err("the API refused");
    let bodies = seen.lock().expect("lock").clone();
    (err.message.to_string(), bodies)
}

/// FAILS IF the answer says only that the update failed, or names a key other than the one sent.
#[tokio::test]
async fn a_5xx_on_an_append_says_it_may_have_landed_and_names_its_key() {
    let key = Uuid::now_v7();
    for given in [Some(key), None] {
        let input = json!({"id": Uuid::now_v7(), "body_append": "x\n", "idempotency_key": given});
        let (message, bodies) = refused(StatusCode::BAD_GATEWAY, input).await;
        let sent = bodies[0]["idempotency_key"].as_str().expect("a key");
        if let Some(given) = given {
            assert_eq!(sent, given.to_string());
        }
        assert!(message.contains("may have landed"), "{message}");
        assert!(message.contains("Read the end of the body"), "{message}");
        assert!(message.contains(sent), "{message}");
    }
}

/// A refusal is an answer: nothing landed. And an update that appends nothing has no key to name.
#[tokio::test]
async fn nothing_else_says_so() {
    let id = Uuid::now_v7();
    let append = json!({"id": id, "body_append": "x\n"});
    let (message, _) = refused(StatusCode::BAD_REQUEST, append).await;
    assert!(!message.contains("may have landed"), "{message}");
    let (message, _) = refused(StatusCode::BAD_GATEWAY, json!({"id": id, "title": "t"})).await;
    assert!(!message.contains("may have landed"), "{message}");
}

/// The append is in the body once the `PATCH` is answered, whatever becomes of the read that follows.
///
/// FAILS IF that read's error is answered bare: the caller would send the text again.
#[tokio::test]
async fn a_failed_read_back_says_the_append_landed() {
    let id = Uuid::now_v7();
    let written = json!({
        "id": id, "ref": format!("log-{id}"), "title": "log", "origin_uri": "test://log",
        "doc_type_name": "research", "owner_handle": "someone",
        "owner_profile_id": Uuid::now_v7(), "originator_profile_id": Uuid::now_v7(),
        "is_active": true, "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z",
        "body_token": "t",
    });
    let input = json!({"id": id, "body_append": "x\n"});
    let (message, _) = refused_after(Some(written), StatusCode::BAD_GATEWAY, input).await;
    assert!(message.contains("The append landed"), "{message}");
    assert!(message.contains("Do not send it again"), "{message}");
}
