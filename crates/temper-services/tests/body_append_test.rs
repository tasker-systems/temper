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
use temper_services::commands::{BodyUpdate, CreateResource, MoveSpec, UpdateResource};
use temper_services::test_support;
use temper_substrate::ids::EntityId;
use temper_substrate::payloads::Incorporation;
use temper_substrate::writes;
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
    let team = test_support::team::insert(pool, "regime-gate").await;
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
        after[..2],
        before[..],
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

/// Every live citation: the section it is on, what it cites, and whether it is a carried copy.
async fn citations(pool: &PgPool, resource: ResourceId) -> Vec<(String, Uuid, bool)> {
    sqlx::query_as(
        "SELECT bc.content, p.source_id, p.is_carried FROM kb_block_provenance p \
           JOIN kb_content_blocks b ON b.id = p.block_id AND NOT b.is_folded \
           JOIN kb_block_content bc ON bc.block_revision_id = b.current_revision_id \
          WHERE b.resource_id = $1 ORDER BY b.seq, p.accretion_seq, p.source_id",
    )
    .bind(Uuid::from(resource))
    .fetch_all(pool)
    .await
    .expect("read the citations")
}

/// An append citing `source`.
fn citing(resource: ResourceId, text: &str, source: ResourceId) -> UpdateResource {
    let mut cmd = append(resource, text, None);
    cmd.body.as_mut().unwrap().sources = vec![ProvenanceSource::Resource(Uuid::from(source))];
    cmd
}

/// **What a section already cited stays when text is added to it.** The section's text changes, so
/// its block is replaced; but the old text is all still there, and so is what it was drawn from. The
/// ledger says where it went, too: never that it is gone.
///
/// FAILS IF an append locates earlier text by chunk hash, as a rewrite does: a section that grew then
/// looks deleted, and each entry of a running log erases the citation of the one before.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_section_that_grows_keeps_its_citations(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "grows@example.com").await;
    let mut cited = Vec::new();
    for body in ["# A\n\na\n", "# B\n\nb\n", "# C\n\nc\n"] {
        cited.push(create(&pool, owner, context, body).await);
    }
    let resource = create(&pool, owner, context, "").await;
    sent(&pool, owner, citing(resource, "# Log\n\none\n", cited[0])).await;
    let started = events(&pool).await;
    sent(&pool, owner, citing(resource, "two\n", cited[1])).await;
    sent(&pool, owner, citing(resource, "\nthree\n", cited[2])).await;
    sent(&pool, owner, append(resource, "four\n", None)).await;

    let body = "# Log\n\none\ntwo\n\nthree\nfour\n".to_string();
    let mut found = citations(&pool, resource).await;
    found.sort_by_key(|(_, source, _)| *source);
    let mut expected: Vec<_> = cited
        .iter()
        .map(|c| (body.clone(), Uuid::from(*c), false))
        .collect();
    expected.sort_by_key(|(_, source, _)| *source);
    assert_eq!(found, expected);

    let gone: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT payload FROM kb_events ORDER BY id OFFSET $1) e, \
                jsonb_each(e.payload->'dispositions') d \
          WHERE d.value->>'state' = 'content_gone'",
    )
    .bind(started)
    .fetch_one(&pool)
    .await
    .expect("read the dispositions");
    assert_eq!(gone, 0, "no append deletes text");
}

/// Two sections with the same text are told apart by where they are: text added to the second leaves
/// the citation of the second there, and gives the first nothing.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_repeated_section_keeps_its_own_citation(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "twin@example.com").await;
    let cited = create(&pool, owner, context, "# A\n\na\n").await;
    let resource = create(&pool, owner, context, "# Entry\n\nsame\n").await;
    sent(&pool, owner, citing(resource, "# Entry\n\nsame\n", cited)).await;
    sent(&pool, owner, append(resource, "more\n", None)).await;
    assert_eq!(
        citations(&pool, resource).await,
        [(
            "# Entry\n\nsame\nmore\n".to_string(),
            Uuid::from(cited),
            false
        )]
    );
}

