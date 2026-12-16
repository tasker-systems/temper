#![cfg(feature = "test-db")]
//! Listing a context's team shares (GitHub #1522, the read half): `GET /api/contexts/{id}/teams`
//! and MCP `context_read` view `shares` answer the teams a context is shared into, to whoever may
//! share or unshare it, and a not-found to everyone else; `team show` names the contexts shared
//! into a team to its managers.
//!
//! The actors: the app principal owns a personal context and owns team T, so it administers the
//! context and manages T (the share gate's delegated arm). A second person is a plain member of T,
//! so they READ the context through the share but may not change it. A third person has no
//! relationship to either.

mod common;

use reqwest::StatusCode;
use rmcp::model::{CallToolResult, ErrorCode};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use temper_core::types::context::ShareContextRequest;
use temper_core::types::team::{AddMemberRequest, TeamCreateRequest, TeamRole};
use temper_mcp::tools::contexts::context_read;

fn input<T: for<'de> Deserialize<'de>>(value: Value) -> T {
    serde_json::from_value(value).expect("input deserializes from its wire shape")
}

fn one_json(res: &CallToolResult) -> Value {
    let text = res.content[0].as_text().expect("a text part").text.clone();
    serde_json::from_str(&text).expect("the part is the tool's JSON response")
}

async fn provision(app: &common::E2eTestApp, token: &str) -> Uuid {
    let resp = app
        .reqwest_client
        .get(app.url("/api/profile"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("preflight");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.expect("json");
    let id: Uuid = body["id"].as_str().expect("id").parse().expect("uuid");
    common::approve(&app.pool, id).await;
    id
}

async fn get(app: &common::E2eTestApp, token: &str, path: &str) -> (StatusCode, Value) {
    let resp = app
        .reqwest_client
        .get(app.url(path))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("request");
    let status = resp.status();
    let body = resp.json().await.unwrap_or(Value::Null);
    (status, body)
}

async fn ledger_len(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM kb_events")
        .fetch_one(pool)
        .await
        .expect("count events")
}

/// FAILS IF the list route or the MCP view is missing, if the sharing authority's list is not
/// exactly `[T]`, or if a caller without that authority — a member who reads the context through
/// the share, or a stranger — is answered anything but the not-found a missing context gets, on
/// either door, or leaves a ledger record by asking.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn the_sharing_authority_lists_the_shares_and_everyone_else_gets_not_found(
    pool: sqlx::PgPool,
) {
    let app = common::setup_relay(pool.clone()).await;
    let _owner = provision(&app, &app.token).await;
    let member_token = common::generate_second_user_jwt();
    let member = provision(&app, &member_token).await;
    let stranger_token = common::generate_third_user_jwt();
    provision(&app, &stranger_token).await;

    let context = app
        .client
        .contexts()
        .create("shares-listed", None)
        .await
        .expect("owner creates a personal context");
    let context_id = *context.id;
    let team = app
        .client
        .teams()
        .create(&TeamCreateRequest {
            slug: "shares-listed-team".to_owned(),
            name: None,
            parent: None,
            parents: None,
            auto_join_role: None,
        })
        .await
        .expect("owner creates team T");
    app.client
        .teams()
        .add_member(
            team.id,
            &AddMemberRequest {
                profile_id: member,
                role: TeamRole::Member,
            },
        )
        .await
        .expect("owner adds the member to T");

    let path = format!("/api/contexts/{context_id}/teams");

    // Before any share: the authority's list is empty, not refused.
    let (status, body) = get(&app, &app.token, &path).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([]), "nothing is shared yet");

    app.client
        .contexts()
        .share_team(context_id, &ShareContextRequest { team_id: team.id })
        .await
        .expect("owner shares the context into T");

    // The authority reads [T], by id and slug.
    let (status, body) = get(&app, &app.token, &path).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!([{ "team_id": team.id, "team_slug": "shares-listed-team" }]),
        "the sharing authority lists exactly the team it shared into"
    );

    // The member reads the context through the share, so the refusal is not hiding a context they
    // cannot see: it is the authority they lack.
    let (status, _) = get(&app, &member_token, &format!("/api/contexts/{context_id}")).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the member reads the shared context"
    );

    // The not-found a missing context gets, byte for byte.
    let (missing_status, missing_body) = get(
        &app,
        &app.token,
        &format!("/api/contexts/{}/teams", Uuid::now_v7()),
    )
    .await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND, "{missing_body}");

    let before = ledger_len(&pool).await;
    let (status, _) = get(&app, &app.token, &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        ledger_len(&pool).await,
        before,
        "an admitted read leaves no ledger record"
    );
    for (who, token) in [("member", &member_token), ("stranger", &stranger_token)] {
        let (status, body) = get(&app, token, &path).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{who} without share authority is refused as not-found, never 403: {body}"
        );
        assert_eq!(
            body, missing_body,
            "{who}'s refusal is indistinguishable from a missing context"
        );
    }

    // The MCP door: the same read, the same gate.
    let svc = app.mcp_relay_service().await;
    let listed = one_json(
        &context_read(
            &svc,
            &app.relay_parts_for(&app.token),
            input(json!({ "view": "shares", "id": context_id })),
        )
        .await
        .expect("the authority lists over MCP"),
    );
    assert_eq!(
        listed,
        json!([{ "team_id": team.id, "team_slug": "shares-listed-team" }])
    );
    let missing_over_mcp = context_read(
        &svc,
        &app.relay_parts_for(&app.token),
        input(json!({ "view": "shares", "id": Uuid::now_v7() })),
    )
    .await
    .expect_err("a missing context is refused over MCP");
    for (who, token) in [("member", &member_token), ("stranger", &stranger_token)] {
        let refused = context_read(
            &svc,
            &app.relay_parts_for(token),
            input(json!({ "view": "shares", "id": context_id })),
        )
        .await
        .expect_err("a caller without share authority is refused over MCP");
        assert_eq!(
            refused.code,
            ErrorCode::INVALID_PARAMS,
            "{who}: {refused:?}"
        );
        assert_eq!(
            refused.message, missing_over_mcp.message,
            "{who}'s MCP refusal is the missing-context refusal"
        );
    }
    assert_eq!(
        ledger_len(&pool).await,
        before,
        "a refused read leaves no ledger record"
    );
}

