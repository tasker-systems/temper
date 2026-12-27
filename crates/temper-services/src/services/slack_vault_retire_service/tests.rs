use super::*;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use temper_workflow::operations::Surface;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Keys `element_trail_node`/`element_trail_edge` match on by shape. Mirrors
/// `BANNED_ADMIN_PAYLOAD_KEYS` in `tests/admin_ledger_test.rs`.
const TRAIL_MATCHED_KEYS: &[&str] = &["resource_id", "block_id", "edge_id", "owner"];

fn assert_no_trail_matched_key(payload: &serde_json::Value) {
    let keys = payload.as_object().expect("the payload is a jsonb object");
    assert!(!keys.is_empty());
    for key in keys.keys() {
        assert!(
            !TRAIL_MATCHED_KEYS.contains(&key.as_str()),
            "payload key {key:?} is matched by element_trail_* on shape alone"
        );
    }
}

const ENDPOINT: &str = "https://idp.example.org/oauth/revoke";

fn key() -> VaultKey {
    VaultKey::from_base64(&STANDARD.encode([5u8; 32])).unwrap()
}

fn other_key() -> VaultKey {
    VaultKey::from_base64(&STANDARD.encode([6u8; 32])).unwrap()
}

/// A profile with its `<handle>@web` emitter entity.
async fn insert_profile(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    let handle = format!("user-{id}");
    crate::test_support::profile::insert_with_id(pool, id, &handle).await;
    crate::test_support::entity::insert(
        pool,
        id,
        &format!("{handle}@{}", Surface::ApiHttp.marker()),
    )
    .await;
    id
}

async fn admin(pool: &PgPool) -> SystemAdmin {
    let id = insert_profile(pool).await;
    crate::test_support::grant_governance(pool, id).await;
    crate::auth::require_system_admin(
        pool,
        &crate::test_support::human_principal_for(pool, id).await,
    )
    .await
    .expect("the fixture admin passes the gate")
}

/// A linked principal with a grant sealed under `key`, last sealed `age_hours` ago.
async fn seed(
    pool: &PgPool,
    key: &VaultKey,
    principal: &str,
    refresh_token: &str,
    age_hours: i32,
) -> Uuid {
    let profile = insert_profile(pool).await;
    let owner = crate::test_support::human_principal_for(pool, profile).await;
    let mut conn = pool.acquire().await.expect("acquire");
    crate::services::slack_link_service::link_slack_principal(&mut conn, &owner, principal)
        .await
        .expect("link");
    slack_grant_vault_service::store_grant(
        &mut conn,
        key,
        slack_grant_vault_service::NewGrant {
            owner: &owner,
            slack_principal_id: principal,
            refresh_token,
            access_token: "at",
            access_ttl_secs: Some(3600),
        },
    )
    .await
    .expect("store");
    sqlx::query(
        "UPDATE kb_slack_grant_vault SET updated_at = now() - make_interval(hours => $2) \
          WHERE slack_principal_id = $1",
    )
    .bind(principal)
    .bind(age_hours)
    .execute(pool)
    .await
    .expect("age the grant");
    profile
}

fn cutoff() -> DateTime<Utc> {
    Utc::now() - chrono::Duration::hours(1)
}

