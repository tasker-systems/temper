//! The Slack account-link flow. Two audiences.
//!
//! `slack_link_state` is server-to-server (the mention agent, HMAC-gated). `callback` and `confirm`
//! are browser-facing and render HTML, never JSON — a human is looking at it. `callback` finishes
//! the sign-in and asks; `confirm` takes the answer, and is the only thing that links an account.

use axum::body::Bytes;
use axum::extract::{FromRequest, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::Json;
use jsonwebtoken::{decode, TokenData};

use temper_core::types::ids::ProfileId;
use temper_services::auth::{AuthzError, Caller, HumanPrincipal, RawJwtClaims};
use temper_services::error::ApiError;
use temper_services::services::slack_link_confirm_service::PendingLink;
use temper_services::services::slack_link_service::SlackDisplayNames;
use temper_services::services::{
    slack_disconnect_service, slack_link_complete_service, slack_link_service, standing_service,
};
use temper_services::state::{AppState, KeyLookupError};
use temper_services::{link_provider, oauth_client};

#[derive(Debug, serde::Deserialize)]
pub struct SlackLinkStateRequest {
    /// The WHOLE opaque principal from `attributes` — 2-4 segments, never split.
    pub slack_principal_id: String,
    /// What the account is called, for the confirmation page. Optional, field by field.
    #[serde(flatten)]
    pub names: SlackDisplayNames,
}

/// What the mention agent should say to this Slack user.
///
/// A discriminated union, not an `Option`-riddled struct: the two states carry disjoint data
/// (a linked user has a handle and NO authorize URL; an unlinked one the reverse), and a
/// struct with two nullable fields would make "both set" and "neither set" representable —
/// two states that must not exist. The agent mirrors this union in `agent/lib/link.ts`, so
/// both ends are forced to handle both arms.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SlackLinkStateResponse {
    /// A `kb_profile_auth_links` row already binds this principal. Nothing to mint.
    Linked {
        /// The profile's slug. The wire key is `handle` — the word a Slack user understands.
        handle: String,
    },
    /// No link row. This is the only arm that mints an intent.
    Unlinked { authorize_url: String },
}

/// `POST /internal/slack/link-state` — answer "what do I say to this Slack user?"
///
/// The agent's real question per mention is not "mint me a URL" — it is what to say. Asking
/// for a URL unconditionally is what made an already-linked user get re-prompted to link on
/// every single mention, forever, and minted a junk intent row each time. So the endpoint
/// answers the question: **the linked arm mints nothing**.
///
/// Gated by `require_slack_link_signature`. The signature covers THIS call, not the URL the
/// user later clicks: `internal_sig`'s skew window is 30s and a human clicks minutes later,
/// so signing the user-facing URL would force us to loosen a gate that is tight for good
/// reason. What the user receives is the IdP's own authorize URL with an opaque state.
pub async fn slack_link_state(
    State(state): State<AppState>,
    Json(req): Json<SlackLinkStateRequest>,
) -> Result<Json<SlackLinkStateResponse>, ApiError> {
    slack_link_service::validate_slack_principal(&req.slack_principal_id)?;

    let cfg = state
        .config
        .slack_link
        .as_ref()
        .ok_or_else(|| ApiError::Unauthorized("slack link disabled".to_string()))?;

    // The read comes FIRST and short-circuits: an already-linked principal never reaches the
    // mint below. That ordering is the whole fix.
    if let Some(handle) =
        slack_link_service::lookup_linked_handle(&state.pool, &req.slack_principal_id).await?
    {
        return Ok(Json(SlackLinkStateResponse::Linked { handle }));
    }

    let authorize_url = slack_link_service::issue_authorize_url(
        &state.pool,
        &state.config.auth,
        cfg,
        &req.slack_principal_id,
        &req.names,
    )
    .await?;

    Ok(Json(SlackLinkStateResponse::Unlinked { authorize_url }))
}

#[derive(Debug, serde::Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

/// `GET /api/auth/slack/callback` — the registered redirect_uri.
///
/// Finishes the sign-in and shows the confirmation page. It links nothing and stores no grant: only
/// [`confirm`] does. Renders HTML on every path. Never JSON, and never a redirect back to Slack:
/// temper-api holds no Slack credential and knows no channel.
pub async fn callback(State(state): State<AppState>, Query(q): Query<CallbackQuery>) -> Response {
    match run_callback(&state, q).await {
        Ok(ask) => confirm_page(&ask),
        Err(message) => not_connected_page(&message),
    }
}

/// `POST /api/auth/slack/callback` — the person's answer on the confirmation page.
///
/// The same path as the page, so an operator's rule on the callback covers the whole browser half of
/// the flow. Public, like the GET, and authenticated by its `Origin` and what the form carries.
pub async fn confirm(State(state): State<AppState>, request: Request) -> Response {
    match run_confirm(&state, request).await {
        Ok(ConfirmOutcome::Connected { slug }) => connected_page(&slug),
        Ok(ConfirmOutcome::ConnectedPending { slug, reason }) => {
            connected_pending_page(&slug, &reason)
        }
        Ok(ConfirmOutcome::Cancelled) => cancelled_page(),
        Err(NotConfirmed::Refused) => {
            let mut page = not_connected_page(EXPIRED_LINK);
            *page.status_mut() = StatusCode::FORBIDDEN;
            page
        }
        Err(NotConfirmed::AttemptOver) => {
            let mut page = attempt_over_page();
            *page.status_mut() = StatusCode::CONFLICT;
            page
        }
        Err(NotConfirmed::Failed(message)) => not_connected_page(&message),
    }
}

/// Everything the confirmation page says and carries.
struct ConfirmAsk {
    slack_principal_id: String,
    names: SlackDisplayNames,
    /// The email of the login that signed in.
    email: String,
    slug: String,
    display_name: String,
    /// The sealed [`PendingLink`].
    sealed: String,
}

