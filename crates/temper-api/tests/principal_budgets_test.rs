#![cfg(feature = "test-db")]
//! Witnesses for the per-principal budgets on the expensive doors
//! (`temper_services::rate_limit::PrincipalDoor`), driven through the real router (`create_app`),
//! so the route table's split is what is under test, not a hand-built router.
//!
//! - every budgeted door refuses past its budget, `429` with a `Retry-After`, and a door's routes
//!   share one budget;
//! - the unbudgeted doors that share a path with a budgeted one spend nothing;
//! - a refused conditional write spends the budget like a landed one;
//! - GCRA's shape: a burst from idle, then the rate, and a refusal never moves the door's state.
//!
//! Observe mode's trace is witnessed in `rate_limit_observe_span_test.rs`, its own binary because
//! the span exporter is process-global. Blob writes are in `blob_rate_limit_test.rs`.

mod common;

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use common::{fixtures, generate_test_jwt, setup_test_app_with_state, TestApp};
use temper_core::types::ids::ProfileId;
use temper_services::rate_limit::{
    check_principal, Budget, PrincipalDoor, RateLimitConfig, RateLimitMode,
};

/// The six doors this build budgets, each with the routes that spend it. Ids are throwaway: the
/// budget runs before the handler reads a path, a query or a body.
fn doors() -> Vec<(PrincipalDoor, Vec<(reqwest::Method, String)>)> {
    use reqwest::Method;
    let id = Uuid::now_v7();
    vec![
        (
            PrincipalDoor::Search,
            vec![(Method::POST, "/api/search".into())],
        ),
        (
            PrincipalDoor::Query,
            vec![(Method::POST, "/api/query".into())],
        ),
        (
            PrincipalDoor::Ingest,
            vec![
                (Method::POST, "/api/ingest".into()),
                (Method::PUT, format!("/api/ingest/{id}")),
            ],
        ),
        (
            PrincipalDoor::Graph,
            vec![
                (Method::GET, "/api/graph/entry".into()),
                (Method::GET, "/api/graph/traverse".into()),
                (Method::GET, "/api/graph/home".into()),
                (Method::GET, "/api/graph/regions/composition".into()),
                (Method::GET, "/api/graph/contexts/panorama".into()),
                (Method::GET, "/api/graph/contexts/composition".into()),
                (Method::GET, format!("/api/graph/cogmaps/{id}/panorama")),
                (Method::POST, format!("/api/cogmaps/{id}/graph/slice")),
                (Method::GET, format!("/api/graph/elements/node/{id}/trail")),
                (Method::POST, "/api/graph/elements/positions".into()),
            ],
        ),
        (
            PrincipalDoor::List,
            vec![(Method::GET, "/api/resources".into())],
        ),
        (
            PrincipalDoor::ResourceWrite,
            vec![
                (Method::PATCH, format!("/api/resources/{id}")),
                (Method::PUT, format!("/api/resources/{id}/meta")),
            ],
        ),
    ]
}

/// The app with every door in `doors()` at `budget`, in `mode`.
async fn app_with(pool: PgPool, budget: Budget, mode: RateLimitMode) -> TestApp {
    setup_test_app_with_state(pool, move |state| {
        let mut config = (*state.config).clone();
        let mut limits = RateLimitConfig::with_mode(mode);
        limits.search = Some(budget);
        limits.query = Some(budget);
        limits.ingest = Some(budget);
        limits.graph = Some(budget);
        limits.list = Some(budget);
        limits.resource_write = Some(budget);
        config.rate_limit = Some(limits);
        state.config = std::sync::Arc::new(config);
    })
    .await
}

fn per_hour(max: i64, burst: i64) -> Budget {
    Budget {
        max,
        window_secs: 3600,
        burst,
    }
}

struct Caller {
    profile: Uuid,
    context: Uuid,
    token: String,
}

async fn caller(pool: &PgPool) -> Caller {
    let email = format!("budget-{}@example.com", Uuid::new_v4());
    let (profile, context) = fixtures::create_test_profile_with_context(pool, &email).await;
    Caller {
        profile,
        context,
        token: generate_test_jwt(&format!("test|{profile}"), &email),
    }
}