async fn vault_rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT slack_principal_id FROM kb_slack_grant_vault ORDER BY slack_principal_id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn slack_links(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM kb_profile_auth_links WHERE auth_provider = 'slack'")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Every `slack_vault_retire` record with `act`, oldest first: (payload, correlation).
async fn records(pool: &PgPool, act: &str) -> Vec<(serde_json::Value, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT e.payload, e.correlation_id FROM kb_events e \
           JOIN kb_event_types t ON t.id = e.event_type_id \
          WHERE t.name = 'slack_vault_retire' AND e.payload->>'act' = $1 ORDER BY e.id",
    )
    .bind(act)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn retired_events(pool: &PgPool) -> Vec<(serde_json::Value, Option<Uuid>)> {
    records(pool, "grant_retired").await
}

async fn all_records(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM kb_events e JOIN kb_event_types t ON t.id = e.event_type_id \
          WHERE t.name = 'slack_vault_retire'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn revoke_answers(server: &MockServer, token: &str, status: u16, times: u64) {
    Mock::given(method("POST"))
        .and(path("/oauth/revoke"))
        .and(body_string_contains(format!("token={token}")))
        .and(body_string_contains("client_id=old-client"))
        .respond_with(ResponseTemplate::new(status))
        .expect(times)
        .mount(server)
        .await;
}

/// The operator's list, holding `url` alone.
fn approving(url: &str) -> ApprovedRevokeUrls {
    let approved = ApprovedRevokeUrls::parse(url);
    assert_eq!(approved, ApprovedRevokeUrls(Ok(vec![url.to_owned()])));
    approved
}

fn request<'a>(
    key: &'a VaultKey,
    approved: &'a ApprovedRevokeUrls,
    url: &'a str,
    execute: bool,
) -> RetireRequest<'a> {
    RetireRequest {
        key,
        approved,
        revoke_url: url,
        client_id: "old-client",
        sealed_before: cutoff(),
        execute,
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(60),
    }
}

/// FAILS IF a dry run sends a token anywhere, deletes or records anything, or miscounts: rows
/// marked revoked locally are eligible, newer rows are counted as skipped, unopenable rows are
/// counted.
#[sqlx::test(migrations = "../../migrations")]
async fn a_dry_run_counts_and_changes_nothing(pool: PgPool) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    seed(&pool, &key, "slack:T1:U2", "rt-old-2", 48).await;
    sqlx::query("UPDATE kb_slack_grant_vault SET revoked_at = now() WHERE slack_principal_id = 'slack:T1:U2'")
        .execute(&pool)
        .await
        .unwrap();
    seed(&pool, &other_key(), "slack:T1:U3", "rt-old-3", 48).await;
    seed(&pool, &key, "slack:T1:U4", "rt-new-4", 0).await;
    let admin = admin(&pool).await;
    let url = format!("{}/oauth/revoke", server.uri());

    let out = retire_vault_grants(
        &pool,
        &admin,
        Surface::ApiHttp,
        request(&key, &approving(&url), &url, false),
    )
    .await
    .expect("dry run");

    assert!(!out.executed);
    assert_eq!((out.eligible, out.skipped_newer, out.unopenable), (3, 1, 1));
    assert_eq!((out.retired, out.revoke_failed, out.changed), (0, 0, 0));
    assert_eq!(out.revoke_url, url);
    assert_eq!(out.client_id, "old-client");
    assert!(out.correlation.is_none());
    let (from, to) = (
        out.eligible_sealed_from.unwrap(),
        out.eligible_sealed_to.unwrap(),
    );
    assert!(from <= to && to < cutoff(), "{from} {to}");
    assert_eq!(vault_rows(&pool).await.len(), 4);
    assert_eq!(all_records(&pool).await, 0, "a dry run records nothing");
}