/// The form the confirmation page posts.
#[derive(serde::Deserialize)]
struct ConfirmForm {
    pending: String,
    decision: Decision,
}

#[derive(serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Connect,
    Cancel,
}

/// Why an answer did not complete.
enum NotConfirmed {
    /// Not an answer from this instance's page: another origin or none, a form it did not seal, or
    /// no account linking here. One answer for all of them, so it tells nobody which. The log says.
    Refused,
    /// The page is this instance's own, and its attempt was already answered, has expired, or was
    /// ended by a disconnect. Only a holder of the sealed form gets here. It may well be linked: a
    /// second press of Connect lands here after the first one worked.
    AttemptOver,
    /// The answer counted, and the link still could not be made. A user-actionable sentence.
    Failed(String),
}

/// What an answer did. Both connected shapes mean the identity row and grant are saved; they differ
/// only in whether the human may act *yet*.
enum ConfirmOutcome {
    /// Linked, vaulted, and admitted — the mention agent can act immediately.
    Connected { slug: String },
    /// Linked and vaulted, but the human's principal standing does not admit them yet (the modal
    /// first-link case: every OAuth-provisioned human is born `Denied`). The link is saved and needs
    /// no repeating; the remedy is an admin approval, which `reason` states. This is the page that
    /// ends the born-`Denied` trap — the old flow rendered a bare "Account connected." here and then
    /// failed every mention forever with a re-link prompt that could not help.
    ConnectedPending { slug: String, reason: String },
    /// The person said no. Nothing is linked and the attempt is over.
    Cancelled,
}

/// The page for a link that cannot be honoured: unknown, expired, replayed, a state that is not a
/// minted nonce, or on an instance with no account linking configured. One sentence for all of them, so the page tells nobody which.
const EXPIRED_LINK: &str =
    "That link has expired or was already used. Mention @temper again to get a fresh one.";

/// The sign-in no longer names a profile that may link.
const SIGN_IN_OVER: &str =
    "Your sign-in is no longer valid. Mention @temper again to get a fresh link.";

/// The longest email address shown, in characters: the most an address can have.
const MAX_EMAIL_CHARS: usize = 254;

/// The sign-in half: open the attempt, exchange the code, resolve the profile, and return what to
/// ask. Writes no link and no grant.
///
/// `Profile` has NO `handle` field — it is `slug` (`temper_core::types::profile::Profile::slug`).
/// The `handle` on the team types is a different thing; do not reach for it.
///
/// Every `Err` string here is shown to a human, so none of them may reveal whether a given
/// profile exists.
async fn run_callback(state: &AppState, q: CallbackQuery) -> Result<ConfirmAsk, String> {
    if let Some(err) = q.error {
        // Bounded: this parameter rides the redirect URL, so its length is whatever
        // the caller crafted, not what the IdP sent.
        tracing::warn!(error = %temper_services::error::bounded(&err), "slack link: IdP returned an error");
        return Err("The sign-in was cancelled or refused. Mention @temper again to retry.".into());
    }

    let (Some(code), Some(state_nonce)) = (q.code, q.state) else {
        return Err("That link is incomplete. Mention @temper again to get a fresh one.".into());
    };

    // A state this instance could have minted is a UUID. Anything else is refused here, before the
    // configuration is read and before the database sees it: a state the database cannot take (a
    // NUL byte) would otherwise answer "Something went wrong" on a configured instance and the
    // expired page on an unconfigured one.
    if uuid::Uuid::try_parse(&state_nonce).is_err() {
        tracing::warn!("slack link: rejected (state is not a minted nonce)");
        return Err(EXPIRED_LINK.into());
    }

    // This route is public, so an unconfigured instance answers exactly as an expired link does:
    // the page must not tell an unauthenticated caller how the instance is configured. The cause
    // is the operator's, and goes to the log.
    let cfg = state.config.slack_link.as_ref().ok_or_else(|| {
        tracing::warn!("slack link: rejected (account linking is not configured on this instance)");
        EXPIRED_LINK.to_string()
    })?;
    let provider = link_provider::derive(&state.config.auth, cfg);

    // Single-use + TTL + unguessability, in one atomic open. Unknown, expired and replayed
    // are indistinguishable here BY DESIGN — do not try to tell the user which it was.
    let intent = slack_link_service::consume_intent(&state.pool, &state_nonce)
        .await
        .map_err(|_| "Something went wrong. Mention @temper again to retry.".to_string())?
        .ok_or_else(|| {
            tracing::warn!("slack link: rejected (unknown, expired or replayed state)");
            EXPIRED_LINK.to_string()
        })?;

    let tokens = oauth_client::exchange_code(
        &provider.token_url,
        &provider.client_id,
        &code,
        &intent.code_verifier,
        &provider.redirect_uri,
    )
    .await
    .map_err(|_| "Sign-in could not be completed. Mention @temper again to retry.".to_string())?;

    // LOOKUP-ONLY. Connecting Slack is not a registration route (spec D3).
    let profile = resolve_existing(state, &tokens.access_token)
        .await
        .map_err(|_| {
            "No temper account is linked to this login. Sign in at temperkb.io first, then \
             mention @temper again to connect."
                .to_string()
        })?;

    let sealed = PendingLink {
        state_nonce,
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        access_ttl_secs: tokens.expires_in,
        obtained_at: chrono::Utc::now().timestamp(),
    }
    .seal(&cfg.vault_key);

    Ok(ConfirmAsk {
        slack_principal_id: intent.slack_principal_id,
        names: intent.names,
        email: profile.claims().email.clone(),
        slug: profile.profile().slug.clone(),
        display_name: profile.profile().display_name.clone(),
        sealed,
    })
}

