//! Every MCP tool that relays a budgeted door answers the door's enforced `429` as the caller's
//! rate limit, never as an internal error: `invalid_params`, a message naming the caller's budget
//! and the wait, and `data` carrying `code` `TOO_MANY_REQUESTS`, `budget_refusal` (`true` for
//! temper's own refusal, `false` for a limit in front of the API) and `retry_after_secs`.
//!
//! Each tool is driven through its own door against a stand-in API on a loopback listener that
//! answers every request `429` with `Retry-After: 7`, the body a per-principal budget renders, and
//! records what it was sent, so the witness also shows the refused request was the budgeted route.
//! A `429` that is not temper's own (the per-IP edge limit, a proxy) is answered as a rate limit
//! too, without claiming the caller's budget, and a wait no `Retry-After` named is never reported.
//! One test per budget (`temper_services::rate_limit::PrincipalDoor`) the MCP tools reach: search,
//! query, ingest, graph, list, resource write and blob write. (A router is assembled here, outside
//! `src/`, where `audit-mcp-route-auth.sh` forbids one.)

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use rmcp::model::ErrorCode;
use serde_json::{json, Value};
use temper_mcp::{BlobDoor, IdentitySeam, OutgoingIdentity, RelayConfig, TemperMcpService};
use temper_workflow::operations::Surface;
use uuid::Uuid;

const RETRY_AFTER_SECS: u64 = 7;

/// Every request the stand-in was sent, as `METHOD /path`.
type Seen = Arc<Mutex<Vec<String>>>;

/// What the stand-in answers every request with.
#[derive(Clone, Copy)]
enum Refusal {
    /// Temper's own budget refusal: the `TOO_MANY_REQUESTS` envelope and a `Retry-After`.
    Temper { retry_after: u64 },
    /// A `429` from something in front of the API (the per-IP edge limit, a proxy): no temper
    /// envelope, and a `Retry-After` only when given.
    Edge { retry_after: Option<u64> },
}

#[derive(Clone)]
struct StandIn {
    seen: Seen,
    refusal: Refusal,
}

async fn refuse(State(stand_in): State<StandIn>, request: axum::extract::Request) -> Response {
    stand_in.seen.lock().expect("lock").push(format!(
        "{} {}",
        request.method(),
        request.uri().path()
    ));
    let status = axum::http::StatusCode::TOO_MANY_REQUESTS;
    match stand_in.refusal {
        Refusal::Temper { retry_after } => {
            let body = json!({
                "error": {
                    "code": "TOO_MANY_REQUESTS",
                    "message": "Too many requests: too many search requests: this principal's budget is spent",
                }
            });
            (
                status,
                [(axum::http::header::RETRY_AFTER, retry_after.to_string())],
                axum::Json(body),
            )
                .into_response()
        }
        Refusal::Edge { retry_after } => {
            let mut response = (status, "Too Many Requests").into_response();
            if let Some(secs) = retry_after {
                response.headers_mut().insert(
                    axum::http::header::RETRY_AFTER,
                    secs.to_string().parse().expect("a header value"),
                );
            }
            response
        }
    }
}

fn refusing_router(seen: Seen, refusal: Refusal) -> axum::Router {
    axum::Router::new()
        .fallback(axum::routing::any(refuse))
        .with_state(StandIn { seen, refusal })
}

async fn stand_in() -> (Seen, String) {
    stand_in_refusing(Refusal::Temper {
        retry_after: RETRY_AFTER_SECS,
    })
    .await
}

async fn stand_in_refusing(refusal: Refusal) -> (Seen, String) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let app = refusing_router(seen.clone(), refusal);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback binds");
    let addr = listener.local_addr().expect("bound address");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("stand-in serves") });
    (seen, format!("http://{addr}"))
}

struct Bearer;

impl IdentitySeam for Bearer {
    fn outgoing_identity(&self, _parts: &http::request::Parts) -> Option<OutgoingIdentity> {
        Some(OutgoingIdentity::new("tok", Surface::CliCloud))
    }
}

fn relaying_to(base_url: &str) -> TemperMcpService {
    TemperMcpService::new(
        BlobDoor::Open {
            single_request_max_bytes: 1 << 20,
        },
        RelayConfig::new(base_url, std::time::Duration::from_secs(10)),
        Arc::new(Bearer),
    )
}

fn parts() -> http::request::Parts {
    http::Request::new(()).into_parts().0
}

fn input<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("the tool input deserializes")
}