async fn send(
    app: &TestApp,
    who: &Caller,
    method: reqwest::Method,
    path: &str,
    body: Value,
) -> reqwest::Response {
    let mut request = app
        .client
        .request(method.clone(), app.url(path))
        .header("Authorization", format!("Bearer {}", who.token));
    if method != reqwest::Method::GET {
        request = request.json(&body);
    }
    request.send().await.expect("request failed")
}

async fn assert_refused(resp: reqwest::Response, what: &str) {
    assert_eq!(resp.status().as_u16(), 429, "{what} is past its budget");
    let retry: i64 = resp
        .headers()
        .get("retry-after")
        .unwrap_or_else(|| panic!("{what}: a refusal carries Retry-After"))
        .to_str()
        .expect("ascii")
        .parse()
        .expect("Retry-After is seconds");
    assert!(retry >= 1, "{what}: Retry-After {retry}");
    let body: Value = resp.json().await.expect("json body");
    assert_eq!(body["error"]["code"], "TOO_MANY_REQUESTS", "{what}: {body}");
}

async fn counter_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM kb_principal_rate_counters")
        .fetch_one(pool)
        .await
        .expect("count counter rows")
}

/// **Limit-bites witness, one per door.** With every door at one call an hour, a door's first call
/// is admitted (whatever the handler then answers) and every later call on any of its routes is
/// refused with the seam's `429`. The graph family, ingest and the conditional writes each spend
/// one budget across their routes. Fails on any door that carries no budget: its second call is
/// answered by its handler.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn every_budgeted_door_refuses_past_its_budget(pool: PgPool) {
    let app = app_with(pool, per_hour(1, 1), RateLimitMode::Enforce).await;
    let who = caller(&app.pool).await;

    for (door, routes) in doors() {
        let (method, path) = &routes[0];
        let first = send(&app, &who, method.clone(), path, json!({})).await;
        assert_ne!(
            first.status().as_u16(),
            429,
            "{}: the first call is inside the budget",
            door.name()
        );
        for (method, path) in &routes {
            let resp = send(&app, &who, method.clone(), path, json!({})).await;
            assert_refused(resp, &format!("{} {method} {path}", door.name())).await;
        }
    }
    assert_eq!(
        counter_rows(&app.pool).await,
        doors().len() as i64,
        "one row per door for the one principal"
    );
}

/// **Split witness: an unbudgeted door on a budgeted path spends nothing.** Every budgeted door is
/// shut (`MAX = 0`), and still the doors that share their paths, and the cheap doors beside
/// them, answer as they would with no budget: create, the single read, delete, the meta read, the
/// segmented ingest doors and the change feed. Fails if a budgeted row swallows a whole path.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn the_unbudgeted_doors_spend_nothing_even_beside_a_shut_one(pool: PgPool) {
    let app = app_with(pool, per_hour(0, 1), RateLimitMode::Enforce).await;
    let who = caller(&app.pool).await;

    let created = send(
        &app,
        &who,
        reqwest::Method::POST,
        "/api/resources",
        json!({
            "title": "Unbudgeted",
            "origin_uri": format!("test://unbudgeted-{}", Uuid::new_v4()),
            "kb_context_id": who.context,
            "doc_type": "research",
        }),
    )
    .await;
    assert_eq!(created.status().as_u16(), 200, "create is unbudgeted");
    let created: Value = created.json().await.expect("create JSON");
    let id = created["id"].as_str().expect("id").to_string();

    use reqwest::Method;
    for (method, path) in [
        (Method::GET, format!("/api/resources/{id}")),
        (Method::GET, format!("/api/resources/{id}/meta")),
        (Method::GET, format!("/api/resources/{id}/content")),
        (Method::GET, format!("/api/resources/{id}/blocks")),
        (Method::POST, format!("/api/resources/{id}/finalize")),
        (Method::GET, format!("/api/events/{}/changes", who.context)),
        (Method::DELETE, format!("/api/resources/{id}")),
    ] {
        let resp = send(&app, &who, method.clone(), &path, json!({})).await;
        assert_ne!(
            resp.status().as_u16(),
            429,
            "{method} {path} carries no budget"
        );
    }
    for (door, routes) in doors() {
        let (method, path) = &routes[0];
        let resp = send(&app, &who, method.clone(), path, json!({})).await;
        assert_refused(resp, &format!("{} (shut)", door.name())).await;
    }
    assert_eq!(
        counter_rows(&app.pool).await,
        0,
        "a shut door writes no row"
    );
}

