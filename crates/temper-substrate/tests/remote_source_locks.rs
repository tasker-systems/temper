//! Writes that cite the same web addresses at the same time.
//!
//! A web address is one `kb_remote_sources` row, shared by every resource that cites it. These
//! tests pin what a write holds on those rows (migration `20261231000000`): citers of an address
//! already there never wait for each other, and two writes adding the same new addresses wait in one
//! order, so neither can hold one the other needs. They also pin that an address is looked up by its
//! index. An erasure's side of the same rows is in `resource_erasure_act.rs`, witness 22.
#![cfg(feature = "test-db")]

mod common;

use std::time::Duration;

use sqlx::PgPool;
use temper_substrate::content::IncomingChunk;
use temper_substrate::events::EventContext;
use temper_substrate::ids::{ContextId, EntityId, ProfileId, ResourceId};
use temper_substrate::payloads::{AnchorRef, Incorporation, ProvenanceSource};
use temper_substrate::writes::{self, AnnotateParams, CreateParams, UpdateParams};
use uuid::Uuid;

/// Long enough that only a write waiting on a lock is still running.
const STUCK: Duration = Duration::from_secs(20);

fn chunk(prose: &str) -> IncomingChunk {
    use sha2::Digest;
    IncomingChunk {
        chunk_index: 0,
        content_hash: hex::encode(sha2::Sha256::digest(prose.trim())),
        content: prose.to_string(),
        embedding: vec![0.1; 768],
        embedded_with: Some("model-sha-1".to_string()),
        header_path: String::new(),
        heading_depth: 0,
    }
}

fn citing(uris: &[&str]) -> Vec<Incorporation> {
    uris.iter()
        .zip(0..)
        .map(|(uri, seq)| Incorporation {
            source: ProvenanceSource::Remote((*uri).to_owned()),
            seq,
        })
        .collect()
}

struct Author {
    owner: ProfileId,
    emitter: EntityId,
    home: ContextId,
}

async fn author(pool: &PgPool) -> Author {
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM kb_profiles WHERE handle = 'system'")
        .fetch_one(pool)
        .await
        .unwrap();
    let emitter: EntityId =
        sqlx::query_scalar("SELECT id FROM kb_entities WHERE profile_id = $1 AND name = 'system'")
            .bind(owner)
            .fetch_one(pool)
            .await
            .unwrap();
    let home = common::insert_context(pool, "kb_profiles", owner, "citers", "citers")
        .await
        .unwrap();
    Author {
        owner: ProfileId::from(owner),
        emitter,
        home: ContextId::from(home),
    }
}

async fn log(pool: &PgPool, author: &Author, cites: &[&str]) -> ResourceId {
    let body = format!("a log {}", Uuid::now_v7());
    writes::create_resource_with(
        pool,
        CreateParams {
            idempotency_key: None,
            title: "a log",
            origin_uri: "test://log",
            body: &body,
            doc_type: "research",
            home: AnchorRef::context(author.home),
            owner: author.owner,
            originator: author.owner,
            emitter: author.emitter,
            properties: &[],
            chunks: Some(vec![chunk(&body)]),
            sources: citing(cites),
        },
        EventContext::default(),
    )
    .await
    .expect("create a log")
}

/// Replace the log's whole body, citing `cites`, as an ordinary update does.
async fn rewrite(
    pool: &PgPool,
    emitter: EntityId,
    resource: ResourceId,
    cites: &[&str],
) -> anyhow::Result<()> {
    let body = format!("rewritten {}", Uuid::now_v7());
    writes::update_resource(
        pool,
        UpdateParams {
            resource,
            body: Some(&body),
            title: None,
            origin_uri: None,
            properties: &[],
            unset_keys: &[],
            chunks: Some(vec![chunk(&body)]),
            sources: citing(cites),
            content_block: None,
            rehome_to: None,
            emitter,
        },
    )
    .await
}

fn annotation(resource: ResourceId, emitter: EntityId, cites: &[&str]) -> AnnotateParams {
    AnnotateParams {
        resource,
        sources: citing(cites),
        content_block: None,
        emitter,
    }
}

