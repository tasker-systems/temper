#![cfg(feature = "test-db")]
//! The OIDC connector doors (`oidc_connector_service`) re-ask the admin's standing under the
//! governance lock on the write's own transaction, so a demotion in flight refuses a set or a
//! remove with nothing written or recorded.

use sqlx::PgPool;
use temper_core::types::oidc_connector::SetOidcConnectorRequest;
use temper_services::error::ApiError;
use temper_services::services::oidc_connector_service;
use temper_services::test_support;
use temper_workflow::operations::Surface;
use uuid::Uuid;

const PROVIDER: &str = "test-provider";
const GOVERNANCE_RECHECK: &str = "%FROM kb_principal_governance%FOR KEY SHARE%";

async fn admin(pool: &PgPool) -> Uuid {
    let id = test_support::profile::insert(pool, "oc-admin").await;
    let surfaces: Vec<&str> = Surface::ALL.iter().map(|s| s.marker()).collect();
    test_support::entity::insert_surfaces(pool, id, "oc-admin", &surfaces).await;
    test_support::approved_admin(pool, id).await;
    id
}

fn req() -> SetOidcConnectorRequest {
    SetOidcConnectorRequest {
        issuer: "https://upstream.example.com/".into(),
        client_id: "client".into(),
        provider_tag: PROVIDER.into(),
        verified_email_sub_prefixes: vec!["google-oauth2|".into()],
        active: false,
    }
}

async fn connectors(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT connector_key FROM kb_oidc_idp ORDER BY connector_key")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn records(pool: &PgPool) -> usize {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM kb_events e JOIN kb_event_types t ON t.id = e.event_type_id \
          WHERE t.name = 'oidc_connector_changed'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    usize::try_from(n).unwrap()
}

/// Opens a demotion of `who` and holds it uncommitted, answering the holder's backend pid.
async fn demotion_in_flight(
    pool: &PgPool,
    who: Uuid,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let mut holder = pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let _: bool = sqlx::query_scalar("SELECT principal_governance_set($1, false, NULL, 'test')")
        .bind(who)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    (holder, pid)
}

async fn await_blocked_at_the_recheck(pool: &PgPool, holder: i32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                             WHERE datname = current_database() AND wait_event_type = 'Lock' \
                               AND $1 = ANY (pg_blocking_pids(pid)) AND query ILIKE $2)",
        )
        .bind(holder)
        .bind(GOVERNANCE_RECHECK)
        .fetch_one(pool)
        .await
        .expect("lock waiters");
        if waiting {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the door never blocked at the governance re-check"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A proof minted before a demotion in flight: the door waits at the re-check, the demotion
/// commits, and the door is refused with nothing written or recorded.
///
/// FAILS IF `set` or `remove` writes on the strength of the proof alone, without re-asking the
/// admin's standing on the write's transaction.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_demotion_in_flight_refuses_set_and_remove(pool: PgPool) {
    let who = admin(&pool).await;

    // Set.
    let proof = test_support::system_admin_proof_for(&pool, who).await;
    let (holder, pid) = demotion_in_flight(&pool, who).await;
    let contender = tokio::spawn({
        let pool = pool.clone();
        async move {
            oidc_connector_service::set(
                &pool,
                &proof,
                Surface::ApiHttp,
                "upstream",
                &req(),
                PROVIDER,
            )
            .await
        }
    });
    await_blocked_at_the_recheck(&pool, pid).await;
    holder.commit().await.unwrap();
    let err = contender.await.unwrap().unwrap_err();
    assert!(matches!(err, ApiError::Forbidden), "{err:?}");
    assert!(connectors(&pool).await.is_empty(), "a refused set wrote");
    assert_eq!(records(&pool).await, 0, "a refused set recorded");

    // Remove: restore the grant, set a connector, then race its removal.
    test_support::grant_governance(&pool, who).await;
    let proof = test_support::system_admin_proof_for(&pool, who).await;
    oidc_connector_service::set(
        &pool,
        &proof,
        Surface::ApiHttp,
        "upstream",
        &req(),
        PROVIDER,
    )
    .await
    .unwrap();
    let (holder, pid) = demotion_in_flight(&pool, who).await;
    let contender = tokio::spawn({
        let pool = pool.clone();
        async move { oidc_connector_service::remove(&pool, &proof, Surface::ApiHttp, "upstream").await }
    });
    await_blocked_at_the_recheck(&pool, pid).await;
    holder.commit().await.unwrap();
    let err = contender.await.unwrap().unwrap_err();
    assert!(matches!(err, ApiError::Forbidden), "{err:?}");
    assert_eq!(
        connectors(&pool).await,
        vec!["upstream".to_owned()],
        "a refused remove deleted"
    );
    assert_eq!(records(&pool).await, 1, "a refused remove recorded");
}
