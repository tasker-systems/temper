//! `open_meta_add` writes the union of the request's list and the stored one. The stored list is read
//! under the resource's writer lock, in the write's own transaction, so an add that had to wait is
//! made to the list the write before it left.
//!
//! Nothing here is left to chance. Each update is stopped at a known step by a lock the test holds,
//! and the test goes on only once Postgres reports the wait.
#![cfg(feature = "test-db")]

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sqlx::PgPool;
use temper_core::error::TemperError;
use temper_core::types::authorship::ActContext;
use temper_core::types::home::HomeAnchor;
use temper_core::types::ids::{CogmapId, ContextId, EntityId, InvocationId, ProfileId, ResourceId};
use temper_services::backend::{substrate_read, DbBackend};
use temper_services::commands::{CreateResource, UpdateResource};
use temper_services::test_support::caller::{door_caller, Caller};
use temper_substrate::writes;
use temper_workflow::operations::Surface;
use temper_workflow::types::managed_meta::ManagedMeta;
use uuid::Uuid;

/// The kernel map, which every profile reads.
const KERNEL_MAP: Uuid = Uuid::from_u128(0x0000_0000_0000_0000_0005_0000_0000_0001);

async fn create(pool: &PgPool, c: &Caller, open_meta: Value) -> ResourceId {
    DbBackend::new(pool.clone(), ProfileId::from(c.profile))
        .create_resource(CreateResource {
            idempotency_key: None,
            slug: "note".to_string(),
            doctype: "research".to_string(),
            home: HomeAnchor::Context(ContextId::from(c.context)),
            title: "note".to_string(),
            body: None,
            managed_meta: ManagedMeta::default(),
            open_meta: Some(open_meta),
            goal: None,
            origin_uri: None,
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

/// An update that sends `add` as `open_meta_add` and nothing else.
fn adding(resource: ResourceId, add: Value) -> UpdateResource {
    UpdateResource {
        resource,
        title: None,
        slug: None,
        body: None,
        managed_meta: None,
        open_meta: None,
        open_meta_add: Some(add),
        goal: None,
        move_to: None,
        context_ref: None,
        expect: None,
        if_match: None,
        act: ActContext::default(),
        origin: Surface::ApiHttp,
    }
}

/// Send `cmd` as `c`, on a task of its own.
fn send(
    pool: &PgPool,
    c: &Caller,
    cmd: UpdateResource,
) -> tokio::task::JoinHandle<Result<(), TemperError>> {
    let backend = DbBackend::new(pool.clone(), ProfileId::from(c.profile));
    tokio::spawn(async move { backend.update_resource(cmd).await.map(|_| ()) })
}

/// Poll until `n` backends of this database wait on a lock of `kinds`.
async fn waiting(pool: &PgPool, kinds: &[&str], n: i64) {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let found: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                AND wait_event_type = 'Lock' AND wait_event = ANY($1)",
        )
        .bind(kinds)
        .fetch_one(pool)
        .await
        .expect("poll the waits");
        if found >= n {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{found} of {n} backends waited on {kinds:?} within 4 seconds"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn tags(pool: &PgPool, c: &Caller, resource: ResourceId) -> Option<Value> {
    substrate_read::get_meta_select(pool, ProfileId::from(c.profile), resource)
        .await
        .expect("read the metadata")
        .open_meta
        .and_then(|open| open.get("tags").cloned())
}

/// **An add that waited is made to the list as it stands when it lands.** The update is held at its
/// invocation read, after its first check of the resource, until another act holds the resource.
///
/// FAILS IF the stored list is read before the resource's lock is held.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn an_add_that_waited_reads_the_list_as_it_stands(pool: PgPool) {
    let c = door_caller(&pool, "scrub@example.com").await;
    let resource = create(&pool, &c, json!({ "tags": ["old"] })).await;
    let emitter = EntityId::from(c.emitters[0]);
    let invocation = writes::open_invocation(
        &pool,
        writes::OpenParams {
            trigger_kind: "manual".into(),
            originating: CogmapId::from(KERNEL_MAP),
            parent: None,
            scoped_entity: emitter,
            emitter,
        },
    )
    .await
    .expect("open an invocation");
    let act = ActContext {
        invocation: Some(InvocationId::from(invocation.uuid())),
        ..ActContext::default()
    };

    let mut stop = pool.begin().await.expect("begin");
    sqlx::query("LOCK TABLE kb_invocations IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *stop)
        .await
        .expect("stop the update at its invocation");
    let update = send(
        &pool,
        &c,
        UpdateResource {
            act,
            ..adding(resource, json!({ "tags": ["new"] }))
        },
    );
    waiting(&pool, &["relation"], 1).await;

    let mut scrub = pool.begin().await.expect("begin");
    sqlx::query(
        "SELECT resource_field_scrub_execute($1, 'property', f.family, true, p.id, e.id, $2) \
           FROM kb_profiles p JOIN kb_entities e ON e.profile_id = p.id, \
                resource_field_scrub_families($1) f JOIN kb_events ev ON ev.id = f.family \
          WHERE p.handle = 'system' AND e.name = 'system' \
            AND ev.payload->>'property_key' = 'tags'",
    )
    .bind(Uuid::from(resource))
    .bind(Uuid::now_v7())
    .fetch_one(&mut *scrub)
    .await
    .expect("scrub");
    stop.commit().await.expect("let the update go on");
    waiting(&pool, &["advisory"], 1).await;
    scrub.commit().await.expect("commit the scrub");

    update.await.expect("join").expect("the add lands");
    assert_eq!(tags(&pool, &c, resource).await, Some(json!(["new"])));
}

/// **Two adds at once both land.** Both updates reach the resource's row while the test holds it, so
/// whichever goes second reads the list the first one wrote.
///
/// FAILS IF the stored list is read before the resource's lock is held.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn two_adds_at_once_both_land(pool: PgPool) {
    let c = door_caller(&pool, "both@example.com").await;
    let resource = create(&pool, &c, json!({ "tags": ["first"] })).await;

    let mut held = pool.begin().await.expect("begin");
    writes::lock_resource_for_write(&mut held, resource)
        .await
        .expect("hold the resource");
    let left = send(&pool, &c, adding(resource, json!({ "tags": ["left"] })));
    let right = send(&pool, &c, adding(resource, json!({ "tags": ["right"] })));
    waiting(&pool, &["tuple", "transactionid"], 2).await;
    held.commit().await.expect("let the updates go on");
    left.await.expect("join").expect("the left add lands");
    right.await.expect("join").expect("the right add lands");

    let mut now: Vec<String> =
        serde_json::from_value(tags(&pool, &c, resource).await.expect("tags")).expect("a list");
    now.sort();
    assert_eq!(now, ["first", "left", "right"]);
}

/// **An add alone is a write a guard may guard**: it lands when the guard on another key holds.
///
/// FAILS IF a guarded request that only adds is refused as one that writes nothing.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_guarded_add_alone_lands(pool: PgPool) {
    let c = door_caller(&pool, "guarded@example.com").await;
    let resource = create(&pool, &c, json!({ "tags": ["first"], "lease": "mine" })).await;
    let guard = serde_json::from_value(json!({ "open": { "lease": "mine" } })).expect("a guard");
    send(
        &pool,
        &c,
        UpdateResource {
            expect: Some(guard),
            ..adding(resource, json!({ "tags": ["second"] }))
        },
    )
    .await
    .expect("join")
    .expect("the add lands");
    assert_eq!(
        tags(&pool, &c, resource).await,
        Some(json!(["first", "second"]))
    );
}

/// **An add on a key the same update replaces is made to the replacement**, not to what is stored.
///
/// FAILS IF the stored list is added to a key the update sets or deletes.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn an_add_beside_a_replace_ignores_what_is_stored(pool: PgPool) {
    let c = door_caller(&pool, "replace@example.com").await;
    for (replace, left) in [
        (json!(null), json!(["new"])),
        (json!([]), json!(["new"])),
        (json!(["set"]), json!(["set", "new"])),
    ] {
        let resource = create(&pool, &c, json!({ "tags": ["old"] })).await;
        let cmd = UpdateResource {
            open_meta: Some(json!({ "tags": replace })),
            ..adding(resource, json!({ "tags": ["new"] }))
        };
        send(&pool, &c, cmd).await.expect("join").expect("it lands");
        assert_eq!(tags(&pool, &c, resource).await, Some(left), "{replace}");
    }
}

