#![allow(dead_code)]
//! Shared test helpers for temper-api integration tests.
//!
//! Provides `TestApp` — a running server bound to a random port, backed by
//! an isolated per-test database (via `#[sqlx::test]`) — and JWT generation
//! utilities signed with the local RSA test key pair.

pub mod fixtures;

use std::net::SocketAddr;

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::net::TcpListener;

use temper_api::create_app;
use temper_services::{
    auth_config::{AuthConfig, AuthMode},
    config::ApiConfig,
    state::{AppState, JwksKeyStore},
};
use uuid::Uuid;

/// Seeds a bare profile with no access to anything. Returns its id.
///
/// A random UUIDv7 handle keeps concurrent `#[sqlx::test]` databases collision-free even
/// though each already runs against its own isolated schema.
pub async fn seed_profile(pool: &PgPool, handle: &str) -> Uuid {
    let id = Uuid::now_v7();
    let unique = format!("{handle}-{id}");
    sqlx::query(
        "INSERT INTO kb_profiles (id, handle, display_name, email) VALUES ($1, $2, $3, $4)",
    )
    .bind(id)
    .bind(&unique)
    .bind(handle)
    .bind(format!("{unique}@test.com"))
    .execute(pool)
    .await
    .expect("insert profile");
    id
}

/// Seeds a profile-owned context holding one `goal` and `n` `task` resources, each linked
/// `goal --parent_of--> task` (edge_kind `contains`, homed in the context). Returns
/// `(profile_id, context_id, goal_id)`.
///
/// A profile-owned context makes every seeded resource visible to the profile (via
/// `kb_resource_homes.owner_profile_id`) AND makes the context's edges readable (via
/// `anchor_readable_by_profile`'s personal-context clause), so the seed satisfies the full
/// canonical edge-visibility predicate. Mirrors `scripts/seed-graph-fixtures.sql` but built
/// programmatically so tests can vary `n`.
pub async fn seed_context_with_goal_and_tasks(pool: &PgPool, n: usize) -> (Uuid, Uuid, Uuid) {
    let (profile, ctx, event) = seed_context_scaffold(pool).await;
    let goal = seed_resource(pool, ctx, profile, event, "Goal", "goal").await;

    for i in 0..n {
        let task = seed_resource(pool, ctx, profile, event, &format!("Task {i}"), "task").await;
        seed_contains_edge(pool, goal, task, ctx, event).await;
    }

    (profile, ctx, goal)
}

/// Seeds a profile-owned context holding a two-hop containment chain:
/// `goal --parent_of--> task --parent_of--> session`. Returns
/// `(profile_id, context_id, session_id)`.
///
/// The session sits two hops from the goal, so it is *contained* at container-walk depth 2 and
/// *residual* at depth 1. That difference is what makes the walk depth observable: any read
/// that resolves a bucket at a different depth than the panorama displayed it returns a
/// different set.
pub async fn seed_context_with_two_hop_session(pool: &PgPool) -> (Uuid, Uuid, Uuid) {
    let (profile, ctx, event) = seed_context_scaffold(pool).await;
    let session = seed_two_hop_chain(pool, profile, ctx, event).await;
    (profile, ctx, session)
}

/// Plant the `goal --> task --> session` chain into an *existing* context. Returns the session id.
///
/// Split out from [`seed_context_with_two_hop_session`] so a handler test can plant the chain in
/// a context owned by a **JWT-reachable** profile (`fixtures::create_test_profile_with_context`),
/// which [`seed_profile`] alone does not provision — it inserts no `kb_profile_auth_links` row,
/// so a token minted for it never resolves.
pub async fn seed_two_hop_chain_in(pool: &PgPool, profile: Uuid, ctx: Uuid) -> Uuid {
    let event = seed_genesis_event(pool, profile, ctx).await;
    seed_two_hop_chain(pool, profile, ctx, event).await
}

async fn seed_two_hop_chain(pool: &PgPool, profile: Uuid, ctx: Uuid, event: Uuid) -> Uuid {
    let goal = seed_resource(pool, ctx, profile, event, "Goal", "goal").await;
    let task = seed_resource(pool, ctx, profile, event, "Task", "task").await;
    let session = seed_resource(pool, ctx, profile, event, "Session", "session").await;

    seed_contains_edge(pool, goal, task, ctx, event).await;
    seed_contains_edge(pool, task, session, ctx, event).await;

    session
}