/// **Refusals-count witness.** A conditional write the door refuses `412` spends the
/// `ResourceWrite` budget like a landed one: two refused writes spend a budget of two, and the
/// third write is refused `429` before its precondition is read. Fails if the budget counts only
/// writes that land: the third would be another `412`.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_refused_conditional_write_spends_the_budget(pool: PgPool) {
    let app = app_with(pool, per_hour(2, 2), RateLimitMode::Enforce).await;
    let who = caller(&app.pool).await;

    let created = send(
        &app,
        &who,
        reqwest::Method::POST,
        "/api/resources",
        json!({
            "title": "Claimed",
            "origin_uri": format!("test://claimed-{}", Uuid::new_v4()),
            "kb_context_id": who.context,
            "doc_type": "research",
            "open_meta": {"claim": "held"},
        }),
    )
    .await;
    assert_eq!(created.status().as_u16(), 200, "create is unbudgeted");
    let created: Value = created.json().await.expect("create JSON");
    let id = created["id"].as_str().expect("id").to_string();

    let meta = format!("/api/resources/{id}/meta");
    let claim = json!({
        "resource_id": id,
        "managed_meta": {},
        "open_meta": {"claim": "mine"},
        "managed_hash": "",
        "open_hash": "",
        "expect": {"open": {"claim": null}},
    });
    let patch = format!("/api/resources/{id}");
    let patch_claim = json!({"open_meta": {"claim": "mine"}, "expect": {"open": {"claim": null}}});

    let resp = send(&app, &who, reqwest::Method::PUT, &meta, claim.clone()).await;
    assert_eq!(resp.status().as_u16(), 412, "the claim is held: refused");
    let resp = send(&app, &who, reqwest::Method::PATCH, &patch, patch_claim).await;
    assert_eq!(resp.status().as_u16(), 412, "the claim is held: refused");
    let resp = send(&app, &who, reqwest::Method::PUT, &meta, claim).await;
    assert_refused(resp, "the third conditional write").await;
}

/// **One unit per batch.** A position read naming the full 200 elements spends exactly one unit
/// of the graph budget: with a burst of two, a 200-element batch and a single trail read are both
/// admitted, and the next batch is refused. Fails if the batch spends nothing (the third call is
/// admitted) or more than one unit, one per element or otherwise (the trail read is refused).
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_batch_position_read_spends_one_graph_unit(pool: PgPool) {
    let app = app_with(pool, per_hour(2, 2), RateLimitMode::Enforce).await;
    let who = caller(&app.pool).await;
    let batch = json!({
        "elements": (0..temper_core::types::element_trail::MAX_ELEMENT_POSITIONS)
            .map(|_| json!({"kind": "node", "id": Uuid::now_v7()}))
            .collect::<Vec<_>>(),
    });
    let positions = "/api/graph/elements/positions";

    let resp = send(&app, &who, reqwest::Method::POST, positions, batch.clone()).await;
    assert_eq!(
        resp.status().as_u16(),
        200,
        "the batch is inside the budget"
    );
    let resp = send(
        &app,
        &who,
        reqwest::Method::GET,
        &format!("/api/graph/elements/node/{}/trail", Uuid::now_v7()),
        json!({}),
    )
    .await;
    assert_eq!(
        resp.status().as_u16(),
        200,
        "the batch left one unit: the trail read is admitted"
    );
    let resp = send(&app, &who, reqwest::Method::POST, positions, batch).await;
    assert_refused(resp, "the second batch, past the budget").await;
}