/// **An entry that repeats an earlier one takes neither its block nor its citation.** The blank line
/// that opens the second is stored on the end of the first, so the first's bytes change and the second
/// is now the one that matches what the first's block held.
///
/// FAILS IF an append keeps a block by its text alone: the second entry then cites both sources and
/// the first none.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_repeated_entry_takes_no_citation_from_the_first(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "status@example.com").await;
    let a = create(&pool, owner, context, "# A\n\na\n").await;
    let b = create(&pool, owner, context, "# B\n\nb\n").await;
    let resource = create(&pool, owner, context, "").await;
    sent(&pool, owner, citing(resource, "# Status\n\nok\n", a)).await;
    sent(&pool, owner, citing(resource, "\n# Status\n\nok\n", b)).await;
    assert_eq!(
        citations(&pool, resource).await,
        [
            ("# Status\n\nok\n\n".to_string(), Uuid::from(a), false),
            ("# Status\n\nok\n".to_string(), Uuid::from(b), false),
        ]
    );
}

/// A heading opened by one append and filled by later ones is a section of its own, which cites
/// nothing it was not given; the section before it keeps its citation as it was.
///
/// FAILS IF a replaced block is located by its bytes alone: the heading's bytes were in it.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_section_opened_by_a_bare_heading_cites_nothing(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "tuesday@example.com").await;
    let s = create(&pool, owner, context, "# S\n\ns\n").await;
    let resource = create(&pool, owner, context, "").await;
    sent(
        &pool,
        owner,
        citing(resource, "# Monday\n\ndrawn from S\n", s),
    )
    .await;
    for text in ["\n# Tuesday\n", "\nnot from S\n", "more, not from S\n"] {
        sent(&pool, owner, append(resource, text, None)).await;
    }
    assert_eq!(
        citations(&pool, resource).await,
        [(
            "# Monday\n\ndrawn from S\n\n".to_string(),
            Uuid::from(s),
            false
        )]
    );
}

/// Sources are for the prose sent with them. A heading with none of its own is stored with the
/// section before it, which must not come to cite them.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_leading_bare_heading_does_not_cite_the_section_before(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "morning@example.com").await;
    let s = create(&pool, owner, context, "# S\n\ns\n").await;
    let resource = create(&pool, owner, context, "# Monday\n\nwritten by hand\n").await;
    let text = "\n# Tuesday\n\n## Morning\n\ndrawn from S\n";
    sent(&pool, owner, citing(resource, text, s)).await;
    assert_eq!(
        citations(&pool, resource).await,
        [(
            "## Morning\n\ndrawn from S\n".to_string(),
            Uuid::from(s),
            false
        )]
    );
}

/// One source over two sections is a carried copy on each, and stays one when a later line grows the
/// last. Citing it there directly makes that one direct.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_carried_citation_stays_carried(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "carried@example.com").await;
    let s = create(&pool, owner, context, "# S\n\ns\n").await;
    let resource = create(&pool, owner, context, "").await;
    sent(&pool, owner, citing(resource, "# A\n\na\n\n# B\n\nb\n", s)).await;
    let cited = |last: &str, carried: bool| {
        [
            ("# A\n\na\n\n".to_string(), Uuid::from(s), true),
            (last.to_string(), Uuid::from(s), carried),
        ]
    };
    sent(&pool, owner, append(resource, "unrelated\n", None)).await;
    assert_eq!(
        citations(&pool, resource).await,
        cited("# B\n\nb\nunrelated\n", true)
    );
    sent(&pool, owner, citing(resource, "from S\n", s)).await;
    assert_eq!(
        citations(&pool, resource).await,
        cited("# B\n\nb\nunrelated\nfrom S\n", false)
    );
}

/// An entity `profile` writes as.
async fn emitter_of(pool: &PgPool, profile: Uuid) -> EntityId {
    let id: Uuid = sqlx::query_scalar("SELECT id FROM kb_entities WHERE profile_id = $1 LIMIT 1")
        .bind(profile)
        .fetch_one(pool)
        .await
        .expect("an emitter");
    EntityId::from(id)
}