/// FAILS IF an executed run deletes a grant it did not revoke, touches a newer or unopenable
/// grant, removes an identity binding, or records anything but one `run_started` before one
/// `grant_retired` per deleted grant (both `slack_vault_retire`), naming the profile and the admin
/// and carrying no token, Slack principal or key the element trail matches on.
#[sqlx::test(migrations = "../../migrations")]
async fn an_executed_run_revokes_then_deletes_and_records_each_grant(pool: PgPool) {
    let server = MockServer::start().await;
    let key = key();
    let p1 = seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    let p2 = seed(&pool, &key, "slack:T1:U2", "rt-old-2", 48).await;
    sqlx::query("UPDATE kb_slack_grant_vault SET revoked_at = now() WHERE slack_principal_id = 'slack:T1:U2'")
        .execute(&pool)
        .await
        .unwrap();
    seed(&pool, &other_key(), "slack:T1:U3", "rt-old-3", 48).await;
    seed(&pool, &key, "slack:T1:U4", "rt-new-4", 0).await;
    revoke_answers(&server, "rt-old-1", 200, 1).await;
    revoke_answers(&server, "rt-old-2", 200, 1).await;
    let admin = admin(&pool).await;
    let url = format!("{}/oauth/revoke", server.uri());

    let out = retire_vault_grants(
        &pool,
        &admin,
        Surface::ApiHttp,
        request(&key, &approving(&url), &url, true),
    )
    .await
    .expect("executed run");

    assert!(out.executed);
    assert_eq!((out.eligible, out.skipped_newer, out.unopenable), (3, 1, 1));
    assert_eq!((out.retired, out.revoke_failed, out.changed), (2, 0, 0));
    assert_eq!(vault_rows(&pool).await, ["slack:T1:U3", "slack:T1:U4"]);
    assert_eq!(
        slack_links(&pool).await,
        4,
        "every identity binding is kept"
    );

    let started = records(&pool, "run_started").await;
    assert_eq!(started.len(), 1);
    let (run, run_correlation) = &started[0];
    assert_eq!(*run_correlation, out.correlation);
    assert_eq!(run["actor"], admin.actor().to_string());
    assert_eq!(run["revoke_url"], url);
    assert_eq!(run["client_id"], "old-client");
    assert_eq!(run["eligible"], 3);
    assert!(run.get("subject_id").is_none() && run.get("subject_table").is_none());
    assert_no_trail_matched_key(run);
    serde_json::from_value::<temper_substrate::payloads::SlackVaultRetire>(run.clone())
        .expect("the run record reads as its typed payload");
    let acts: Vec<String> = sqlx::query_scalar(
        "SELECT e.payload->>'act' FROM kb_events e JOIN kb_event_types t \
             ON t.id = e.event_type_id WHERE t.name = 'slack_vault_retire' ORDER BY e.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        acts,
        ["run_started", "grant_retired", "grant_retired"],
        "the run record precedes every retired grant"
    );

    let events = retired_events(&pool).await;
    assert_eq!(events.len(), 2);
    let mut subjects: Vec<Uuid> = events
        .iter()
        .map(|(p, _)| p["subject_id"].as_str().unwrap().parse().unwrap())
        .collect();
    subjects.sort();
    let mut expected = vec![p1, p2];
    expected.sort();
    assert_eq!(subjects, expected);
    for (payload, correlation) in &events {
        assert_eq!(*correlation, out.correlation);
        assert_eq!(payload["subject_table"], "kb_profiles");
        assert_eq!(payload["actor"], admin.actor().to_string());
        assert_eq!(payload["revoke_url"], url);
        assert_eq!(payload["client_id"], "old-client");
        serde_json::from_value::<temper_substrate::payloads::SlackVaultRetire>(payload.clone())
            .expect("the record reads as its typed payload");
        assert_no_trail_matched_key(payload);
        let text = payload.to_string();
        assert!(
            !text.contains("rt-old") && !text.contains("slack:T1"),
            "{text}"
        );
    }
}

/// FAILS IF a revocation the identity provider did not confirm deletes its grant, or a rerun does
/// not finish the job once the provider confirms.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_revoke_keeps_its_grant_and_a_rerun_finishes(pool: PgPool) {
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    let admin = admin(&pool).await;

    let down = MockServer::start().await;
    revoke_answers(&down, "rt-old-1", 503, 1).await;
    let url = format!("{}/oauth/revoke", down.uri());
    let out = retire_vault_grants(
        &pool,
        &admin,
        Surface::ApiHttp,
        request(&key, &approving(&url), &url, true),
    )
    .await
    .expect("run");
    assert_eq!((out.retired, out.revoke_failed), (0, 1));
    assert_eq!(vault_rows(&pool).await, ["slack:T1:U1"]);
    assert!(retired_events(&pool).await.is_empty());

    let up = MockServer::start().await;
    revoke_answers(&up, "rt-old-1", 200, 1).await;
    let url = format!("{}/oauth/revoke", up.uri());
    let out = retire_vault_grants(
        &pool,
        &admin,
        Surface::ApiHttp,
        request(&key, &approving(&url), &url, true),
    )
    .await
    .expect("rerun");
    assert_eq!((out.retired, out.revoke_failed), (1, 0));
    assert!(vault_rows(&pool).await.is_empty());
    assert_eq!(retired_events(&pool).await.len(), 1);
}