/// Whether the request came from a page on this instance's own public origin.
///
/// Compared with `PUBLIC_BASE_URL`, never with `Host`: the website's reverse proxy forwards the
/// browser's `Origin` unchanged and sends the API's own name as `Host`. The page was reached at
/// `PUBLIC_BASE_URL`, because that is where the identity provider redirects to. A missing `Origin`,
/// an opaque one (`null`) and more than one are all refused.
fn is_from_own_origin(headers: &HeaderMap, public_base_url: &str) -> bool {
    let mut sent = headers.get_all(header::ORIGIN).iter();
    let (Some(origin), None) = (sent.next(), sent.next()) else {
        return false;
    };
    reqwest::Url::parse(public_base_url).is_ok_and(|own| {
        own.origin().is_tuple()
            && origin.as_bytes() == own.origin().ascii_serialization().as_bytes()
    })
}

/// The answer half: the only path that links an account.
///
/// Four things have to hold before anything is written, in this order:
///
/// 1. the form was posted by this instance's own page ([`is_from_own_origin`]);
/// 2. it carries a [`PendingLink`] this instance sealed, which only the browser that was shown the
///    page has;
/// 3. the sign-in still resolves to a profile that may link;
/// 4. the attempt is still waiting ([`slack_link_service::settle_intent`]), which this answer ends in
///    the transaction that writes the link.
///
/// No cookie takes part: the website's reverse proxy forwards none.
async fn run_confirm(state: &AppState, request: Request) -> Result<ConfirmOutcome, NotConfirmed> {
    let refuse = |why: &'static str| {
        tracing::warn!(why, "slack link: answer refused");
        NotConfirmed::Refused
    };

    let cfg = state
        .config
        .slack_link
        .as_ref()
        .ok_or_else(|| refuse("account linking is not configured on this instance"))?;
    if !is_from_own_origin(request.headers(), &cfg.public_base_url) {
        return Err(refuse("Origin is not PUBLIC_BASE_URL's"));
    }
    // Read only now, so a post from anywhere else is refused without waiting for its body.
    let form: ConfirmForm = Bytes::from_request(request, state)
        .await
        .ok()
        .and_then(|b| serde_urlencoded::from_bytes(&b).ok())
        .ok_or_else(|| refuse("malformed form"))?;
    let pending = PendingLink::open(&cfg.vault_key, &form.pending)
        .ok_or_else(|| refuse("not a form this instance sealed"))?;

    let over = || {
        tracing::warn!("slack link: answer refused (already answered, expired or disconnected)");
        NotConfirmed::AttemptOver
    };

    if form.decision == Decision::Cancel {
        slack_link_service::settle_intent(&state.pool, &pending.state_nonce)
            .await
            .map_err(|_| {
                NotConfirmed::Failed("Something went wrong. Mention @temper again to retry.".into())
            })?
            .ok_or_else(over)?;
        if let Some(refresh_token) = &pending.refresh_token {
            // The attempt is already over, so a failure here is the operator's and not the page's.
            if let Err(e) = slack_disconnect_service::revoke_cancelled_grant(
                &state.pool,
                state.config.auth.mode,
                refresh_token,
            )
            .await
            {
                tracing::error!(error = %e, "slack link: revoking a cancelled grant failed");
            }
        }
        tracing::info!("slack link: cancelled by the person asked");
        return Ok(ConfirmOutcome::Cancelled);
    }

    // Verified again rather than trusted from the page: the profile may have been deactivated, or
    // the access token may have expired, while it was open.
    let Ok(profile) = resolve_existing(state, &pending.access_token).await else {
        // The remedy is a fresh link, so this attempt ends here. If it had already ended, say that
        // instead: an earlier answer may have connected the account.
        return Err(
            match slack_link_service::settle_intent(&state.pool, &pending.state_nonce).await {
                Ok(None) => over(),
                _ => NotConfirmed::Failed(SIGN_IN_OVER.into()),
            },
        );
    };

    // Ending the attempt, the identity row and the sealed grant are one write, owned by the service
    // command: it opens the transaction, and this handler renders what it did. Why they are one transaction, and
    // the order the writes run in, are documented on `slack_link_complete_service`.
    let outcome = slack_link_complete_service::complete_link(
        &state.pool,
        &cfg.vault_key,
        state.config.auth.mode,
        &profile,
        &pending.state_nonce,
        slack_link_complete_service::LinkGrant {
            refresh_token: pending.refresh_token.as_deref(),
            access_token: &pending.access_token,
            access_ttl_secs: Some(pending.remaining_access_ttl(chrono::Utc::now().timestamp())),
        },
    )
    .await
    .map_err(|e| {
        NotConfirmed::Failed(match e {
            slack_link_complete_service::CompleteLinkError::Link(_) => {
                "Something went wrong saving the link. Mention @temper again.".into()
            }
            slack_link_complete_service::CompleteLinkError::Grant(_) => {
                "Something went wrong saving your connection. Mention @temper again.".into()
            }
        })
    })?;

    match outcome {
        slack_link_complete_service::CompleteLinkOutcome::Linked => {}
        slack_link_complete_service::CompleteLinkOutcome::AttemptOver => return Err(over()),
        slack_link_complete_service::CompleteLinkOutcome::LinkerErased => {
            tracing::warn!("slack link: refused (the profile was erased while the page was open)");
            return Err(NotConfirmed::Failed(SIGN_IN_OVER.into()));
        }
        slack_link_complete_service::CompleteLinkOutcome::AlreadyLinkedToAnotherProfile => {
            tracing::warn!(
                profile_id = %profile.profile().id,
                "slack link: refused (principal already bound to a different profile)",
            );
            // DELIBERATE, BOUNDED DISCLOSURE. This message admits the principal IS linked, which
            // the generic "no temper account is linked" refusal does not. That is the right
            // trade: the legitimate user needs to understand why their link failed and what to do
            // about it, and collapsing this into the generic message would actively mislead them
            // — they'd be told to sign in at temperkb.io, which would not help. An attacker who
            // stole a link URL learns only that their attack failed. The other profile's handle
            // is NOT named: which account holds it is not theirs to learn.
            return Err(NotConfirmed::Failed(
                "This Slack account is already connected to a different temper account. \
                        Disconnect it there first, then mention @temper again to reconnect."
                    .into(),
            ));
        }
        slack_link_complete_service::CompleteLinkOutcome::NoRefreshToken => {
            // `offline_access` was requested but the IdP returned no refresh token, so acting as
            // the human is impossible and the link was rolled back rather than left inert.
            //
            // THIS ARM MUST NOT RENDER SUCCESS. It used to `warn!` and return `Ok(slug)`, which
            // rendered "Account connected." at a user whose link was inert — they were told the
            // thing worked, then hit an unexplained failure at their next mention, with no reason
            // to suspect the link. Telling them the truth costs one retry; the lie costs a silent
            // dead end. (`tests/e2e/tests/slack_link_test.rs` documented that broken shape.)
            tracing::warn!(
                profile_id = %profile.profile().id,
                "slack link: NO refresh token returned -- link rolled back rather than left inert; \
                 check the link client's offline_access / refresh-token-rotation settings",
            );
            return Err(NotConfirmed::Failed(
                "Your account was verified, but the connection could not be completed — this \
                 instance's sign-in client did not return the credential needed to act on your \
                 behalf. Nothing was saved. Mention @temper again to retry, and tell your temper \
                 administrator if it keeps happening."
                    .into(),
            ));
        }
    }

    tracing::info!(profile_id = %profile.profile().id, "slack link: established and grant vaulted");

    // The link and grant are saved. Whether the human may ACT yet is a separate question, and the
    // page must answer it honestly rather than render a bare success: an OAuth-provisioned human
    // is born `Denied` (D11), and this ungated route lets a `Denied` principal complete the whole
    // flow — so "connected" without qualification is the born-`Denied` trap. Decide it with the same
    // `admit` the mint path uses (a shared predicate, never restated); a read failure collapses to a
    // `NoStanding` refusal, which fails safe to the pending page (the link is saved regardless, and
    // the next mention resolves standing for real).
    let slug = profile.profile().slug.clone();
    match standing_service::admit(&state.pool, ProfileId::from(profile.profile().id)).await {
        Ok(_) => Ok(ConfirmOutcome::Connected { slug }),
        Err(refusal) => {
            tracing::info!(
                profile_id = %profile.profile().id,
                "slack link: established but the principal is not yet admitted — pending page shown",
            );
            Ok(ConfirmOutcome::ConnectedPending {
                slug,
                reason: refusal.reason(),
            })
        }
    }
}

