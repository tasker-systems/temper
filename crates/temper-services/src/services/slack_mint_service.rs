//! The mention path's act-as-the-human mint — T4's single sanctioned door to the grant vault.
//!
//! [`super::slack_grant_vault_service::mint_access_token`] is the persistence primitive: it locks the row, spends the refresh token, and re-seals what
//! rotation returned. This module is the *service* above it — it resolves the instance's Slack
//! config, derives the OAuth endpoints for the current auth mode, and maps the outcome. A surface
//! calls this; a surface never assembles a mint itself.
//!
//! # Why the authorization gate here is a *precondition*, not a predicate
//!
//! The disconnect path's admin gate lives in its service rather than its handler, deliberately, so
//! that the anticipated `@temper disconnect` Slack surface cannot ship without it
//! (`slack_disconnect.rs`). The instinct to mirror that here is right, but the thing being
//! enforced is not the same shape, and pretending otherwise would produce a gate that proves
//! nothing.
//!
//! An admin gate is a **predicate on an argument**: given `actor`, `is_system_admin(actor)` is
//! answerable from the value itself. The mint's rule is not — it is a claim about where the
//! principal *came from*:
//!
//! > Naming a principal must not be sufficient to mint its token.
//!
//! Provenance is extrinsic. Handed `"slack:T123:U456"`, no function can tell whether it was read
//! off a Slack-signed webhook or typed by an attacker; the string is identical either way. So
//! there is no argument predicate to write, and a service-side check would be theatre.
//!
//! What actually enforces it is the **transport**: `/internal/slack/mint` is mounted only inside
//! `slack_mint_internal_routes`, which is layered with `require_slack_mint_signature` at every
//! merge site, keyed on a secret distinct from `SLACK_LINK_SECRET`. Only a holder of that secret
//! can reach this code, and the sole holder is the mention agent, which derives the principal from
//! eve's verified `app_mention` rather than from any client-supplied field.
//!
//! **That rule is now also STRUCTURAL, via [`VerifiedSlackPrincipal`].** A newtype was once
//! considered and rejected here on the premise that "its constructor must be `pub` for the handler
//! (a different crate) to call it, so any code could mint the proof alongside the claim." That
//! premise was true when written and is now stale: the middleware→extensions pattern shipped five
//! commits later (`AuthenticatedProfile`, sealed in this crate and extracted in temper-api), and a
//! `pub` struct with a *private field* is nameable and extractable across the crate boundary while
//! being un-forgeable — a struct literal outside this module is a compile error (proven by
//! `tests/compile_fail/forge_verified_slack_principal.rs`). The honest shape the old comment named
//! as "a larger change than T4 warrants" is exactly what [`verify_mint_request`] now is: the HMAC
//! verify moved into THIS crate, so the sole way to obtain the proof is to pass a request that
//! verifies against the mint secret.
//!
//! What that does and does not buy, stated precisely (spec §5.3): it does NOT make the principal
//! string more trustworthy — provenance is still extrinsic. It makes **calling the mint with a
//! principal that did not come through the gate** unrepresentable — the enclosure's class of bug,
//! not a wire-level upgrade. Possession of `SLACK_MINT_SECRET` remains the wire-level enforcement.
//! `mint_for_mention` still authorizes nothing; a test that calls it directly still proves nothing
//! about authorization — the authorization now lives in `verify_mint_request` and the route.

use sqlx::PgPool;

use temper_core::types::slack::{LinkRefusal, SlackMintRefusal};

use super::internal_sig_service::{self, SignedRequest};
use super::slack_grant_vault_service::{self, MintOutcome};
use super::slack_link_service::{issue_authorize_url, validate_slack_principal, SlackDisplayNames};
use crate::config::ApiConfig;
use crate::error::{ApiError, ApiResult};
use crate::link_provider;

/// Proof that a Slack principal arrived on a signature-verified mint request.
///
/// SEALED: the field is private and [`verify_mint_request`] is this module's only constructor, so a
/// struct-literal forgery outside `slack_mint_service` is a compile error. It is the same kind of
/// thing as [`crate::auth::SystemAdmin`] — a proof obtainable only from the gate that establishes
/// it — and it crosses the crate boundary the same way `AuthenticatedProfile` does: nameable and
/// `Clone`-able in temper-api (so the mint gate can insert it into request extensions and the
/// handler can extract it), un-constructible there.
///
/// `Clone` is required for axum's `Extension<T>` extractor; the payload is one opaque principal, no
/// secret, so a derived `Debug` is safe.
#[derive(Clone, Debug)]
pub struct VerifiedSlackPrincipal {
    id: String,
    names: SlackDisplayNames,
}

impl VerifiedSlackPrincipal {
    /// The verified Slack principal, WHOLE — the only value the mint may act on. Never re-parse or
    /// split it.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// What the agent says this account is called. Display text for a re-link's confirmation page.
    pub fn names(&self) -> &SlackDisplayNames {
        &self.names
    }
}

/// The mint request body. Parsed inside [`verify_mint_request`] rather than by the handler, so the
/// principal never exists as a client-supplied field the handler could read: the handler receives
/// only the sealed proof.
#[derive(serde::Deserialize)]
struct MintRequestBody {
    slack_principal_id: String,
    #[serde(flatten)]
    names: SlackDisplayNames,
}