/// The one answer every budgeted tool gives temper's own enforced `429`. FAILS IF the refusal is
/// an internal error, drops the wait, speaks of a window, does not name the caller's budget, or
/// loses its structured `data` (`budget_refusal: true` among it).
fn assert_rate_limited<T: std::fmt::Debug>(tool: &str, answer: Result<T, rmcp::ErrorData>) {
    let err = answer.expect_err(&format!("{tool}: a 429 must refuse"));
    assert_eq!(err.code, ErrorCode::INVALID_PARAMS, "{tool}: {err:?}");
    assert!(
        err.message.contains("rate limit"),
        "{tool}: the message names the rate limit: {}",
        err.message
    );
    assert!(
        err.message.contains(&format!("{RETRY_AFTER_SECS}s")),
        "{tool}: the message carries the wait: {}",
        err.message
    );
    assert!(
        !err.message.contains("window"),
        "{tool}: a GCRA budget has no window: {}",
        err.message
    );
    assert!(
        err.message.contains("budget"),
        "{tool}: temper's own refusal names the caller's budget: {}",
        err.message
    );
    let data = err.data.expect("the refusal carries data");
    assert_eq!(data["code"], "TOO_MANY_REQUESTS", "{tool}: {data}");
    assert_eq!(data["budget_refusal"], true, "{tool}: {data}");
    assert_eq!(data["retry_after_secs"], RETRY_AFTER_SECS, "{tool}: {data}");
}

/// The stand-in's first request was the budgeted route, so the `429` the tool answered is the
/// budgeted door's.
fn assert_first_request(seen: &Seen, method: &str, path_prefix: &str, path_suffix: &str) {
    let seen = seen.lock().expect("lock");
    let first = seen.first().expect("the tool reached the API");
    let (m, path) = first.split_once(' ').expect("METHOD /path");
    assert!(
        m == method && path.starts_with(path_prefix) && path.ends_with(path_suffix),
        "expected {method} {path_prefix}…{path_suffix}, the stand-in saw {seen:?}"
    );
}

#[tokio::test]
async fn search_answers_a_429_as_a_rate_limit() {
    let (seen, base) = stand_in().await;
    let svc = relaying_to(&base);
    let answer =
        temper_mcp::tools::search::search(&svc, &parts(), input(json!({ "query": "x" }))).await;
    assert_rate_limited("search", answer);
    assert_first_request(&seen, "POST", "/api/search", "");
}

#[tokio::test]
async fn run_query_answers_a_429_as_a_rate_limit() {
    let (seen, base) = stand_in().await;
    let svc = relaying_to(&base);
    let answer =
        temper_mcp::tools::query::run_query(&svc, &parts(), input(json!({ "plan": {} }))).await;
    assert_rate_limited("run_query", answer);
    assert_first_request(&seen, "POST", "/api/query", "");
}

#[tokio::test]
async fn the_ingest_doors_answer_a_429_as_a_rate_limit() {
    let create = json!({
        "context_ref": "@someone/notes",
        "doc_type_name": "research",
        "title": "t",
        "content": "body",
    });

    let (seen, base) = stand_in().await;
    let svc = relaying_to(&base);
    let answer =
        temper_mcp::tools::resources::create_resource(&svc, &parts(), input(create.clone())).await;
    assert_rate_limited("create_resource", answer);
    assert_first_request(&seen, "POST", "/api/ingest", "");

    let (seen, base) = stand_in().await;
    let svc = relaying_to(&base);
    let mut begin = create;
    begin["content_hash"] = json!(temper_core::hash::sha256_hex(b"body"));
    let answer = temper_mcp::tools::ingest::ingest_begin(&svc, &parts(), input(begin)).await;
    assert_rate_limited("ingest_begin", answer);
    assert_first_request(&seen, "POST", "/api/ingest", "");
}

#[tokio::test]
async fn element_trail_answers_a_429_as_a_rate_limit() {
    let (seen, base) = stand_in().await;
    let svc = relaying_to(&base);
    let answer = temper_mcp::tools::trail::element_trail(
        &svc,
        &parts(),
        input(json!({ "kind": "node", "element": Uuid::now_v7().to_string() })),
    )
    .await;
    assert_rate_limited("element_trail", answer);
    assert_first_request(&seen, "GET", "/api/graph/elements/", "/trail");
}

#[tokio::test]
async fn element_positions_answers_a_429_as_a_rate_limit() {
    let (seen, base) = stand_in().await;
    let svc = relaying_to(&base);
    let answer = temper_mcp::tools::trail::element_positions(
        &svc,
        &parts(),
        input(json!({ "elements": [{ "kind": "node", "element": Uuid::now_v7().to_string() }] })),
    )
    .await;
    assert_rate_limited("element_positions", answer);
    assert_first_request(&seen, "POST", "/api/graph/elements/positions", "");
}

