#![cfg(feature = "test-db")]

//! Sharing or unsharing a context, and binding or unbinding a cognitive map, leaves exactly one
//! admin-ledger record naming who did it, or none when nothing changed (#1522). Whoever administers
//! either side reads the record; the system-admin arm stops at someone else's personal space, as it
//! does on the share list.
//!
//! ```text
//!   pat: a person; owns `src` (which owns the context `plans`) and `dst`; creates the map `pat-map`
//!   dana: maintains `dst` only
//!   mel: a plain member of `dst`
//!   admin: a system admin on none of them
//! ```

use sqlx::PgPool;
use temper_core::types::cognitive_maps::BindTeamRequest;
use temper_core::types::context::ShareContextRequest;
use temper_core::types::ids::ProfileId;
use temper_services::backend::DbBackend;
use temper_services::commands::CreateCognitiveMap;
use temper_services::error::ApiError;
use temper_services::services::{admin_ledger_service, cogmap_service, context_service};
use temper_services::test_support;
use temper_substrate::payloads::{AnchorTable, RefTarget};
use temper_workflow::operations::Surface;
use uuid::Uuid;

const REACH: [&str; 2] = ["context_share_changed", "cogmap_team_binding_changed"];

async fn person(pool: &PgPool, handle: &str) -> Uuid {
    let id = test_support::profile::insert(pool, handle).await;
    let surfaces: Vec<&str> = Surface::ALL.iter().map(|s| s.marker()).collect();
    test_support::entity::insert_surfaces(pool, id, handle, &surfaces).await;
    test_support::approve(pool, id).await;
    id
}

async fn team_owned_by(pool: &PgPool, slug: &str, owner: Uuid) -> Uuid {
    let team = test_support::team::insert(pool, slug).await;
    test_support::team::add_member(pool, team, owner, "owner").await;
    team
}

async fn genesis(pool: &PgPool, creator: Uuid, name: &str) -> Uuid {
    DbBackend::new(pool.clone(), ProfileId::from(creator))
        .create_cognitive_map(CreateCognitiveMap {
            request: temper_core::types::reconcile::CreateCogmapRequest {
                cogmap_id: None,
                telos_resource_id: None,
                name: name.to_string(),
                telos_title: format!("{name} telos"),
                telos: None,
            },
            origin: Surface::ApiHttp,
        })
        .await
        .expect("genesis a map")
        .value
        .cogmap_id
}

async fn share(pool: &PgPool, by: Uuid, context: Uuid, team: Uuid) -> bool {
    let by = test_support::human_principal_for(pool, by).await;
    context_service::share(
        pool,
        &by,
        context,
        &ShareContextRequest { team_id: team },
        Surface::ApiHttp,
    )
    .await
    .expect("share")
    .shared
}

async fn unshare(pool: &PgPool, by: Uuid, context: Uuid, team: Uuid) -> bool {
    let by = test_support::human_principal_for(pool, by).await;
    context_service::unshare(pool, &by, context, team, Surface::ApiHttp)
        .await
        .expect("unshare")
        .unshared
}

async fn bind(pool: &PgPool, by: Uuid, map: Uuid, team: Uuid) -> bool {
    let by = test_support::human_principal_for(pool, by).await;
    cogmap_service::bind_team(
        pool,
        &by,
        map,
        &BindTeamRequest { team_id: team },
        Surface::ApiHttp,
    )
    .await
    .expect("bind")
    .bound
}

async fn unbind(pool: &PgPool, by: Uuid, map: Uuid, team: Uuid) -> bool {
    let by = test_support::human_principal_for(pool, by).await;
    cogmap_service::unbind_team(pool, &by, map, team, Surface::ApiHttp)
        .await
        .expect("unbind")
        .unbound
}

/// Every share or binding event, oldest first: its payload, its emitter's profile, and whether it is
/// anchored to anything.
async fn recorded(pool: &PgPool) -> Vec<(serde_json::Value, Uuid, bool)> {
    sqlx::query_as(
        "SELECT e.payload, en.profile_id, e.producing_anchor_table IS NOT NULL \
           FROM kb_events e \
           JOIN kb_event_types t ON t.id = e.event_type_id \
           JOIN kb_entities en ON en.id = e.emitter_entity_id \
          WHERE t.name = ANY($1) ORDER BY e.id",
    )
    .bind(REACH.as_slice())
    .fetch_all(pool)
    .await
    .unwrap()
}