/// Verify the freshly-exchanged access token and resolve the profile it names — **lookup-only**.
///
/// The token arrived over our own back-channel exchange, which is exactly the reasoning that
/// must not be relied on: a token we did not verify is a token we did not authenticate,
/// whatever channel delivered it. So this walks the identical JWKS path as
/// `middleware::auth::require_auth` — same key store, same algorithm-scoped validation, same
/// `decode` — before handing the verified claims to the seam.
///
/// `authenticate_caller_existing_only`, never `authenticate_caller`: the latter auto-provisions
/// a profile, which on a stray click would mint an account and confer auto-join team reach.
/// Linking an existing identity is not a registration route. Its classification is what lets
/// this return a [`HumanPrincipal`]: a machine never links a Slack account.
async fn resolve_existing(
    state: &AppState,
    access_token: &str,
) -> Result<HumanPrincipal, ApiError> {
    let vk = state
        .jwks_store
        .get_decoding_key_for_token(access_token)
        .await
        .map_err(|e| match e {
            // Same split as `middleware::auth::require_auth`, and for the same reason. Lower risk
            // here — this token came from our own back-channel exchange rather than from a caller
            // — but the two walk the identical JWKS path deliberately, and a divergence in how
            // they classify a refusal is how they start answering the same question differently.
            KeyLookupError::UnknownKid(kid) => {
                // Unverified-header value: attacker-chosen length. Bounded.
                tracing::debug!(kid = %temper_services::error::bounded(&kid), "slack link: token names an unpublished kid");
                ApiError::Unauthorized("Invalid or expired token".to_string())
            }
            e => {
                // Debug once the store is failing: it has logged the outage itself.
                if state.jwks_store.is_failing() {
                    tracing::debug!("slack link: JWKS key retrieval failed: {e}");
                } else {
                    tracing::error!("slack link: JWKS key retrieval failed: {e}");
                }
                ApiError::Unauthorized("Authentication service unavailable".to_string())
            }
        })?;

    let issuer = &state.config.auth.issuer;
    let audience = state.config.auth.audience.as_str();
    let validation = state
        .jwks_store
        .validation(issuer, &[audience], vk.algorithm);

    let token_data: TokenData<RawJwtClaims> =
        decode(access_token, &vk.key, &validation).map_err(|e| {
            tracing::debug!("slack link: JWT verification failed: {e}");
            ApiError::Unauthorized("Invalid or expired token".to_string())
        })?;
    let raw = token_data.claims;

    let caller =
        temper_services::auth::authenticate_caller_existing_only(state, &raw, access_token)
            .await
            .map_err(|e| {
                // Every arm collapses to ONE refusal, here and in the caller, so that no page
                // ever reveals whether a profile exists (D3). Mapping the arms to distinct
                // `ApiError`s would only look like it did something: both callers discard
                // this value and render a single fixed sentence. The seam has already logged
                // each reason with the `sub`.
                //
                // The one arm worth distinguishing is `Deactivated`, and what makes it worth it
                // is the log line, not the error — a deactivated profile reaching the link flow
                // is an operator-visible event.
                if let AuthzError::Deactivated { profile_id } = e {
                    tracing::warn!(%profile_id, "slack link: rejected (profile is deactivated)");
                }
                ApiError::Unauthorized("Invalid or expired token".to_string())
            })?;

    // Linking a Slack account vaults a credential grant — a person's act. A login that resolves to
    // a machine profile is refused here, before the page is shown and again before the link
    // transaction opens, with the same single sentence as every other refusal.
    match caller {
        Caller::Human(human) => Ok(human),
        Caller::Machine(machine) => {
            tracing::warn!(
                profile_id = %machine.profile_id(),
                "slack link: rejected (the login resolves to a machine principal)"
            );
            Err(temper_services::auth::machine_principal_refused())
        }
    }
}

