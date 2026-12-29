//! What keeps the resource list's property reads cheap: the index that serves them, and the
//! planning mode of the statement that makes them. Neither changes an answer, so neither can be
//! seen in a list's rows; both are read from the database's own catalogs here.
#![cfg(feature = "test-db")]

use std::collections::BTreeSet;
use std::future::Future;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;

use temper_core::types::ids::ProfileId;
use temper_services::backend::substrate_read;
use temper_workflow::types::resource::ResourceListParams;

/// The single-quoted literals of a deparsed SQL expression that satisfy `keep`.
fn literals(sql: &str, keep: impl Fn(&str) -> bool) -> BTreeSet<String> {
    sql.split('\'')
        .skip(1)
        .step_by(2)
        .filter(|literal| keep(literal))
        .map(str::to_string)
        .collect()
}

/// A pool of one, so what a list prepares can be read back on the same connection.
async fn one_connection(options: PgConnectOptions) -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("one connection")
}

async fn seeded_profile(pool: &PgPool, email: &str) -> ProfileId {
    temper_services::test_support::caller::with_context(
        pool,
        email,
        &temper_services::test_support::entity::DOOR_SURFACES,
        "temper",
    )
    .await
    .profile
    .into()
}

/// **The index covers every key the list reads.** Postgres uses a partial index only when the
/// query's keys are all in its predicate, so a key the view gains and the index lacks takes the
/// list off the index without changing any row.
///
/// FAILS IF the index is missing, invalid, keyed or restricted differently, or
/// `kb_resource_workflow_props` reads a key it does not hold.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn the_list_index_covers_doc_type_and_every_workflow_key(pool: PgPool) {
    let (valid, definition, predicate): (bool, String, String) = sqlx::query_as(
        "SELECT i.indisvalid, pg_get_indexdef(i.indexrelid), pg_get_expr(i.indpred, i.indrelid)
           FROM pg_index i
          WHERE i.indexrelid = to_regclass('public.idx_kb_properties_list_keys')",
    )
    .fetch_one(&pool)
    .await
    .expect("idx_kb_properties_list_keys exists");
    assert!(valid, "the index is usable");
    assert!(
        definition.contains("(owner_id, property_key) INCLUDE (property_value)"),
        "probed by resource, answering the value: {definition}"
    );
    assert!(predicate.contains("NOT is_folded"), "{predicate}");
    assert!(
        predicate.contains("(owner_table)::text = 'kb_resources'::text"),
        "{predicate}"
    );

    let view: String =
        sqlx::query_scalar("SELECT pg_get_viewdef('public.kb_resource_workflow_props'::regclass)")
            .fetch_one(&pool)
            .await
            .expect("the workflow view exists");
    // The view's other literals are the owner table and the empty `#>>` path.
    let mut read = literals(&view, |l| l != "kb_resources" && l != "{}");
    assert!(
        read.contains("temper-stage"),
        "precondition: the view's keys were found: {view}"
    );
    read.insert("doc_type".to_string());

    assert_eq!(
        literals(&predicate, |l| l != "kb_resources"),
        read,
        "the index holds exactly the keys the list reads"
    );
}

/// **Properties are looked up per listed resource, through the index.** Joined as whole sets
/// instead, the list reads every resource's properties whoever asks.
///
/// The statement's own text is explained, under the name sqlx prepared it by. On a table this small
/// Postgres picks among scans and indexes by accident of its statistics, so sequential and bitmap
/// scans are priced out and the other indexes that could answer are dropped: what is left to see is
/// whether the statement can use this one.
///
/// FAILS IF either lookup is planned as anything but a probe of the index by the listed resource's
/// id: the index is gone or lacks a key, or the joins let Postgres read the set first.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn the_list_probes_the_index_once_per_listed_resource(
    _: PgPoolOptions,
    connect: PgConnectOptions,
) {
    let pool =
        one_connection(connect.options([("enable_seqscan", "off"), ("enable_bitmapscan", "off")]))
            .await;
    let profile = seeded_profile(&pool, "list-probe@example.com").await;
    substrate_read::list_select(&pool, profile, ResourceListParams::default())
        .await
        .expect("list");
    sqlx::raw_sql(
        "DROP INDEX uq_kb_properties_active, idx_kb_properties_owner, idx_kb_properties_key;
         ANALYZE kb_properties",
    )
    .execute(&pool)
    .await
    .expect("leave one index that can answer");

    let name: String = sqlx::query_scalar(
        "SELECT name FROM pg_prepared_statements WHERE statement LIKE '%listed AS MATERIALIZED%'
            AND statement NOT LIKE '%pg_prepared_statements%'",
    )
    .fetch_one(&pool)
    .await
    .expect("the list statement is prepared on this connection");
    let plan: Vec<String> = sqlx::query_scalar(&format!(
        "EXPLAIN (COSTS OFF) EXECUTE {name}('{}', NULL, NULL, NULL, NULL, NULL, 'advances', NULL, \
         NULL, NULL, NULL)",
        *profile
    ))
    .persistent(false)
    .fetch_all(&pool)
    .await
    .expect("explain the list statement");

    let probes = plan
        .windows(2)
        .filter(|pair| {
            pair[0].contains("using idx_kb_properties_list_keys")
                && pair[1].contains("(owner_id = l.id)")
        })
        .count();
    assert_eq!(
        probes,
        2,
        "one probe for doc_type, one for the workflow keys:\n{}",
        plan.join("\n")
    );
}

