//! Appending to a body through `DbBackend::update_resource`: the server adds the text to the body as
//! it stands when the write lands, so concurrent appends all land and no caller resends the body. An
//! idempotency key makes a repeat write nothing.
//!
//! Every witness drives the backend command the `PATCH` door builds. The doors themselves are
//! witnessed in `tests/e2e/tests/body_append_doors_test.rs`.
#![cfg(feature = "test-db")]

use std::time::{Duration, Instant};

use serde_json::json;
use sqlx::PgPool;

use temper_core::body_token;
use temper_core::error::TemperError;
use temper_core::types::authorship::ActContext;
use temper_core::types::home::HomeAnchor;
use temper_core::types::ids::{ContextId, ProfileId, ResourceId};
use temper_core::types::precondition::{PreconditionFailure, ResourceExpect};
use temper_core::types::provenance::ProvenanceSource;
use temper_services::backend::{substrate_read, DbBackend};
use temper_services::commands::{BodyUpdate, CreateResource, UpdateResource};
use temper_services::test_support;
use temper_workflow::operations::Surface;
use temper_workflow::types::managed_meta::ManagedMeta;
use uuid::Uuid;

// ── fixtures (each test-target crate keeps its own copy: `body_precondition_test.rs`) ────────────

/// Seed a substrate profile, its emitters, and a profile-owned context. Each test-target crate
/// keeps its own copy (`meta_precondition_test.rs`).
async fn seed_profile(pool: &PgPool, email: &str) -> (Uuid, Uuid) {
    let c = temper_services::test_support::caller::with_context(
        pool,
        email,
        &temper_services::test_support::entity::DOOR_SURFACES,
        "drafts",
    )
    .await;
    (c.profile, c.context)
}

fn backend(pool: &PgPool, profile: Uuid) -> DbBackend {
    DbBackend::new(pool.clone(), ProfileId::from(profile))
}