/// FAILS IF `team show` stops naming the contexts shared into a team to its manager, or names them
/// to a plain member.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn team_detail_names_the_shared_contexts_to_its_managers_only(pool: sqlx::PgPool) {
    let app = common::setup(pool.clone()).await;
    provision(&app, &app.token).await;
    let member_token = common::generate_second_user_jwt();
    let member = provision(&app, &member_token).await;

    let context = app
        .client
        .contexts()
        .create("shared-into-team", None)
        .await
        .expect("owner creates a context");
    let team = app
        .client
        .teams()
        .create(&TeamCreateRequest {
            slug: "receiving-team".to_owned(),
            name: None,
            parent: None,
            parents: None,
            auto_join_role: None,
        })
        .await
        .expect("owner creates team T");
    app.client
        .teams()
        .add_member(
            team.id,
            &AddMemberRequest {
                profile_id: member,
                role: TeamRole::Member,
            },
        )
        .await
        .expect("owner adds the member");
    app.client
        .contexts()
        .share_team(*context.id, &ShareContextRequest { team_id: team.id })
        .await
        .expect("owner shares the context into T");

    let path = format!("/api/teams/{}", team.id);
    let (status, detail) = get(&app, &app.token, &path).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let shared = detail["shared_contexts"]
        .as_array()
        .unwrap_or_else(|| panic!("the manager's detail carries shared_contexts: {detail}"));
    assert_eq!(shared.len(), 1, "{detail}");
    assert_eq!(shared[0]["context_id"], json!(*context.id));
    assert_eq!(shared[0]["name"], "shared-into-team");
    assert!(
        shared[0]["context_ref"]
            .as_str()
            .is_some_and(|r| r.ends_with("/shared-into-team")),
        "{detail}"
    );

    let (status, detail) = get(&app, &member_token, &path).await;
    assert_eq!(status, StatusCode::OK, "the member reads the team");
    assert_eq!(
        detail["shared_contexts"],
        json!([]),
        "a plain member is not shown the team's shared contexts: {detail}"
    );
}