/// The addresses the resource's live blocks cite, in citation order; `None` for a citation whose
/// address is gone.
async fn cited(pool: &PgPool, resource: ResourceId) -> Vec<Option<String>> {
    sqlx::query_scalar(
        "SELECT r.uri FROM kb_block_provenance p \
           JOIN kb_content_blocks b ON b.id = p.block_id \
           LEFT JOIN kb_remote_sources r ON r.id = p.source_id \
          WHERE b.resource_id = $1 AND NOT b.is_folded AND p.source_kind = 'remote' \
          ORDER BY p.accretion_seq",
    )
    .bind(resource.uuid())
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Wait until `count` sessions of this test's database are waiting for a lock.
async fn wait_for_blocked(pool: &PgPool, count: i64) {
    let started = std::time::Instant::now();
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
              WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if blocked >= count {
            return;
        }
        assert!(started.elapsed() < STUCK, "{blocked} of {count} blocked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Run two rewrites that cite `a` and `b` in opposite orders, each stopped between its two by an
/// address someone else holds, so both are part-way when they are let go.
async fn cross(
    pool: &PgPool,
    who: &Author,
    a: &str,
    b: &str,
) -> (anyhow::Result<()>, anyhow::Result<()>) {
    const GATES: [&str; 2] = ["https://gate.example/1", "https://gate.example/2"];
    log(pool, who, &GATES).await;
    let (first, second) = (log(pool, who, &[]).await, log(pool, who, &[]).await);

    let mut gate = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM kb_remote_sources WHERE uri = ANY($1) FOR UPDATE")
        .bind(GATES)
        .execute(&mut *gate)
        .await
        .unwrap();
    let one = [a, GATES[0], b];
    let other = [b, GATES[1], a];
    let release = async {
        wait_for_blocked(pool, 2).await;
        gate.commit().await.unwrap();
    };
    let (one_done, other_done, ()) = tokio::time::timeout(STUCK, async {
        tokio::join!(
            rewrite(pool, who.emitter, first, &one),
            rewrite(pool, who.emitter, second, &other),
            release,
        )
    })
    .await
    .expect("both writes finish");
    if one_done.is_ok() && other_done.is_ok() {
        assert_eq!(
            cited(pool, first).await,
            one.map(|uri| Some(uri.to_owned()))
        );
        assert_eq!(
            cited(pool, second).await,
            other.map(|uri| Some(uri.to_owned()))
        );
    }
    (one_done, other_done)
}

/// FAILS IF citing an address already there locks other citers out of it and each block's
/// addresses are taken in the order given: Postgres ends one of the two (`40P01`).
#[sqlx::test(migrator = "temper_substrate::MIGRATOR")]
async fn two_writes_citing_the_same_addresses_in_opposite_orders_both_land(pool: PgPool) {
    let (a, b) = ("https://a.example/", "https://b.example/");
    let who = author(&pool).await;
    log(&pool, &who, &[a, b]).await;
    let (one, other) = cross(&pool, &who, a, b).await;
    one.expect("the first write lands");
    other.expect("the second write lands");
}

/// The addresses are new, so a write that adds one makes the other wait until it commits.
///
/// FAILS IF `_insert_block_provenance` takes a block's addresses in the order given: a citer's
/// shared lock does not help here, and Postgres ends one of the two (`40P01`).
#[sqlx::test(migrator = "temper_substrate::MIGRATOR")]
async fn two_writes_adding_the_same_new_addresses_in_opposite_orders_both_land(pool: PgPool) {
    let (a, b) = ("https://a.example/new", "https://b.example/new");
    let who = author(&pool).await;
    let (one, other) = cross(&pool, &who, a, b).await;
    one.expect("the first write lands");
    other.expect("the second write lands");
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM kb_remote_sources WHERE uri = ANY($1)")
            .bind([a, b])
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 2, "each address was added once");
}

/// A write may hold an address for as long as its transaction runs. Nobody else citing it waits.
///
/// FAILS IF `_upsert_remote_source` writes to a row that is already there: taking the addresses in
/// one order prevents the deadlock, but every citer still waits for the one before it.
#[sqlx::test(migrator = "temper_substrate::MIGRATOR")]
async fn citing_an_address_another_open_write_cites_does_not_wait(pool: PgPool) {
    const URL: &str = "https://a.example/";
    let who = author(&pool).await;
    let (first, second) = (log(&pool, &who, &[URL]).await, log(&pool, &who, &[]).await);

    let mut open = pool.begin().await.unwrap();
    writes::annotate_block_sources_in_tx(
        &mut open,
        annotation(first, who.emitter, &[URL]),
        EventContext::default(),
    )
    .await
    .unwrap();

    tokio::time::timeout(
        STUCK,
        writes::annotate_block_sources(&pool, annotation(second, who.emitter, &[URL])),
    )
    .await
    .expect("a second citer does not wait for the first to commit")
    .unwrap();
    open.commit().await.unwrap();
    assert_eq!(cited(&pool, second).await, [Some(URL.to_owned())]);
}

/// What a citation records does not depend on the order its addresses were locked in.
///
/// FAILS IF the citations are recorded in the locking order (reads leave equal positions in the
/// order they were recorded), or the stored spelling of an address is not the first one given.
#[sqlx::test(migrator = "temper_substrate::MIGRATOR")]
async fn citations_are_recorded_in_the_order_given(pool: PgPool) {
    let who = author(&pool).await;
    let known = Uuid::now_v7();
    let resource = log(&pool, &who, &[]).await;
    let given = [
        ProvenanceSource::Remote("https://z.example/".to_owned()),
        ProvenanceSource::Resource(known),
        ProvenanceSource::Remote("HTTPS://a.example/".to_owned()),
        ProvenanceSource::Remote("https://a.example".to_owned()),
        ProvenanceSource::Remote("https://m.example/".to_owned()),
    ];
    writes::annotate_block_sources(
        &pool,
        AnnotateParams {
            resource,
            sources: given
                .into_iter()
                .map(|source| Incorporation { source, seq: 7 })
                .collect(),
            content_block: None,
            emitter: who.emitter,
        },
    )
    .await
    .unwrap();

    let recorded: Vec<(Option<String>, Uuid)> = sqlx::query_as(
        "SELECT r.uri, p.source_id FROM kb_block_provenance p \
           JOIN kb_content_blocks b ON b.id = p.block_id \
           LEFT JOIN kb_remote_sources r ON r.id = p.source_id \
          WHERE b.resource_id = $1 ORDER BY p.ctid",
    )
    .bind(resource.uuid())
    .fetch_all(&pool)
    .await
    .unwrap();
    let uris: Vec<Option<&str>> = recorded.iter().map(|(uri, _)| uri.as_deref()).collect();
    assert_eq!(
        uris,
        [
            Some("https://z.example/"),
            None,
            Some("HTTPS://a.example/"),
            Some("https://m.example/"),
        ]
    );
    assert_eq!(recorded[1].1, known);
}

/// Full scans and index scans of `kb_remote_sources` this transaction has made.
async fn scans(conn: &mut sqlx::PgConnection) -> (i64, i64) {
    sqlx::query_as(
        "SELECT seq_scan, idx_scan FROM pg_stat_xact_user_tables WHERE relname = 'kb_remote_sources'",
    )
    .fetch_one(conn)
    .await
    .unwrap()
}

/// With a few rows a full scan is the cheapest way to find one, and a connection keeps the plan it
/// made then however large the table grows.
///
/// FAILS IF `_upsert_remote_source` loses its `enable_seqscan = off`, as a later
/// `CREATE OR REPLACE` that does not restate it would do.
#[sqlx::test(migrator = "temper_substrate::MIGRATOR")]
async fn an_address_is_looked_up_by_its_index_in_a_table_of_a_few_rows(pool: PgPool) {
    let who = author(&pool).await;
    let known = [
        "https://a.example/",
        "https://b.example/",
        "https://c.example/",
    ];
    log(&pool, &who, &known).await;
    let resource = log(&pool, &who, &[]).await;
    sqlx::query("ANALYZE kb_remote_sources")
        .execute(&pool)
        .await
        .unwrap();

    let mut tx = pool.begin().await.unwrap();
    let unaided: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT id FROM kb_remote_sources WHERE uri_normalized = 'https://a.example'",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert!(
        unaided[0].starts_with("Seq Scan"),
        "left to itself Postgres reads the whole table here, or this test shows nothing: {unaided:?}"
    );

    let (full_before, by_index_before) = scans(&mut tx).await;
    let cites = [known[0], "https://new.example/1", "https://new.example/2"];
    writes::annotate_block_sources_in_tx(
        &mut tx,
        annotation(resource, who.emitter, &cites),
        EventContext::default(),
    )
    .await
    .unwrap();
    let (full, by_index) = scans(&mut tx).await;
    assert_eq!(full - full_before, 0, "no lookup read the whole table");
    assert!(
        by_index - by_index_before >= 3,
        "each address was looked up by the index: {by_index_before} then {by_index}"
    );
}