/// A research resource in `context` with `body`.
async fn create(pool: &PgPool, owner: Uuid, context: Uuid, body: &str) -> ResourceId {
    backend(pool, owner)
        .create_resource(CreateResource {
            idempotency_key: None,
            slug: "draft".to_string(),
            doctype: "research".to_string(),
            home: HomeAnchor::Context(ContextId::from(context)),
            title: "draft".to_string(),
            body: Some(BodyUpdate::new(body)),
            managed_meta: ManagedMeta::default(),
            open_meta: Some(json!({"lease": "mine"})),
            goal: None,
            origin_uri: Some(format!("test://draft/{}", Uuid::now_v7())),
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

/// `GET /api/resources/{id}/content`: the markdown and its token.
async fn content(pool: &PgPool, reader: Uuid, resource: ResourceId) -> (String, String) {
    let read = substrate_read::get_content_select(pool, ProfileId::from(reader), resource)
        .await
        .expect("read content");
    let token = read.body_token.expect("a /content read answers a token");
    (read.markdown, token)
}

fn failure(answer: Result<impl std::fmt::Debug, TemperError>) -> PreconditionFailure {
    match answer {
        Err(TemperError::PreconditionFailed(f)) => f,
        other => panic!("expected PreconditionFailed, got {other:?}"),
    }
}

/// Every event on the ledger (each test has its own database).
async fn events(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM kb_events")
        .fetch_one(pool)
        .await
        .expect("count events")
}

/// The event types recorded after the first `after` events, in order.
async fn event_types_since(pool: &PgPool, after: i64) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT t.name FROM kb_events e JOIN kb_event_types t ON t.id = e.event_type_id \
          ORDER BY e.id OFFSET $1",
    )
    .bind(after)
    .fetch_all(pool)
    .await
    .expect("event types")
}

async fn grant_context_write(pool: &PgPool, context: Uuid, grantee: Uuid, by: Uuid) {
    sqlx::query(
        "INSERT INTO kb_access_grants (subject_table, subject_id, principal_table, principal_id, \
                                       can_read, can_write, granted_by_profile_id) \
         VALUES ('kb_contexts', $1, 'kb_profiles', $2, true, true, $3)",
    )
    .bind(context)
    .bind(grantee)
    .bind(by)
    .execute(pool)
    .await
    .expect("grant context write");
}

async fn hold_writer_lock(
    pool: &PgPool,
    resource: ResourceId,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut held = pool.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM kb_resources WHERE id = $1 FOR NO KEY UPDATE")
        .bind(Uuid::from(resource))
        .execute(&mut *held)
        .await
        .expect("take the writer lock");
    held
}

/// Poll until `n` backends wait on R's writer lock (a row-lock wait on `lock_resource_for_write`'s
/// statement), never on an advisory lock. As in `meta_precondition_test.rs`.
async fn writers_wait_on_the_row_lock(pool: &PgPool, n: i64) {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let advisory: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
              WHERE datname = current_database() AND wait_event_type = 'Lock' \
                AND wait_event = 'advisory'",
        )
        .fetch_one(pool)
        .await
        .expect("poll advisory waits");
        assert_eq!(advisory, 0, "a writer waited on an advisory lock");
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
              WHERE datname = current_database() AND wait_event_type = 'Lock' \
                AND wait_event IN ('tuple', 'transactionid') \
                AND query ILIKE '%FROM kb_resources WHERE id = $1 FOR NO KEY UPDATE%'",
        )
        .fetch_one(pool)
        .await
        .expect("poll row-lock waits");
        if waiting >= n {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{waiting} of {n} writers waited on the writer lock within 4 seconds"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A map in the admin-only regime with a telos owned by someone else, and a system admin who may
/// therefore modify the telos but cannot read it. As in `meta_precondition_test.rs`; the standing
/// is asserted.
async fn modify_but_not_read(pool: &PgPool) -> (Uuid, ResourceId) {
    let (admin, _) = seed_profile(pool, "regime-admin@example.com").await;
    test_support::approved_admin(pool, admin).await;
    let (owner, _) = seed_profile(pool, "regime-owner@example.com").await;
    let (cogmap, telos) = birth_map(pool, owner).await;
    let team = Uuid::now_v7();
    sqlx::query("INSERT INTO kb_teams (id, slug, name) VALUES ($1, 'regime-gate', 'regime-gate')")
        .bind(team)
        .execute(pool)
        .await
        .expect("seed the gating team");
    sqlx::query("INSERT INTO kb_team_cogmaps (cogmap_id, team_id) VALUES ($1, $2)")
        .bind(cogmap)
        .bind(team)
        .execute(pool)
        .await
        .expect("bind the map");
    sqlx::query("UPDATE kb_system_settings SET gating_team_slug = 'regime-gate' WHERE id = 1")
        .execute(pool)
        .await
        .expect("point the gate at it");
    let (modify, read): (bool, bool) = sqlx::query_as(
        "SELECT can_modify_resource($1, $2), \
                EXISTS (SELECT 1 FROM resources_visible_to($1) v WHERE v.resource_id = $2)",
    )
    .bind(admin)
    .bind(Uuid::from(telos))
    .fetch_one(pool)
    .await
    .expect("standing");
    assert!(
        modify && !read,
        "the fixture is modify-but-not-read: modify {modify}, read {read}"
    );
    (admin, telos)
}

/// A cognitive map owned by `owner`, born with a telos. Returns `(cogmap, telos)`.
async fn birth_map(pool: &PgPool, owner: Uuid) -> (Uuid, ResourceId) {
    let cogmap = Uuid::now_v7();
    let telos = Uuid::now_v7();
    sqlx::query(
        "SELECT cogmap_genesis($1, '{}'::jsonb, \
             (SELECT e.id FROM kb_entities e JOIN kb_profiles p ON p.id = e.profile_id \
               WHERE p.handle = 'system' AND e.name = 'system'))",
    )
    .bind(json!({
        "cogmap_id": cogmap,
        "name": format!("map-{cogmap}"),
        "owner_profile_id": owner,
        "telos": {"resource_id": telos, "title": "telos",
                  "origin_uri": format!("temper://test/{cogmap}/telos"), "blocks": []},
    }))
    .execute(pool)
    .await
    .expect("birth the map");
    (cogmap, ResourceId::from(telos))
}

/// The `PATCH` an append builds: the text, an optional key, and nothing else.
fn append(resource: ResourceId, text: &str, key: Option<Uuid>) -> UpdateResource {
    UpdateResource {
        resource,
        title: None,
        slug: None,
        body: Some(BodyUpdate::appending(text, key)),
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

/// The same update, guarded by a body token.
fn guarded(cmd: UpdateResource, token: &str) -> UpdateResource {
    UpdateResource {
        expect: Some(ResourceExpect {
            body: Some(token.to_string()),
            ..Default::default()
        }),
        ..cmd
    }
}

/// Send `cmd` and return the token it answers.
async fn sent(pool: &PgPool, who: Uuid, cmd: UpdateResource) -> String {
    backend(pool, who)
        .update_resource(cmd)
        .await
        .expect("the update lands")
        .value
        .body_token
        .expect("a body write answers its token")
}

/// Every live block: its id, text, and how many of its current chunks have no vector.
async fn blocks(pool: &PgPool, resource: ResourceId) -> Vec<(Uuid, String, i64)> {
    sqlx::query_as(
        "SELECT b.id, bc.content, \
                (SELECT count(*) FROM kb_chunks c \
                  WHERE c.block_id = b.id AND c.is_current AND c.embedding IS NULL) \
           FROM kb_content_blocks b \
           JOIN kb_block_content bc ON bc.block_revision_id = b.current_revision_id \
          WHERE b.resource_id = $1 AND NOT b.is_folded ORDER BY b.seq",
    )
    .bind(Uuid::from(resource))
    .fetch_all(pool)
    .await
    .expect("read the blocks")
}

// ── what is added ────────────────────────────────────────────────────────────────────────────────

/// The text goes on the end, after one line break when the body has text that does not end in one and
/// nothing otherwise. The answered token is of the whole body it left.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn the_text_is_added_at_the_end(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "end@example.com").await;
    for (body, text, expected) in [
        ("# Log\n\none\n", "\ntwo\n", "# Log\n\none\n\ntwo\n"),
        ("# Log\n\none", "two", "# Log\n\none\ntwo"),
        ("", "# Log\n\nfirst\n", "# Log\n\nfirst\n"),
        ("one\n", "# New\n\ntwo\n", "one\n# New\n\ntwo\n"),
    ] {
        let resource = create(&pool, owner, context, body).await;
        let token = sent(&pool, owner, append(resource, text, None)).await;
        assert_eq!(token, body_token(expected), "onto {body:?}");
        assert_eq!(
            content(&pool, owner, resource).await,
            (expected.to_string(), token)
        );
    }
}

/// An append touches only the end: the sections before it keep their blocks, and the ledger names the
/// new one alone.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn the_sections_before_it_are_left_alone(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "sections@example.com").await;
    let resource = create(&pool, owner, context, "# One\n\nfirst\n\n# Two\n\nsecond\n").await;
    let before = blocks(&pool, resource).await;
    let events_before = events(&pool).await;

    sent(&pool, owner, append(resource, "# Three\n\nthird\n", None)).await;

    let after = blocks(&pool, resource).await;
    assert_eq!(before.len(), 2);
    assert_eq!(after.len(), 3);
    assert_eq!(
        after[0], before[0],
        "an untouched section is the same block"
    );
    assert_eq!(after[2].1, "# Three\n\nthird\n");
    assert_eq!(
        event_types_since(&pool, events_before).await,
        ["resource_reblocked"]
    );
}

/// Sources sent with an append are for the sections holding the added text, never the earlier ones.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn sources_attribute_only_the_added_text(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "sources@example.com").await;
    let cited = create(&pool, owner, context, "# Cited\n\nsource\n").await;
    let resource = create(&pool, owner, context, "# One\n\nfirst\n\n# Two\n\nsecond\n").await;
    let mut cmd = append(resource, "\n# Three\n\nthird\n", None);
    cmd.body.as_mut().unwrap().sources = vec![ProvenanceSource::Resource(Uuid::from(cited))];
    sent(&pool, owner, cmd).await;

    let attributed: Vec<String> = sqlx::query_scalar(
        "SELECT bc.content FROM kb_block_provenance p \
           JOIN kb_content_blocks b ON b.id = p.block_id \
           JOIN kb_block_content bc ON bc.block_revision_id = b.current_revision_id \
          WHERE b.resource_id = $1",
    )
    .bind(Uuid::from(resource))
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        attributed,
        ["# Three\n\nthird\n"],
        "the blank line the text opens with closes the section before, and does not cite it"
    );
}