/// A block that holds one source both carried and direct leaves the direct one when it grows, though
/// the carried one came first.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_direct_citation_outranks_a_carried_one(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "both@example.com").await;
    let s = create(&pool, owner, context, "# S\n\ns\n").await;
    let resource = create(&pool, owner, context, "").await;
    sent(&pool, owner, citing(resource, "# A\n\na\n\n# B\n\nb\n", s)).await;
    let last = blocks(&pool, resource).await[1].0;
    writes::annotate_block_sources(
        &pool,
        writes::AnnotateParams {
            resource,
            sources: vec![Incorporation {
                source: ProvenanceSource::Resource(Uuid::from(s)),
                seq: 9,
            }],
            content_block: Some(last),
            emitter: emitter_of(&pool, owner).await,
        },
    )
    .await
    .expect("cite S on the last section directly");
    let on_last = |found: Vec<(String, Uuid, bool)>| -> Vec<bool> {
        found
            .into_iter()
            .filter(|(text, ..)| text.starts_with("# B"))
            .map(|(.., carried)| carried)
            .collect()
    };
    let mut both = on_last(citations(&pool, resource).await);
    both.sort();
    assert_eq!(both, [false, true], "the setup: one source, held both ways");
    sent(&pool, owner, append(resource, "unrelated\n", None)).await;
    assert_eq!(on_last(citations(&pool, resource).await), [false]);
}

// ── concurrency ──────────────────────────────────────────────────────────────────────────────────

/// **Two appends at once both land.** Both writers are seen waiting on the resource's row lock, so
/// each has read and prepared the body without the other's text; the second still adds to what the
/// first left. They add to one section, so the second's chunk is one nobody prepared, and it has a
/// vector all the same: with async embedding off, no drain may ever fill it.
///
/// FAILS IF the body is composed from the read taken before the lock: the second then drops the
/// first. Or if the chunk that read could not foresee is left without a vector.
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
    let a = spawn(owner, "owner's entry\n");
    let b = spawn(other, "other's entry\n");
    writers_wait_on_the_row_lock(&pool, 2).await;
    held.commit().await.expect("release");
    let tokens = [a.await.unwrap(), b.await.unwrap()];

    let (body, token) = content(&pool, owner, resource).await;
    let owner_first = "# Log\n\nstart\nowner's entry\nother's entry\n";
    let other_first = "# Log\n\nstart\nother's entry\nowner's entry\n";
    assert!(body == owner_first || body == other_first, "{body:?}");
    assert!(tokens.contains(&token), "the later append answers the body");
    assert_ne!(tokens[0], tokens[1], "each answers the body it left");

    for (_, text, bare) in blocks(&pool, resource).await {
        assert_eq!(bare, 0, "every chunk of {text:?} has a vector");
    }
}

/// An append prepared when the body had no prose is judged on the body it lands on. The heading alone
/// could not have started one; behind the text that got there first, it lands.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn an_append_prepared_from_a_body_without_prose_lands_on_one_with_it(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "bare@example.com").await;
    let resource = create(&pool, owner, context, "").await;
    let mut held = hold_writer_lock(&pool, resource).await;
    let heading = tokio::spawn({
        let pool = pool.clone();
        async move { sent(&pool, owner, append(resource, "# Next\n", None)).await }
    });
    writers_wait_on_the_row_lock(&pool, 1).await;
    // The text lands in the transaction the heading waits on, so it is there first.
    writes::update_resource_in_tx(
        &mut held,
        writes::UpdateParams {
            resource,
            body: Some("one\n"),
            title: None,
            origin_uri: None,
            properties: &[],
            unset_keys: &[],
            chunks: None,
            sources: vec![],
            content_block: None,
            rehome_to: None,
            emitter: emitter_of(&pool, owner).await,
        },
        Default::default(),
        true,
    )
    .await
    .expect("write the text");
    held.commit().await.expect("release");
    heading.await.unwrap();
    assert_eq!(content(&pool, owner, resource).await.0, "one\n# Next\n");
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