fn on(kind: AnchorTable, id: Uuid) -> RefTarget {
    RefTarget { kind, id }
}

/// How many share and binding records `reader` reads on `subject`; `None` when the door answers 404.
async fn reads(pool: &PgPool, reader: Uuid, subject: RefTarget) -> Option<usize> {
    let caller = test_support::human_principal_for(pool, reader).await;
    match admin_ledger_service::list_by_subject(pool, &caller, subject, 50, 0).await {
        Ok(page) => Some(count(&page)),
        Err(ApiError::NotFound(_)) => None,
        Err(other) => panic!("unexpected ledger refusal {other:?}"),
    }
}

/// How many share and binding records `auditor` reads in `actor`'s history.
async fn audits(pool: &PgPool, auditor: Uuid, actor: Uuid) -> usize {
    let caller = test_support::human_principal_for(pool, auditor).await;
    count(
        &admin_ledger_service::list_by_actor(pool, &caller, ProfileId::from(actor), 50, 0)
            .await
            .expect("the actor axis answers"),
    )
}

fn count(page: &[admin_ledger_service::AdminLedgerEntry]) -> usize {
    page.iter()
        .filter(|e| REACH.contains(&e.event_type.as_str()))
        .count()
}

struct Scene {
    pat: Uuid,
    admin: Uuid,
    dst: Uuid,
    plans: Uuid,
    map: Uuid,
}

async fn scene(pool: &PgPool) -> Scene {
    let pat = person(pool, "pat").await;
    let admin = person(pool, "admin").await;
    test_support::approved_admin(pool, admin).await;
    let src = team_owned_by(pool, "src", pat).await;
    Scene {
        pat,
        admin,
        dst: team_owned_by(pool, "dst", pat).await,
        plans: test_support::context::insert_team(pool, src, "plans", "Plans").await,
        map: genesis(pool, pat, "pat-map").await,
    }
}

/// Each of the four acts, by a delegate and by a system admin, records once; repeating it changes
/// nothing and records nothing. The record names the actor, and is the actor's own emission.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn each_act_records_once_and_a_repeat_records_nothing(pool: PgPool) {
    let s = scene(&pool).await;
    // A map bound to a shared team is nobody's personal space, so the admin arm reaches it.
    let keep = team_owned_by(&pool, "keep", s.pat).await;
    assert!(bind(&pool, s.pat, s.map, keep).await);

    for by in [s.pat, s.admin] {
        let before = recorded(&pool).await.len();
        assert!(share(&pool, by, s.plans, s.dst).await);
        assert!(!share(&pool, by, s.plans, s.dst).await);
        assert!(unshare(&pool, by, s.plans, s.dst).await);
        assert!(!unshare(&pool, by, s.plans, s.dst).await);
        assert!(bind(&pool, by, s.map, s.dst).await);
        assert!(!bind(&pool, by, s.map, s.dst).await);
        assert!(unbind(&pool, by, s.map, s.dst).await);
        assert!(!unbind(&pool, by, s.map, s.dst).await);

        let events = recorded(&pool).await.split_off(before);
        let expected = [
            serde_json::json!({"context_id": s.plans, "team_id": s.dst, "act": "shared", "actor": by}),
            serde_json::json!({"context_id": s.plans, "team_id": s.dst, "act": "unshared", "actor": by}),
            serde_json::json!({"cogmap_id": s.map, "team_id": s.dst, "act": "bound", "actor": by}),
            serde_json::json!({"cogmap_id": s.map, "team_id": s.dst, "act": "unbound", "actor": by}),
        ];
        assert_eq!(events.len(), expected.len(), "{events:?}");
        for ((payload, emitter, anchored), want) in events.iter().zip(&expected) {
            assert_eq!(payload, want);
            assert_eq!(*emitter, by, "emitted by the person who acted");
            assert!(!anchored, "NULL-anchored, so no cognition read counts it");
        }
    }
    temper_substrate::payloads::verify_ledger_roundtrip(&pool)
        .await
        .expect("every payload deserializes into its struct");
}