/// **The list statement is planned for each call's own binds**, even on a connection told to reuse
/// one plan for all of them.
///
/// The connection forces the reused plan, which is what Postgres may settle on by itself after five
/// runs; `pg_prepared_statements` then counts how the statement was really planned.
///
/// FAILS IF the statement runs outside the transaction that sets `plan_cache_mode`.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn the_list_statement_never_runs_on_a_reused_plan(
    _: PgPoolOptions,
    connect: PgConnectOptions,
) {
    let pool = one_connection(connect.options([("plan_cache_mode", "force_generic_plan")])).await;
    let profile = seeded_profile(&pool, "list-plan-mode@example.com").await;
    for _ in 0..2 {
        substrate_read::list_select(&pool, profile, ResourceListParams::default())
            .await
            .expect("list");
    }

    let (custom, generic): (i64, i64) = sqlx::query_as(
        "SELECT custom_plans, generic_plans FROM pg_prepared_statements
          WHERE statement LIKE '%listed AS MATERIALIZED%'
            AND statement NOT LIKE '%pg_prepared_statements%'",
    )
    .fetch_one(&pool)
    .await
    .expect("the list statement is prepared once on this connection");
    assert_eq!((custom, generic), (2, 0), "(custom, generic) plans");

    let mode: String = sqlx::query_scalar("SHOW plan_cache_mode")
        .fetch_one(&pool)
        .await
        .expect("read the setting");
    assert_eq!(
        mode, "force_generic_plan",
        "the list's setting ends with its transaction"
    );
}

/// **A list dropped at any point leaves its connection clean.** A caller who disconnects drops the
/// read wherever it is waiting, its opening `BEGIN` included. A connection returned with that
/// transaction still open would hold the next caller's writes uncommitted.
///
/// The list is dropped after its first wait, then its second, and so on until one runs to the end;
/// the pool has one connection, so the next statement always meets whatever was left behind.
///
/// FAILS IF the transaction is opened by a future that can be dropped halfway.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_list_dropped_midway_leaves_no_open_transaction(
    _: PgPoolOptions,
    connect: PgConnectOptions,
) {
    let pool = one_connection(connect).await;
    let profile = seeded_profile(&pool, "list-dropped@example.com").await;

    let mut waits = 0;
    loop {
        waits += 1;
        let finished = {
            let mut list = std::pin::pin!(substrate_read::list_select(
                &pool,
                profile,
                ResourceListParams::default()
            ));
            let mut polls = 0;
            std::future::poll_fn(|cx| {
                polls += 1;
                match list.as_mut().poll(cx) {
                    std::task::Poll::Ready(page) => {
                        page.expect("list");
                        std::task::Poll::Ready(true)
                    }
                    std::task::Poll::Pending if polls == waits => std::task::Poll::Ready(false),
                    std::task::Poll::Pending => std::task::Poll::Pending,
                }
            })
            .await
        };
        // Outside a transaction each statement starts its own, so two never share a start time.
        let first: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&pool)
            .await
            .expect("the connection is usable");
        let second: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&pool)
            .await
            .expect("the connection is usable");
        assert_ne!(
            first, second,
            "a transaction is still open after {waits} waits"
        );
        if finished {
            break;
        }
    }
    assert!(
        waits > 3,
        "precondition: the list waited, so some runs were dropped midway: {waits}"
    );
}
