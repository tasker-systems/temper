//! `temper resource update --body-append` whose answer was lost, and whose retry inside the client was
//! then refused. The refusal speaks only for the last send, so the hint beside it says that the append
//! may have landed. These tests drive the real binary against a mock API.

#![cfg(feature = "embed")]

use std::process::{Command, Stdio};

use tempfile::TempDir;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A JWT-shaped bearer (`{"alg":"HS256"}.{"sub":"idempotency-probe","exp":4102444800}.sig`): the
/// CLI checks a token's shape and expiry before sending it, and the mock API never verifies it.
const TEST_TOKEN: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.\
eyJzdWIiOiJpZGVtcG90ZW5jeS1wcm9iZSIsImV4cCI6NDEwMjQ0NDgwMH0.c2ln";

/// The JSON error payload of an append sent with `key`, whose sends are answered `answers` in turn;
/// the last one repeats.
fn append_answered(key: Uuid, answers: Vec<ResponseTemplate>) -> serde_json::Value {
    append_after_read(key, None, answers).0
}

/// The same, with the read before the write answered `read` when there is one, and how many times the
/// append was sent.
fn append_after_read(
    key: Uuid,
    read: Option<ResponseTemplate>,
    answers: Vec<ResponseTemplate>,
) -> (serde_json::Value, usize) {
    let rt = tokio::runtime::Runtime::new().expect("test runtime");
    let id = Uuid::now_v7();
    let server = rt.block_on(async {
        let server = MockServer::start().await;
        let last = answers.len() - 1;
        for (i, answer) in answers.into_iter().enumerate() {
            let mock = Mock::given(method("PATCH")).respond_with(answer);
            if i == last {
                mock.mount(&server).await;
            } else {
                mock.up_to_n_times(1).mount(&server).await;
            }
        }
        // The CLI reads the row before it writes.
        Mock::given(method("GET"))
            .respond_with(read.unwrap_or_else(|| {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id, "ref": format!("log-{id}"), "title": "log", "origin_uri": "test://log",
                "doc_type_name": "research", "owner_handle": "someone",
                "owner_profile_id": Uuid::now_v7(), "originator_profile_id": Uuid::now_v7(),
                "is_active": true, "created": "2026-01-01T00:00:00Z",
                "updated": "2026-01-01T00:00:00Z",
            }))
            }))
            .mount(&server)
            .await;
        server
    });
    let dir = TempDir::new().expect("tempdir");
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[vault]\npath = \"{}\"\n\n[cloud]\napi_url = \"{}\"\n",
            dir.path().join("vault").display(),
            server.uri()
        ),
    )
    .expect("write config");
    let text = dir.path().join("more.md");
    std::fs::write(&text, "more\n").expect("write the text");

    let output = Command::new(env!("CARGO_BIN_EXE_temper"))
        .env("TEMPER_GLOBAL_CONFIG", &config)
        .env("TEMPER_API_URL", server.uri())
        .env("TEMPER_TOKEN", TEST_TOKEN)
        .env("HOME", dir.path())
        .env_remove("TEMPER_AUTH")
        .env_remove("TEMPER_M2M_CLIENT_ID")
        .env_remove("TEMPER_M2M_CLIENT_SECRET")
        .env_remove("TEMPER_M2M_TOKEN_URL")
        .env_remove("TEMPER_M2M_AUDIENCE")
        .env_remove("TEMPER_FORMAT")
        .stdin(Stdio::null())
        .args(["--format", "json", "resource", "update", &id.to_string()])
        .args(["--body-append", &format!("@{}", text.display())])
        .args(["--idempotency-key", &key.to_string()])
        .output()
        .expect("run the temper binary");
    assert!(!output.status.success(), "the append failed");
    let sends = rt
        .block_on(server.received_requests())
        .expect("recording is on")
        .iter()
        .filter(|r| r.method.as_str() == "PATCH")
        .count();
    let payload = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({e}): stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (payload, sends)
}

fn busy() -> ResponseTemplate {
    ResponseTemplate::new(503)
        .insert_header("Retry-After", "0")
        .set_body_json(serde_json::json!({"error": {
            "code": temper_core::error::RESOURCE_BUSY_CODE,
            "message": "the resource is busy; nothing was applied, retry the request",
        }}))
}

/// FAILS IF a send whose answer was lost is forgotten once a later one is refused, or a busy answer
/// then still says, in its message or its code, that nothing was applied.
#[test]
fn a_lost_send_is_hinted_whatever_the_last_one_was_told() {
    for last in [busy(), ResponseTemplate::new(429)] {
        let key = Uuid::now_v7();
        let payload = append_answered(key, vec![ResponseTemplate::new(502), last]);
        assert_eq!(payload["code"], "api", "{payload}");
        let message = payload["message"].as_str().expect("a message");
        assert!(!message.contains("nothing was applied"), "{message}");
        let hint = payload["hint"].as_str().expect("a hint");
        assert!(hint.contains("may have landed"), "{hint}");
        assert!(hint.contains("Read the end of the body first"), "{hint}");
        assert!(hint.contains(&format!("--idempotency-key {key}")), "{hint}");
    }
}

/// FAILS IF an append every send of which was refused is hinted as one that may have landed, or its
/// busy answer loses its code.
#[test]
fn a_refused_append_is_not_hinted() {
    for (last, code) in [
        (busy(), temper_core::error::RESOURCE_BUSY_CODE),
        (ResponseTemplate::new(429), "api"),
    ] {
        let payload = append_answered(Uuid::now_v7(), vec![last]);
        assert_eq!(payload["code"], code, "{payload}");
        assert!(payload["hint"].is_null(), "{payload}");
    }
}

/// FAILS IF a command that failed before it sent the append says that a send of it got no clear answer.
#[test]
fn an_append_that_was_never_sent_is_not_hinted() {
    let gateway = || ResponseTemplate::new(502);
    let (payload, sends) = append_after_read(Uuid::now_v7(), Some(gateway()), vec![gateway()]);
    assert_eq!(sends, 0, "{payload}");
    assert_eq!(payload["code"], "api", "{payload}");
    assert!(payload["hint"].is_null(), "{payload}");
}
