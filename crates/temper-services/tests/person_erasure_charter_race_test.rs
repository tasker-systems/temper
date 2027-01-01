//! A person erasure beside another write to a charter homed in that person's context. Resource erasure
//! refuses a charter, so the act empties it itself, under the locks resource erasure takes: the act
//! queue, then the row.
//!
//! Each race is run in both orders. The write goes first by being stopped after its events, by a row
//! the test holds; the act goes first by being stopped after it has emptied the text, at the record of
//! the hashes it emptied. Nothing here retries, so a deadlock fails the test.
#![cfg(feature = "test-db")]

use std::time::{Duration, Instant};

use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::task::JoinHandle;

use temper_core::error::TemperError;
use temper_core::types::authorship::ActContext;
use temper_core::types::data_artifact::KindOwnerInput;
use temper_core::types::graph::{EdgeKind, Polarity};
use temper_core::types::home::HomeAnchor;
use temper_core::types::ids::{CogmapId, ContextId, ProfileId, ResourceId};
use temper_core::types::ingest::{pack_chunks, PackedChunk};
use temper_core::types::provenance::ProvenanceSource;
use temper_core::types::reconcile::{ReconcileCogmapRequest, ReconcileTelos, ReconcileTelosBlock};
use temper_core::types::relationship_requests::RelationshipTarget;
use temper_services::backend::DbBackend;
use temper_services::commands::{
    AssertRelationship, BodyUpdate, CommitDataArtifact, CreateResource, DeleteResource, GoalPatch,
    MoveSpec, ReconcileCognitiveMap, RetypeRelationship, UpdateResource,
};
use temper_services::services::erasure_service;
use temper_services::test_support::{caller, entity, system_admin_proof};
use temper_substrate::embed;
use temper_substrate::ids::EntityId;
use temper_substrate::writes;
use temper_workflow::operations::Surface;
use temper_workflow::types::managed_meta::ManagedMeta;
use uuid::Uuid;

/// An address no row holds until a test does.
const URL: &str = "https://example.test/charter-source";
/// In the charter's text before any race, and in nothing a racing write adds of its own.
const BEFORE: &str = "lighthouse";

// ── fixtures (each test-target crate keeps its own copy: `body_append_test.rs`) ──────────────────

async fn seed_profile(pool: &PgPool, email: &str) -> (Uuid, Uuid) {
    let c = caller::with_context(pool, email, &entity::DOOR_SURFACES, "drafts").await;
    (c.profile, c.context)
}

fn backend(pool: &PgPool, profile: Uuid) -> DbBackend {
    DbBackend::new(pool.clone(), ProfileId::from(profile))
}

async fn grant_write(pool: &PgPool, table: &str, subject: Uuid, to: Uuid, by: Uuid) {
    sqlx::query(
        "INSERT INTO kb_access_grants (subject_table, subject_id, principal_table, principal_id, \
                                       can_read, can_write, granted_by_profile_id) \
         VALUES ($1, $2, 'kb_profiles', $3, true, true, $4)",
    )
    .bind(table)
    .bind(subject)
    .bind(to)
    .bind(by)
    .execute(pool)
    .await
    .expect("grant write");
}

/// A context of another person's that `writer` may write in.
async fn shared_context(pool: &PgPool, writer: Uuid) -> Uuid {
    let (host, context) = seed_profile(pool, &format!("host-{writer}@example.com")).await;
    grant_write(pool, "kb_contexts", context, writer, host).await;
    context
}

/// The operator and emitter the acts are recorded under.
async fn operator(pool: &PgPool) -> (Uuid, Uuid) {
    sqlx::query_as(
        "SELECT p.id, e.id FROM kb_profiles p JOIN kb_entities e ON e.profile_id = p.id \
          WHERE p.handle = 'system' AND e.name = 'system'",
    )
    .fetch_one(pool)
    .await
    .expect("the system operator")
}

/// An update of `resource` that changes nothing.
fn update(resource: ResourceId) -> UpdateResource {
    UpdateResource {
        resource,
        title: None,
        slug: None,
        body: None,
        managed_meta: None,
        open_meta: None,
        open_meta_add: None,
        goal: None,
        move_to: None,
        context_ref: None,
        expect: None,
        if_match: None,
        act: ActContext::default(),
        origin: Surface::ApiHttp,
    }
}

fn moved(resource: ResourceId, to: Uuid) -> UpdateResource {
    UpdateResource {
        move_to: Some(MoveSpec {
            context_to: Some(ContextId::from(to)),
            type_to: None,
        }),
        ..update(resource)
    }
}

async fn sent(pool: &PgPool, who: Uuid, cmd: UpdateResource) {
    backend(pool, who)
        .update_resource(cmd)
        .await
        .expect("the update lands");
}

/// A research resource homed in `context`, which the act erases by resource erasure.
async fn note(pool: &PgPool, owner: Uuid, context: Uuid) -> ResourceId {
    created(pool, owner, context, "research").await
}