/// The profile + context + genesis event every context seed needs. Returns
/// `(profile_id, context_id, event_id)`; the event is reused as every `asserted_by`/`last` FK.
async fn seed_context_scaffold(pool: &PgPool) -> (Uuid, Uuid, Uuid) {
    let profile = seed_profile(pool, "owner").await;

    let ctx = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO kb_contexts (id, owner_table, owner_id, slug, name) \
         VALUES ($1, 'kb_profiles', $2, $3, $3)",
    )
    .bind(ctx)
    .bind(profile)
    .bind(format!("ctx-{ctx}"))
    .execute(pool)
    .await
    .expect("insert context");

    let event = seed_genesis_event(pool, profile, ctx).await;
    (profile, ctx, event)
}

/// An emitter entity plus the one genesis event a context's seeded edges hang their
/// `asserted_by_event_id` / `last_event_id` FKs on.
pub async fn seed_genesis_event(pool: &PgPool, profile: Uuid, ctx: Uuid) -> Uuid {
    let entity = Uuid::now_v7();
    sqlx::query("INSERT INTO kb_entities (id, profile_id, name) VALUES ($1, $2, $3)")
        .bind(entity)
        .bind(profile)
        .bind(format!("owner-{entity}@web"))
        .execute(pool)
        .await
        .expect("insert entity");

    let event = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO kb_events \
             (id, event_type_id, emitter_entity_id, producing_anchor_table, producing_anchor_id) \
         SELECT $1, (SELECT id FROM kb_event_types WHERE name = 'relationship_asserted'), \
                $2, 'kb_contexts', $3",
    )
    .bind(event)
    .bind(entity)
    .bind(ctx)
    .execute(pool)
    .await
    .expect("insert genesis event");

    event
}

/// `source --parent_of--> target`: the historical containment spine (edge_kind `contains`,
/// forward), homed in the context. The backfill (20260709000005) rewrites this to `advances`,
/// reversing direction — which is precisely why container walks filter on neither.
pub async fn seed_contains_edge(pool: &PgPool, source: Uuid, target: Uuid, ctx: Uuid, event: Uuid) {
    sqlx::query(
        "INSERT INTO kb_edges \
             (source_table, source_id, target_table, target_id, edge_kind, polarity, label, \
              home_anchor_table, home_anchor_id, asserted_by_event_id, last_event_id) \
         VALUES ('kb_resources', $1, 'kb_resources', $2, 'contains', 'forward', 'parent_of', \
                 'kb_contexts', $3, $4, $4)",
    )
    .bind(source)
    .bind(target)
    .bind(ctx)
    .bind(event)
    .execute(pool)
    .await
    .expect("insert parent_of edge");
}

/// Insert one resource homed in `ctx` (owned + originated by `profile`) carrying a
/// `doc_type` property. Returns the resource id.
pub async fn seed_resource(
    pool: &PgPool,
    ctx: Uuid,
    profile: Uuid,
    event: Uuid,
    title: &str,
    doc_type: &str,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO kb_resources (id, title, origin_uri, is_active) VALUES ($1, $2, $3, true)",
    )
    .bind(id)
    .bind(title)
    .bind(format!("test://{id}"))
    .execute(pool)
    .await
    .expect("insert resource");
    sqlx::query(
        "INSERT INTO kb_resource_homes \
             (resource_id, anchor_table, anchor_id, originator_profile_id, owner_profile_id) \
         VALUES ($1, 'kb_contexts', $2, $3, $3)",
    )
    .bind(id)
    .bind(ctx)
    .bind(profile)
    .execute(pool)
    .await
    .expect("insert home");
    sqlx::query(
        "INSERT INTO kb_properties \
             (owner_table, owner_id, property_key, property_value, asserted_by_event_id, last_event_id) \
         VALUES ('kb_resources', $1, 'doc_type', to_jsonb($2::text), $3, $3)",
    )
    .bind(id)
    .bind(doc_type)
    .bind(event)
    .execute(pool)
    .await
    .expect("insert doc_type property");
    id
}

/// A live test server with its backing pool and HTTP client.
pub struct TestApp {
    pub addr: SocketAddr,
    pub pool: PgPool,
    pub client: reqwest::Client,
}

impl TestApp {
    /// Base URL for the running server (e.g. `http://127.0.0.1:54321`).
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Construct a full URL for the given path (e.g. `/api/health`).
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url(), path)
    }
}

/// The audience this test instance validates. Every test JWT must carry it as its `aud`.
///
/// Before the auth-config work, the fixture set `auth_audience: None`, which set
/// `validate_aud = false` — so these tokens carried no `aud` at all and the suite never exercised
/// audience validation. It does now.
pub const TEST_AUDIENCE: &str = "test-audience";

/// Claim shape used for test JWT encoding.
#[derive(Debug, Serialize, Deserialize)]
struct TestClaims {
    sub: String,
    email: String,
    email_verified: bool,
    iss: String,
    aud: String,
    iat: i64,
    exp: i64,
}