/// FAILS IF the run follows a redirect from the revocation endpoint, which would resend the
/// token to the address the response named, or counts a redirect as a revocation.
#[sqlx::test(migrations = "../../migrations")]
async fn a_redirect_from_the_revoke_endpoint_is_a_failed_revoke(pool: PgPool) {
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    let admin = admin(&pool).await;
    let server = MockServer::start().await;
    let elsewhere = format!("{}/elsewhere", server.uri());
    Mock::given(method("POST"))
        .and(path("/oauth/revoke"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", elsewhere.as_str()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/elsewhere"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let url = format!("{}/oauth/revoke", server.uri());

    let out = retire_vault_grants(
        &pool,
        &admin,
        Surface::ApiHttp,
        request(&key, &approving(&url), &url, true),
    )
    .await
    .expect("run");
    assert_eq!((out.retired, out.revoke_failed), (0, 1));
    assert_eq!(vault_rows(&pool).await, ["slack:T1:U1"]);
}

/// FAILS IF the writer deletes a row whose token changed since it was read, or one sealed at or
/// after the cutoff, or records anything when it deleted nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn the_writer_deletes_only_the_row_that_was_read_and_revoked(pool: PgPool) {
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    let admin = admin(&pool).await;
    let emitter = temper_substrate::writes::resolve_emitter(&pool, admin.actor(), "web")
        .await
        .unwrap();
    let snapshot = slack_grant_vault_service::grants_sealed_before(&pool, &key, cutoff())
        .await
        .unwrap();
    let grant = &snapshot.grants[0];
    let approved = approving(ENDPOINT);
    let req = request(&key, &approved, ENDPOINT, true);

    let stale = slack_grant_vault_service::RetirableGrant {
        id: grant.id,
        rt_ciphertext: b"another token".to_vec(),
        refresh_token: None,
    };
    assert!(!delete_retired(
        &pool,
        admin.actor(),
        emitter.uuid(),
        &stale,
        &req,
        Uuid::now_v7()
    )
    .await
    .unwrap());

    let early = RetireRequest {
        sealed_before: Utc::now() - chrono::Duration::hours(72),
        ..req
    };
    assert!(!delete_retired(
        &pool,
        admin.actor(),
        emitter.uuid(),
        grant,
        &early,
        Uuid::now_v7()
    )
    .await
    .unwrap());
    assert_eq!(vault_rows(&pool).await, ["slack:T1:U1"]);
    assert!(retired_events(&pool).await.is_empty());

    assert!(delete_retired(
        &pool,
        admin.actor(),
        emitter.uuid(),
        grant,
        &req,
        Uuid::now_v7()
    )
    .await
    .unwrap());
    assert!(vault_rows(&pool).await.is_empty());
    assert_eq!(retired_events(&pool).await.len(), 1);
}

/// Runs naming `named` under the list `raw` are refused, dry and executed, with a message that says
/// `says`, while a grant is eligible and `server` would answer success: no request reaches it,
/// the grant is kept, and nothing is recorded.
async fn refused_with_nothing_sent(
    pool: &PgPool,
    server: &MockServer,
    raw: &str,
    named: &str,
    says: &str,
) {
    let key = key();
    let admin = admin(pool).await;
    let approved = ApprovedRevokeUrls::parse(raw);
    for execute in [false, true] {
        let err = retire_vault_grants(
            pool,
            &admin,
            Surface::ApiHttp,
            request(&key, &approved, named, execute),
        )
        .await
        .expect_err(named);
        let ApiError::BadRequest(message) = &err else {
            panic!("{named}: {err:?}");
        };
        assert!(message.contains(APPROVED_REVOKE_URLS_VAR), "{message}");
        assert!(message.contains(says), "{message}");
    }
    let received = server.received_requests().await.expect("recording is on");
    assert!(received.is_empty(), "{named}: {received:?}");
    assert_eq!(vault_rows(pool).await, ["slack:T1:U1"]);
    assert_eq!(all_records(pool).await, 0);
}

/// A server that answers any POST with success, and one eligible grant.
async fn a_willing_server_and_a_grant(pool: &PgPool) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    seed(pool, &key(), "slack:T1:U1", "rt-old-1", 48).await;
    server
}