// ── Branded callback pages ──────────────────────────────────────────────────────
//
// The human is looking straight at this page, and one of them asks for a decision — it must feel
// like temper, not a bare `<h1>`. The look is ported from the CLI-auth callback pages
// (`temper-client/src/login_page.rs`): obsidian ground, parchment serif, one steel-blue accent,
// the inline threaded-t wordmark. It is NOT imported: temper-api must not depend on
// temper-client (that inverts the server→client direction), and this is a few dozen lines of
// static HTML that rarely change — duplication is the right call over a manufactured dependency.
//
// DELIBERATELY self-contained with NO external asset requests — no font `<link>`, no images. The
// browser hitting this callback may have no route to temper's assets, and the connected/failed
// message must render regardless; the `font-family` fallbacks carry the look offline. (The CLI
// page keeps a Google Fonts `<link>`; here it is dropped on purpose.)

/// The threaded-t brand mark + wordmark, inlined. Geometry lifted from `login_page.rs`.
const BRAND_MARK: &str = r##"<svg width="118" height="24" viewBox="0 0 200 40" xmlns="http://www.w3.org/2000/svg" aria-hidden="true">
  <path d="M 12 6 L 12 34" stroke="#7eb8da" stroke-width="3.5" stroke-linecap="round" fill="none"/>
  <path d="M 4 16 L 20 16 Q 27 16 30 21 Q 33 26 31 32" stroke="#7eb8da" stroke-width="2.6" stroke-linecap="round" fill="none"/>
  <text x="46" y="27" font-family="'JetBrains Mono','Fira Code',monospace" font-size="18" fill="#7eb8da" letter-spacing="0.12em">temper</text>
</svg>"##;

/// Page skeleton. `{{MARK}}`/`{{EYEBROW}}`/`{{HEADING}}`/`{{BODY}}` are filled by [`render`];
/// placeholders (not `format!`) keep the CSS braces intact.
const TEMPLATE: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>temper · Slack</title>
<style>
  :root {
    --obsidian: #0a0a0f;
    --parchment: #e8e4df;
    --chalk: rgba(255, 255, 255, 0.65);
    --temper-blue: #7eb8da;
    --serif: "Source Serif 4", "Source Serif Pro", Georgia, "Times New Roman", serif;
    --mono: "JetBrains Mono", "Fira Code", ui-monospace, monospace;
  }
  * { box-sizing: border-box; }
  html, body { height: 100%; }
  body {
    margin: 0;
    background: var(--obsidian);
    color: var(--parchment);
    font-family: var(--serif);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 2rem;
    -webkit-font-smoothing: antialiased;
    text-rendering: optimizeLegibility;
  }
  .card {
    width: 100%;
    max-width: 30rem;
    border-left: 2px solid rgba(126, 184, 218, 0.25);
    padding-left: 1.9rem;
  }
  .mark { margin-bottom: 1.7rem; line-height: 0; }
  .eyebrow {
    font-family: var(--mono);
    font-size: 0.65rem;
    letter-spacing: 0.2em;
    text-transform: uppercase;
    color: var(--temper-blue);
    margin-bottom: 0.9rem;
  }
  .heading {
    font-family: var(--serif);
    font-weight: 300;
    font-size: clamp(1.7rem, 5vw, 2rem);
    line-height: 1.25;
    margin: 0 0 1.05rem 0;
    color: var(--parchment);
  }
  .heading em { font-style: italic; color: var(--temper-blue); }
  .body {
    font-family: var(--serif);
    font-size: 1rem;
    line-height: 1.75;
    color: var(--chalk);
    margin: 0;
  }
  .body strong { color: var(--parchment); font-weight: 400; }
  .body + .body, .facts + .body, form, form + .body { margin-top: 1.05rem; }
  .facts { margin: 0; font-family: var(--serif); line-height: 1.6; }
  .facts dt { font-family: var(--mono); font-size: 0.7rem; color: var(--chalk); margin-top: 0.8rem; }
  .facts dd { margin: 0; color: var(--parchment); overflow-wrap: anywhere; overflow: hidden; }
  .facts code { font-family: var(--mono); font-size: 0.9rem; }
  .note { font-size: 0.85rem; color: var(--chalk); }
  .warning { border: 1px solid var(--temper-blue); padding: 0.8rem 1rem; color: var(--parchment); }
  button {
    font-family: var(--mono);
    font-size: 0.85rem;
    padding: 0.65rem 1.2rem;
    margin-right: 0.8rem;
    border: 1px solid var(--temper-blue);
    background: transparent;
    color: var(--temper-blue);
    cursor: pointer;
  }
  button.primary { background: var(--temper-blue); color: var(--obsidian); }
</style>
</head>
<body>
  <main class="card">
    <div class="mark">{{MARK}}</div>
    <div class="eyebrow">{{EYEBROW}}</div>
    <h1 class="heading">{{HEADING}}</h1>
    {{BODY}}
  </main>
</body>
</html>"##;