/// Sign a JWT with the test RSA private key (matches Auth0 RS256 production flow).
///
/// The token is valid for 1 hour from `now`, issued by `"test-issuer"`.
pub fn generate_test_jwt(sub: &str, email: &str) -> String {
    generate_test_jwt_with_audience(sub, email, TEST_AUDIENCE)
}

/// Like [`generate_test_jwt`] but the token names `aud` instead of [`TEST_AUDIENCE`].
///
/// The parity seam's witness: a token minted for the MCP surface's RFC 8707 resource
/// audience (`aud = mcp_audience`) must authenticate at the HTTP door exactly as it does
/// at the MCP middleware — same validated bearer token, same authority, either door.
pub fn generate_test_jwt_with_audience(sub: &str, email: &str, aud: &str) -> String {
    let encoding_key = EncodingKey::from_rsa_pem(include_bytes!("test_rsa.key"))
        .expect("Failed to load test RSA private key");

    let now = chrono::Utc::now().timestamp();
    let claims = TestClaims {
        sub: sub.to_string(),
        email: email.to_string(),
        email_verified: true,
        iss: "test-issuer".to_string(),
        aud: aud.to_string(),
        iat: now,
        exp: now + 3600,
    };

    jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &encoding_key)
        .expect("Failed to sign test JWT")
}

/// Claim shape of an Auth0 `client_credentials` token — a machine's.
#[derive(Debug, Serialize, Deserialize)]
struct MachineTestClaims {
    sub: String,
    azp: String,
    gty: String,
    iss: String,
    aud: String,
    iat: i64,
    exp: i64,
}

/// Sign a machine JWT with the test RSA private key, valid for 1 hour. The claim shape mirrors the
/// e2e suite's `generate_machine_jwt`, which mirrors the real `client_credentials` token.
pub fn generate_machine_jwt(client_id: &str) -> String {
    let encoding_key = EncodingKey::from_rsa_pem(include_bytes!("test_rsa.key"))
        .expect("Failed to load test RSA private key");

    let now = chrono::Utc::now().timestamp();
    let claims = MachineTestClaims {
        sub: format!("{client_id}@clients"),
        azp: client_id.to_string(),
        gty: "client-credentials".to_string(),
        iss: "test-issuer".to_string(),
        aud: TEST_AUDIENCE.to_string(),
        iat: now,
        exp: now + 3600,
    };

    jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &encoding_key)
        .expect("Failed to sign machine JWT")
}

/// Sign a JWT that expired 1 hour ago.
pub fn generate_expired_jwt(sub: &str, email: &str) -> String {
    let encoding_key = EncodingKey::from_rsa_pem(include_bytes!("test_rsa.key"))
        .expect("Failed to load test RSA private key");

    let now = chrono::Utc::now().timestamp();
    let claims = TestClaims {
        sub: sub.to_string(),
        email: email.to_string(),
        email_verified: true,
        iss: "test-issuer".to_string(),
        aud: TEST_AUDIENCE.to_string(),
        iat: now - 7200,
        exp: now - 3600,
    };

    jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &encoding_key)
        .expect("Failed to sign expired test JWT")
}

/// Build a `TestApp` from a pool provided by `#[sqlx::test]`.
///
/// The pool already points at an isolated per-test database with migrations
/// applied. We seed fixtures and start the Axum server on a random port.
pub async fn setup_test_app(pool: PgPool) -> TestApp {
    // Seed test data into the isolated database.
    fixtures::clean_and_seed(&pool).await;

    // Build AppState with a static test key.
    let decoding_key = jsonwebtoken::DecodingKey::from_rsa_pem(include_bytes!("test_rsa.pub"))
        .expect("Failed to load test RSA public key");
    let jwks_store = JwksKeyStore::with_static_key(decoding_key, Algorithm::RS256);

    let config = ApiConfig {
        database_url: "unused".to_string(),
        auth: AuthConfig {
            issuer: "test-issuer".to_string(),
            jwks_url: "unused".to_string(),
            audience: TEST_AUDIENCE.to_string(),
            mcp_audience: TEST_AUDIENCE.to_string(),
            mode: AuthMode::ExternalIdp,
            retired_issuers: Vec::new(),
        },
        auth_provider_name: "test-provider".to_string(),
        cors_origins: vec![],
        port: 0,
        enable_swagger: false,
        internal_reconcile_secret: None,
        embed_dispatch_secret: None,
        cron_host: None,
        sensitivity_sweep_salt: None,
        sensitivity_sweep_enabled: false,
        mcp_service_secret: None,
        vercel_connect: None,
        github_webhook_secret: None,
        slack_link: None,
        slack_mint_secret: None,
        rate_limit: None,
        blob: None,
        blob_disabled_by_policy: false,
    };

    let state = AppState::new(pool.clone(), jwks_store, config);
    let app = create_app(state);

    // Bind to any available port.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind test listener");
    let addr = listener.local_addr().expect("Failed to get local addr");

    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("Test server failed");
    });

    TestApp {
        addr,
        pool,
        client: reqwest::Client::new(),
    }
}