/// **The position read's body limit, and what it costs.** The route carries its own
/// `DefaultBodyLimit` (`ELEMENT_POSITIONS_MAX_BODY_BYTES`), not the gated tier's 25 MiB:
///
/// - a body one byte past it is refused `413`, and the body is not JSON at all, so a `413` rather
///   than a `400` shows the refusal comes before parsing;
/// - the full 200 elements pretty-printed still fit, so the limit is not tighter than the cap;
/// - the refusal spends one unit of the graph budget. The budget layer wraps the handler, and the
///   limit is enforced by the handler's `Json` extractor, so the budget runs first: with a burst
///   of two, the `413` and the admitted batch spend both units and the next batch is refused.
///
/// Fails if the route inherits the tier's ceiling (the oversized body is a `400`), if the limit
/// is below a legal indented batch (that batch is a `413`), or if the order of the budget and the
/// limit flips (the third call is admitted).
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn an_oversized_position_body_is_refused_before_parsing_and_spends_one_unit(pool: PgPool) {
    use temper_api::routes::ELEMENT_POSITIONS_MAX_BODY_BYTES;
    use temper_core::types::element_trail::MAX_ELEMENT_POSITIONS;

    let app = app_with(pool, per_hour(2, 2), RateLimitMode::Enforce).await;
    let who = caller(&app.pool).await;
    let positions = "/api/graph/elements/positions";

    let oversized = "x".repeat(ELEMENT_POSITIONS_MAX_BODY_BYTES + 1);
    let resp = app
        .client
        .post(app.url(positions))
        .header("Authorization", format!("Bearer {}", who.token))
        .header("Content-Type", "application/json")
        .body(oversized)
        .send()
        .await
        .expect("request failed");
    assert_eq!(
        resp.status().as_u16(),
        413,
        "a body past the route's limit is refused before it is parsed"
    );

    let batch = json!({
        "elements": (0..MAX_ELEMENT_POSITIONS)
            .map(|_| json!({"kind": "node", "id": Uuid::now_v7()}))
            .collect::<Vec<_>>(),
    });
    let pretty = serde_json::to_string_pretty(&batch).expect("serialize");
    assert!(
        pretty.len() < ELEMENT_POSITIONS_MAX_BODY_BYTES,
        "an indented full batch is {} bytes",
        pretty.len()
    );
    let resp = app
        .client
        .post(app.url(positions))
        .header("Authorization", format!("Bearer {}", who.token))
        .header("Content-Type", "application/json")
        .body(pretty)
        .send()
        .await
        .expect("request failed");
    assert_eq!(
        resp.status().as_u16(),
        200,
        "the full batch, indented, is inside the limit"
    );

    let resp = send(&app, &who, reqwest::Method::POST, positions, batch).await;
    assert_refused(resp, "the batch after a 413 and an admitted batch").await;
}

/// **The position read's body limit binds that route alone.** The limit is a layer in
/// `graph_routes`, which axum applies only to the routes added before it, so the positions route
/// is mounted first. A body twice the limit sent to another graph POST, the cognitive map slice,
/// reaches that handler's `Json` extractor under the gated tier's 25 MiB and is refused `400` as
/// not JSON, not `413`. Fails if the layer covers the other graph routes too (the slice answers
/// `413`).
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn the_position_body_limit_does_not_bind_the_other_graph_routes(pool: PgPool) {
    use temper_api::routes::ELEMENT_POSITIONS_MAX_BODY_BYTES;

    let app = app_with(pool, per_hour(100, 100), RateLimitMode::Enforce).await;
    let who = caller(&app.pool).await;
    let resp = app
        .client
        .post(app.url(&format!("/api/cogmaps/{}/graph/slice", Uuid::now_v7())))
        .header("Authorization", format!("Bearer {}", who.token))
        .header("Content-Type", "application/json")
        .body("x".repeat(2 * ELEMENT_POSITIONS_MAX_BODY_BYTES))
        .send()
        .await
        .expect("request failed");
    assert_eq!(
        resp.status().as_u16(),
        400,
        "the slice parses a body past the position read's limit, and refuses it as not JSON"
    );
}

