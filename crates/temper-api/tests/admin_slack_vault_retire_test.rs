#![cfg(feature = "test-db")]
//! The Slack vault retirement door (`POST /api/admin/slack/vault/retire`) at the wire: a caller who
//! is not a system admin is answered 404 with nothing recorded, and the same caller made an admin
//! reaches the door; and the door holds a run to the deployment's approved endpoints.

mod common;

use serde_json::Value;
use sqlx::PgPool;
use temper_services::services::slack_vault_retire_service::ApprovedRevokeUrls;
use uuid::Uuid;

async fn profile_of_sub(pool: &PgPool, sub: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT profile_id FROM kb_profile_auth_links WHERE auth_provider_user_id = $1",
    )
    .bind(sub)
    .fetch_one(pool)
    .await
    .expect("the provisioned profile")
}

/// FAILS IF a non-admin learns anything but 404 from the door, or the attempt records anything;
/// and, as the bite, if the 404 came from anywhere but the door's gate: the same caller with the
/// gate granted is answered by the door itself.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_non_admin_gets_404_and_nothing_recorded_until_made_an_admin(pool: PgPool) {
    let app = common::setup_test_app(pool).await;
    let token = common::generate_test_jwt("vault-retire-nonadmin", "nonadmin@example.com");
    let resp = app
        .client
        .get(app.url("/api/profile"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("provisioning request");
    assert_eq!(resp.status().as_u16(), 200);
    let profile = profile_of_sub(&app.pool, "vault-retire-nonadmin").await;
    common::fixtures::approve_standing(&app.pool, profile).await;

    let body = serde_json::json!({
        "revoke_url": "https://idp.example.org/oauth/revoke",
        "client_id": "old-client",
        "sealed_before": "2026-12-22T00:00:00Z",
        "execute": true,
    });
    let events_before: i64 = sqlx::query_scalar("SELECT count(*) FROM kb_events")
        .fetch_one(&app.pool)
        .await
        .unwrap();

    let resp = app
        .client
        .post(app.url("/api/admin/slack/vault/retire"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&body)
        .send()
        .await
        .expect("the door answers");
    assert_eq!(resp.status().as_u16(), 404);
    let answer: Value = resp.json().await.expect("the 404 body");
    assert_eq!(answer["error"]["message"], "not found");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM kb_events")
            .fetch_one(&app.pool)
            .await
            .unwrap(),
        events_before,
        "a refused caller appends nothing"
    );

    // The bite: only `is_system_admin` moves, and the door itself answers. This instance has no
    // Slack link configured, so the door's own answer is a 400 naming that.
    temper_services::test_support::grant_governance(&app.pool, profile).await;
    let resp = app
        .client
        .post(app.url("/api/admin/slack/vault/retire"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&body)
        .send()
        .await
        .expect("the door answers again");
    assert_eq!(resp.status().as_u16(), 400);
    let answer: Value = resp.json().await.expect("the 400 body");
    assert!(
        answer["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("Slack linking is not configured")),
        "{answer}"
    );
}

/// FAILS IF the door does not hold a run to the deployment's `SLACK_VAULT_RETIRE_REVOKE_URLS`: with
/// the list unset every run is refused, and with it set only the listed endpoint is answered.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn the_door_reads_the_deployments_approved_endpoints(pool: PgPool) {
    const LISTED: &str = "https://idp.example.org/oauth/revoke";
    for (list, named, status) in [
        ("", LISTED, 400),
        (LISTED, "https://other.example.org/oauth/revoke", 400),
        (LISTED, LISTED, 200),
    ] {
        let app = common::setup_test_app_with_config(pool.clone(), |config| {
            config.slack_link = Some(temper_services::config::SlackLinkConfig {
                client_id: "slack-link-client".to_string(),
                hmac_secret: "link-secret".to_string(),
                public_base_url: "https://temper.example".to_string(),
                vault_key: temper_services::services::grant_crypto::VaultKey::from_base64(
                    "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                )
                .expect("a 32-byte key"),
                retired_vault_keys: Default::default(),
                vault_retire_revoke_urls: ApprovedRevokeUrls::parse(list),
            });
        })
        .await;
        let token = common::generate_test_jwt("vault-retire-admin", "admin@example.com");
        let resp = app
            .client
            .get(app.url("/api/profile"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("provisioning request");
        assert_eq!(resp.status().as_u16(), 200);
        let profile = profile_of_sub(&app.pool, "vault-retire-admin").await;
        temper_services::test_support::approved_admin(&app.pool, profile).await;

        // A dry run: the answer is the same as an executed run's, and no address is contacted.
        let resp = app
            .client
            .post(app.url("/api/admin/slack/vault/retire"))
            .header("Authorization", format!("Bearer {token}"))
            .json(&serde_json::json!({
                "revoke_url": named,
                "client_id": "old-client",
                "sealed_before": "2026-12-22T00:00:00Z",
            }))
            .send()
            .await
            .expect("the door answers");
        assert_eq!(
            resp.status().as_u16(),
            status,
            "list {list:?}, named {named}"
        );
        let answer: Value = resp.json().await.expect("the body");
        if status == 200 {
            assert_eq!(answer["revoke_url"], LISTED);
        } else {
            let message = answer["error"]["message"].as_str().unwrap_or_default();
            assert!(
                message.contains("SLACK_VAULT_RETIRE_REVOKE_URLS"),
                "{answer}"
            );
        }
    }
}