/// A system admin who is not on the team reads its shared contexts, but not another person's
/// personal context among them: the admin arm stops at personal space, as it does on the context's
/// own share list, while the team's manager (who reads every context shared into the team) sees all.
///
/// FAILS IF a system admin outside the team is shown someone else's personal context on the
/// team's detail, or stops being shown a team-owned one.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_system_admin_is_not_shown_another_persons_personal_context_on_a_team(
    pool: sqlx::PgPool,
) {
    let app = common::setup(pool.clone()).await;
    provision(&app, &app.token).await;
    let admin_token = common::generate_third_user_jwt();
    let admin = provision(&app, &admin_token).await;
    common::approved_admin(&pool, admin).await;

    let team = app
        .client
        .teams()
        .create(&TeamCreateRequest {
            slug: "admin-view-team".to_owned(),
            name: None,
            parent: None,
            parents: None,
            auto_join_role: None,
        })
        .await
        .expect("owner creates team T");
    let personal = app
        .client
        .contexts()
        .create("owner-personal", None)
        .await
        .expect("owner creates a personal context");
    let team_owned = app
        .client
        .contexts()
        .create(
            "team-owned",
            Some(temper_core::context_ref::ContextOwnerRef::Team(
                "admin-view-team".to_owned(),
            )),
        )
        .await
        .expect("owner creates a context owned by T");
    for id in [*personal.id, *team_owned.id] {
        app.client
            .contexts()
            .share_team(id, &ShareContextRequest { team_id: team.id })
            .await
            .expect("owner shares the context into T");
    }

    let path = format!("/api/teams/{}", team.id);
    let ids = |detail: &Value| -> Vec<Value> {
        detail["shared_contexts"]
            .as_array()
            .unwrap_or_else(|| panic!("detail carries shared_contexts: {detail}"))
            .iter()
            .map(|c| c["context_id"].clone())
            .collect()
    };

    let (status, detail) = get(&app, &app.token, &path).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let mut manager_sees = ids(&detail);
    manager_sees.sort_by_key(|v| v.to_string());
    let mut both = vec![json!(*personal.id), json!(*team_owned.id)];
    both.sort_by_key(|v| v.to_string());
    assert_eq!(manager_sees, both, "the manager sees every shared context");

    let (status, detail) = get(&app, &admin_token, &path).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a system admin reads the team: {detail}"
    );
    assert_eq!(
        ids(&detail),
        vec![json!(*team_owned.id)],
        "a system admin outside the team sees the team-owned context, not the person's own"
    );
}

/// A machine principal is refused the share list at the route on both doors, as it is share and
/// unshare: the principal-class 403, which names no context, and not the gate's 404. The machine is
/// seated on the team that owns the context.
///
/// FAILS IF the list route admits a machine principal, or the MCP view turns the route's refusal
/// into an internal fault.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_machine_is_refused_the_share_list(pool: sqlx::PgPool) {
    let app = common::setup_relay(pool.clone()).await;
    let m = common::register_team_machine(&app, "shares-list-agent", "member").await;
    let refusal = temper_services::auth::MACHINE_PRINCIPAL_REFUSAL;

    let resp = app
        .reqwest_client
        .get(app.url(&format!("/api/contexts/{}/teams", m.context)))
        .header("Authorization", format!("Bearer {}", m.token))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = resp.text().await.expect("body");
    assert!(body.contains(refusal), "{body}");

    let svc = app.mcp_relay_service().await;
    let err = context_read(
        &svc,
        &app.relay_parts_for(&m.token),
        input(json!({ "view": "shares", "id": m.context })),
    )
    .await
    .expect_err("a machine is refused over MCP");
    assert_eq!(err.code, ErrorCode::INVALID_REQUEST, "{err:?}");
    assert!(err.message.ends_with(refusal), "{err:?}");
}

