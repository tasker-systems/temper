#![cfg(feature = "test-db")]
//! Appending to a body through each door: HTTP, MCP and the CLI carry the text and its key to the
//! server, which decides where the text goes. What an append does to the body is witnessed in
//! `temper-services`' `body_append_test.rs`; this suite witnesses the wire.
//!
//! The CLI cases run the real `temper` binary: build it first (`cargo build -p temper-cli --bin
//! temper`).

mod common;

use serde_json::{json, Value};
use sqlx::PgPool;
use temper_core::types::ingest::IngestPayload;
use temper_core::types::resource::ResourceUpdateRequest;
use uuid::Uuid;

use common::E2eTestApp;

/// A note holding `body`, in the caller's own default context.
async fn note(app: &E2eTestApp, body: &str) -> Uuid {
    app.client.profile().get().await.expect("provision");
    app.client
        .ingest()
        .create(&IngestPayload {
            idempotency_key: None,
            title: "Log".to_string(),
            origin_uri: String::new(),
            context_ref: "@me/default".to_string(),
            home_cogmap_id: None,
            doc_type_name: "research".to_string(),
            goal: None,
            content_hash: None,
            content: body.to_string(),
            metadata: None,
            managed_meta: None,
            open_meta: None,
            chunks_packed: None,
            sources: Vec::new(),
            act: Default::default(),
            segmented: None,
        })
        .await
        .expect("create lands")
        .id
        .into()
}

async fn stored(app: &E2eTestApp, id: Uuid) -> String {
    app.client
        .resources()
        .content(id)
        .await
        .expect("content")
        .markdown
}

async fn patch(app: &E2eTestApp, id: Uuid, body: Value) -> (u16, Value) {
    let answer = app
        .reqwest_client
        .patch(app.url(&format!("/api/resources/{id}")))
        .bearer_auth(&app.token)
        .json(&body)
        .send()
        .await
        .expect("send");
    let status = answer.status().as_u16();
    (status, answer.json().await.expect("a JSON answer"))
}

/// `PATCH` appends, answers the token of the body it left, repeats safely under a key, and answers
/// `409` for a used key and `400` for a request that also replaces the body.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn http_appends_and_honours_the_key(pool: PgPool) {
    let app = common::setup(pool).await;
    let id = note(&app, "one\n").await;
    let request = ResourceUpdateRequest {
        body_append: Some("two\n".to_string()),
        idempotency_key: Some(Uuid::now_v7()),
        ..Default::default()
    };
    for _ in 0..2 {
        let view = app
            .client
            .resources()
            .update(id, &request)
            .await
            .expect("the append and its repeat are both answered");
        assert_eq!(
            view.body_token.as_deref(),
            Some(temper_core::body_token("one\ntwo\n").as_str())
        );
    }
    assert_eq!(stored(&app, id).await, "one\ntwo\n");

    let (status, answer) = patch(
        &app,
        id,
        json!({"body_append": "three\n", "idempotency_key": request.idempotency_key}),
    )
    .await;
    assert_eq!(status, 409, "{answer}");
    let (status, answer) = patch(
        &app,
        id,
        json!({"body_append": "three\n", "content": "all\n"}),
    )
    .await;
    assert_eq!(status, 400, "{answer}");
    assert_eq!(stored(&app, id).await, "one\ntwo\n");
}

/// The MCP tool appends, passes the write's token through, and names a used key as the caller's to
/// correct rather than a server fault.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn mcp_appends_and_honours_the_key(pool: PgPool) {
    let app = common::setup_relay(pool).await;
    let svc = app.mcp_relay_service().await;
    let parts = app.relay_parts();
    let id = note(&app, "one\n").await;
    let key = Uuid::now_v7();
    let call = |text: &str| {
        serde_json::from_value(json!({"id": id, "body_append": text, "idempotency_key": key}))
            .expect("input deserializes from its wire shape")
    };
    for _ in 0..2 {
        let answer = temper_mcp::tools::resources::update_resource(&svc, &parts, call("two\n"))
            .await
            .expect("the append and its repeat are both answered");
        let answer: Value =
            serde_json::from_str(&answer.content[0].as_text().expect("text").text).expect("JSON");
        assert_eq!(
            answer["body_token"],
            json!(temper_core::body_token("one\ntwo\n"))
        );
    }
    let refused = temper_mcp::tools::resources::update_resource(&svc, &parts, call("three\n"))
        .await
        .expect_err("a used key with other text");
    assert_eq!(refused.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert!(refused.message.contains("already used"), "{refused:?}");
    assert_eq!(stored(&app, id).await, "one\ntwo\n");
}

async fn cli(app: &E2eTestApp, args: &[&str]) -> std::process::Output {
    common::run_temper_cli(app, args).await.expect("cli run")
}

/// `resource update --body-append` reads its text from a file and repeats safely under a key.
/// `--body` beside it, or a key without it, is refused before anything is sent.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn cli_appends_and_honours_the_key(pool: PgPool) {
    let app = common::setup(pool).await;
    let id = note(&app, "one\n").await;
    let path = app.vault_dir.path().join("more.md");
    std::fs::write(&path, "two\n").unwrap();
    let source = format!("@{}", path.display());
    let (id_arg, key) = (id.to_string(), Uuid::now_v7().to_string());
    let base = ["--format", "json", "resource", "update", &id_arg];

    let append = [
        &base[..],
        &["--body-append", &source, "--idempotency-key", &key],
    ]
    .concat();
    for _ in 0..2 {
        let answer = cli(&app, &append).await;
        let stderr = String::from_utf8_lossy(&answer.stderr);
        assert!(answer.status.success(), "{stderr}");
    }
    assert_eq!(stored(&app, id).await, "one\ntwo\n");

    for refused in [
        &["--body-append", &source, "--body", &source][..],
        &["--idempotency-key", &key, "--title", "Renamed"][..],
    ] {
        let answer = cli(&app, &[&base[..], refused].concat()).await;
        assert_eq!(answer.status.code(), Some(2), "a usage error: {refused:?}");
    }
    assert_eq!(stored(&app, id).await, "one\ntwo\n");
}
