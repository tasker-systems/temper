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
    let svc = service(app).await;
    let err = update(&svc, input).await.expect_err("the API refused");
    let bodies = seen.lock().expect("lock").clone();
    (err.message.to_string(), bodies)
}

/// The MCP service, relaying to `app` on a loopback listener.
async fn service(app: axum::Router) -> TemperMcpService {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback binds");
    let base = format!("http://{}", listener.local_addr().expect("bound address"));
    tokio::spawn(async move { axum::serve(listener, app).await.expect("stand-in serves") });
    TemperMcpService::new(
        BlobDoor::Open {
            single_request_max_bytes: 1 << 20,
        },
        RelayConfig::new(&base, std::time::Duration::from_secs(10)),
        Arc::new(Bearer),
    )
}

async fn update(
    svc: &TemperMcpService,
    input: Value,
) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
    temper_mcp::tools::resources::update_resource(
        svc,
        &http::Request::new(()).into_parts().0,
        serde_json::from_value(input).expect("the tool input deserializes"),
    )
    .await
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

/// One answer the stand-in gives a send.
#[derive(Debug, Clone, Copy)]
enum Answer {
    /// The connection closes with no answer.
    Dropped,
    Status(u16),
    /// The server's own `503 RESOURCE_BUSY`, to be sent again at once.
    Busy,
    /// A `200` whose body is a proxy's page.
    Page,
    /// The server's own `412`.
    GuardFailed,
}

impl Answer {
    fn give(self) -> axum::response::Response {
        match self {
            // Unwinding ends the connection's task, which closes the socket; no panic is printed.
            Answer::Dropped => std::panic::resume_unwind(Box::new("no answer")),
            Answer::Status(status) => (
                StatusCode::from_u16(status).expect("a status"),
                [("Retry-After", "1")],
                "refused",
            )
                .into_response(),
            Answer::Busy => (
                StatusCode::SERVICE_UNAVAILABLE,
                [("Retry-After", "0")],
                axum::Json(json!({"error": {
                    "code": temper_core::error::RESOURCE_BUSY_CODE,
                    "message": "the resource is busy; nothing was applied, retry the request",
                }})),
            )
                .into_response(),
            Answer::Page => "<html></html>".into_response(),
            Answer::GuardFailed => (
                StatusCode::PRECONDITION_FAILED,
                axum::Json(json!({"error": {
                    "code": temper_core::error::PRECONDITION_FAILED_CODE,
                    "message": "1 precondition failed: body",
                    "precondition": {"failed": [
                        {"tier": "body", "expected": "old", "current": "new"}
                    ]},
                }})),
            )
                .into_response(),
        }
    }
}

/// Everything `update_resource` says, as an error or as a failed guard's tool result, about an append
/// whose sends are answered `answers` in turn (the last one repeats), the key it was sent with, and how
/// many times it was sent.
async fn append_answered(answers: &'static [Answer]) -> (String, String, usize) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let app = axum::Router::new().fallback({
        let seen = seen.clone();
        move |body: String| async move {
            let sends = {
                let mut seen = seen.lock().expect("lock");
                seen.push(serde_json::from_str(&body).unwrap_or_default());
                seen.len()
            };
            answers[sends.min(answers.len()) - 1].give()
        }
    });
    let svc = service(app).await;
    let input = json!({"id": Uuid::now_v7(), "body_append": "x\n"});
    let said = match update(&svc, input).await {
        Err(e) => {
            let guard = matches!(answers.last(), Some(Answer::GuardFailed));
            assert!(!guard, "a failed guard is a tool result: {e:?}");
            e.message.to_string()
        }
        Ok(result) => {
            assert_eq!(result.is_error, Some(true), "{answers:?}: {result:?}");
            assert!(result.structured_content.is_some(), "{result:?}");
            serde_json::to_string(&result.content).expect("content serializes")
        }
    };
    let bodies = seen.lock().expect("lock").clone();
    let key = bodies[0]["idempotency_key"].as_str().expect("a key");
    assert!(
        bodies.iter().all(|b| b["idempotency_key"] == key),
        "every send carries one key: {bodies:?}"
    );
    (said, key.to_string(), bodies.len())
}

/// The relay re-sends an append itself. What the last send was told does not speak for one before it
/// whose answer was lost.
///
/// FAILS IF any later failure is answered bare, or a busy answer still says that nothing was applied.
#[tokio::test]
async fn a_lost_send_is_reported_whatever_the_last_one_was_told() {
    use Answer::{Busy, Dropped, GuardFailed, Page, Status};
    let cases: [(&'static [Answer], usize); 12] = [
        (&[Status(502), Busy], 3),
        (&[Dropped, Busy], 3),
        (&[Busy, Status(502), Busy], 3),
        (&[Status(502), Status(429)], 2),
        (&[Dropped, Status(429)], 2),
        (&[Status(502), Status(400)], 2),
        (&[Status(502), Status(401)], 2),
        (&[Status(502), Status(403)], 2),
        (&[Status(502), Status(409)], 2),
        (&[Status(502), GuardFailed], 2),
        (&[Dropped], 3),
        (&[Page], 1),
    ];
    for (answers, sends) in cases {
        let (said, key, sent) = append_answered(answers).await;
        assert_eq!(sent, sends, "{answers:?}");
        assert!(said.contains("may have landed"), "{answers:?}: {said}");
        assert!(
            said.contains("Read the end of the body first"),
            "{answers:?}: {said}"
        );
        assert!(
            said.contains(&format!("idempotency_key {key}")),
            "{answers:?}: {said}"
        );
        assert!(!said.contains("nothing was applied"), "{answers:?}: {said}");
    }
}

/// FAILS IF an append every send of which was refused is said to have perhaps landed, or a busy
/// answer stops saying that nothing was applied.
#[tokio::test]
async fn a_refused_append_is_not_said_to_have_landed() {
    use Answer::{Busy, GuardFailed, Status};
    let cases: [&'static [Answer]; 8] = [
        &[Busy],
        &[Busy, Status(429)],
        &[Status(429)],
        &[Status(401)],
        &[Status(409)],
        &[Status(413)],
        &[Status(422)],
        &[GuardFailed],
    ];
    for answers in cases {
        let (said, key, _) = append_answered(answers).await;
        assert!(!said.contains("may have landed"), "{answers:?}: {said}");
        assert!(!said.contains(&key), "{answers:?}: {said}");
    }
    let (said, _, sent) = append_answered(&[Busy]).await;
    assert_eq!(sent, 3);
    assert!(said.contains("nothing was applied"), "{said}");
}