/// The same metadata in another key order is the same request.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_repeat_may_order_its_metadata_differently(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "order@example.com").await;
    let resource = create(&pool, owner, context, "one\n").await;
    let key = Uuid::now_v7();
    let with = |meta: &str| UpdateResource {
        open_meta: Some(serde_json::from_str(meta).unwrap()),
        ..append(resource, "two\n", Some(key))
    };
    let first = sent(&pool, owner, with(r#"{"a": 1, "b": {"c": 2, "d": 3}}"#)).await;
    let again = sent(&pool, owner, with(r#"{"b": {"d": 3, "c": 2}, "a": 1}"#)).await;
    assert_eq!(again, first);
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

// ── erasure ──────────────────────────────────────────────────────────────────────────────────────

/// What `kb_body_append_keys` holds for `resource`: whether each digest is there.
async fn digests_kept(pool: &PgPool, resource: ResourceId) -> Vec<(bool, bool)> {
    sqlx::query_as(
        "SELECT request_hash IS NOT NULL, body_token IS NOT NULL \
           FROM kb_body_append_keys WHERE resource_id = $1",
    )
    .bind(Uuid::from(resource))
    .fetch_all(pool)
    .await
    .expect("read the keys")
}

/// The operator and emitter the erasure acts are recorded under.
async fn operator(pool: &PgPool) -> (Uuid, Uuid) {
    sqlx::query_as(
        "SELECT p.id, e.id FROM kb_profiles p JOIN kb_entities e ON e.profile_id = p.id \
          WHERE p.handle = 'system' AND e.name = 'system'",
    )
    .fetch_one(pool)
    .await
    .expect("the system operator")
}

/// Erasing a resource leaves no digest of its text, here or for another resource to lose. A repeat is
/// refused, as every write to it is.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn an_erased_resource_keeps_no_key(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "erased@example.com").await;
    let resource = create(&pool, owner, context, "one\n").await;
    let other = create(&pool, owner, context, "one\n").await;
    let key = Some(Uuid::now_v7());
    for r in [resource, other] {
        sent(&pool, owner, append(r, "two\n", key)).await;
    }
    let (profile, emitter) = operator(&pool).await;
    sqlx::query("SELECT resource_erasure_execute($1, $2, $3, $4)")
        .bind(Uuid::from(resource))
        .bind(profile)
        .bind(emitter)
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await
        .expect("the erasure completes");
    assert_eq!(digests_kept(&pool, resource).await, []);
    assert_eq!(digests_kept(&pool, other).await, [(true, true)]);
    let answer = backend(&pool, owner)
        .update_resource(append(resource, "two\n", key))
        .await;
    assert!(answer.is_err(), "{answer:?}");
}

/// Scrubbing a resource's block history clears the digests, which name bodies the scrub removed, and
/// keeps the key. A repeat is a `409`, whatever it asks, and never a second copy; a new key appends.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_key_from_before_a_scrub_is_refused(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "scrubbed@example.com").await;
    let resource = create(&pool, owner, context, "one\n").await;
    let key = Some(Uuid::now_v7());
    sent(&pool, owner, append(resource, "two\n", key)).await;
    let (profile, emitter) = operator(&pool).await;
    let live: Vec<Uuid> = blocks(&pool, resource)
        .await
        .into_iter()
        .map(|b| b.0)
        .collect();
    sqlx::query("SELECT block_history_scrub_execute($1, $2, $3, $4, $5)")
        .bind(Uuid::from(resource))
        .bind(live)
        .bind(profile)
        .bind(emitter)
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await
        .expect("the scrub completes");
    assert_eq!(digests_kept(&pool, resource).await, [(false, false)]);
    for text in ["two\n", "other\n"] {
        let answer = backend(&pool, owner)
            .update_resource(append(resource, text, key))
            .await;
        assert!(
            matches!(answer, Err(TemperError::Conflict(ref why)) if why.contains("scrubbed")),
            "{answer:?}"
        );
    }
    assert_eq!(content(&pool, owner, resource).await.0, "one\ntwo\n");
    sent(
        &pool,
        owner,
        append(resource, "three\n", Some(Uuid::now_v7())),
    )
    .await;
    assert_eq!(content(&pool, owner, resource).await.0, "one\ntwo\nthree\n");
}

/// A field scrub clears them too, in both modes: the request digest covers the title and properties
/// sent with the append. Another resource's keys keep theirs.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_key_from_before_a_field_scrub_is_refused(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "field@example.com").await;
    let other = create(&pool, owner, context, "one\n").await;
    sent(&pool, owner, append(other, "two\n", Some(Uuid::now_v7()))).await;
    let (profile, emitter) = operator(&pool).await;
    for clear in [false, true] {
        let resource = create(&pool, owner, context, "one\n").await;
        let key = Some(Uuid::now_v7());
        let titled = |title: &str| UpdateResource {
            title: Some(title.to_string()),
            ..append(resource, "two\n", key)
        };
        sent(&pool, owner, titled("a title to scrub")).await;
        assert_eq!(digests_kept(&pool, resource).await, [(true, true)]);
        sqlx::query("SELECT resource_field_scrub_execute($1, 'title', NULL, $2, $3, $4, $5)")
            .bind(Uuid::from(resource))
            .bind(clear)
            .bind(profile)
            .bind(emitter)
            .bind(Uuid::now_v7())
            .execute(&pool)
            .await
            .expect("the scrub completes");
        assert_eq!(digests_kept(&pool, resource).await, [(false, false)]);
        for title in ["a title to scrub", "another title"] {
            let answer = backend(&pool, owner).update_resource(titled(title)).await;
            assert!(
                matches!(answer, Err(TemperError::Conflict(ref why)) if why.contains("scrubbed")),
                "{answer:?}"
            );
        }
        assert_eq!(content(&pool, owner, resource).await.0, "one\ntwo\n");
    }
    assert_eq!(digests_kept(&pool, other).await, [(true, true)]);
}

/// Poll until `n` backends wait on a lock of any kind.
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

/// **An append racing an act that clears digests leaves none the act should have reached**, whichever
/// is first. The first of the two holds its place in line when the second starts, so each order is
/// the one named. A key from before the act is cleared in both. The racing append's digests are
/// cleared when it landed first; when it landed after a scrub they are of text the act never held, and
/// stay. After an erasure nothing lands.
///
/// FAILS IF an act or an append leaves the resource's row lock out: the append's row then commits
/// behind the act's sweep.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn an_append_racing_an_erasure_act_keeps_no_digest_it_should_lose(pool: PgPool) {
    const HISTORY: &str = "SELECT block_history_scrub_execute($1, \
        (SELECT array_agg(id) FROM kb_content_blocks WHERE resource_id = $1 AND NOT is_folded), \
        $2, $3, $4)";
    const FIELD: &str = "SELECT resource_field_scrub_execute($1, 'title', NULL, false, $2, $3, $4)";
    const ERASURE: &str = "SELECT resource_erasure_execute($1, $2, $3, $4)";
    let (owner, context) = seed_profile(&pool, "act-race@example.com").await;
    let (profile, emitter) = operator(&pool).await;
    for act in [HISTORY, FIELD, ERASURE] {
        for append_first in [true, false] {
            let resource = create(&pool, owner, context, "# One\n\none\n").await;
            let earlier = UpdateResource {
                title: Some("a title to scrub".to_string()),
                ..append(resource, "two\n", Some(Uuid::now_v7()))
            };
            sent(&pool, owner, earlier).await;

            let held = hold_writer_lock(&pool, resource).await;
            let start_append = || {
                let pool = pool.clone();
                let cmd = append(resource, "# Three\n\nthree\n", Some(Uuid::now_v7()));
                tokio::spawn(async move { backend(&pool, owner).update_resource(cmd).await })
            };
            let start_act = || {
                let pool = pool.clone();
                tokio::spawn(async move {
                    sqlx::query(act)
                        .bind(Uuid::from(resource))
                        .bind(profile)
                        .bind(emitter)
                        .bind(Uuid::now_v7())
                        .execute(&pool)
                        .await
                })
            };
            let (appended, acted) = if append_first {
                let a = start_append();
                backends_wait(&pool, 1).await;
                let b = start_act();
                backends_wait(&pool, 2).await;
                (a, b)
            } else {
                let b = start_act();
                backends_wait(&pool, 1).await;
                let a = start_append();
                backends_wait(&pool, 2).await;
                (a, b)
            };
            held.commit().await.expect("release");
            let case = format!("append first: {append_first}, act: {act}");
            acted
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("{case}: {e}"));
            let answer = appended.await.unwrap();

            let erased = act == ERASURE;
            // An append reads its answer after it commits. One that landed first is told the
            // resource is erased when the erasure finishes before that read.
            let expected = match &answer {
                Ok(_) => append_first || !erased,
                Err(TemperError::ResourceErased(_)) => erased,
                Err(_) => false,
            };
            assert!(expected, "{case}: {answer:?}");
            let mut kept = digests_kept(&pool, resource).await;
            kept.sort();
            let expected: &[(bool, bool)] = match (erased, append_first) {
                (true, _) => &[],
                (false, true) => &[(false, false), (false, false)],
                (false, false) => &[(false, false), (true, true)],
            };
            assert_eq!(kept, expected, "{case}");
        }
    }
}

