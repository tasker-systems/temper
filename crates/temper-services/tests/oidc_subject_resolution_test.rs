#![cfg(feature = "test-db")]
//! How a subject signed in through an OpenID Connect upstream resolves, through the federated human
//! door the authorization server's resolve call and every API request share
//! (`auth::resolve_federated_human`).
//!
//! The upstream `sub` arrives unchanged under the deployment's provider tag, and `email_verified`
//! is true only when the upstream asserted it for an allowlisted `sub` prefix. That rule is the
//! authorization server's (`mapIdTokenToClaims` in temper-cloud); these tests pin what the door does
//! with each shape of login it produces:
//!
//! - a `google-oauth2|` member and an `auth0|` member each resolve to their existing profile by
//!   subject, whatever the login says about the email;
//! - an unverified copy of a member's email lands on a new profile, never the member's;
//! - a verified `google-oauth2|` login whose subject has no link yet reconciles to the member who
//!   holds that verified email.

use sqlx::PgPool;
use temper_services::auth;
use uuid::Uuid;

const PROVIDER: &str = "neon_auth";

async fn sign_in(pool: &PgPool, sub: &str, email: &str, email_verified: bool) -> Uuid {
    auth::resolve_federated_human(pool, PROVIDER, sub, email, Some(email_verified))
        .await
        .expect("federated human door")
        .id
}

async fn links(pool: &PgPool, profile: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT auth_provider_user_id FROM kb_profile_auth_links WHERE profile_id = $1 \
          ORDER BY auth_provider_user_id",
    )
    .bind(profile)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// FAILS IF a member's own subject stops resolving to their profile when the login's email is
/// unverified, which is every `auth0|` login through the connector.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_google_and_an_auth0_member_each_resolve_to_their_existing_profile(pool: PgPool) {
    let google = sign_in(&pool, "google-oauth2|g-1", "g@example.test", true).await;
    let auth0 = sign_in(&pool, "auth0|a-1", "a@example.test", true).await;

    assert_eq!(
        sign_in(&pool, "google-oauth2|g-1", "g@example.test", false).await,
        google
    );
    assert_eq!(
        sign_in(&pool, "auth0|a-1", "a@example.test", false).await,
        auth0
    );
    assert_ne!(google, auth0);
}

/// FAILS IF an unverified email captures the profile that holds it.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn an_unverified_copy_of_a_members_email_lands_on_a_new_profile(pool: PgPool) {
    let member = sign_in(&pool, "google-oauth2|g-1", "member@example.test", true).await;

    let copy = sign_in(&pool, "auth0|someone-else", "member@example.test", false).await;
    assert_ne!(
        copy, member,
        "an unverified email reached the member's profile"
    );
    assert_eq!(
        links(&pool, member).await,
        vec!["google-oauth2|g-1".to_owned()]
    );
}

/// FAILS IF a verified login whose subject has no link yet cannot reach the member who holds the
/// verified email, so a member whose link was not carried over signs in as a stranger.
#[sqlx::test(migrator = "temper_services::MIGRATOR")]
async fn a_verified_google_login_without_a_link_reconciles_to_the_member(pool: PgPool) {
    let member = sign_in(&pool, "auth0|legacy-1", "member@example.test", true).await;

    let login = sign_in(&pool, "google-oauth2|g-9", "member@example.test", true).await;
    assert_eq!(login, member);
    assert_eq!(
        links(&pool, member).await,
        vec!["auth0|legacy-1".to_owned(), "google-oauth2|g-9".to_owned()]
    );
}