// ── concurrency ──────────────────────────────────────────────────────────────────────────────────

/// **Two appends at once both land.** Both writers are seen waiting on the resource's row lock, so
/// each has read and prepared the body without the other's text; the second still adds to what the
/// first left. The chunk it could not have prepared is queued for embedding, and none before it lost
/// a vector.
///
/// FAILS IF the body is composed from the read taken before the lock: the second then drops the first.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn two_concurrent_appends_both_land(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "race-owner@example.com").await;
    let (other, _) = seed_profile(&pool, "race-other@example.com").await;
    grant_context_write(&pool, context, other, owner).await;
    let resource = create(&pool, owner, context, "# Log\n\nstart\n").await;

    let held = hold_writer_lock(&pool, resource).await;
    let spawn = |who: Uuid, text: &'static str| {
        let pool = pool.clone();
        tokio::spawn(async move { sent(&pool, who, append(resource, text, None)).await })
    };
    let a = spawn(owner, "\n# Owner\n\nowner's entry\n");
    let b = spawn(other, "\n# Other\n\nother's entry\n");
    writers_wait_on_the_row_lock(&pool, 2).await;
    held.commit().await.expect("release");
    let tokens = [a.await.unwrap(), b.await.unwrap()];

    let (body, token) = content(&pool, owner, resource).await;
    let owner_first = "# Log\n\nstart\n\n# Owner\n\nowner's entry\n\n# Other\n\nother's entry\n";
    let other_first = "# Log\n\nstart\n\n# Other\n\nother's entry\n\n# Owner\n\nowner's entry\n";
    assert!(body == owner_first || body == other_first, "{body:?}");
    assert!(tokens.contains(&token), "the later append answers the body");
    assert_ne!(tokens[0], tokens[1], "each answers the body it left");

    if blocks(&pool, resource)
        .await
        .iter()
        .any(|(_, _, bare)| *bare > 0)
    {
        let queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM kb_workflow_jobs \
              WHERE resource_id = $1 AND persona = 'embed'",
        )
        .bind(Uuid::from(resource))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(queued > 0, "a chunk without a vector is queued for one");
    }
}