/// The one relaxation of the app-wide content-security policy, and it is one directive wide.
///
/// `apply_base_layers` sets `default-src \'none\'` for both surfaces, which is right for the JSON
/// they answer with and wrong for this page: the template carries an inline `<style>` block, and
/// under the baseline the page renders unstyled. Everything else the baseline forbids stays
/// forbidden — there is no script, no external font, no image fetch (the mark is inline SVG, which
/// is markup rather than a load), and nothing here relaxes those.
///
/// It lives beside the markup it is about rather than in the shared policy so that widening it
/// requires touching this page, and so that the shared policy stays the strict one it should be for
/// every other route on either surface.
const CALLBACK_CONTENT_SECURITY_POLICY: &str =
    "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'";

/// Assemble a callback page. `heading_html` carries its own static `<em>` accent and is trusted
/// markup; `body_html` is assembled by the callers below, which escape any dynamic text first.
fn render(eyebrow: &str, heading_html: &str, body_html: &str) -> Response {
    let html = TEMPLATE
        .replace("{{MARK}}", BRAND_MARK)
        .replace("{{EYEBROW}}", eyebrow)
        .replace("{{HEADING}}", heading_html)
        .replace("{{BODY}}", body_html);

    let mut response = Html(html).into_response();
    // Set here rather than layered: the baseline is applied `if_not_present`, so a header already
    // on the response wins, and this is the response that needs the exception.
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CALLBACK_CONTENT_SECURITY_POLICY),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The confirmation page's policy: the callback pages' own, plus the one form it carries.
const CONFIRM_CONTENT_SECURITY_POLICY: &str = "default-src 'none'; style-src 'unsafe-inline'; \
     form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

/// The confirmation page's referrer policy.
///
/// Not the baseline `no-referrer`: under that a browser sends `Origin: null` on the form's POST, and
/// [`is_from_own_origin`] refuses it. Not `same-origin` either: that would put this page's URL, with
/// its `code` and `state`, in the POST's `Referer`. `strict-origin` never sends a path or a query to
/// anyone, and the page links to nothing and loads nothing.
const CONFIRM_REFERRER_POLICY: &str = "strict-origin";

/// The question. Everything shown is escaped. A name its owner can change says so next to it, and
/// each account also shows something its owner cannot simply type: the ID Slack assigned, and the
/// signed-in login's email.
fn confirm_page(ask: &ConfirmAsk) -> Response {
    let workspace = match (&ask.names.workspace_name, &ask.names.workspace_host) {
        (Some(name), Some(host)) => format!("{} ({})", html_escape(name), html_escape(host)),
        (Some(only), None) | (None, Some(only)) => html_escape(only),
        (None, None) => "Name not available".to_string(),
    };
    let user = ask
        .names
        .user_name
        .as_deref()
        .map_or("Name not available".to_string(), html_escape);
    // The workspace named is the app's own. In a channel shared between workspaces the user may
    // belong to another one, and the ID below carries the app's workspace either way.
    let (membership_class, membership) = match ask.names.user_from_other_workspace {
        Some(true) => (
            "warning",
            "This Slack user is from a different workspace, not this one.",
        ),
        Some(false) => ("note", "This Slack user is from this workspace."),
        None => (
            "warning",
            "It is not known whether this Slack user is from this workspace or a different one.",
        ),
    };
    let email = slack_link_service::visible_line(&ask.email, MAX_EMAIL_CHARS)
        .map_or("Email not available".to_string(), |e| html_escape(&e));
    let display_name = slack_link_service::clean_display_name(&ask.display_name)
        .map_or("Name not available".to_string(), |n| html_escape(&n));
    let slug = html_escape(&ask.slug);
    let body = format!(
        "<dl class=\"facts\">\
         <dt>Slack workspace</dt><dd><bdi>{workspace}</bdi>\
         <div class=\"note\">The workspace this @temper belongs to.</div>\
         <div class=\"{membership_class}\">{membership}</div></dd>\
         <dt>Slack user</dt><dd><bdi>{user}</bdi>\
         <div class=\"note\">Slack users choose this name themselves.</div></dd>\
         <dt>Slack account ID</dt><dd><code>{principal}</code>\
         <div class=\"note\">Slack assigns this and nobody can choose it. The last part is the \
         member ID: in Slack, open your own profile, then the ⋮ menu, then “Copy member ID”, and \
         check that it is the same.</div></dd>\
         <dt>Signed in to Temper as</dt><dd><bdi>{email}</bdi></dd>\
         <dt>Temper profile</dt><dd><strong>@{slug}</strong> (<bdi>{display_name}</bdi>)\
         <div class=\"note\">The name in brackets is chosen by the profile's owner.</div></dd>\
         </dl>\
         <p class=\"body\">If you connect them, @temper will answer that Slack account as \
         <strong>@{slug}</strong>, using everything <strong>@{slug}</strong> can read.</p>\
         <p class=\"body warning\">If you did not just ask @temper for this link yourself, \
         cancel.</p>\
         <form method=\"post\" action=\"{action}\">\
         <input type=\"hidden\" name=\"pending\" value=\"{sealed}\">\
         <button class=\"primary\" name=\"decision\" value=\"connect\">Connect</button>\
         <button name=\"decision\" value=\"cancel\">Cancel</button>\
         </form>\
         <p class=\"body note\">This page can be answered once, within {minutes} minutes.</p>",
        principal = html_escape(&ask.slack_principal_id),
        action = link_provider::CALLBACK_PATH,
        sealed = html_escape(&ask.sealed),
        minutes = slack_link_service::CONFIRM_TTL.as_secs() / 60,
    );
    let mut response = render(
        "temper · Slack",
        "Connect this <em>Slack account</em>?",
        &body,
    );
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONFIRM_CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static(CONFIRM_REFERRER_POLICY),
    );
    response
}

/// Shown when the person cancels.
fn cancelled_page() -> Response {
    render(
        "temper · Slack",
        "Nothing was <em>connected</em>.",
        "<p class=\"body\">You cancelled, so this Slack account was not connected and this link no \
         longer works. You can close this tab. To connect later, mention @temper again.</p>",
    )
}