/// FAILS IF a run may name an endpoint the operator did not approve: another path on the approved
/// host, a longer or shorter spelling of it, or another host.
#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_not_on_the_list_is_refused(pool: PgPool) {
    let server = a_willing_server_and_a_grant(&pool).await;
    let listed = format!("{}/oauth/revoke", server.uri());
    for named in [
        format!("{}/elsewhere", server.uri()),
        format!("{listed}/"),
        format!("{listed}?x=1"),
        format!(" {listed}"),
        server.uri(),
        listed.to_uppercase(),
        listed.replace("127.0.0.1", "localhost"),
        String::new(),
    ] {
        refused_with_nothing_sent(&pool, &server, &listed, &named, "not one of the endpoints")
            .await;
    }
}

/// FAILS IF an unset, empty or blank list approves anything.
#[sqlx::test(migrations = "../../migrations")]
async fn an_unset_list_refuses_every_run(pool: PgPool) {
    let server = a_willing_server_and_a_grant(&pool).await;
    let named = format!("{}/oauth/revoke", server.uri());
    for raw in ["", " ", " , ,"] {
        refused_with_nothing_sent(&pool, &server, raw, &named, "unset or empty").await;
    }
}

/// FAILS IF a malformed entry is dropped and the rest of the list still approves: the named
/// endpoint is itself listed and well-formed.
#[sqlx::test(migrations = "../../migrations")]
async fn a_malformed_entry_closes_the_whole_list(pool: PgPool) {
    let server = a_willing_server_and_a_grant(&pool).await;
    let named = format!("{}/oauth/revoke", server.uri());
    let raw = format!("{named}, https://user:pw@idp.example.org/oauth/revoke");
    refused_with_nothing_sent(&pool, &server, &raw, &named, "entry 2").await;
}

/// FAILS IF an entry that could carry the token in the clear, or that is more than an address, is
/// approved, or a loopback http entry is not.
#[test]
fn list_entries_are_held_to_the_endpoint_rule() {
    for entry in [
        "http://idp.example.org/oauth/revoke",
        "https://user:pw@idp.example.org/oauth/revoke",
        "https://user@idp.example.org/oauth/revoke",
        "https://idp.example.org/oauth/revoke?x=1",
        "https://idp.example.org/oauth/revoke#x",
        "ftp://idp.example.org/oauth/revoke",
        "https://idp.example.org/oauth /revoke",
        "idp.example.org/oauth/revoke",
    ] {
        let approved = ApprovedRevokeUrls::parse(&format!("{ENDPOINT},{entry}"));
        assert_eq!(approved.malformed_entry(), Some(2), "{entry}");
        let ApiError::BadRequest(message) = approved.approve(ENDPOINT).unwrap_err() else {
            panic!("{entry}: not a bad request");
        };
        assert!(!message.contains(entry), "the entry is not echoed");
    }
    for entry in [
        "http://127.0.0.1:9/oauth/revoke",
        "http://[::1]:9/oauth/revoke",
        "http://localhost/oauth/revoke",
        ENDPOINT,
    ] {
        assert_eq!(approving(entry).approve(entry).unwrap(), entry);
    }
}

/// FAILS IF only the first entry of a list approves, or the URL a run goes on with is the
/// caller's string rather than the list's entry.
#[test]
fn approval_answers_the_list_entry_itself() {
    let approved =
        ApprovedRevokeUrls::parse(&format!("https://a.example.org/revoke , {ENDPOINT},"));
    let named = ENDPOINT.to_owned();
    let answer = approved.approve(&named).unwrap();
    assert!(std::ptr::eq(
        answer,
        approved.0.as_ref().unwrap()[1].as_str()
    ));
}

/// FAILS IF a malformed client id is accepted.
#[sqlx::test(migrations = "../../migrations")]
async fn client_ids_are_held_to_their_rule(pool: PgPool) {
    let key = key();
    let admin = admin(&pool).await;
    let approved = approving(ENDPOINT);
    for client_id in ["", "old client", "old\u{7f}client"] {
        let req = RetireRequest {
            client_id,
            ..request(&key, &approved, ENDPOINT, false)
        };
        let err = retire_vault_grants(&pool, &admin, Surface::ApiHttp, req)
            .await
            .expect_err(client_id);
        assert!(
            matches!(&err, ApiError::BadRequest(m) if m.contains("client_id")),
            "{client_id:?}: {err:?}"
        );
    }
}

