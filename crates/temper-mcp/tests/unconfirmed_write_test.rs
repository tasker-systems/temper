//! A write whose answer was lost may have landed, and the relay re-sends some writes itself, so the last
//! answer does not speak for the others. These tests pin what each tool then says and how many times it
//! sent the write. The API is a stand-in on a loopback listener. (A router is assembled here, outside
//! `src/`, where `audit-mcp-route-auth.sh` forbids one.)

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

/// A write's answer: the resource `id`, and the body token when the write changed the body.
fn view(id: Uuid, body_token: Option<&str>) -> Value {
    json!({
        "id": id, "ref": format!("log-{id}"), "title": "log", "origin_uri": "test://log",
        "doc_type_name": "research", "owner_handle": "someone",
        "owner_profile_id": Uuid::now_v7(), "originator_profile_id": Uuid::now_v7(),
        "is_active": true, "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z",
        "body_token": body_token,
    })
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
    let written = view(id, Some("t"));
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
    /// A create that landed, as the resource [`CREATED`].
    Created,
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
            Answer::Created => axum::Json(view(CREATED, None)).into_response(),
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

/// Runs `$call` against a stand-in that answers its writes `$answers` in turn (the last one repeats)
/// and every read `$read`. Yields the tool's result and the bodies of the writes.
macro_rules! answered {
    ($answers:expr, $read:expr, |$svc:ident, $parts:ident| $call:expr) => {{
        let answers: &[Answer] = $answers;
        let answers = answers.to_vec();
        let read: Answer = $read;
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let app = axum::Router::new().fallback({
            let seen = seen.clone();
            move |method: axum::http::Method, body: String| async move {
                if method == "GET" {
                    return read.give();
                }
                let sends = {
                    let mut seen = seen.lock().expect("lock");
                    seen.push(serde_json::from_str(&body).unwrap_or_default());
                    seen.len()
                };
                answers[sends.min(answers.len()) - 1].give()
            }
        });
        let $svc = &service(app).await;
        let $parts = &http::Request::new(()).into_parts().0;
        let result: Result<rmcp::model::CallToolResult, rmcp::ErrorData> = $call.await;
        let bodies = seen.lock().expect("lock").clone();
        (result, bodies)
    }};
}

fn input<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("the tool input deserializes")
}

/// The id of every resource [`Answer::Created`] answers.
const CREATED: Uuid = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001);

/// What `commit_data_artifact` says when its sends are answered `answers`, and how many there were.
async fn commit_answered(answers: &[Answer]) -> (String, usize) {
    let (result, bodies) = answered!(answers, Answer::Status(500), |svc, parts| {
        temper_mcp::tools::data_artifacts::commit_artifact(
            svc,
            parts,
            input(json!({
                "resource_id": Uuid::now_v7(), "kind": "claim", "intent": "member", "content": {},
            })),
        )
    });
    let said = result.expect_err("no send succeeded").message.to_string();
    (said, bodies.len())
}

/// A commit takes no key, so a second send after a lost answer would save a second copy.
///
/// FAILS IF the relay sends a commit again once one send of it may have landed, or the answer does not
/// say that it may have, and to wait before listing: a list made at once can miss it.
#[tokio::test]
async fn a_commit_whose_answer_was_lost_is_not_sent_again() {
    use Answer::{Busy, Dropped, Page, Status};
    let cases: [(&[Answer], usize); 6] = [
        (&[Status(502)], 1),
        (&[Status(502), Busy], 1),
        (&[Dropped], 1),
        (&[Page], 1),
        (&[Busy, Status(502)], 2),
        (&[Busy, Dropped, Busy], 2),
    ];
    for (answers, sends) in cases {
        let (said, sent) = commit_answered(answers).await;
        assert_eq!(sent, sends, "{answers:?}: {said}");
        assert!(said.contains("may have landed"), "{answers:?}: {said}");
        assert!(said.contains("Wait a little"), "{answers:?}: {said}");
        assert!(said.contains("list_data_artifacts"), "{answers:?}: {said}");
        assert!(!said.contains("nothing was applied"), "{answers:?}: {said}");
    }
}

/// FAILS IF a refused commit is said to have perhaps landed, or a busy one is no longer sent again.
#[tokio::test]
async fn a_refused_commit_is_not_said_to_have_landed() {
    use Answer::{Busy, Status};
    let cases: [(&[Answer], usize); 5] = [
        (&[Busy], 3),
        (&[Busy, Status(429)], 2),
        (&[Status(429)], 1),
        (&[Status(400)], 1),
        (&[Status(403)], 1),
    ];
    for (answers, sends) in cases {
        let (said, sent) = commit_answered(answers).await;
        assert_eq!(sent, sends, "{answers:?}: {said}");
        assert!(!said.contains("may have landed"), "{answers:?}: {said}");
    }
    let (said, _) = commit_answered(&[Busy]).await;
    assert!(said.contains("nothing was applied"), "{said}");
}

/// The two tools that create a resource.
#[derive(Debug, Clone, Copy)]
enum Create {
    OneShot,
    Segmented,
}