/// Verify a mint request end to end and seal the principal — the **sole** constructor of
/// [`VerifiedSlackPrincipal`], and the whole of what enforces *"naming a principal must not be
/// sufficient to mint its token."*
///
/// The HMAC verify lives HERE, in temper-services, not in the temper-api middleware, and that is
/// what makes the seal real rather than decorative (spec §5.1): the only way for the transport
/// crate to obtain a proof is to pass a request that verifies against the mint secret. A `pub`
/// constructor that trusted pre-verified bytes would be forgeable by any temper-api code; this one
/// cannot be, because it does the verification itself.
///
/// Checks, in order: a valid v2 signature for this door ([`internal_sig_service::verify`]), a
/// parseable body, a well-shaped principal, and then a nonce never accepted before
/// ([`internal_sig_service::spend`]). The nonce is spent last so a malformed body stays a 400 rather
/// than consuming it. A stale timestamp, a bad signature or a replay is [`ApiError::Unauthorized`];
/// a malformed body or principal is [`ApiError::BadRequest`] (400) — the shape error stays distinct
/// from the auth error (`mint_rejects_a_malformed_principal`).
///
/// **Single use lives here, not in the route.** A replay inside the freshness window used to verify
/// again and hand the replayer a fresh token. Spending the nonce inside the sealed constructor means
/// no code path can hold a [`VerifiedSlackPrincipal`] for a request whose nonce was already spent.
///
/// **Cross-gate containment is structural.** The other two signature gates never call this, so a
/// `SLACK_LINK_SECRET` or reconcile-secret holder cannot obtain a proof: the wrong secret fails the
/// HMAC verify here, and no other code path constructs one. That is separation, not a discipline
/// applied inside a shared helper — see the unit tests and `tests/compile_fail`.
pub async fn verify_mint_request(
    pool: &PgPool,
    secret: &str,
    request: &SignedRequest<'_>,
    now: i64,
) -> ApiResult<VerifiedSlackPrincipal> {
    internal_sig_service::verify(secret.as_bytes(), request, now, "slack mint")?;
    let parsed: MintRequestBody = serde_json::from_slice(request.body)
        .map_err(|_| ApiError::BadRequest("malformed mint request body".to_string()))?;
    validate_slack_principal(&parsed.slack_principal_id)?;
    internal_sig_service::spend(pool, request, now, "slack mint").await?;
    Ok(VerifiedSlackPrincipal {
        id: parsed.slack_principal_id,
        names: parsed.names,
    })
}

/// Mint an access token for a Slack principal that arrived on a signature-verified mention.
///
/// `slack_principal_id` is the WHOLE opaque principal (`slack:<team>:<user>`), never split — the
/// same value `kb_profile_auth_links.auth_provider_user_id` is keyed on.
///
/// Returns [`ApiError::Unauthorized`] when the instance has no Slack link configuration at all:
/// without `SLACK_VAULT_ENC_KEY` there is no key to unseal a grant with, so minting is not
/// merely unconfigured but impossible. That mirrors `slack_link_state`'s treatment of the same
/// missing config.
pub async fn mint_for_mention(
    pool: &PgPool,
    config: &ApiConfig,
    slack_principal_id: &str,
) -> ApiResult<MintOutcome> {
    let cfg = config
        .slack_link
        .as_ref()
        .ok_or_else(|| ApiError::Unauthorized("slack link disabled".to_string()))?;

    // The same public client that minted the grant, resolved from THIS instance's auth mode
    // rather than stored on the row — a config change that invalidates old grants invalidates
    // them at the IdP too.
    let provider = link_provider::derive(&config.auth, cfg);

    slack_grant_vault_service::mint_access_token(
        pool,
        &cfg.vault_key,
        &cfg.retired_vault_keys,
        &provider.token_url,
        &provider.client_id,
        slack_principal_id,
    )
    .await
}

/// Turn a mint refusal into the refusal the mention agent receives, attaching the remedy the
/// server can hand over.
///
/// Only [`LinkRefusal::NotVaulted`] gets one: a fresh authorize URL that re-links this principal.
/// It is issued HERE, after the mint has itself decided `NotVaulted`, so the URL exists exactly when
/// re-linking is the remedy. The other arms pass through without a URL, so the agent cannot offer
/// re-linking to a user whose standing refuses them. The match is exhaustive, so a new
/// `LinkRefusal` variant has to choose its remedy here.
///
/// A re-link URL for an already-linked principal is safe because the callback never rebinds: see
/// [`super::slack_link_service::issue_authorize_url`].
///
/// The same caveat as [`mint_for_mention`] applies: this authorizes nothing. The
/// [`VerifiedSlackPrincipal`] is what its caller had to hold.
pub async fn refusal_for_mention(
    pool: &PgPool,
    config: &ApiConfig,
    principal: &VerifiedSlackPrincipal,
    refusal: LinkRefusal,
) -> ApiResult<SlackMintRefusal> {
    Ok(match refusal {
        LinkRefusal::NotLinked => SlackMintRefusal::NotLinked,
        LinkRefusal::NotVaulted => {
            let cfg = config
                .slack_link
                .as_ref()
                .ok_or_else(|| ApiError::Unauthorized("slack link disabled".to_string()))?;
            let authorize_url =
                issue_authorize_url(pool, &config.auth, cfg, principal.id(), principal.names())
                    .await
                    .inspect_err(|e| {
                        // The 500 this becomes tells the agent nothing about which step failed.
                        tracing::error!(
                            principal = %principal.id(),
                            error = %e,
                            "slack mint: issuing the not_vaulted re-link URL failed"
                        );
                    })?;
            SlackMintRefusal::NotVaulted { authorize_url }
        }
        LinkRefusal::Standing { refusal } => SlackMintRefusal::Standing { refusal },
    })
}
