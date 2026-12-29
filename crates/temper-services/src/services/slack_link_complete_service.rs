//! Completing a Slack account link: the identity row and the sealed grant, as one write.
//!
//! The person's answer on the confirmation page (`temper-api`'s `slack_link::run_confirm`) is the one
//! caller. It re-verifies the sign-in, resolves the profile, and hands this command everything the
//! write needs. The command owns the transaction, and the handler renders the outcome. The handler
//! opens no transaction.
//!
//! **Why one transaction.** The identity row (`kb_profile_auth_links`) and the vaulted grant are
//! one fact. A link with no grant can never mint. Ending the attempt is part of the same write: the
//! attempt's row is what a disconnect sweeps, so holding it from before the link is written to the
//! commit is what orders the two. A disconnect that got there first leaves nothing to settle, and one that
//! comes second waits, then removes what this wrote. A failure rolls all of it back, and the page
//! can still be answered.
//!
//! **Write order** is deliberate and is what a later edit must keep:
//!
//! 1. Lock the linker's profile row (`slack_link_service::linker_is_erased`). A person erasure takes
//!    that row, then the attempts, the grants and the links, so taking it first keeps one order. An
//!    erased profile gets no link and no grant, and the attempt still ends.
//! 2. Settle the attempt (`slack_link_service::settle_intent`), which locks its row and names the
//!    principal. Nothing to settle, nothing is written. A refusal below still ends the attempt.
//! 3. Bind the principal (`link_slack_principal`). A principal already bound to a *different*
//!    profile is refused here, before anything else is written.
//! 4. With no refresh token there is nothing to vault, so the link is rolled back rather than left
//!    inert. That check comes after the bind so a principal bound elsewhere still answers
//!    [`CompleteLinkOutcome::AlreadyLinkedToAnotherProfile`].
//! 5. Revoke a superseded grant (AS mode only, see `revoke_superseded_grant`), then store the new
//!    one, then commit.

use sqlx::{Acquire, PgPool};

use super::grant_crypto::VaultKey;
use super::{slack_disconnect_service, slack_grant_vault_service, slack_link_service};
use crate::auth::HumanPrincipal;
use crate::auth_config::AuthMode;
use crate::error::ApiError;

/// What the IdP exchange produced, as the link write needs it.
///
/// No `Debug`: it carries the refresh and access tokens, and a derived `Debug` plus a stray `?`
/// would put the durable grant in a log.
pub struct LinkGrant<'a> {
    /// The refresh token, if the IdP returned one. `None` is a client misconfiguration
    /// (`offline_access` or refresh-token rotation not enabled on the link client).
    pub refresh_token: Option<&'a str>,
    /// The access token from the same exchange.
    pub access_token: &'a str,
    /// The exchange's `expires_in`.
    pub access_ttl_secs: Option<u64>,
}

/// What a confirmed link attempt did. Every arm but `Linked` wrote no link and no grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompleteLinkOutcome {
    /// The attempt is not waiting for an answer: already answered, expired, or disconnected.
    AttemptOver,
    /// The profile was erased after the sign-in was verified.
    LinkerErased,
    /// The identity row and the grant are committed together.
    Linked,
    /// The principal is already bound to a different profile. The existing binding stands.
    AlreadyLinkedToAnotherProfile,
    /// The IdP returned no refresh token, so the link could never mint. Nothing was saved.
    NoRefreshToken,
}

/// Which phase a failure came from. The callback page words the two differently, so the phase is
/// part of the answer and the command keeps it.
#[derive(Debug)]
pub enum CompleteLinkError {
    /// Opening the transaction or binding the principal failed.
    Link(ApiError),
    /// Revoking the superseded grant, storing the new one, or the commit failed.
    Grant(ApiError),
}