/// Like [`setup_test_app`] but lets the caller replace pieces of the built `AppState` before the
/// router is constructed — the seam a transport test needs to install a broker.
///
/// Distinct from [`setup_test_app_with_config`]: `vercel_connect` config selects the *real* Vercel
/// adapter pointed at the *live* JWKS, which no test may reach. What a test needs is the same
/// adapter with a static key, or a fake — both of which are values, not config.
pub async fn setup_test_app_with_state(
    pool: PgPool,
    configure: impl FnOnce(&mut AppState),
) -> TestApp {
    fixtures::clean_and_seed(&pool).await;

    let decoding_key = jsonwebtoken::DecodingKey::from_rsa_pem(include_bytes!("test_rsa.pub"))
        .expect("Failed to load test RSA public key");
    let jwks_store = JwksKeyStore::with_static_key(decoding_key, Algorithm::RS256);

    let config = ApiConfig {
        database_url: "unused".to_string(),
        auth: AuthConfig {
            issuer: "test-issuer".to_string(),
            jwks_url: "unused".to_string(),
            audience: TEST_AUDIENCE.to_string(),
            mcp_audience: TEST_AUDIENCE.to_string(),
            mode: AuthMode::ExternalIdp,
            retired_issuers: Vec::new(),
        },
        auth_provider_name: "test-provider".to_string(),
        cors_origins: vec![],
        port: 0,
        enable_swagger: false,
        internal_reconcile_secret: None,
        embed_dispatch_secret: None,
        cron_host: None,
        sensitivity_sweep_salt: None,
        sensitivity_sweep_enabled: false,
        mcp_service_secret: None,
        vercel_connect: None,
        github_webhook_secret: None,
        slack_link: None,
        slack_mint_secret: None,
        rate_limit: None,
        blob: None,
        blob_disabled_by_policy: false,
    };

    let mut state = AppState::new(pool.clone(), jwks_store, config);
    configure(&mut state);
    let app = create_app(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind test listener");
    let addr = listener.local_addr().expect("Failed to get local addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("Test server failed");
    });

    TestApp {
        addr,
        pool,
        client: reqwest::Client::new(),
    }
}

/// Build a test `AppState` from a pool, letting the caller mutate the `ApiConfig` before
/// the state is built — the same seam [`setup_test_app_with_config`] uses, for tests that
/// want the **router itself** (via `create_app`) rather than a listening server: the
/// in-process door test hands it to temper-client's `Router::oneshot` transport.
pub async fn test_state_with_config(
    pool: PgPool,
    configure: impl FnOnce(&mut ApiConfig),
) -> AppState {
    fixtures::clean_and_seed(&pool).await;

    let decoding_key = jsonwebtoken::DecodingKey::from_rsa_pem(include_bytes!("test_rsa.pub"))
        .expect("Failed to load test RSA public key");
    let jwks_store = JwksKeyStore::with_static_key(decoding_key, Algorithm::RS256);

    let mut config = ApiConfig {
        database_url: "unused".to_string(),
        auth: AuthConfig {
            issuer: "test-issuer".to_string(),
            jwks_url: "unused".to_string(),
            audience: TEST_AUDIENCE.to_string(),
            mcp_audience: TEST_AUDIENCE.to_string(),
            mode: AuthMode::ExternalIdp,
            retired_issuers: Vec::new(),
        },
        auth_provider_name: "test-provider".to_string(),
        cors_origins: vec![],
        port: 0,
        enable_swagger: false,
        internal_reconcile_secret: None,
        embed_dispatch_secret: None,
        cron_host: None,
        sensitivity_sweep_salt: None,
        sensitivity_sweep_enabled: false,
        mcp_service_secret: None,
        vercel_connect: None,
        github_webhook_secret: None,
        slack_link: None,
        slack_mint_secret: None,
        rate_limit: None,
        blob: None,
        blob_disabled_by_policy: false,
    };
    configure(&mut config);

    AppState::new(pool, jwks_store, config)
}

/// Like [`setup_test_app`] but lets the caller mutate the `ApiConfig` before the app is built
/// (e.g. to set `internal_reconcile_secret` / `auth_provider_name` for a specific test).
pub async fn setup_test_app_with_config(
    pool: PgPool,
    configure: impl FnOnce(&mut ApiConfig),
) -> TestApp {
    let state = test_state_with_config(pool.clone(), configure).await;
    let app = create_app(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind test listener");
    let addr = listener.local_addr().expect("Failed to get local addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("Test server failed");
    });

    TestApp {
        addr,
        pool,
        client: reqwest::Client::new(),
    }
}