/// **GCRA witness.** From idle a door admits its burst at once, then refuses; the refusal names
/// the moment the next call fits (one emission interval at the sustained rate, here one second),
/// and a refusal never moves the door's state, so calling into a refusal does not push the
/// principal's next admission later. Fails under the fixed window (the burst would be `MAX`, and
/// `Retry-After` the rest of the window) and if a refusal advances `tat`.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_door_admits_its_burst_then_its_rate_and_a_refusal_moves_nothing(pool: PgPool) {
    let who = caller(&pool).await;
    let profile = ProfileId::from(who.profile);
    let mut config = RateLimitConfig::with_mode(RateLimitMode::Enforce);
    // 3,600 an hour is one a second; three at once from idle.
    config.search = Some(per_hour(3600, 3));

    for call in 0..3 {
        check_principal(&pool, Some(&config), PrincipalDoor::Search, profile)
            .await
            .unwrap_or_else(|e| panic!("call {call} is inside the burst: {e:?}"));
    }
    let tat = || async {
        sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
            "SELECT tat FROM kb_principal_rate_counters WHERE profile_id = $1 AND door = 'search'",
        )
        .bind(who.profile)
        .fetch_one(&pool)
        .await
        .expect("the door's row")
    };
    let before = tat().await;
    for _ in 0..3 {
        match check_principal(&pool, Some(&config), PrincipalDoor::Search, profile).await {
            Err(temper_services::error::ApiError::TooManyRequests {
                retry_after_secs, ..
            }) => assert!(
                (1..=2).contains(&retry_after_secs),
                "one interval, rounded up: {retry_after_secs}"
            ),
            other => panic!("past the burst is refused: {other:?}"),
        }
    }
    assert_eq!(
        tat().await,
        before,
        "a refusal leaves the door's state alone"
    );
}

/// **Observe witness, behavioral half.** In observe mode a door past its budget admits every call:
/// the same traffic that is refused under enforce reaches its handler, and each door's state moves
/// only for the one call its budget admits, exactly as under enforce. The trace it leaves is
/// witnessed in `rate_limit_observe_span_test.rs`. Fails if observe refuses, or if a call observe
/// would refuse advances the door's `tat`.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn observe_mode_refuses_nothing(pool: PgPool) {
    let app = app_with(pool, per_hour(1, 1), RateLimitMode::Observe).await;
    let who = caller(&app.pool).await;

    for (door, routes) in doors() {
        for _ in 0..3 {
            for (method, path) in &routes {
                let resp = send(&app, &who, method.clone(), path, json!({})).await;
                assert_ne!(
                    resp.status().as_u16(),
                    429,
                    "{} {method} {path}: observe never refuses",
                    door.name()
                );
            }
        }
    }
    assert_eq!(
        counter_rows(&app.pool).await,
        doors().len() as i64,
        "one row per door for the one principal"
    );
    // One admitted call at one an hour puts a door's tat one hour ahead; every call past it left
    // the row alone. A refusal that advanced tat would put it hours ahead.
    let ahead: Vec<(String, f64)> = sqlx::query_as(
        "SELECT door, extract(epoch FROM tat - now())::float8 \
           FROM kb_principal_rate_counters WHERE profile_id = $1 ORDER BY door",
    )
    .bind(who.profile)
    .fetch_all(&app.pool)
    .await
    .expect("read the doors' state");
    assert_eq!(ahead.len(), doors().len());
    for (door, secs) in ahead {
        assert!(
            (3000.0..=3600.0).contains(&secs),
            "{door}: tat is {secs}s ahead; observe moves it only for the admitted call"
        );
    }
}

/// The previous release's blob-write statement, verbatim: what a function still running that code
/// runs against this table during the deploy, or after a rollback. Its compile-time decode reads
/// `call_count` as non-null.
const PREVIOUS_RELEASE_BUMP: &str = r#"
    INSERT INTO kb_principal_rate_counters AS c
           (profile_id, door, window_started_at, call_count)
    VALUES ($1, $2, now(), 1)
    ON CONFLICT (profile_id, door) DO UPDATE SET
        call_count = CASE
            WHEN c.window_started_at < now() - make_interval(secs => $3)
                THEN 1
                ELSE c.call_count + 1
        END,
        window_started_at = CASE
            WHEN c.window_started_at < now() - make_interval(secs => $3)
                THEN now()
                ELSE c.window_started_at
        END
    RETURNING call_count,
              GREATEST(1, ceil(extract(epoch FROM
                  (window_started_at + make_interval(secs => $3)) - now())))::bigint
                  AS "retry_after_secs!"
"#;

