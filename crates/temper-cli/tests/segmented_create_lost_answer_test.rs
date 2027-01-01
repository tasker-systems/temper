//! A large `resource create` begins with a keyed create of its first segment, and the client re-sends
//! that itself. When one send of it loses its answer and the next is refused, the hint must still name
//! the key. One test, in its own process, because what it reads back is the process's own record.

#![cfg(feature = "test-embed")]

use temper_cli::actions::ingest::{run_segmented_create, SegmentedCreateParams};
use temper_cli::reconcile_hint::LostAckProne;
use temper_workflow::shaping::{CreateInput, Home};
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// FAILS IF a begin one send of which got no clear answer is forgotten once a later one is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_begin_whose_answer_was_lost_is_recorded() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server)
        .await;
    let client = temper_client::TemperClient::with_token(
        &server.uri(),
        None,
        temper_workflow::operations::Surface::CliCloud,
        "token".to_string(),
        std::sync::Arc::new(temper_client::auth::MemoryTokenStore::empty()),
    )
    .expect("a client");
    let vault = tempfile::tempdir().expect("tempdir");
    let key = Uuid::now_v7();
    let input = CreateInput {
        title: "t".to_string(),
        doc_type: "research".to_string(),
        home: Home::Context("@me/x".parse().expect("a context ref")),
        content: Some("# One\n\nfirst\n\n# Two\n\nsecond\n".to_string()),
        sources: Vec::new(),
        managed_meta: None,
        open_meta: None,
        goal: None,
        origin_uri: None,
        idempotency_key: Some(key),
        act: Default::default(),
    };
    let pinned = LostAckProne::ResourceCreate {
        idempotency_key: Some(key),
        may_have_landed: false,
    };
    assert_eq!(pinned.as_dispatched(), pinned);

    run_segmented_create(SegmentedCreateParams {
        client: &client,
        vault_root: vault.path(),
        input: &input,
        budget: 16,
        key_given: true,
    })
    .await
    .expect_err("the begin was refused");

    let sends = server.received_requests().await.expect("recording is on");
    assert_eq!(
        sends.len(),
        2,
        "the lost begin is sent again, the 429 is not"
    );
    assert_eq!(
        pinned.as_dispatched(),
        LostAckProne::ResourceCreate {
            idempotency_key: Some(key),
            may_have_landed: true,
        }
    );
}