/// Shown when the account is now linked. `slug` is the resolved profile handle, escaped.
fn connected_page(slug: &str) -> Response {
    let body = format!(
        "<p class=\"body\">Linked as <strong>@{}</strong>. You can close this tab and return to \
         Slack.</p>",
        html_escape(slug)
    );
    render("temper · Slack", "Account <em>connected</em>.", &body)
}

/// Shown when the link is SAVED but the human is not admitted yet — the born-`Denied` case. It must
/// say two true things the old bare-success page did not: the connection is complete (so they need
/// not repeat it), and they cannot act until an admin approves (so a subsequent silent-failing
/// mention is not a mystery). `slug` and `reason` are both escaped; `reason` is a
/// [`temper_principal::Refusal::reason`] sentence, already free of any identifier.
fn connected_pending_page(slug: &str, reason: &str) -> Response {
    let body = format!(
        "<p class=\"body\">Linked as <strong>@{}</strong> — the connection is saved, so you \
         won't need to do this again.</p><p class=\"body\">You can't act through @temper just \
         yet: {}. Once that's resolved, mention @temper again.</p>",
        html_escape(slug),
        html_escape(reason),
    );
    render("temper · Slack", "Almost <em>there</em>.", &body)
}

/// Shown for an answer to a page that is no longer waiting for one. It does not say "not connected",
/// because an earlier answer may have connected the account.
fn attempt_over_page() -> Response {
    render(
        "temper · Slack",
        "This page is no longer <em>open</em>.",
        "<p class=\"body\">This page was already answered, or it has expired. If you pressed \
         Connect, mention @temper in Slack to see whether you are connected.</p>",
    )
}