/// **A charter that a person erasure empties keeps no digest of its text.** The act erases every
/// resource homed in the person's contexts but a map's charter, which it empties and holds; an update
/// that moves the charter to one of them puts it there. The key stays used. A charter's keys in
/// another person's context keep their digests.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_charter_emptied_by_a_person_erasure_keeps_no_digest(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "charter@example.com").await;
    let (other, elsewhere) = seed_profile(&pool, "bystander@example.com").await;
    let (profile, emitter) = operator(&pool).await;
    let mut charters = Vec::new();
    for (who, home) in [(owner, context), (other, elsewhere)] {
        let (cogmap, telos) = birth_map(&pool, who).await;
        let charter = [temper_substrate::content::prepare_block_deferred(
            0,
            Some("purpose"),
            "# Purpose\n\nwhat this map is for\n",
        )];
        let mut tx = pool.begin().await.expect("begin");
        writes::set_charter_in_tx(
            &mut tx,
            temper_core::types::ids::CogmapId::from(cogmap),
            &charter,
            EntityId::from(emitter),
            Default::default(),
        )
        .await
        .expect("set the charter");
        tx.commit().await.expect("commit");
        let moved = UpdateResource {
            body: None,
            move_to: Some(MoveSpec {
                context_to: Some(ContextId::from(home)),
                type_to: None,
            }),
            ..append(telos, "", None)
        };
        backend(&pool, who)
            .update_resource(moved)
            .await
            .expect("move the charter");
        // A charter is stored without its exact text, so it is saved whole before it can be added to.
        let saved = UpdateResource {
            body: Some(BodyUpdate::new("# Purpose\n\nwhat this map is for\n")),
            ..append(telos, "", None)
        };
        sent(&pool, who, saved).await;
        sent(&pool, who, append(telos, "more\n", Some(Uuid::now_v7()))).await;
        assert_eq!(digests_kept(&pool, telos).await, [(true, true)]);
        charters.push(telos);
    }
    sqlx::query("SELECT principal_erasure_execute($1, $2, $3, $4)")
        .bind(owner)
        .bind(profile)
        .bind(emitter)
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await
        .expect("the person erasure completes");
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM kb_chunks c JOIN kb_chunk_content cc ON cc.chunk_id = c.id \
          WHERE c.resource_id = $1 AND cc.content <> ''",
    )
    .bind(Uuid::from(charters[0]))
    .fetch_one(&pool)
    .await
    .expect("read the charter's text");
    assert_eq!(left, 0, "the charter's text is emptied");
    assert_eq!(digests_kept(&pool, charters[0]).await, [(false, false)]);
    assert_eq!(digests_kept(&pool, charters[1]).await, [(true, true)]);
}