async fn created(pool: &PgPool, owner: Uuid, context: Uuid, doctype: &str) -> ResourceId {
    backend(pool, owner)
        .create_resource(CreateResource {
            idempotency_key: None,
            slug: "note".to_string(),
            doctype: doctype.to_string(),
            home: HomeAnchor::Context(ContextId::from(context)),
            title: "note".to_string(),
            body: Some(BodyUpdate::new("a note\n")),
            managed_meta: ManagedMeta::default(),
            open_meta: None,
            goal: None,
            origin_uri: Some(format!("test://note/{}", Uuid::now_v7())),
            chunks_packed: None,
            content_hash: None,
            act: ActContext::default(),
            origin: Surface::ApiHttp,
        })
        .await
        .expect("create")
        .value
        .id
}

/// An artifact of `owner`'s own kind, the kind the act empties.
fn artifact(resource: ResourceId, owner: Uuid) -> CommitDataArtifact {
    CommitDataArtifact {
        resource,
        kind: "chart".to_string(),
        kind_owner: Some(KindOwnerInput::Profile(owner)),
        intent: "current".to_string(),
        precedence: 0.0,
        content: json!({"drawn": BEFORE}),
        supersedes: Vec::new(),
        act: ActContext::default(),
        origin: Surface::ApiHttp,
    }
}

fn link(source: ResourceId, target: ResourceId) -> AssertRelationship {
    AssertRelationship {
        source,
        target,
        target_table: RelationshipTarget::Resource,
        edge_kind: EdgeKind::Near,
        polarity: Polarity::Forward,
        label: "beside".to_string(),
        weight: 1.0,
        act: ActContext::default(),
        origin: Surface::ApiHttp,
    }
}

/// Write standing on `charter` for a person who is not its owner.
async fn teammate(pool: &PgPool, charter: ResourceId, owner: Uuid) -> Uuid {
    let (other, _) = seed_profile(pool, &format!("teammate-{charter}@example.com")).await;
    grant_write(pool, "kb_resources", Uuid::from(charter), other, owner).await;
    other
}

/// A map `owner` owns, and its charter, which holds no text.
async fn birth_map(pool: &PgPool, owner: Uuid) -> (Uuid, ResourceId) {
    let (_, emitter) = operator(pool).await;
    let cogmap = Uuid::now_v7();
    let telos = ResourceId::from(Uuid::now_v7());
    sqlx::query("SELECT cogmap_genesis($1, '{}'::jsonb, $2)")
        .bind(json!({
            "cogmap_id": cogmap,
            "name": format!("map-{cogmap}"),
            "owner_profile_id": owner,
            "telos": {"resource_id": telos, "title": "telos",
                      "origin_uri": format!("temper://test/{cogmap}/telos"), "blocks": []},
        }))
        .bind(emitter)
        .execute(pool)
        .await
        .expect("birth the map");
    (cogmap, telos)
}

/// The charter of a map `owner` owns, homed in `context`, with two sections of text, a keyed append, a
/// title, keywords, a data artifact, and a vector and a heading on every chunk. `tag` is in its text and no other charter's.
async fn charter(pool: &PgPool, owner: Uuid, context: Uuid, tag: &str) -> ResourceId {
    let (_, emitter) = operator(pool).await;
    let (cogmap, telos) = birth_map(pool, owner).await;
    let text = format!("# Purpose\n\n{BEFORE} {tag}\n\n# Shared\n\n{BEFORE}\n");
    let blocks = [temper_substrate::content::prepare_block_deferred(
        0,
        Some("purpose"),
        &text,
    )];
    let mut tx = pool.begin().await.expect("begin");
    writes::set_charter_in_tx(
        &mut tx,
        CogmapId::from(cogmap),
        &blocks,
        EntityId::from(emitter),
        Default::default(),
    )
    .await
    .expect("set the charter");
    tx.commit().await.expect("commit");
    sent(pool, owner, moved(telos, context)).await;
    // A charter is stored without its exact text, so it is saved whole before it can be added to.
    sent(
        pool,
        owner,
        UpdateResource {
            title: Some("a map".to_string()),
            open_meta: Some(json!({"keywords": ["charted"]})),
            body: Some(BodyUpdate::new(text)),
            ..update(telos)
        },
    )
    .await;
    sent(
        pool,
        owner,
        UpdateResource {
            body: Some(BodyUpdate::appending(
                format!("# More\n\n{BEFORE} more\n"),
                Some(Uuid::now_v7()),
            )),
            ..update(telos)
        },
    )
    .await;
    backend(pool, owner)
        .commit_data_artifact(artifact(telos, owner))
        .await
        .expect("commit an artifact");
    sqlx::query(
        "UPDATE kb_chunks SET embedded_with = 'test', \
                embedding = ('[' || repeat('0.1,', 767) || '0.1]')::vector \
          WHERE resource_id = $1",
    )
    .bind(Uuid::from(telos))
    .execute(pool)
    .await
    .expect("give every chunk a vector");
    telos
}

async fn map_of(pool: &PgPool, charter: ResourceId) -> Uuid {
    sqlx::query_scalar("SELECT id FROM kb_cogmaps WHERE telos_resource_id = $1")
        .bind(Uuid::from(charter))
        .fetch_one(pool)
        .await
        .expect("the charter's map")
}