/// The not-found a person gets for a context id that does not exist, from the list route.
async fn missing_refusal(app: &common::E2eTestApp, token: &str) -> Value {
    let (status, body) = get(
        app,
        token,
        &format!("/api/contexts/{}/teams", Uuid::now_v7()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    body
}

/// A context owned by a team: the team's owner and a maintainer administer it and list its shares;
/// a plain member of the owning team reads the context but is refused as for a missing one.
///
/// FAILS IF the owning-team manager arm (`can_manage`, direct role) stops admitting a maintainer,
/// or widens to a plain member, on either door.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_team_owned_contexts_managers_list_its_shares_and_a_plain_member_is_refused(
    pool: sqlx::PgPool,
) {
    let app = common::setup_relay(pool.clone()).await;
    provision(&app, &app.token).await;
    let member_token = common::generate_second_user_jwt();
    let member = provision(&app, &member_token).await;
    let maintainer_token = common::generate_third_user_jwt();
    let maintainer = provision(&app, &maintainer_token).await;

    let owning = app
        .client
        .teams()
        .create(&TeamCreateRequest {
            slug: "owning-team".to_owned(),
            name: None,
            parent: None,
            parents: None,
            auto_join_role: None,
        })
        .await
        .expect("owner creates the owning team");
    for (profile_id, role) in [
        (member, TeamRole::Member),
        (maintainer, TeamRole::Maintainer),
    ] {
        app.client
            .teams()
            .add_member(owning.id, &AddMemberRequest { profile_id, role })
            .await
            .expect("owner seats the member and the maintainer");
    }
    let target = app
        .client
        .teams()
        .create(&TeamCreateRequest {
            slug: "share-target".to_owned(),
            name: None,
            parent: None,
            parents: None,
            auto_join_role: None,
        })
        .await
        .expect("owner creates the target team");
    let context = app
        .client
        .contexts()
        .create(
            "owned-by-team",
            Some(temper_core::context_ref::ContextOwnerRef::Team(
                "owning-team".to_owned(),
            )),
        )
        .await
        .expect("owner creates a team-owned context");
    app.client
        .contexts()
        .share_team(*context.id, &ShareContextRequest { team_id: target.id })
        .await
        .expect("owner shares it into the target team");

    let path = format!("/api/contexts/{}/teams", *context.id);
    let expected = json!([{ "team_id": target.id, "team_slug": "share-target" }]);
    for (who, token) in [("owner", &app.token), ("maintainer", &maintainer_token)] {
        let (status, body) = get(&app, token, &path).await;
        assert_eq!(status, StatusCode::OK, "{who}: {body}");
        assert_eq!(body, expected, "{who} lists the share");
    }

    let (status, _) = get(
        &app,
        &member_token,
        &format!("/api/contexts/{}", *context.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the plain member reads the context");
    let (status, body) = get(&app, &member_token, &path).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, missing_refusal(&app, &member_token).await);

    let svc = app.mcp_relay_service().await;
    let listed = one_json(
        &context_read(
            &svc,
            &app.relay_parts_for(&maintainer_token),
            input(json!({ "view": "shares", "id": *context.id })),
        )
        .await
        .expect("the maintainer lists over MCP"),
    );
    assert_eq!(listed, expected);
    let refused = context_read(
        &svc,
        &app.relay_parts_for(&member_token),
        input(json!({ "view": "shares", "id": *context.id })),
    )
    .await
    .expect_err("the plain member is refused over MCP");
    assert_eq!(refused.code, ErrorCode::INVALID_PARAMS, "{refused:?}");
}

/// A system admin outside the context's owning team lists a team-owned context's shares, is
/// stopped at another person's personal context with the personal-space 403 share and unshare
/// give there, and is refused on an id that does not exist rather than told it is shared into
/// nothing, on both doors.
///
/// FAILS IF the admin arm stops admitting a team-owned context, starts reaching someone else's
/// personal context, renders that stop as anything but the shared personal-space sentence, or
/// admits an id with no context behind it.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_system_admin_lists_a_team_owned_context_but_not_a_personal_or_missing_one(
    pool: sqlx::PgPool,
) {
    let app = common::setup_relay(pool.clone()).await;
    let owner = provision(&app, &app.token).await;
    let owner_handle: String = sqlx::query_scalar("SELECT handle FROM kb_profiles WHERE id = $1")
        .bind(owner)
        .fetch_one(&pool)
        .await
        .expect("the owner has a handle");
    let stopped = format!(
        "this context is @{owner_handle}'s personal space; the admin arm does not reach it"
    );
    let admin_token = common::generate_third_user_jwt();
    let admin = provision(&app, &admin_token).await;
    common::approved_admin(&pool, admin).await;

    let target = app
        .client
        .teams()
        .create(&TeamCreateRequest {
            slug: "admin-arm-team".to_owned(),
            name: None,
            parent: None,
            parents: None,
            auto_join_role: None,
        })
        .await
        .expect("owner creates team T");
    let team_owned = app
        .client
        .contexts()
        .create(
            "admin-arm-team-owned",
            Some(temper_core::context_ref::ContextOwnerRef::Team(
                "admin-arm-team".to_owned(),
            )),
        )
        .await
        .expect("owner creates a context owned by T");
    let personal = app
        .client
        .contexts()
        .create("admin-arm-personal", None)
        .await
        .expect("owner creates a personal context");
    for id in [*team_owned.id, *personal.id] {
        app.client
            .contexts()
            .share_team(id, &ShareContextRequest { team_id: target.id })
            .await
            .expect("owner shares it into T");
    }

    // The admin does not read the team-owned context: admission is the admin arm's alone.
    let (status, _) = get(
        &app,
        &admin_token,
        &format!("/api/contexts/{}", *team_owned.id),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the admin does not read it");

    let (status, body) = get(
        &app,
        &admin_token,
        &format!("/api/contexts/{}/teams", *team_owned.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!([{ "team_id": target.id, "team_slug": "admin-arm-team" }])
    );

    let missing = Uuid::now_v7();
    let (status, missing_body) = get(
        &app,
        &admin_token,
        &format!("/api/contexts/{missing}/teams"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a missing id is refused, not answered as shared into nothing: {missing_body}"
    );

    let (status, body) = get(
        &app,
        &admin_token,
        &format!("/api/contexts/{}/teams", *personal.id),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"]["code"],
        temper_core::error::FORBIDDEN_DETAIL_CODE,
        "{body}"
    );
    assert_eq!(
        body["error"]["message"], stopped,
        "another person's personal context answers the shared personal-space sentence"
    );

    let svc = app.mcp_relay_service().await;
    let parts = app.relay_parts_for(&admin_token);
    let listed = one_json(
        &context_read(
            &svc,
            &parts,
            input(json!({ "view": "shares", "id": *team_owned.id })),
        )
        .await
        .expect("the admin lists over MCP"),
    );
    assert_eq!(
        listed,
        json!([{ "team_id": target.id, "team_slug": "admin-arm-team" }])
    );
    let missing_over_mcp = context_read(
        &svc,
        &parts,
        input(json!({ "view": "shares", "id": missing })),
    )
    .await
    .expect_err("a missing id is refused over MCP");
    assert_eq!(missing_over_mcp.code, ErrorCode::INVALID_PARAMS);
    let personal_over_mcp = context_read(
        &svc,
        &parts,
        input(json!({ "view": "shares", "id": *personal.id })),
    )
    .await
    .expect_err("another person's personal context is refused over MCP");
    assert_eq!(
        personal_over_mcp.code,
        ErrorCode::INVALID_REQUEST,
        "{personal_over_mcp:?}"
    );
    assert_eq!(
        personal_over_mcp.message,
        format!("context_read shares: {stopped}")
    );
}