// ── the key ──────────────────────────────────────────────────────────────────────────────────────

/// **A repeat of a keyed append writes nothing** and answers what the first did, even after someone
/// else has added to the body. A save guarded by that token is then refused, so the caller cannot
/// replace the text it was never told of.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_repeated_key_writes_nothing_and_answers_the_first_token(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "repeat@example.com").await;
    let resource = create(&pool, owner, context, "one\n").await;
    let key = Uuid::now_v7();
    let first = sent(&pool, owner, append(resource, "two\n", Some(key))).await;
    sent(&pool, owner, append(resource, "three\n", None)).await;
    let before = events(&pool).await;

    let again = sent(&pool, owner, append(resource, "two\n", Some(key))).await;

    assert_eq!(again, first);
    assert_eq!(events(&pool).await, before, "nothing was written");
    assert_eq!(content(&pool, owner, resource).await.0, "one\ntwo\nthree\n");
    let mut save = append(resource, "", None);
    save.body = Some(BodyUpdate::new("one\ntwo\nmine\n"));
    failure(
        backend(&pool, owner)
            .update_resource(guarded(save, &again))
            .await,
    );
}

/// The first append of a guarded, keyed pair moves the body, so its repeat carries a stale token. It
/// is answered all the same: the key says it landed, and the guard is not judged again.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_repeat_is_answered_before_its_guard_is_judged(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "guarded@example.com").await;
    let resource = create(&pool, owner, context, "one\n").await;
    let read = body_token("one\n");
    let cmd = guarded(append(resource, "two\n", Some(Uuid::now_v7())), &read);
    let first = sent(&pool, owner, cmd.clone()).await;
    assert_eq!(sent(&pool, owner, cmd).await, first);
    assert_eq!(content(&pool, owner, resource).await.0, "one\ntwo\n");
}

/// Two sends of one key at once write once: the second waits on the resource's row and then finds the
/// key landed.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn one_key_sent_twice_at_once_lands_once(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "twice@example.com").await;
    let resource = create(&pool, owner, context, "one\n").await;
    let key = Uuid::now_v7();
    let held = hold_writer_lock(&pool, resource).await;
    let spawn = || {
        let pool = pool.clone();
        tokio::spawn(async move { sent(&pool, owner, append(resource, "two\n", Some(key))).await })
    };
    let (a, b) = (spawn(), spawn());
    writers_wait_on_the_row_lock(&pool, 2).await;
    held.commit().await.expect("release");
    assert_eq!(a.await.unwrap(), b.await.unwrap());
    assert_eq!(content(&pool, owner, resource).await.0, "one\ntwo\n");
}