/// A reconcile of `cogmap` that sets its charter's text, or changes nothing.
fn reconcile(cogmap: Uuid, text: Option<&str>) -> ReconcileCognitiveMap {
    let telos = text.map(|text| ReconcileTelos {
        blocks: vec![ReconcileTelosBlock {
            role: "statement".to_string(),
            chunks_packed: pack_chunks(&[PackedChunk {
                chunk_index: 0,
                header_path: "Purpose".to_string(),
                heading_depth: 1,
                content: text.to_string(),
                content_hash: temper_core::hash::compute_body_hash(text),
                embedding: vec![0.1; 768],
                embedded_with: None,
            }])
            .expect("pack the chunk"),
        }],
    });
    ReconcileCognitiveMap {
        cogmap_id: CogmapId::from(cogmap),
        request: ReconcileCogmapRequest {
            entries: Vec::new(),
            fold_resources: Vec::new(),
            fold_edges: Vec::new(),
            telos,
        },
        act: ActContext::default(),
        origin: Surface::ApiHttp,
    }
}

/// What the charter still holds of what the act empties.
#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct Held {
    /// Chunks and block revisions with text in them.
    texts: i64,
    /// Those whose text holds [`BEFORE`].
    texts_before: i64,
    /// Block revisions whose stored hash is not of the text stored beside it.
    stray_hashes: i64,
    /// Chunks with a vector.
    vectors: i64,
    /// Chunks with a heading trail.
    headings: i64,
    /// Data artifacts with content.
    artifacts: i64,
    /// Whether a search for [`BEFORE`] finds it.
    found: bool,
    /// Keyed appends, and how many still have their digests.
    keys: i64,
    digests: i64,
}

async fn held(pool: &PgPool, resource: ResourceId) -> Held {
    sqlx::query_as(
        "WITH t AS (
             SELECT cc.content, NULL::text AS hash FROM kb_chunk_content cc
               JOIN kb_chunks c ON c.id = cc.chunk_id WHERE c.resource_id = $1
              UNION ALL
             SELECT bc.content, bc.content_hash FROM kb_block_content bc
               JOIN kb_block_revisions br ON br.id = bc.block_revision_id
               JOIN kb_content_blocks b ON b.id = br.block_id WHERE b.resource_id = $1)
         SELECT count(*) FILTER (WHERE content <> '') AS texts,
                count(*) FILTER (WHERE content LIKE '%' || $2 || '%') AS texts_before,
                count(*) FILTER (WHERE hash <> encode(sha256(convert_to(content, 'UTF8')), 'hex'))
                    AS stray_hashes,
                (SELECT count(*) FROM kb_chunks c WHERE c.resource_id = $1
                    AND (c.embedding IS NOT NULL OR c.embedded_with IS NOT NULL)) AS vectors,
                (SELECT count(*) FROM kb_chunks c WHERE c.resource_id = $1
                    AND c.header_path IS NOT NULL) AS headings,
                (SELECT count(*) FROM kb_data_artifacts a
                   JOIN kb_data_artifact_content ac ON ac.artifact_id = a.id
                  WHERE a.resource_id = $1 AND ac.content <> '{}'::jsonb) AS artifacts,
                EXISTS (SELECT 1 FROM kb_resource_search_index s WHERE s.resource_id = $1
                    AND s.search_vector @@ plainto_tsquery('english', $2)) AS found,
                (SELECT count(*) FROM kb_body_append_keys k WHERE k.resource_id = $1) AS keys,
                (SELECT count(*) FROM kb_body_append_keys k WHERE k.resource_id = $1
                    AND (k.request_hash IS NOT NULL OR k.body_token IS NOT NULL)) AS digests
           FROM t",
    )
    .bind(Uuid::from(resource))
    .bind(BEFORE)
    .fetch_one(pool)
    .await
    .expect("read what is held")
}

/// What an emptied charter holds: its append keys, and nothing of its text.
fn emptied(keys: i64) -> Held {
    Held {
        texts: 0,
        texts_before: 0,
        stray_hashes: 0,
        vectors: 0,
        headings: 0,
        artifacts: 0,
        found: false,
        keys,
        digests: 0,
    }
}

type Act = JoinHandle<Result<serde_json::Value, sqlx::Error>>;

/// The act, as one statement: no retry, so a deadlock is an error here.
async fn start_act(pool: &PgPool, subject: Uuid) -> Act {
    let (profile, emitter) = operator(pool).await;
    let pool = pool.clone();
    tokio::spawn(async move {
        sqlx::query_scalar("SELECT principal_erasure_execute($1, $2, $3, $4)")
            .bind(subject)
            .bind(profile)
            .bind(emitter)
            .bind(Uuid::now_v7())
            .fetch_one(&pool)
            .await
    })
}

/// The act through its service. Answers how much live content it reports left in the estate.
async fn act_as_an_operator_runs_it(pool: &PgPool, subject: Uuid) -> Option<u32> {
    let admin = system_admin_proof(pool).await;
    erasure_service::execute_erasure(
        pool,
        &admin,
        ProfileId::from(subject),
        Uuid::now_v7(),
        Surface::ApiHttp,
        &Default::default(),
    )
    .await
    .expect("the act completes")
    .estate_stragglers
}

fn start(pool: &PgPool, who: Uuid, cmd: UpdateResource) -> JoinHandle<Result<(), TemperError>> {
    let pool = pool.clone();
    tokio::spawn(async move { backend(&pool, who).update_resource(cmd).await.map(|_| ()) })
}