/// FAILS IF a cutoff later than now is accepted: a grant sealed after the provider was replaced
/// came from the new one, and its live token would be sent to the old one.
#[sqlx::test(migrations = "../../migrations")]
async fn a_cutoff_later_than_now_is_refused(pool: PgPool) {
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-new-1", 0).await;
    let admin = admin(&pool).await;
    let approved = approving(ENDPOINT);
    let req = RetireRequest {
        sealed_before: Utc::now() + chrono::Duration::hours(1),
        ..request(&key, &approved, ENDPOINT, true)
    };
    let err = retire_vault_grants(&pool, &admin, Surface::ApiHttp, req)
        .await
        .expect_err("refused");
    assert!(matches!(err, ApiError::BadRequest(_)), "{err:?}");
    assert_eq!(vault_rows(&pool).await.len(), 1);
    assert_eq!(all_records(&pool).await, 0);
}

/// FAILS IF an admin demoted after the door's check can still send tokens or record a run.
#[sqlx::test(migrations = "../../migrations")]
async fn a_demoted_admin_sends_nothing(pool: PgPool) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    let admin = admin(&pool).await;
    sqlx::query("DELETE FROM kb_principal_governance WHERE profile_id = $1")
        .bind(*admin.actor())
        .execute(&pool)
        .await
        .unwrap();
    let url = format!("{}/oauth/revoke", server.uri());
    let err = retire_vault_grants(
        &pool,
        &admin,
        Surface::ApiHttp,
        request(&key, &approving(&url), &url, true),
    )
    .await
    .expect_err("refused");
    assert!(matches!(err, ApiError::Forbidden), "{err:?}");
    assert_eq!(vault_rows(&pool).await.len(), 1);
    assert_eq!(all_records(&pool).await, 0);

    // And on each delete: a proof held across a demotion deletes nothing.
    let snapshot = slack_grant_vault_service::grants_sealed_before(&pool, &key, cutoff())
        .await
        .unwrap();
    let emitter = temper_substrate::writes::resolve_emitter(&pool, admin.actor(), "web")
        .await
        .unwrap();
    let err = delete_retired(
        &pool,
        admin.actor(),
        emitter.uuid(),
        &snapshot.grants[0],
        &request(&key, &approving(&url), &url, true),
        Uuid::now_v7(),
    )
    .await
    .expect_err("refused");
    assert!(matches!(err, ApiError::Forbidden), "{err:?}");
    assert_eq!(vault_rows(&pool).await.len(), 1);
}

/// FAILS IF a run sends a token when its run record could not be appended.
#[sqlx::test(migrations = "../../migrations")]
async fn no_token_is_sent_unless_the_run_record_is_appended(pool: PgPool) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    let admin = admin(&pool).await;
    sqlx::query(
        "DROP FUNCTION _admin_slack_vault_retire_run_started(uuid, uuid, text, text, timestamptz, integer, uuid)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let url = format!("{}/oauth/revoke", server.uri());
    retire_vault_grants(
        &pool,
        &admin,
        Surface::ApiHttp,
        request(&key, &approving(&url), &url, true),
    )
    .await
    .expect_err("the run stops when its record cannot be appended");
    assert_eq!(vault_rows(&pool).await.len(), 1);
}

/// FAILS IF a run keeps starting revocations past its deadline, or does not report what it left.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_past_its_budget_reports_what_remains(pool: PgPool) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    seed(&pool, &key, "slack:T1:U2", "rt-old-2", 48).await;
    seed(&pool, &other_key(), "slack:T1:U3", "rt-old-3", 48).await;
    let admin = admin(&pool).await;
    let url = format!("{}/oauth/revoke", server.uri());
    let approved = approving(&url);
    let req = RetireRequest {
        deadline: std::time::Instant::now(),
        ..request(&key, &approved, &url, true)
    };
    let out = retire_vault_grants(&pool, &admin, Surface::ApiHttp, req)
        .await
        .expect("run");
    assert_eq!((out.eligible, out.unopenable, out.remaining), (3, 1, 2));
    assert_eq!((out.retired, out.revoke_failed, out.changed), (0, 0, 0));
    assert_eq!(vault_rows(&pool).await.len(), 3);
}