/// Settle the attempt `state_nonce` names, bind its Slack principal to `linker` and vault `grant`,
/// in one transaction.
///
/// Auth before write: `linker` is a [`HumanPrincipal`] the caller has already verified, and
/// `state_nonce` came sealed from the page that person answered. This command authorizes nothing
/// further.
pub async fn complete_link(
    pool: &PgPool,
    vault_key: &VaultKey,
    mode: AuthMode,
    linker: &HumanPrincipal,
    state_nonce: &str,
    grant: LinkGrant<'_>,
) -> Result<CompleteLinkOutcome, CompleteLinkError> {
    let link_phase = |e: sqlx::Error| CompleteLinkError::Link(e.into());
    let grant_phase = |e: sqlx::Error| CompleteLinkError::Grant(e.into());

    let mut tx = pool.begin().await.map_err(link_phase)?;
    let erased = slack_link_service::linker_is_erased(&mut tx, linker)
        .await
        .map_err(CompleteLinkError::Link)?;
    let Some(slack_principal_id) = slack_link_service::settle_intent(&mut *tx, state_nonce)
        .await
        .map_err(CompleteLinkError::Link)?
    else {
        return Ok(CompleteLinkOutcome::AttemptOver);
    };

    if erased {
        tx.commit().await.map_err(link_phase)?;
        return Ok(CompleteLinkOutcome::LinkerErased);
    }

    // A savepoint, so a refusal undoes the link and still ends the attempt.
    let mut write = tx.begin().await.map_err(link_phase)?;
    let outcome = write_link(
        &mut write,
        vault_key,
        mode,
        linker,
        &slack_principal_id,
        grant,
    )
    .await?;
    if outcome == CompleteLinkOutcome::Linked {
        write.commit().await.map_err(grant_phase)?;
    } else {
        write.rollback().await.map_err(link_phase)?;
    }
    tx.commit().await.map_err(grant_phase)?;
    Ok(outcome)
}

/// The link and the grant, on the caller's transaction. Any outcome but `Linked` must be rolled back.
async fn write_link(
    conn: &mut sqlx::PgConnection,
    vault_key: &VaultKey,
    mode: AuthMode,
    linker: &HumanPrincipal,
    slack_principal_id: &str,
    grant: LinkGrant<'_>,
) -> Result<CompleteLinkOutcome, CompleteLinkError> {
    let bound = slack_link_service::link_slack_principal(conn, linker, slack_principal_id)
        .await
        .map_err(CompleteLinkError::Link)?;
    if bound == slack_link_service::SlackLinkOutcome::AlreadyLinkedToAnotherProfile {
        return Ok(CompleteLinkOutcome::AlreadyLinkedToAnotherProfile);
    }

    // The caller rolls the directory row back too. Half-linked is the worst of the three
    // states: `lookup_linked_handle` reads the auth-link table, not the vault, so a link with no
    // grant reads as "connected" and the user's next mention spends a mint that answers
    // `not_vaulted`. Unlinked, their next mention gets a fresh intent.
    let Some(refresh_token) = grant.refresh_token else {
        return Ok(CompleteLinkOutcome::NoRefreshToken);
    };

    slack_disconnect_service::revoke_superseded_grant(
        conn,
        vault_key,
        mode,
        slack_principal_id,
        refresh_token,
    )
    .await
    .map_err(|e| {
        // Logged here because the page shares one sentence across revoke, store and commit;
        // without this line a failed revoke reads the same as either of the others.
        tracing::error!(error = %e, "slack link: revoking the superseded grant failed");
        CompleteLinkError::Grant(e)
    })?;

    slack_grant_vault_service::store_grant(
        conn,
        vault_key,
        slack_grant_vault_service::NewGrant {
            owner: linker,
            slack_principal_id,
            refresh_token,
            access_token: grant.access_token,
            access_ttl_secs: grant.access_ttl_secs,
        },
    )
    .await
    .map_err(CompleteLinkError::Grant)?;
    Ok(CompleteLinkOutcome::Linked)
}