/// Poll until `n` backends of this test's database wait on a lock of any kind.
async fn backends_wait(pool: &PgPool, n: i64) {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
              WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .expect("poll lock waits");
        if waiting >= n {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{waiting} of {n} backends waited on a lock within 4 seconds"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn hold(pool: &PgPool, sql: &str, id: Uuid) -> Transaction<'static, Postgres> {
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query(sql)
        .bind(id)
        .execute(&mut *tx)
        .await
        .expect("take the lock");
    tx
}

/// Stop the act after it has emptied `charter`'s text, at the record of one of the hashes it emptied.
/// The hash must be new to that record, so each charter has text of its own.
async fn stop_the_act(pool: &PgPool, charter: ResourceId) -> Transaction<'static, Postgres> {
    hold(
        pool,
        "INSERT INTO kb_erased_content (content_hash, erased_by_event_id) \
         SELECT (SELECT content_hash FROM kb_chunks WHERE resource_id = $1 \
                    AND content_hash NOT IN (SELECT content_hash FROM kb_erased_content) LIMIT 1), \
                (SELECT id FROM kb_events LIMIT 1)",
        Uuid::from(charter),
    )
    .await
}

const SEARCH_ROW: &str = "SELECT 1 FROM kb_resource_search_index WHERE resource_id = $1 FOR UPDATE";
const HOME_ROW: &str = "SELECT 1 FROM kb_resource_homes WHERE resource_id = $1 FOR UPDATE";
const SOURCE: &str = "INSERT INTO kb_remote_sources (uri, uri_normalized) \
                      SELECT u, normalize_remote_uri(u) \
                        FROM (VALUES ('https://example.test/charter-source')) AS a(u) \
                       WHERE $1::uuid IS NOT NULL \
                      ON CONFLICT (uri_normalized) DO UPDATE SET uri_normalized = excluded.uri_normalized";

/// The person's own writes, each with the row that stops it after its events.
fn writes_to(resource: ResourceId) -> Vec<(&'static str, UpdateResource, &'static str)> {
    let sourced = |mut body: BodyUpdate| {
        body.sources = vec![ProvenanceSource::Remote(URL.to_string())];
        Some(body)
    };
    vec![
        (
            "append",
            UpdateResource {
                body: sourced(BodyUpdate::appending("# New\n\nadded\n", None)),
                ..update(resource)
            },
            SOURCE,
        ),
        (
            "keyed append",
            UpdateResource {
                body: sourced(BodyUpdate::appending(
                    "# New\n\nadded\n",
                    Some(Uuid::now_v7()),
                )),
                ..update(resource)
            },
            SOURCE,
        ),
        (
            "rewrite",
            UpdateResource {
                body: sourced(BodyUpdate::new("# New\n\nrewritten\n")),
                ..update(resource)
            },
            SOURCE,
        ),
        (
            "title",
            UpdateResource {
                title: Some("renamed".to_string()),
                ..update(resource)
            },
            SEARCH_ROW,
        ),
        (
            "metadata",
            UpdateResource {
                open_meta: Some(json!({"keywords": ["other"]})),
                ..update(resource)
            },
            SEARCH_ROW,
        ),
    ]
}

// ── the person's own writes ──────────────────────────────────────────────────────────────────────

/// **A write that is in the charter first is emptied with it.**
///
/// FAILS IF the act reads or empties the charter before it has the charter's locks.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_write_that_lands_before_the_act_is_emptied_with_the_charter(pool: PgPool) {
    for n in 0..5 {
        let (owner, context) = seed_profile(&pool, &format!("before-{n}@example.com")).await;
        let charter = charter(&pool, owner, context, &owner.to_string()).await;
        let (case, cmd, stop) = writes_to(charter).remove(n);
        let stopped = hold(&pool, stop, Uuid::from(charter)).await;
        let writing = start(&pool, owner, cmd);
        backends_wait(&pool, 1).await;
        let acting = start_act(&pool, owner).await;
        backends_wait(&pool, 2).await;
        stopped.rollback().await.expect("release");
        let wrote = writing.await.unwrap();
        let acted = acting.await.unwrap();
        assert!(wrote.is_ok(), "{case}: {wrote:?}");
        assert!(acted.is_ok(), "{case}: {acted:?}");
        let keys = if case == "keyed append" { 2 } else { 1 };
        assert_eq!(held(&pool, charter).await, emptied(keys), "{case}");
    }
}

/// **A write that comes after the act waits for it, and writes nothing**: its sender is erased by then.
///
/// FAILS IF the act empties the charter without its locks: the write then takes the person's entity
/// and waits for a row the act has, and the act waits for the entity.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_write_that_comes_after_the_act_writes_nothing(pool: PgPool) {
    for n in 0..5 {
        let (owner, context) = seed_profile(&pool, &format!("after-{n}@example.com")).await;
        let charter = charter(&pool, owner, context, &owner.to_string()).await;
        let (case, cmd, _) = writes_to(charter).remove(n);
        let stopped = stop_the_act(&pool, charter).await;
        let acting = start_act(&pool, owner).await;
        backends_wait(&pool, 1).await;
        let writing = start(&pool, owner, cmd);
        backends_wait(&pool, 2).await;
        stopped.rollback().await.expect("release");
        let acted = acting.await.unwrap();
        let wrote = writing.await.unwrap();
        assert!(acted.is_ok(), "{case}: {acted:?}");
        assert!(
            matches!(wrote, Err(TemperError::Forbidden)),
            "{case}: {wrote:?}"
        );
        assert_eq!(held(&pool, charter).await, emptied(1), "{case}");
    }
}