/// FAILS IF a grant resealed while its earlier token was being revoked is deleted, or is not
/// counted as changed.
#[sqlx::test(migrations = "../../migrations")]
async fn a_grant_resealed_mid_run_is_kept_and_counted_changed(pool: PgPool) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/revoke"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_millis(1500)))
        .expect(1)
        .mount(&server)
        .await;
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    let admin = admin(&pool).await;
    let url = format!("{}/oauth/revoke", server.uri());

    let reseal = {
        let pool = pool.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            sqlx::query(
                "UPDATE kb_slack_grant_vault SET rt_ciphertext = '\\x00'::bytea, \
                        updated_at = now() - interval '2 hours'",
            )
            .execute(&pool)
            .await
            .unwrap();
        })
    };
    let out = retire_vault_grants(
        &pool,
        &admin,
        Surface::ApiHttp,
        request(&key, &approving(&url), &url, true),
    )
    .await
    .expect("run");
    reseal.await.unwrap();
    assert_eq!((out.retired, out.changed), (0, 1));
    assert_eq!(vault_rows(&pool).await, ["slack:T1:U1"]);
    assert!(retired_events(&pool).await.is_empty());
}

/// FAILS IF an admin demoted during a run is sent another token: after a revocation that was not
/// answered with success there is no delete to re-check the admin, so the check before each
/// revocation is what stops the run.
#[sqlx::test(migrations = "../../migrations")]
async fn a_demotion_mid_run_stops_the_next_revocation(pool: PgPool) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/revoke"))
        .respond_with(ResponseTemplate::new(503).set_delay(std::time::Duration::from_millis(1500)))
        .expect(1)
        .mount(&server)
        .await;
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    seed(&pool, &key, "slack:T1:U2", "rt-old-2", 48).await;
    let admin = admin(&pool).await;
    let url = format!("{}/oauth/revoke", server.uri());

    let demote = {
        let pool = pool.clone();
        let actor = *admin.actor();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            sqlx::query("DELETE FROM kb_principal_governance WHERE profile_id = $1")
                .bind(actor)
                .execute(&pool)
                .await
                .unwrap();
        })
    };
    let err = retire_vault_grants(
        &pool,
        &admin,
        Surface::ApiHttp,
        request(&key, &approving(&url), &url, true),
    )
    .await
    .expect_err("the run stops");
    demote.await.unwrap();
    assert!(matches!(err, ApiError::Forbidden), "{err:?}");
    assert_eq!(vault_rows(&pool).await.len(), 2);
}

/// FAILS IF a delete waits on a row another transaction holds for longer than its lock timeout: a
/// mint refreshing that grant holds it across its own call to the identity provider, and a run
/// that waits it out can overrun the request time limit. The held row is kept and counted
/// changed; a rerun revokes it again and deletes it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_row_held_past_the_lock_timeout_is_kept_and_counted_changed(pool: PgPool) {
    let server = MockServer::start().await;
    revoke_answers(&server, "rt-old-1", 200, 1).await;
    let key = key();
    seed(&pool, &key, "slack:T1:U1", "rt-old-1", 48).await;
    let admin = admin(&pool).await;
    let url = format!("{}/oauth/revoke", server.uri());

    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM kb_slack_grant_vault FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        holder.rollback().await.unwrap();
    });

    let begun = std::time::Instant::now();
    let out = retire_vault_grants(
        &pool,
        &admin,
        Surface::ApiHttp,
        request(&key, &approving(&url), &url, true),
    )
    .await
    .expect("run");
    let took = begun.elapsed();
    release.await.unwrap();

    assert_eq!((out.retired, out.changed), (0, 1));
    assert!(
        took < std::time::Duration::from_secs(5),
        "the delete waited {took:?}"
    );
    assert_eq!(vault_rows(&pool).await, ["slack:T1:U1"]);
    assert!(retired_events(&pool).await.is_empty());
}