/// **A keyed append to someone else's resource and the erasure of its caller both finish.** The append
/// is stopped after its events, by a remote source another transaction holds, while the erasure runs.
///
/// FAILS IF the append first locks its caller's profile when it records its key: the erasure then holds
/// the profile and waits for the entity the append's events reference, and the two deadlock.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_keyed_append_does_not_deadlock_with_its_callers_erasure(pool: PgPool) {
    const URL: &str = "https://example.test/source";
    let (owner, context) = seed_profile(&pool, "host@example.com").await;
    let (caller, _) = seed_profile(&pool, "leaving@example.com").await;
    grant_context_write(&pool, context, caller, owner).await;
    let (profile, emitter) = operator(&pool).await;
    let resource = create(&pool, owner, context, "one\n").await;

    let mut held = pool.begin().await.expect("begin");
    sqlx::query("SELECT _upsert_remote_source($1)")
        .bind(URL)
        .execute(&mut *held)
        .await
        .expect("hold the source");
    let mut cmd = append(resource, "two\n", Some(Uuid::now_v7()));
    cmd.body.as_mut().unwrap().sources = vec![ProvenanceSource::Remote(URL.to_string())];
    let appending = tokio::spawn({
        let pool = pool.clone();
        async move { backend(&pool, caller).update_resource(cmd).await }
    });
    backends_wait(&pool, 1).await;
    let erasing = tokio::spawn({
        let pool = pool.clone();
        async move {
            sqlx::query("SELECT principal_erasure_execute($1, $2, $3, $4)")
                .bind(caller)
                .bind(profile)
                .bind(emitter)
                .bind(Uuid::now_v7())
                .execute(&pool)
                .await
        }
    });
    backends_wait(&pool, 2).await;
    held.commit().await.expect("release");
    appending.await.unwrap().expect("the append lands");
    erasing.await.unwrap().expect("the erasure completes");
    assert_eq!(content(&pool, owner, resource).await.0, "one\ntwo\n");
}