/// **A write that arrives while the act waits for the charter waits behind it**, though the row lock it
/// would take conflicts with no holder's.
///
/// FAILS IF the act takes the charter's row without its queue: writes that overlap can then keep the
/// act waiting for as long as they arrive.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_write_that_arrives_while_the_act_waits_queues_behind_it(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "queues@example.com").await;
    let charter = charter(&pool, owner, context, "first").await;
    let on_row = hold(
        &pool,
        "SELECT 1 FROM kb_resources WHERE id = $1 FOR KEY SHARE",
        Uuid::from(charter),
    )
    .await;
    let acting = start_act(&pool, owner).await;
    backends_wait(&pool, 1).await;
    let (_, cmd, _) = writes_to(charter).remove(3);
    let writing = start(&pool, owner, cmd);
    backends_wait(&pool, 2).await;
    on_row.rollback().await.expect("release");
    acting.await.unwrap().expect("the act completes");
    assert!(matches!(
        writing.await.unwrap(),
        Err(TemperError::Forbidden)
    ));
    assert_eq!(held(&pool, charter).await, emptied(1));
}

/// **The person's write that is under way when the act takes the charter writes nothing.** It was let
/// in and prepared before the act, and takes the charter's locks after it. A teammate's lands: they
/// may write there after the act as before it. The act run again empties what they wrote.
///
/// FAILS IF the write floor does not ask, under the charter's locks, whether the caller is erased.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_write_under_way_is_refused_if_its_sender_is_erased(pool: PgPool) {
    for by_teammate in [false, true] {
        let (owner, context) =
            seed_profile(&pool, &format!("under-way-{by_teammate}@example.com")).await;
        let charter = charter(&pool, owner, context, &owner.to_string()).await;
        let writer = if by_teammate {
            teammate(&pool, charter, owner).await
        } else {
            owner
        };
        // The append looks its key up before it takes any lock, and the act clears the keys last.
        let mut stopped = pool.begin().await.expect("begin");
        sqlx::query("LOCK TABLE kb_body_append_keys IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *stopped)
            .await
            .expect("hold the keys");
        let (_, cmd, _) = writes_to(charter).remove(1);
        let writing = start(&pool, writer, cmd);
        backends_wait(&pool, 1).await;
        let acting = start_act(&pool, owner).await;
        backends_wait(&pool, 2).await;
        stopped.rollback().await.expect("release");
        acting.await.unwrap().expect("the act completes");
        let wrote = writing.await.unwrap();
        if !by_teammate {
            assert!(matches!(wrote, Err(TemperError::Forbidden)), "{wrote:?}");
            assert_eq!(held(&pool, charter).await, emptied(1));
            continue;
        }
        wrote.expect("the teammate's append lands");
        let after = held(&pool, charter).await;
        assert!(after.texts > 0, "the setup: it landed after the act");
        assert_eq!(
            (after.texts_before, after.stray_hashes, after.found),
            (0, 0, false),
            "{after:?}"
        );
        start_act(&pool, owner)
            .await
            .await
            .unwrap()
            .expect("the act runs again");
        assert_eq!(held(&pool, charter).await, emptied(2));
    }
}

/// **Every door that writes a charter refuses an erased caller**, with the answer a caller who may not
/// write there gets. The person still owns the charter and the map, which is all the doors' other
/// checks ask.
///
/// FAILS IF a door writes a charter under an authority that does not ask for the tombstone.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn an_erased_caller_is_refused_at_every_door_of_a_charter(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "doors@example.com").await;
    let charter = charter(&pool, owner, context, "doors").await;
    let cogmap = map_of(&pool, charter).await;
    grant_write(&pool, "kb_cogmaps", cogmap, owner, owner).await;
    let reconcile = || reconcile(cogmap, None);
    let door = backend(&pool, owner);
    door.reconcile_cognitive_map(reconcile())
        .await
        .expect("the setup: the person may reconcile the map before the act");
    start_act(&pool, owner)
        .await
        .await
        .unwrap()
        .expect("the act completes");

    let (_, append, _) = writes_to(charter).remove(0);
    let (stranger, _) = seed_profile(&pool, "stranger@example.com").await;
    let unauthorized = backend(&pool, stranger)
        .update_resource(append.clone())
        .await
        .map(|_| ());
    let answers = [
        ("update", door.update_resource(append).await.map(|_| ())),
        (
            "artifact",
            door.commit_data_artifact(artifact(charter, owner))
                .await
                .map(|_| ()),
        ),
        (
            "link",
            door.assert_relationship(link(charter, charter))
                .await
                .map(|_| ()),
        ),
        (
            "delete",
            door.delete_resource(DeleteResource {
                resource: charter,
                force: true,
                act: ActContext::default(),
                origin: Surface::ApiHttp,
            })
            .await
            .map(|_| ()),
        ),
        (
            "reconcile",
            door.reconcile_cognitive_map(reconcile()).await.map(|_| ()),
        ),
    ];
    assert!(
        matches!(unauthorized, Err(TemperError::Forbidden)),
        "{unauthorized:?}"
    );
    for (door, answer) in answers {
        assert!(
            matches!(answer, Err(TemperError::Forbidden)),
            "{door}: {answer:?}"
        );
    }
    assert_eq!(held(&pool, charter).await, emptied(1));
}