/// **A malformed add is refused without waiting for the resource**: another write holds it here, so
/// an add that asked for the lock first would be answered busy.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_malformed_add_is_refused_before_the_lock(pool: PgPool) {
    let c = door_caller(&pool, "malformed@example.com").await;
    let resource = create(&pool, &c, json!({ "tags": ["first"] })).await;
    let mut held = pool.begin().await.expect("begin");
    writes::lock_resource_for_write(&mut held, resource)
        .await
        .expect("hold the resource");
    for add in [json!({ "tags": "x" }), json!({ "tags": [1] }), json!([])] {
        let answer = send(&pool, &c, adding(resource, add.clone())).await;
        assert!(
            matches!(answer.expect("join"), Err(TemperError::BadRequest(_))),
            "{add}"
        );
    }
}

/// **The list an add leaves is held to the key's shape**, the stored part included.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn an_add_to_a_misshapen_stored_list_is_refused(pool: PgPool) {
    let c = door_caller(&pool, "shape@example.com").await;
    let resource = create(&pool, &c, json!({ "tags": ["first"] })).await;
    // A list no door would write now, as a row older than the shape rule could hold it.
    let changed = sqlx::query(
        "UPDATE kb_properties SET property_value = '[1]' \
          WHERE owner_id = $1 AND property_key = 'tags' AND NOT is_folded",
    )
    .bind(Uuid::from(resource))
    .execute(&pool)
    .await
    .expect("misshape the stored list")
    .rows_affected();
    assert_eq!(changed, 1);
    let answer = send(&pool, &c, adding(resource, json!({ "tags": ["second"] }))).await;
    assert!(matches!(
        answer.expect("join"),
        Err(TemperError::BadRequest(_))
    ));
    assert_eq!(tags(&pool, &c, resource).await, Some(json!([1])));
}