/// **Deploy-overlap witness.** A row this release inserted stays valid for the previous release's
/// statement: the retired columns take their defaults, so the old statement counts from the row
/// and returns a non-null `call_count`. And a row the previous release inserted, with no `tat`,
/// reads here as an idle door. Fails if a row this release inserts holds NULL in the retired
/// columns: the old statement carries the NULL forward on every call, and its decode fails.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_row_either_release_wrote_stays_valid_for_the_other(pool: PgPool) {
    let mut config = RateLimitConfig::with_mode(RateLimitMode::Enforce);
    config.blob_write = Some(per_hour(2, 2));

    let new_first = caller(&pool).await;
    check_principal(
        &pool,
        Some(&config),
        PrincipalDoor::BlobWrite,
        ProfileId::from(new_first.profile),
    )
    .await
    .expect("the first call is admitted");
    for expected in [1_i64, 2] {
        let (call_count, _retry): (Option<i64>, i64) = sqlx::query_as(PREVIOUS_RELEASE_BUMP)
            .bind(new_first.profile)
            .bind(PrincipalDoor::BlobWrite.name())
            .bind(3600_f64)
            .fetch_one(&pool)
            .await
            .expect("the previous release's statement runs on this release's row");
        assert_eq!(
            call_count,
            Some(expected),
            "the previous release counts from a row this release inserted"
        );
    }

    let old_first = caller(&pool).await;
    sqlx::query(PREVIOUS_RELEASE_BUMP)
        .bind(old_first.profile)
        .bind(PrincipalDoor::BlobWrite.name())
        .bind(3600_f64)
        .execute(&pool)
        .await
        .expect("the previous release inserts its row");
    for call in 0..2 {
        check_principal(
            &pool,
            Some(&config),
            PrincipalDoor::BlobWrite,
            ProfileId::from(old_first.profile),
        )
        .await
        .unwrap_or_else(|e| panic!("call {call}: a row with no tat is an idle door: {e:?}"));
    }
}

/// A budget whose tolerance (`burst` intervals) is past Postgres's interval range, so the counter
/// statement itself fails. Boot refuses such a burst; the tests build it directly to make the
/// counter fail on demand.
fn overflowing() -> Budget {
    Budget {
        max: 1,
        window_secs: 3600,
        burst: 10_000_000_000,
    }
}

/// **Counter-failure witness.** When the counter statement fails, observe admits the call (it
/// refuses nothing, so a broken counter cannot refuse either) and enforce answers with the error,
/// never admitting a call it could not count. Fails if observe propagates the error, or if enforce
/// swallows it.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_counter_failure_admits_in_observe_and_fails_closed_in_enforce(pool: PgPool) {
    let who = caller(&pool).await;
    let profile = ProfileId::from(who.profile);
    for mode in [RateLimitMode::Observe, RateLimitMode::Enforce] {
        let mut config = RateLimitConfig::with_mode(mode);
        config.search = Some(overflowing());
        let outcome = check_principal(&pool, Some(&config), PrincipalDoor::Search, profile).await;
        match mode {
            RateLimitMode::Observe => assert!(
                outcome.is_ok(),
                "observe admits a call its counter could not count: {outcome:?}"
            ),
            RateLimitMode::Enforce => assert!(
                matches!(
                    outcome,
                    Err(ref e) if !matches!(e, temper_services::error::ApiError::TooManyRequests { .. })
                ),
                "enforce answers with the counter's error: {outcome:?}"
            ),
        }
    }
    assert_eq!(
        counter_rows(&pool).await,
        0,
        "the failed statement wrote nothing"
    );
}

/// **Burst-bound witness, database half.** The largest burst boot accepts
/// (`rate_limit::MAX_TOLERANCE_SECS`) is counted without error: the bound sits inside what the
/// counter statement can add to `now()`. Fails if the bound is past Postgres's interval or
/// timestamp range, where boot would accept a burst whose every call fails.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_burst_at_the_boot_bound_counts_without_error(pool: PgPool) {
    let who = caller(&pool).await;
    let mut config = RateLimitConfig::with_mode(RateLimitMode::Enforce);
    config.search = Some(Budget {
        max: 1,
        window_secs: i32::MAX,
        burst: (temper_services::rate_limit::MAX_TOLERANCE_SECS / f64::from(i32::MAX)).floor()
            as i64,
    });
    for call in 0..2 {
        check_principal(
            &pool,
            Some(&config),
            PrincipalDoor::Search,
            ProfileId::from(who.profile),
        )
        .await
        .unwrap_or_else(|e| panic!("call {call} at the bound is counted: {e:?}"));
    }
}