/// **A map's reconcile under way when its sender is erased writes no charter text**, whether the charter
/// held any before or not. It has asked whether the caller is erased, and the act runs to its end
/// before the run writes.
///
/// FAILS IF the run does not hold its caller's row at its end: with an empty charter the act changes no
/// row the run writes, so nothing else stops it.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_reconcile_under_way_writes_nothing_if_its_sender_is_erased(pool: PgPool) {
    for empty in [true, false] {
        let (owner, context) = seed_profile(&pool, &format!("run-{empty}@example.com")).await;
        let (cogmap, charter, keys) = if empty {
            let (cogmap, telos) = birth_map(&pool, owner).await;
            sent(&pool, owner, moved(telos, context)).await;
            (cogmap, telos, 0)
        } else {
            let telos = charter(&pool, owner, context, &owner.to_string()).await;
            (map_of(&pool, telos).await, telos, 1)
        };
        grant_write(&pool, "kb_cogmaps", cogmap, owner, owner).await;
        // The run opens its envelope after the check and before it writes.
        let mut stopped = pool.begin().await.expect("begin");
        sqlx::query("LOCK TABLE kb_invocations IN EXCLUSIVE MODE")
            .execute(&mut *stopped)
            .await
            .expect("hold the envelopes");
        let door = backend(&pool, owner);
        let run = tokio::spawn(async move {
            door.reconcile_cognitive_map(reconcile(cogmap, Some("set again")))
                .await
                .map(|_| ())
        });
        backends_wait(&pool, 1).await;
        start_act(&pool, owner)
            .await
            .await
            .unwrap()
            .expect("the act completes");
        stopped.rollback().await.expect("release");
        let refused = run.await.unwrap().expect_err("the run fails");
        if empty {
            assert!(matches!(refused, TemperError::Conflict(_)), "{refused:?}");
        }
        assert_eq!(held(&pool, charter).await, emptied(keys), "empty: {empty}");
    }
}

// ── links ────────────────────────────────────────────────────────────────────────────────────────

/// **A link made or changed while the act runs waits for it, holding nothing the act wants**, whatever
/// the two ends are, a goal included. The act takes the charter, then the rest in id order. It is
/// stopped at one of them, with one end of the link taken and the other not.
///
/// FAILS IF an edge write locks its source before a target the act takes first: the two then wait for
/// each other. The case from a note older than the charter fails if the order is by id alone.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_link_and_the_act_do_not_wait_for_each_other(pool: PgPool) {
    for case in [
        "to the charter",
        "to the charter from an older note",
        "from the charter",
        "to a note",
        "retype",
        "goal set",
        "goal cleared",
    ] {
        let email = format!("{}@example.com", case.replace(' ', "-"));
        let (owner, context) = seed_profile(&pool, &email).await;
        let oldest = note(&pool, owner, context).await;
        let older = note(&pool, owner, context).await;
        let charter = charter(&pool, owner, context, &owner.to_string()).await;
        let first = created(&pool, owner, context, "goal").await;
        let second = note(&pool, owner, context).await;
        let third = note(&pool, owner, context).await;
        assert!(
            [oldest, older, charter, first, second, third].is_sorted(),
            "the setup: the order by id"
        );
        let edge = backend(&pool, owner)
            .assert_relationship(link(third, charter))
            .await
            .expect("link")
            .value;
        let goal = |goal| UpdateResource {
            goal: Some(goal),
            ..update(third)
        };
        if case == "goal cleared" {
            sent(&pool, owner, goal(GoalPatch::Set(first))).await;
        }
        let stop_at = if case == "to the charter from an older note" {
            oldest
        } else {
            second
        };
        let stopped = hold(
            &pool,
            "SELECT 1 FROM kb_resources WHERE id = $1 FOR KEY SHARE",
            Uuid::from(stop_at),
        )
        .await;
        let acting = start_act(&pool, owner).await;
        backends_wait(&pool, 1).await;
        let asserted = |link| {
            let door = backend(&pool, owner);
            tokio::spawn(async move { door.assert_relationship(link).await.map(|_| ()) })
        };
        let writing = match case {
            "to the charter" => asserted(link(third, charter)),
            "to the charter from an older note" => asserted(link(older, charter)),
            "from the charter" => asserted(link(charter, third)),
            "to a note" => asserted(link(third, first)),
            "goal set" => start(&pool, owner, goal(GoalPatch::Set(first))),
            "goal cleared" => start(&pool, owner, goal(GoalPatch::Clear)),
            _ => {
                let door = backend(&pool, owner);
                tokio::spawn(async move {
                    door.retype_relationship(RetypeRelationship {
                        edge_handle: edge,
                        edge_kind: EdgeKind::LeadsTo,
                        polarity: Polarity::Forward,
                        act: ActContext::default(),
                        origin: Surface::ApiHttp,
                    })
                    .await
                    .map(|_| ())
                })
            }
        };
        backends_wait(&pool, 2).await;
        stopped.rollback().await.expect("release");
        let acted = acting.await.unwrap();
        let wrote = writing.await.unwrap();
        assert!(acted.is_ok(), "{case}: {acted:?}");
        assert!(
            matches!(
                wrote,
                Err(TemperError::Forbidden | TemperError::ResourceErased(_))
            ),
            "{case}: {wrote:?}"
        );
    }
}