/// A used key with a different request is a `409` that writes nothing, whichever part differs.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_used_key_with_a_different_request_is_refused(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "reused@example.com").await;
    let resource = create(&pool, owner, context, "one\n").await;
    let key = Uuid::now_v7();
    sent(&pool, owner, append(resource, "two\n", Some(key))).await;
    let before = events(&pool).await;

    let other_text = append(resource, "three\n", Some(key));
    let other_title = UpdateResource {
        title: Some("renamed".to_string()),
        ..append(resource, "two\n", Some(key))
    };
    let other_meta = UpdateResource {
        open_meta: Some(json!({"lease": "theirs"})),
        ..append(resource, "two\n", Some(key))
    };
    let mut other_sources = append(resource, "two\n", Some(key));
    other_sources.body.as_mut().unwrap().sources =
        vec![ProvenanceSource::Resource(Uuid::from(resource))];
    for cmd in [other_text, other_title, other_meta, other_sources] {
        let answer = backend(&pool, owner).update_resource(cmd).await;
        assert!(
            matches!(answer, Err(TemperError::Conflict(_))),
            "{answer:?}"
        );
    }
    assert_eq!(events(&pool).await, before);
    assert_eq!(content(&pool, owner, resource).await.0, "one\ntwo\n");
}

/// A key is its caller's own and one resource's: the same key from someone else, or on another
/// resource, appends.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_key_belongs_to_one_caller_and_one_resource(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "mine@example.com").await;
    let (other, _) = seed_profile(&pool, "theirs@example.com").await;
    grant_context_write(&pool, context, other, owner).await;
    let first = create(&pool, owner, context, "one\n").await;
    let second = create(&pool, owner, context, "uno\n").await;
    let key = Uuid::now_v7();
    sent(&pool, owner, append(first, "two\n", Some(key))).await;
    sent(&pool, other, append(first, "three\n", Some(key))).await;
    sent(&pool, owner, append(second, "dos\n", Some(key))).await;
    assert_eq!(content(&pool, owner, first).await.0, "one\ntwo\nthree\n");
    assert_eq!(content(&pool, owner, second).await.0, "uno\ndos\n");
}

/// A refused append leaves its key unused: sent again when it can land, it lands.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_refused_append_does_not_use_its_key(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "refused@example.com").await;
    let resource = create(&pool, owner, context, "one\n").await;
    let cmd = append(resource, "two\n", Some(Uuid::now_v7()));
    failure(
        backend(&pool, owner)
            .update_resource(guarded(cmd.clone(), &body_token("stale")))
            .await,
    );
    assert_eq!(content(&pool, owner, resource).await.0, "one\n");
    sent(&pool, owner, cmd).await;
    assert_eq!(content(&pool, owner, resource).await.0, "one\ntwo\n");
}

// ── refusals ─────────────────────────────────────────────────────────────────────────────────────

/// An append to a body still arriving is refused, as any whole-body write is.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn an_unfinished_ingest_is_refused(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "ingest@example.com").await;
    let resource = create(&pool, owner, context, "one\n").await;
    sqlx::query("UPDATE kb_resources SET ingest_state = 'in_progress' WHERE id = $1")
        .bind(Uuid::from(resource))
        .execute(&pool)
        .await
        .expect("mark the ingest incomplete");
    let before = events(&pool).await;
    let answer = backend(&pool, owner)
        .update_resource(append(resource, "two\n", None))
        .await;
    assert!(
        matches!(answer, Err(ref e) if e.to_string().contains("not complete")),
        "{answer:?}"
    );
    assert_eq!(events(&pool).await, before);
}

/// A caller who may modify a resource it cannot read gets GET's `404`, and nothing lands: told `404`
/// after a write that landed, it would send the text again.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_modifier_who_cannot_read_appends_nothing(pool: PgPool) {
    let (admin, telos) = modify_but_not_read(&pool).await;
    let before = events(&pool).await;
    for key in [None, Some(Uuid::now_v7())] {
        let answer = backend(&pool, admin)
            .update_resource(append(telos, "more\n", key))
            .await;
        assert!(
            matches!(answer, Err(TemperError::NotFound(_))),
            "{answer:?}"
        );
    }
    assert_eq!(events(&pool).await, before);
}