/// Shown for every non-success outcome. `message` is one of this flow's user-actionable
/// sentences (already free of any secret) and is escaped before display.
fn not_connected_page(message: &str) -> Response {
    let body = format!("<p class=\"body\">{}</p>", html_escape(message));
    render("temper · Slack", "Not <em>connected</em>.", &body)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Extract a rendered page's HTML body.
    async fn body_html(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn an_ask() -> ConfirmAsk {
        ConfirmAsk {
            slack_principal_id: "slack:T0ACME:U0DANA".to_string(),
            names: SlackDisplayNames {
                user_name: Some("Dana".to_string()),
                workspace_name: Some("Acme".to_string()),
                workspace_host: Some("acme.slack.com".to_string()),
                user_from_other_workspace: Some(false),
            },
            email: "dana@example.invalid".to_string(),
            slug: "dana".to_string(),
            display_name: "Dana Reed".to_string(),
            sealed: "SEALED".to_string(),
        }
    }

    #[tokio::test]
    async fn the_confirm_page_names_both_accounts_and_offers_both_answers() {
        let html = body_html(confirm_page(&an_ask())).await;
        for shown in [
            "Acme (acme.slack.com)",
            "<bdi>Dana</bdi>",
            "<code>slack:T0ACME:U0DANA</code>",
            "<strong>@dana</strong> (<bdi>Dana Reed</bdi>)",
            "If you did not just ask @temper for this link yourself, cancel.",
            "<form method=\"post\" action=\"/api/auth/slack/callback\">",
            "name=\"pending\" value=\"SEALED\"",
            "name=\"decision\" value=\"connect\"",
            "name=\"decision\" value=\"cancel\"",
        ] {
            assert!(html.contains(shown), "missing {shown}: {html}");
        }
    }

    /// An agent that sends no names still gets a page a person can check: the ID Slack assigned.
    #[tokio::test]
    async fn the_confirm_page_renders_without_any_name() {
        let html = body_html(confirm_page(&ConfirmAsk {
            names: SlackDisplayNames::default(),
            ..an_ask()
        }))
        .await;
        assert_eq!(html.matches("Name not available").count(), 2, "{html}");
        assert!(html.contains("<code>slack:T0ACME:U0DANA</code>"));
    }

    #[tokio::test]
    async fn the_confirm_page_escapes_every_value() {
        let hostile = "\"'><script>x</script>&".to_string();
        let html = body_html(confirm_page(&ConfirmAsk {
            slack_principal_id: hostile.clone(),
            names: SlackDisplayNames {
                user_name: Some(hostile.clone()),
                workspace_name: Some(hostile.clone()),
                workspace_host: Some(hostile.clone()),
                user_from_other_workspace: None,
            },
            email: hostile.clone(),
            slug: hostile.clone(),
            display_name: hostile.clone(),
            sealed: hostile,
        }))
        .await;
        assert!(!html.contains("<script"), "{html}");
        let escaped = "&quot;&#39;&gt;&lt;script&gt;x&lt;/script&gt;&amp;";
        // Workspace name and host, user, principal, email, display name, sealed, and the slug three
        // times.
        assert_eq!(html.matches(escaped).count(), 10, "{html}");
    }

    /// The workspace shown is the app's, so the page says whether the user is from it, and says so
    /// when nobody could tell.
    #[tokio::test]
    async fn the_confirm_page_says_whether_the_user_is_from_that_workspace() {
        let same = "This Slack user is from this workspace.";
        let other =
            "<div class=\"warning\">This Slack user is from a different workspace, not this one.";
        let unknown =
            "<div class=\"warning\">It is not known whether this Slack user is from this workspace";
        for (told, shown) in [(Some(false), same), (Some(true), other), (None, unknown)] {
            let mut ask = an_ask();
            ask.names.user_from_other_workspace = told;
            let html = body_html(confirm_page(&ask)).await;
            for line in [same, other, unknown] {
                assert_eq!(
                    html.contains(line),
                    line == shown,
                    "{told:?}: {line}: {html}"
                );
            }
        }
    }

    /// The display name is its owner's to choose, so it is capped like the Slack names, marked, and
    /// shown beside the login's email.
    #[tokio::test]
    async fn the_confirm_page_caps_and_marks_the_profile_name() {
        let html = body_html(confirm_page(&ConfirmAsk {
            display_name: format!("\u{202E}{}\n", "n".repeat(200)),
            ..an_ask()
        }))
        .await;
        assert!(
            html.contains(&format!("(<bdi>{}</bdi>)", "n".repeat(80))),
            "{html}"
        );
        assert!(html.contains("chosen by the profile's owner"), "{html}");
        assert!(html.contains("<bdi>dana@example.invalid</bdi>"), "{html}");
    }

    /// The page can be posted from and cannot be framed, cached, or read out of a `Referer`.
    #[tokio::test]
    async fn the_confirm_page_carries_its_own_headers() {
        let page = confirm_page(&an_ask());
        let header = |name| page.headers().get(name).and_then(|v| v.to_str().ok());
        assert_eq!(
            header("content-security-policy"),
            Some(
                "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
                 frame-ancestors 'none'; base-uri 'none'"
            )
        );
        assert_eq!(header("referrer-policy"), Some("strict-origin"));
        assert_eq!(header("cache-control"), Some("no-store"));
    }

    #[test]
    fn only_this_instances_own_origin_may_answer() {
        let from = |origins: &[&'static str], base: &str| {
            let mut headers = HeaderMap::new();
            for origin in origins {
                headers.append(header::ORIGIN, HeaderValue::from_static(origin));
            }
            is_from_own_origin(&headers, base)
        };
        let base = "https://temper.test";
        assert!(from(&["https://temper.test"], base));
        assert!(from(&["https://temper.test"], "https://temper.test/"));
        assert!(from(&["https://temper.test"], "https://Temper.test:443/x"));
        assert!(from(&["http://localhost:3000"], "http://localhost:3000"));
        for refused in [
            "null",
            "",
            "http://temper.test",
            "https://temper.test:8443",
            "https://temper.test.evil.example",
            "https://evil.example",
            "https://temper.test/",
        ] {
            assert!(!from(&[refused], base), "{refused:?}");
        }
        assert!(!from(&[], base), "a missing Origin");
        assert!(
            !from(&["https://temper.test", "https://temper.test"], base),
            "two of them"
        );
        assert!(!from(&["null"], "data:text/plain,x"), "an opaque base");
        assert!(!from(&["https://temper.test"], "temper.test"), "no scheme");
    }

    /// The rendered page carries the temper look: obsidian ground, the steel-blue accent, and the
    /// inline threaded-t wordmark — matching `login_page.rs`.
    #[tokio::test]
    async fn connected_page_carries_the_brand_and_the_handle() {
        let html = body_html(connected_page("j-cole-taylor")).await;
        assert!(html.contains("Account <em>connected</em>."));
        assert!(html.contains("@j-cole-taylor"));
        assert!(html.contains("#0a0a0f"), "obsidian ground present");
        assert!(html.contains("temper"), "wordmark present");
    }

    /// The fold-in's load-bearing constraint: the page fetches NOTHING to render. No font link,
    /// no remote stylesheet, no image — the callback browser may have no route to temper's assets.
    ///
    /// Checks the actual fetch vectors, not any `http` substring: the inline SVG legitimately
    /// carries the `xmlns="http://www.w3.org/2000/svg"` NAMESPACE, which is declarative and never
    /// fetched. What must be absent is anything that triggers a network load.
    #[tokio::test]
    async fn pages_request_no_external_assets() {
        for html in [
            body_html(connected_page("someone")).await,
            body_html(connected_pending_page(
                "someone",
                "your access request is pending review",
            ))
            .await,
            body_html(not_connected_page("That link has expired.")).await,
            body_html(cancelled_page()).await,
            body_html(attempt_over_page()).await,
            body_html(confirm_page(&an_ask())).await,
        ] {
            assert!(
                !html.contains("<link"),
                "no external <link> stylesheet/font"
            );
            assert!(!html.contains("googleapis"), "no web-font fetch");
            assert!(!html.contains("@import"), "no CSS @import");
            assert!(!html.contains("src="), "no <img>/<script> src");
            assert!(!html.contains("href=\"http"), "no external href");
            assert!(!html.contains("url(http"), "no CSS url() fetch");
        }
    }

    /// A dynamic message is HTML-escaped — a refusal sentence can never break out of the page.
    #[tokio::test]
    async fn not_connected_page_escapes_the_message() {
        let html = body_html(not_connected_page("<script>alert(1)</script>")).await;
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;"));
    }

    /// The pending page is NOT a bare success: it must acknowledge the link is saved AND state that
    /// the human cannot act yet, carrying the refusal reason. This is the page that ends the
    /// born-`Denied` trap — the old flow rendered "Account connected." here and then failed silently.
    #[tokio::test]
    async fn connected_pending_page_is_not_bare_success_and_names_the_reason() {
        let html = body_html(connected_pending_page(
            "j-cole-taylor",
            "your access request is pending review",
        ))
        .await;
        assert!(
            !html.contains("Account <em>connected</em>."),
            "the pending page must not render the plain success heading: {html}",
        );
        assert!(html.contains("@j-cole-taylor"), "the handle is still shown");
        assert!(
            html.contains("can't act through @temper just yet"),
            "the page must say the human cannot act yet: {html}",
        );
        assert!(
            html.contains("your access request is pending review"),
            "the refusal reason must be shown: {html}",
        );
    }

    /// The pending page's dynamic `reason` is escaped too — refusal sentences are static today, but
    /// `Refusal::UnrecognizedStanding` interpolates a raw DB value, so the renderer must not depend
    /// on a CHECK constraint in another table to stay safe.
    #[tokio::test]
    async fn connected_pending_page_escapes_the_reason() {
        let html = body_html(connected_pending_page(
            "someone",
            "<script>alert(1)</script>",
        ))
        .await;
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;"));
    }
}