/// **A link to a note the act erases lands nothing**, when the link waited for the act and its sender is
/// someone else, whose own note stays. The sender could read the note when the link took its place.
///
/// FAILS IF a link that locks its target ahead of its source does not ask, under that lock, whether the
/// caller still reads it.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_link_that_waited_for_the_act_asks_again_if_its_target_is_readable(pool: PgPool) {
    for case in ["link", "retype", "goal set"] {
        let (owner, context) = seed_profile(&pool, &format!("{}@example.com", &case[..4])).await;
        let target = created(&pool, owner, context, "goal").await;
        let last = note(&pool, owner, context).await;
        let (mate, home) = seed_profile(&pool, &format!("{}-mate@example.com", &case[..4])).await;
        grant_write(&pool, "kb_contexts", context, mate, owner).await;
        let source = note(&pool, mate, home).await;
        assert!(
            [target, last, source].is_sorted(),
            "the setup: the order by id"
        );
        let door = backend(&pool, mate);
        let edge = if case == "retype" {
            let made = door.assert_relationship(link(source, target)).await;
            Some(made.expect("link").value)
        } else {
            None
        };
        let stopped = hold(
            &pool,
            "SELECT 1 FROM kb_resources WHERE id = $1 FOR KEY SHARE",
            Uuid::from(last),
        )
        .await;
        let acting = start_act(&pool, owner).await;
        backends_wait(&pool, 1).await;
        let writing = tokio::spawn(async move {
            match (case, edge) {
                ("link", _) => door
                    .assert_relationship(link(source, target))
                    .await
                    .map(|_| ()),
                (_, Some(edge_handle)) => door
                    .retype_relationship(RetypeRelationship {
                        edge_handle,
                        edge_kind: EdgeKind::LeadsTo,
                        polarity: Polarity::Forward,
                        act: ActContext::default(),
                        origin: Surface::ApiHttp,
                    })
                    .await
                    .map(|_| ()),
                _ => door
                    .update_resource(UpdateResource {
                        goal: Some(GoalPatch::Set(target)),
                        ..update(source)
                    })
                    .await
                    .map(|_| ()),
            }
        });
        backends_wait(&pool, 2).await;
        stopped.rollback().await.expect("release");
        acting.await.unwrap().expect("the act completes");
        let wrote = writing.await.unwrap();
        assert!(
            matches!(wrote, Err(TemperError::NotFound(_))),
            "{case}: {wrote:?}"
        );
        let edges: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM kb_edges WHERE target_id = $1 AND NOT is_folded",
        )
        .bind(Uuid::from(target))
        .fetch_one(&pool)
        .await
        .expect("edges");
        assert_eq!(edges, 0, "{case}");
    }
}

// ── moves ────────────────────────────────────────────────────────────────────────────────────────

/// **A charter that leaves the person's context before the act is left alone; after it, none leaves.**
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_charter_moved_out_is_whole_or_empty(pool: PgPool) {
    for move_first in [true, false] {
        let (owner, context) = seed_profile(&pool, &format!("out-{move_first}@example.com")).await;
        let shared = shared_context(&pool, owner).await;
        let charter = charter(&pool, owner, context, &owner.to_string()).await;
        let whole = held(&pool, charter).await;
        let stopped = if move_first {
            hold(&pool, HOME_ROW, Uuid::from(charter)).await
        } else {
            stop_the_act(&pool, charter).await
        };
        let (moving, acting) = if move_first {
            let moving = start(&pool, owner, moved(charter, shared));
            backends_wait(&pool, 1).await;
            (moving, start_act(&pool, owner).await)
        } else {
            let acting = start_act(&pool, owner).await;
            backends_wait(&pool, 1).await;
            (start(&pool, owner, moved(charter, shared)), acting)
        };
        backends_wait(&pool, 2).await;
        stopped.rollback().await.expect("release");
        let left = moving.await.unwrap();
        assert_eq!(left.is_ok(), move_first, "{left:?}");
        let record = acting.await.unwrap().expect("the act completes");
        let after = held(&pool, charter).await;
        if move_first {
            assert_eq!(after, whole);
            assert_eq!(record["charters_held"], json!([]));
            assert_eq!(
                record["redacted_hashes"],
                json!([]),
                "no hash it did not empty"
            );
        } else {
            assert_eq!(after, emptied(1));
            assert_eq!(record["charters_held"], json!([charter]));
        }
    }
}