// ── refusals ─────────────────────────────────────────────────────────────────────────────────────

/// An append to a body still arriving is a `409` that says why, not a server fault.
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
        matches!(answer, Err(TemperError::Conflict(ref why)) if why.contains("not finished")),
        "{answer:?}"
    );
    assert_eq!(events(&pool).await, before);
}

/// A body whose exact bytes were never stored reads back as a reconstruction. An append refuses to
/// save that unseen; once a caller has saved the body whole, the append lands.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_body_without_its_exact_text_is_refused_until_saved(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "derived@example.com").await;
    let resource = create(&pool, owner, context, "# One\n\nfirst\n").await;
    sqlx::query(
        "DELETE FROM kb_block_content WHERE block_revision_id IN \
             (SELECT current_revision_id FROM kb_content_blocks WHERE resource_id = $1)",
    )
    .bind(Uuid::from(resource))
    .execute(&pool)
    .await
    .expect("forget the exact text");
    let before = events(&pool).await;
    let answer = backend(&pool, owner)
        .update_resource(append(resource, "more\n", None))
        .await;
    assert!(
        matches!(answer, Err(TemperError::Conflict(_))),
        "{answer:?}"
    );
    assert_eq!(events(&pool).await, before);

    let mut save = append(resource, "", None);
    save.body = Some(BodyUpdate::new("# One\n\nfirst\n"));
    sent(&pool, owner, save).await;
    sent(&pool, owner, append(resource, "more\n", None)).await;
    assert_eq!(
        content(&pool, owner, resource).await.0,
        "# One\n\nfirst\nmore\n"
    );
}

/// Headings alone are no body, so an append that would leave only those is the caller's to correct,
/// whether the body was empty or headings already. On a body with text they land.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn headings_alone_do_not_start_a_body(pool: PgPool) {
    let (owner, context) = seed_profile(&pool, "headings@example.com").await;
    for body in ["", " \n", "# Title\n"] {
        let bare = create(&pool, owner, context, body).await;
        let answer = backend(&pool, owner)
            .update_resource(append(bare, "# Log\n", None))
            .await;
        assert!(
            matches!(answer, Err(TemperError::BadRequest(_))),
            "onto {body:?}: {answer:?}"
        );
    }
    let started = create(&pool, owner, context, "one\n").await;
    sent(&pool, owner, append(started, "# Log\n", None)).await;
    assert_eq!(content(&pool, owner, started).await.0, "one\n# Log\n");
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