/// The record is emitted under the surface the request came through, not a fixed one.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn the_record_carries_the_requests_own_surface(pool: PgPool) {
    let s = scene(&pool).await;
    let pat = test_support::human_principal_for(&pool, s.pat).await;
    let to = ShareContextRequest { team_id: s.dst };
    context_service::share(&pool, &pat, s.plans, &to, Surface::CliCloud)
        .await
        .unwrap();
    let bind = BindTeamRequest { team_id: s.dst };
    cogmap_service::bind_team(&pool, &pat, s.map, &bind, Surface::Mcp)
        .await
        .unwrap();
    let emitters: Vec<String> = sqlx::query_scalar(
        "SELECT en.name FROM kb_events e \
           JOIN kb_event_types t ON t.id = e.event_type_id \
           JOIN kb_entities en ON en.id = e.emitter_entity_id \
          WHERE t.name = ANY($1) ORDER BY e.id",
    )
    .bind(REACH.as_slice())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        emitters,
        [Surface::CliCloud, Surface::Mcp].map(|x| format!("pat@{}", x.marker()))
    );
}

/// A refused act records nothing.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_refused_act_records_nothing(pool: PgPool) {
    let s = scene(&pool).await;
    let mel = person(&pool, "mel").await;
    test_support::team::add_member(&pool, s.dst, mel, "member").await;
    let as_mel = test_support::human_principal_for(&pool, mel).await;
    context_service::share(
        &pool,
        &as_mel,
        s.plans,
        &ShareContextRequest { team_id: s.dst },
        Surface::ApiHttp,
    )
    .await
    .expect_err("a plain member shares nothing");
    cogmap_service::bind_team(
        &pool,
        &as_mel,
        s.map,
        &BindTeamRequest { team_id: s.dst },
        Surface::ApiHttp,
    )
    .await
    .expect_err("nor binds");
    assert_eq!(recorded(&pool).await.len(), 0);
}

/// Whoever administers either side reads the record on that side, and so does a system admin. A
/// plain member of the team reads none, and a manager of the team alone reads none on the object.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn either_sides_administrators_read_the_record_and_no_one_else(pool: PgPool) {
    let s = scene(&pool).await;
    let dana = person(&pool, "dana").await;
    let mel = person(&pool, "mel").await;
    test_support::team::add_member(&pool, s.dst, dana, "maintainer").await;
    test_support::team::add_member(&pool, s.dst, mel, "member").await;
    share(&pool, s.pat, s.plans, s.dst).await;
    bind(&pool, s.pat, s.map, s.dst).await;

    let team = on(AnchorTable::Teams, s.dst);
    let context = on(AnchorTable::Contexts, s.plans);
    let map = on(AnchorTable::Cogmaps, s.map);
    for (who, reader, expected) in [
        ("pat", s.pat, [Some(2), Some(1), Some(1)]),
        ("admin", s.admin, [Some(2), Some(1), Some(1)]),
        ("dana", dana, [Some(2), None, None]),
        ("mel", mel, [None, None, None]),
    ] {
        let got = [
            reads(&pool, reader, team).await,
            reads(&pool, reader, context).await,
            reads(&pool, reader, map).await,
        ];
        assert_eq!(got, expected, "{who} on team, context, map");
    }
    assert_eq!(audits(&pool, s.admin, s.pat).await, 2);
}

/// The system-admin arm stops at someone else's personal space on every axis: a personal context
/// shared into a team, and a map bound to its person's personal team. Its person reads both, the
/// team's manager reads the share, and an admin who manages the team reads it as its manager.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn the_admin_arm_stops_at_someone_elses_personal_space(pool: PgPool) {
    let s = scene(&pool).await;
    let dana = person(&pool, "dana").await;
    test_support::team::add_member(&pool, s.dst, dana, "maintainer").await;
    let journal = test_support::context::insert_personal(&pool, s.pat, "diary", "Diary").await;
    let pats_team = test_support::profile::personal_team(&pool, s.pat).await;
    share(&pool, s.pat, journal, s.dst).await;
    bind(&pool, s.pat, s.map, pats_team).await;

    let team = on(AnchorTable::Teams, s.dst);
    let personal = on(AnchorTable::Teams, pats_team);
    let context = on(AnchorTable::Contexts, journal);
    let map = on(AnchorTable::Cogmaps, s.map);

    for subject in [team, personal, context, map] {
        assert_eq!(
            reads(&pool, s.admin, subject).await,
            Some(0),
            "the admin arm does not reach {subject:?}"
        );
    }
    assert_eq!(audits(&pool, s.admin, s.pat).await, 0);

    assert_eq!(audits(&pool, s.pat, s.pat).await, 2);
    for subject in [team, personal, context, map] {
        assert_eq!(reads(&pool, s.pat, subject).await, Some(1), "{subject:?}");
    }
    assert_eq!(reads(&pool, dana, team).await, Some(1));

    test_support::team::add_member(&pool, s.dst, s.admin, "maintainer").await;
    assert_eq!(
        reads(&pool, s.admin, team).await,
        Some(1),
        "an admin who manages the team reads as its manager"
    );
}