/// **A charter that arrives while the act waits for its charters' locks is emptied too**, with the
/// write already in line for it.
///
/// FAILS IF the act takes the locks of the charters it found at its start, and no later ones.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_charter_that_arrives_while_the_act_takes_its_locks_is_emptied(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "arrives@example.com").await;
    let elsewhere = shared_context(&pool, owner).await;
    let first = charter(&pool, owner, context, "first").await;
    let second = charter(&pool, owner, elsewhere, "second").await;
    let on_first = hold(
        &pool,
        "SELECT 1 FROM kb_resources WHERE id = $1 FOR NO KEY UPDATE",
        Uuid::from(first),
    )
    .await;
    let acting = start_act(&pool, owner).await;
    backends_wait(&pool, 1).await;
    sent(&pool, owner, moved(second, context)).await;
    let on_source = hold(&pool, SOURCE, Uuid::from(second)).await;
    let (_, cmd, _) = writes_to(second).remove(1);
    let writing = start(&pool, owner, cmd);
    backends_wait(&pool, 2).await;
    on_first.rollback().await.expect("release the first");
    // The act is now behind the write on the second charter.
    backends_wait(&pool, 2).await;
    on_source.rollback().await.expect("release the source");
    writing.await.unwrap().expect("the append lands");
    let record = acting.await.unwrap().expect("the act completes");
    assert_eq!(record["charters_held"], json!([first, second]));
    assert_eq!(held(&pool, first).await, emptied(1));
    assert_eq!(held(&pool, second).await, emptied(2));
}

/// **A charter that arrives after the act has read the estate is left whole**, as any resource that
/// arrives then is, and the act run again empties it.
///
/// FAILS IF the act empties by home alone: it then reaches some of a charter it does not hold.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_charter_that_arrives_after_the_plan_is_left_whole(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "late@example.com").await;
    let elsewhere = shared_context(&pool, owner).await;
    let first = charter(&pool, owner, context, "first").await;
    let late = charter(&pool, owner, elsewhere, "late").await;
    let waited_on = note(&pool, owner, context).await;
    let whole = held(&pool, late).await;
    let stopped = hold(
        &pool,
        "SELECT 1 FROM kb_resources WHERE id = $1 FOR NO KEY UPDATE",
        Uuid::from(waited_on),
    )
    .await;
    let acting = tokio::spawn({
        let pool = pool.clone();
        async move { act_as_an_operator_runs_it(&pool, owner).await }
    });
    backends_wait(&pool, 1).await;
    sent(&pool, owner, moved(late, context)).await;
    stopped.rollback().await.expect("release");
    let left = acting.await.unwrap();
    assert_eq!(held(&pool, first).await, emptied(1));
    assert_eq!(held(&pool, late).await, whole);
    assert_eq!(left, Some(1), "the operator is told of it");

    assert_eq!(act_as_an_operator_runs_it(&pool, owner).await, Some(0));
    assert_eq!(held(&pool, late).await, emptied(1));
}

// ── a second act, and the embed drain ────────────────────────────────────────────────────────────

/// **Two erasures of one person both finish**, and the second finds the charters emptied.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn two_erasures_of_one_person_both_finish(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "twice@example.com").await;
    let mut charters = Vec::new();
    for tag in ["first", "second", "third"] {
        charters.push(charter(&pool, owner, context, tag).await);
    }
    let stopped = stop_the_act(&pool, charters[2]).await;
    let one = start_act(&pool, owner).await;
    backends_wait(&pool, 1).await;
    let two = start_act(&pool, owner).await;
    backends_wait(&pool, 2).await;
    stopped.rollback().await.expect("release");
    let one = one.await.unwrap().expect("the first completes");
    let two = two.await.unwrap().expect("the second completes");
    assert_eq!(one["already_erased"], json!(false));
    assert_eq!(two["already_erased"], json!(true));
    for charter in charters {
        assert_eq!(held(&pool, charter).await, emptied(1));
    }
}

/// **A vector made from a charter's text before the act is not stored after it.** The drain reads a
/// chunk, embeds it, and stores the vector later; here the act runs in between, or has the charter
/// when the drain comes back.
///
/// FAILS IF the store does not ask whether the chunk still holds text, or asks before it has waited for
/// the act.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_vector_of_emptied_text_is_not_stored(pool: PgPool) {
    for act_done in [true, false] {
        let (owner, context) = seed_profile(&pool, &format!("drain-{act_done}@example.com")).await;
        let charter = charter(&pool, owner, context, &owner.to_string()).await;
        // Chunks the drain has yet to embed: the act changes none of their columns.
        let chunks: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE kb_chunks SET embedding = NULL, embedded_with = NULL, header_path = NULL \
              WHERE resource_id = $1 AND is_current RETURNING id",
        )
        .bind(Uuid::from(charter))
        .fetch_all(&pool)
        .await
        .expect("leave the chunks to the drain");
        let store = |chunk: Uuid| {
            let pool = pool.clone();
            tokio::spawn(async move {
                let vector = format!("[{}]", vec!["0.1"; 768].join(","));
                embed::write_back_vector(&pool, Uuid::from(charter), chunk, &vector, "test").await
            })
        };
        assert!(
            store(chunks[0]).await.unwrap().expect("store"),
            "the setup: the same store lands before the act"
        );
        let stored = if act_done {
            start_act(&pool, owner)
                .await
                .await
                .unwrap()
                .expect("the act completes");
            store(chunks[1]).await.unwrap()
        } else {
            let stopped = stop_the_act(&pool, charter).await;
            let acting = start_act(&pool, owner).await;
            backends_wait(&pool, 1).await;
            let storing = store(chunks[1]);
            backends_wait(&pool, 2).await;
            stopped.rollback().await.expect("release");
            acting.await.unwrap().expect("the act completes");
            storing.await.unwrap()
        };
        assert!(!stored.expect("the store is refused, not failed"));
        assert_eq!(held(&pool, charter).await, emptied(1), "done: {act_done}");
    }
}
