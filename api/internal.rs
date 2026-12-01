//! Vercel serverless function entry point for temper-api's internal/system surface.
//!
//! Serves ONLY the non-user-auth, infrastructure-invoked routes — the Vercel crons
//! (`routes::embed_internal`, the `CronSecret` tier: the cron host pin and
//! `EMBED_DISPATCH_SECRET`) and the server-to-server internal routes (`/internal/*`,
//! signature-gated). It is a
//! separate Vercel Function from `api/axum.rs` for one reason: Vercel's `maxDuration`
//! is per-function, and the crons' drain passes (the embed drain, region settling) can
//! exceed the 60s public-API ceiling. Isolating them here lets `vercel.json` give this
//! function a longer timeout without letting a public request hang for that window.
//!
//! Same VercelLayer bridge and startup shape as `api/axum.rs`; only the router differs
//! (`create_internal_app` instead of `create_app`).

use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use temper_telemetry::after_response::vercel::AfterResponseLayer;
use tower::ServiceBuilder;
use vercel_runtime::axum::VercelLayer;

use temper_services::config::ApiConfig;
use temper_services::services::{replay_posture_service, slack_grant_vault_service};
use temper_services::state::{AppState, JwksKeyStore};

#[tokio::main]
async fn main() -> Result<(), vercel_runtime::Error> {
    // Name this executable in exported spans before the exporter is built — see api/axum.rs. The
    // internal/system surface shares a Vercel project with the public API and MCP executables, so a
    // distinct code-set name is what tells its embed-cron and `/internal/*` spans apart from theirs
    // (work item 2b).
    temper_telemetry::set_service_name("temper-internal");
    temper_telemetry::init_server_logging();

    // `unwrap_or_else(panic!)` rather than `.expect()`: expect prints Debug, and these errors carry
    // their remedy in Display. An instance that cannot state which audience it validates must not
    // serve traffic.
    let config = ApiConfig::from_env().unwrap_or_else(|e| panic!("refusing to start: {e}"));

    // Bound connection acquisition so a cold Neon compute-resume fails fast rather than hanging the
    // whole serverless invocation window until Vercel kills it. Same rationale as `api/axum.rs`.
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(8))
        .connect(&config.database_url)
        .await
        .expect("Failed to connect to database");

    // Log, once per process, if this database is marked as a replay target or carries a
    // `temper.replaying` default. Never blocks boot; temper-migrate refuses the deploy.
    replay_posture_service::check(&pool).await;

    // Warn loudly, once per process, if the vault key is not the one that sealed the most recent
    // grants. Never blocks boot.
    if let Some(slack) = &config.slack_link {
        slack_grant_vault_service::check_configured_key(&pool, slack).await;
    }

    let jwks_store = JwksKeyStore::new(config.auth.jwks_url.clone());
    let state = AppState::new(pool, jwks_store, config);
    let app = temper_api::create_internal_app(state);

    // `AfterResponseLayer` outside `VercelLayer`, which receives each request's `AppState` and drops
    // it: the outer layer hands the request's span flush to that state's `wait_until`, so the response
    // is sent without waiting on the telemetry backend (`temper_telemetry::after_response`).
    let service = ServiceBuilder::new()
        .layer(AfterResponseLayer)
        .layer(VercelLayer::new())
        .service(app);

    // Named for the service this binary claims above — see the note in `api/axum.rs`.
    tracing::info!("temper-internal: Vercel function initialized");

    vercel_runtime::run(service).await
}