/// What a create says when its sends are answered `answers`, the key every send carried, and how many
/// there were.
async fn create_answered(
    tool: Create,
    given: Option<Uuid>,
    answers: &[Answer],
) -> (String, String, usize) {
    let fields = json!({
        "title": "t", "doc_type_name": "research", "context_ref": "@me/x", "content": "x",
        "content_hash": temper_core::hash::sha256_hex(b"x"), "idempotency_key": given,
    });
    let (result, bodies) = answered!(answers, Answer::Status(500), |svc, parts| async {
        match tool {
            Create::OneShot => {
                temper_mcp::tools::resources::create_resource(svc, parts, input(fields)).await
            }
            Create::Segmented => {
                temper_mcp::tools::ingest::ingest_begin(svc, parts, input(fields)).await
            }
        }
    });
    let said = result.expect_err("no send succeeded").message.to_string();
    let key = bodies[0]["idempotency_key"].as_str().expect("a key");
    assert!(
        bodies.iter().all(|b| b["idempotency_key"] == key),
        "every send carries one key: {bodies:?}"
    );
    if let Some(given) = given {
        assert_eq!(key, given.to_string());
    }
    (said, key.to_string(), bodies.len())
}

/// FAILS IF a create that may have landed does not say so, or does not name the key its sends carried,
/// whether the caller gave it or the tool minted it.
#[tokio::test]
async fn a_create_whose_answer_was_lost_says_so_and_names_its_key() {
    use Answer::{Busy, Dropped, Page, Status};
    let cases: [(&[Answer], usize); 10] = [
        (&[Status(502)], 3),
        (&[Dropped], 3),
        (&[Page], 1),
        (&[Status(502), Busy], 3),
        (&[Dropped, Busy], 3),
        (&[Busy, Status(502), Busy], 3),
        (&[Status(502), Status(429)], 2),
        (&[Status(502), Status(401)], 2),
        (&[Status(502), Status(403)], 2),
        (&[Status(502), Status(400)], 2),
    ];
    for tool in [Create::OneShot, Create::Segmented] {
        for (answers, sends) in cases {
            for given in [None, Some(Uuid::now_v7())] {
                let (said, key, sent) = create_answered(tool, given, answers).await;
                let case = format!("{tool:?} {answers:?}: {said}");
                assert_eq!(sent, sends, "{case}");
                assert!(said.contains("may have been created"), "{case}");
                assert!(said.contains(&format!("idempotency_key {key}")), "{case}");
                assert!(!said.contains("nothing was applied"), "{case}");
            }
        }
    }
}

/// FAILS IF a create every send of which was refused is said to have perhaps landed.
#[tokio::test]
async fn a_refused_create_is_not_said_to_have_landed() {
    use Answer::{Busy, Status};
    let cases: [&[Answer]; 6] = [
        &[Busy],
        &[Busy, Status(429)],
        &[Status(429)],
        &[Status(401)],
        &[Status(403)],
        &[Status(400)],
    ];
    for tool in [Create::OneShot, Create::Segmented] {
        for answers in cases {
            let (said, key, _) = create_answered(tool, None, answers).await;
            assert!(
                !said.contains("may have been created"),
                "{answers:?}: {said}"
            );
            assert!(!said.contains(&key), "{answers:?}: {said}");
        }
        let (said, _, _) = create_answered(tool, None, &[Busy]).await;
        assert!(said.contains("nothing was applied"), "{said}");
    }
}

/// The resource exists once the create is answered, whatever becomes of the read that follows, and
/// whether or not an earlier send of the create was lost.
///
/// FAILS IF that read's error is answered bare, or without the ref of what was created.
#[tokio::test]
async fn a_failed_read_back_says_the_resource_was_created() {
    use Answer::{Created, Status};
    let sequences: [&[Answer]; 2] = [&[Created], &[Status(502), Created]];
    for answers in sequences {
        for read in [Status(502), Status(429), Status(404)] {
            let (result, _) = answered!(answers, read, |svc, parts| {
                temper_mcp::tools::resources::create_resource(
                    svc,
                    parts,
                    input(
                        json!({"title": "t", "doc_type_name": "research", "context_ref": "@me/x"}),
                    ),
                )
            });
            let said = result.expect_err("the read failed").message.to_string();
            assert!(
                said.contains("The resource was created"),
                "{read:?}: {said}"
            );
            assert!(said.contains(&CREATED.to_string()), "{read:?}: {said}");
            assert!(said.contains("Do not create it again"), "{read:?}: {said}");
            assert!(!said.contains("may have"), "{read:?}: {said}");
        }
    }
}

/// The relay sends any unkeyed write a second time after a lost answer, and a busy answer to that one
/// says nothing of the first. Every tool prints the client's error, so one stands for them all.
///
/// FAILS IF a busy answer says that nothing was applied when an earlier send may have been, or stops
/// saying so when none was.
#[tokio::test]
async fn a_busy_answer_speaks_for_every_send() {
    use Answer::{Busy, Status};
    let cases: [(&[Answer], bool); 2] = [(&[Status(502), Busy], true), (&[Busy], false)];
    for (answers, lost) in cases {
        let (result, bodies) = answered!(answers, Status(500), |svc, parts| {
            temper_mcp::tools::resources::annotate_resource(
                svc,
                parts,
                input(json!({"id": Uuid::now_v7(), "sources": ["https://example.com/"]})),
            )
        });
        let said = result.expect_err("no send succeeded").message.to_string();
        assert_eq!(bodies.len(), 3, "{said}");
        assert_eq!(said.contains("may have been applied"), lost, "{said}");
        assert_eq!(said.contains("nothing was applied"), !lost, "{said}");
    }
}
