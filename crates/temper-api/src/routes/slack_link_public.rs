//! The browser-facing Slack link callback — the registered `redirect_uri` — and the answer to the
//! confirmation page it shows.
//!
//! Ungated by design: a browser arrives at it with no bearer and no signature. The GET is
//! authenticated by the PKCE code exchange plus the single-use state nonce it burns, and links
//! nothing. The POST is authenticated by its `Origin` and by the sealed form only that page
//! carries, once. Both render HTML rather than JSON because a human is looking at it.
//! `create_app` only — the internal function never serves a browser. Excluded from the
//! OpenAPI contract entirely.

use axum::routing::get;
use axum::Router;

use crate::handlers;
use temper_services::state::AppState;

pub(super) fn slack_link_public_routes() -> Router<AppState> {
    Router::new().route(
        "/api/auth/slack/callback",
        get(handlers::slack_link::callback).post(handlers::slack_link::confirm),
    )
}