#[tokio::test]
async fn the_list_doors_answer_a_429_as_a_rate_limit() {
    let (seen, base) = stand_in().await;
    let svc = relaying_to(&base);
    let answer =
        temper_mcp::tools::resources::list_resources(&svc, &parts(), input(json!({}))).await;
    assert_rate_limited("list_resources", answer);
    assert_first_request(&seen, "GET", "/api/resources", "");

    // The resources protocol's `resources/list` reaches the same door.
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let client = temper_client::TemperClient::in_process_with_token(
        refusing_router(
            seen.clone(),
            Refusal::Temper {
                retry_after: RETRY_AFTER_SECS,
            },
        ),
        Surface::Mcp,
        "tok".to_owned(),
        Arc::new(temper_client::auth::MemoryTokenStore::empty()),
    )
    .expect("in-process client builds");
    let answer = temper_mcp::resources::list_resources(&client, None).await;
    assert_rate_limited("resources/list", answer);
    assert_first_request(&seen, "GET", "/api/resources", "");

    // So does `resources/read` on a context's resources.
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let client = temper_client::TemperClient::in_process_with_token(
        refusing_router(
            seen.clone(),
            Refusal::Temper {
                retry_after: RETRY_AFTER_SECS,
            },
        ),
        Surface::Mcp,
        "tok".to_owned(),
        Arc::new(temper_client::auth::MemoryTokenStore::empty()),
    )
    .expect("in-process client builds");
    let uri = format!("temper://contexts/{}/resources", Uuid::now_v7());
    let answer = temper_mcp::resources::read_resource(
        &client,
        rmcp::model::ReadResourceRequestParams::new(uri),
    )
    .await;
    assert_rate_limited("resources/read (context)", answer);
    assert_first_request(&seen, "GET", "/api/resources", "");
}

#[tokio::test]
async fn the_resource_write_doors_answer_a_429_as_a_rate_limit() {
    let id = Uuid::now_v7();

    let (seen, base) = stand_in().await;
    let svc = relaying_to(&base);
    let answer = temper_mcp::tools::resources::update_resource(
        &svc,
        &parts(),
        input(json!({ "id": id, "title": "t" })),
    )
    .await;
    assert_rate_limited("update_resource", answer);
    assert_first_request(&seen, "PATCH", &format!("/api/resources/{id}"), "");

    let (seen, base) = stand_in().await;
    let svc = relaying_to(&base);
    let answer = temper_mcp::tools::resources::update_resource_meta(
        &svc,
        &parts(),
        input(json!({ "id": id, "managed_meta": {}, "open_meta": {} })),
    )
    .await;
    assert_rate_limited("update_resource_meta", answer);
    assert_first_request(&seen, "PUT", &format!("/api/resources/{id}"), "/meta");
}

#[tokio::test]
async fn blob_commit_answers_a_429_as_a_rate_limit() {
    let (seen, base) = stand_in().await;
    let svc = relaying_to(&base);
    let answer = temper_mcp::tools::blobs::blob_manage(
        &svc,
        &parts(),
        input(json!({
            "action": "commit",
            "home_table": "kb_contexts",
            "home_id": Uuid::now_v7(),
            "content_type": "text/plain",
            "content": "aGVsbG8=",
        })),
    )
    .await;
    assert_rate_limited("blob_commit", answer);
    assert_first_request(&seen, "POST", "/api/blobs", "");
}

/// Search, called through a stand-in that answers `refusal`.
async fn search_refused_with(refusal: Refusal) -> rmcp::ErrorData {
    let (_, base) = stand_in_refusing(refusal).await;
    let svc = relaying_to(&base);
    temper_mcp::tools::search::search(&svc, &parts(), input(json!({ "query": "x" })))
        .await
        .expect_err("a 429 refuses")
}

/// **A `429` temper did not send names no budget, and a wait no `Retry-After` named is not
/// reported.** FAILS IF an edge or proxy `429` is described as the caller's budget (in the message,
/// or `data.budget_refusal` true), or the client's
/// missing-header fallback is presented as a wait the answer named (in the message or in
/// `data.retry_after_secs`).
#[tokio::test]
async fn a_429_from_in_front_of_the_api_names_no_budget_and_no_unnamed_wait() {
    let err = search_refused_with(Refusal::Edge { retry_after: None }).await;
    assert_eq!(err.code, ErrorCode::INVALID_PARAMS, "{err:?}");
    assert!(err.message.contains("rate limit"), "{}", err.message);
    assert!(!err.message.contains("budget"), "{}", err.message);
    assert!(!err.message.contains("Retry after"), "{}", err.message);
    let data = err.data.expect("the refusal carries data");
    assert_eq!(data["code"], "TOO_MANY_REQUESTS", "{data}");
    assert_eq!(data["budget_refusal"], false, "{data}");
    assert!(data.get("retry_after_secs").is_none(), "{data}");

    let err = search_refused_with(Refusal::Edge {
        retry_after: Some(5),
    })
    .await;
    assert!(!err.message.contains("budget"), "{}", err.message);
    assert!(err.message.contains("Retry after 5s"), "{}", err.message);
    let data = err.data.expect("data");
    assert_eq!(data["retry_after_secs"], 5, "{data}");
    assert_eq!(data["budget_refusal"], false, "{data}");
}

/// **A `Retry-After: 0` reports a wait of at least one second**, the server's own floor. FAILS IF
/// the answer tells the agent to retry after 0 s.
#[tokio::test]
async fn a_zero_retry_after_reports_at_least_one_second() {
    let err = search_refused_with(Refusal::Temper { retry_after: 0 }).await;
    assert!(err.message.contains("Retry after 1s"), "{}", err.message);
    assert_eq!(err.data.expect("data")["retry_after_secs"], 1);
}