/// The team side decides alone too: a shared team's context, which is nobody's personal space, shared
/// into Pat's personal team.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_share_into_a_personal_team_is_left_out_for_the_admin(pool: PgPool) {
    let s = scene(&pool).await;
    let pats_team = test_support::profile::personal_team(&pool, s.pat).await;
    share(&pool, s.pat, s.plans, pats_team).await;
    let context = on(AnchorTable::Contexts, s.plans);
    assert_eq!(reads(&pool, s.admin, context).await, Some(0));
    assert_eq!(reads(&pool, s.pat, context).await, Some(1));
}

/// So does the map side. Whose space a map is follows who holds it now: unbound from its only shared
/// team it is Pat's own again, and the records of that binding are left out on the team's page.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn an_unbound_maps_records_are_left_out_for_the_admin(pool: PgPool) {
    let s = scene(&pool).await;
    let team = on(AnchorTable::Teams, s.dst);
    bind(&pool, s.pat, s.map, s.dst).await;
    assert_eq!(reads(&pool, s.admin, team).await, Some(1), "while bound");
    unbind(&pool, s.pat, s.map, s.dst).await;
    assert_eq!(reads(&pool, s.admin, team).await, Some(0));
    assert_eq!(reads(&pool, s.pat, team).await, Some(2));
}

/// A record left out takes no place on the page. The newest record on the team is of Pat's diary, so a
/// page of one still holds the share before it.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_record_left_out_takes_no_place_on_the_page(pool: PgPool) {
    let s = scene(&pool).await;
    let diary = test_support::context::insert_personal(&pool, s.pat, "diary", "Diary").await;
    assert!(share(&pool, s.pat, s.plans, s.dst).await);
    assert!(share(&pool, s.pat, diary, s.dst).await);
    let admin = test_support::human_principal_for(&pool, s.admin).await;
    let team = on(AnchorTable::Teams, s.dst);
    let page = admin_ledger_service::list_by_subject(&pool, &admin, team, 1, 0)
        .await
        .expect("the admin reads the team");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].event_type, "context_share_changed");
    assert_eq!(page[0].payload["context_id"], serde_json::json!(s.plans));
}

/// Holding a manager's role on the root team does not make a system admin its ordinary reader: a
/// personal context shared into it stays left out, as it does for an admin with no role there.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_role_on_the_root_team_does_not_open_personal_space(pool: PgPool) {
    let s = scene(&pool).await;
    let root: Uuid = sqlx::query_scalar("SELECT id FROM kb_teams WHERE slug = 'temper-system'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let journal = test_support::context::insert_personal(&pool, s.pat, "diary", "Diary").await;
    // Only an admin may share into the root team, and only its owner may share the diary.
    test_support::approved_admin(&pool, s.pat).await;
    share(&pool, s.pat, journal, root).await;
    test_support::team::add_member(&pool, root, s.admin, "maintainer").await;
    assert_eq!(
        reads(&pool, s.admin, on(AnchorTable::Teams, root)).await,
        Some(0)
    );
}

/// A system admin may share into the root team, which reaches every profile, and it is recorded.
/// Someone who manages the root without being an admin may not (`TwoSidedAuthority`).
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_system_admin_may_share_into_the_root_team_and_it_is_recorded(pool: PgPool) {
    let s = scene(&pool).await;
    let root: Uuid = sqlx::query_scalar("SELECT id FROM kb_teams WHERE slug = 'temper-system'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let before = recorded(&pool).await.len();
    assert!(share(&pool, s.admin, s.plans, root).await);
    let events = recorded(&pool).await.split_off(before);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0["team_id"], serde_json::json!(root));
    assert_eq!(events[0].0["actor"], serde_json::json!(s.admin));
}
