//! Retiring the Slack link's vaulted grants: revoke each refresh token last sealed before a cutoff
//! at an approved revocation endpoint, then delete its vault row. The identity bindings
//! (`kb_profile_auth_links`) are kept, so each person stays linked and authorizes again on their
//! next mention.
//!
//! This is for replacing the identity provider the vaulted tokens came from, so it never reads the
//! deployment's own sign-in settings: the admin names the endpoint and the client id. The endpoint
//! must be one the operator approved in the server's environment ([`APPROVED_REVOKE_URLS_VAR`]),
//! which no API writes, and the URL requested, recorded and answered is the approved entry
//! ([`ApprovedRevokeUrls`]). A run naming any other endpoint is refused, dry or executed,
//! before the vault is read. The call follows no redirect, because its body carries the token.
//!
//! A system admin's act. The [`SystemAdmin`] proof is minted by the door; the admin is asked again
//! before each revocation, and under the governance lock on each writer's transaction. Before the
//! run sends any token it appends a `run_started` record naming the endpoint, the client id and the
//! cutoff; if that append fails, nothing is sent. Each deleted row and its `grant_retired` record
//! are one statement. Both writers are in migration `20261222000030`, and every record of one run
//! shares the run's correlation id.
//!
//! No transaction is held across a call to the identity provider. A row is deleted only once the
//! endpoint answered success for its token (RFC 7009: a revocation endpoint also answers success
//! for a token it does not know), and only if it still holds the ciphertext that was sent, so:
//!
//! - a revocation the endpoint did not answer with success keeps its row, and a rerun retries it;
//! - a revocation answered whose delete then failed leaves the row, and a rerun revokes it again
//!   (revoking a revoked token succeeds) and deletes it;
//! - a row resealed since it was read keeps its new token.
//!
//! A run stops starting revocations at its deadline, [`RUN_BUDGET`] after the door is entered, so
//! the one in flight has begun its delete within 46 seconds of the door; it reports the grants it
//! did not reach, and a rerun, reading in random order, reaches them.
//!
//! Neither a token nor a Slack principal reaches the response or a log line.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use temper_core::types::ids::ProfileId;
use temper_core::types::slack::SlackVaultRetireResponse;
use temper_workflow::operations::Surface;
use uuid::Uuid;

use super::grant_crypto::VaultKey;
use super::slack_grant_vault_service;
use crate::auth::SystemAdmin;
use crate::error::{ApiError, ApiResult};
use crate::oauth_client;

/// How long after the door is entered a run keeps starting revocations. After the deadline one
/// revocation may still be in flight: it times out after five seconds, and on the hosted
/// deployment each of its two database connections waits at most the pool's eight-second
/// acquire timeout, so its delete has begun by 46 seconds after the door. Each lock the delete
/// statement waits on is bounded at two seconds; the admin re-check before it waits only on a
/// concurrent change to that admin's governance. Time spent before the door, and the statements'
/// own run time, are not counted.
pub const RUN_BUDGET: std::time::Duration = std::time::Duration::from_secs(25);

/// How long a delete waits for a lock another transaction holds (a mint refreshing that grant
/// holds its row across its call to the identity provider). A delete that waits longer keeps the
/// row, counted `changed`; a rerun revokes it again and deletes it.
const DELETE_LOCK_TIMEOUT: &str = "2s";

/// The variable holding the revocation endpoints a run may send tokens to, comma-separated.
pub const APPROVED_REVOKE_URLS_VAR: &str = "SLACK_VAULT_RETIRE_REVOKE_URLS";

/// The revocation endpoints approved in [`APPROVED_REVOKE_URLS_VAR`], or the position of the entry
/// that made the list unreadable.
///
/// A malformed entry closes the whole list rather than being dropped: every run is then refused
/// with a message naming the variable and the entry's position. The entry's text is never repeated,
/// since it may be a credential pasted into the wrong variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedRevokeUrls(Result<Vec<String>, usize>);

impl ApprovedRevokeUrls {
    /// Parse the variable's value. Entries are trimmed and blank ones skipped, so an unset, empty
    /// or all-blank value approves nothing.
    pub fn parse(raw: &str) -> Self {
        let mut urls = Vec::new();
        for (i, entry) in raw.split(',').map(str::trim).enumerate() {
            if entry.is_empty() {
                continue;
            }
            if !is_revoke_url(entry) {
                return Self(Err(i + 1));
            }
            urls.push(entry.to_owned());
        }
        Self(Ok(urls))
    }

    /// The position, from 1, of the entry that made the list unreadable.
    pub fn malformed_entry(&self) -> Option<usize> {
        self.0.as_ref().err().copied()
    }

    /// The approved entry equal to `named`, character for character. The answer borrows from the
    /// list, never from `named`.
    fn approve(&self, named: &str) -> ApiResult<&str> {
        let urls = self.0.as_ref().map_err(|entry| {
            bad(format!(
                "{APPROVED_REVOKE_URLS_VAR} on the server is invalid: entry {entry} is not \
                 {REVOKE_URL_RULE}. No endpoint is approved until it is corrected, and nothing was \
                 sent or recorded"
            ))
        })?;
        if urls.is_empty() {
            return Err(bad(format!(
                "no revocation endpoint is approved on this server: {APPROVED_REVOKE_URLS_VAR} is \
                 unset or empty. Nothing was sent or recorded. Set it to the identity provider's \
                 revocation endpoint and redeploy"
            )));
        }
        urls.iter()
            .find(|url| *url == named)
            .map(String::as_str)
            .ok_or_else(|| {
                bad(format!(
                    "revoke_url is not one of the endpoints approved in {APPROVED_REVOKE_URLS_VAR} \
                     on the server; the whole URL must match exactly. Nothing was sent or recorded"
                ))
            })
    }
}

/// What one retirement run is held to.
#[derive(Debug, Clone, Copy)]
pub struct RetireRequest<'a> {
    pub key: &'a VaultKey,
    /// The endpoints the operator approved.
    pub approved: &'a ApprovedRevokeUrls,
    /// The endpoint the admin names. [`retire_vault_grants`] replaces it with the approved entry
    /// it equals before anything else reads it.
    pub revoke_url: &'a str,
    pub client_id: &'a str,
    pub sealed_before: DateTime<Utc>,
    pub execute: bool,
    /// When the run stops starting revocations; [`RUN_BUDGET`] after the door is entered.
    pub deadline: std::time::Instant,
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::BadRequest(msg.into())
}

/// [`is_revoke_url`]'s rule, as a refusal states it.
const REVOKE_URL_RULE: &str =
    "an https URL (http only on a loopback host) with no credentials, query or fragment";

/// The revocation endpoint receives the token in its body, so it must be `https` (or `http` on a
/// loopback host) and carry no credentials, query or fragment.
fn is_revoke_url(raw: &str) -> bool {
    if raw.contains('#') || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    let scheme_ok = match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")),
        _ => false,
    };
    scheme_ok && url.username().is_empty() && url.password().is_none() && url.query().is_none()
}

fn refuse_bad_client_id(client_id: &str) -> ApiResult<()> {
    if client_id.is_empty()
        || client_id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(bad(
            "client_id must be non-empty and contain no whitespace or control characters",
        ));
    }
    Ok(())
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Retire the vault's grants last sealed before `req.sealed_before`. A dry run reads and counts;
/// an executed run records its start, revokes and deletes, and answers what it did.
pub async fn retire_vault_grants(
    pool: &PgPool,
    admin: &SystemAdmin,
    surface: Surface,
    req: RetireRequest<'_>,
) -> ApiResult<SlackVaultRetireResponse> {
    let req = RetireRequest {
        revoke_url: req.approved.approve(req.revoke_url)?,
        ..req
    };
    refuse_bad_client_id(req.client_id)?;
    if req.sealed_before > Utc::now() {
        return Err(bad(
            "sealed_before is later than now: a grant sealed since the identity provider was \
             replaced came from the new one",
        ));
    }
    let snapshot =
        slack_grant_vault_service::grants_sealed_before(pool, req.key, req.sealed_before).await?;
    let grants = snapshot.grants;
    let mut out = SlackVaultRetireResponse {
        executed: req.execute,
        revoke_url: req.revoke_url.to_owned(),
        client_id: req.client_id.to_owned(),
        sealed_before: req.sealed_before,
        eligible: count(grants.len()),
        skipped_newer: u32::try_from(snapshot.newer).unwrap_or(u32::MAX),
        eligible_sealed_from: snapshot.sealed_range.map(|(from, _)| from),
        eligible_sealed_to: snapshot.sealed_range.map(|(_, to)| to),
        unopenable: count(grants.iter().filter(|g| g.refresh_token.is_none()).count()),
        retired: 0,
        revoke_failed: 0,
        changed: 0,
        remaining: 0,
        correlation: None,
    };
    if !req.execute {
        return Ok(out);
    }

    let actor = admin.actor();
    let emitter = temper_substrate::writes::resolve_emitter(pool, actor, surface.marker())
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let correlation = Uuid::now_v7();
    record_run_started(pool, actor, emitter.uuid(), &req, out.eligible, correlation).await?;
    out.correlation = Some(correlation);

    let openable: Vec<_> = grants
        .iter()
        .filter_map(|g| g.refresh_token.as_ref().map(|rt| (g, rt)))
        .collect();
    for (n, (grant, refresh_token)) in openable.iter().enumerate() {
        if std::time::Instant::now() >= req.deadline {
            out.remaining = count(openable.len() - n);
            break;
        }
        // Revoking is itself the act, so a demotion since the door stops the run before the next
        // token is sent anywhere.
        if !crate::services::access_service::is_system_admin(pool, actor).await? {
            return Err(ApiError::Forbidden);
        }
        let revoked = oauth_client::revoke_grant_without_redirects(
            req.revoke_url,
            req.client_id,
            refresh_token,
        )
        .await;
        if let Err(error) = revoked {
            tracing::warn!(
                vault_row = %grant.id,
                %error,
                "slack vault retire: the revocation endpoint did not answer success; the grant \
                 is kept, and a rerun retries it"
            );
            out.revoke_failed += 1;
            continue;
        }
        if delete_retired(pool, actor, emitter.uuid(), grant, &req, correlation).await? {
            out.retired += 1;
        } else {
            out.changed += 1;
        }
    }

    tracing::info!(
        %correlation,
        eligible = out.eligible,
        retired = out.retired,
        revoke_failed = out.revoke_failed,
        unopenable = out.unopenable,
        changed = out.changed,
        remaining = out.remaining,
        skipped_newer = out.skipped_newer,
        "slack vault retire: run finished"
    );
    Ok(out)
}

/// Append the run's `run_started` record, asking the admin again under the governance lock. The
/// run sends nothing unless this commits.
async fn record_run_started(
    pool: &PgPool,
    actor: ProfileId,
    emitter: Uuid,
    req: &RetireRequest<'_>,
    eligible: u32,
    correlation: Uuid,
) -> ApiResult<()> {
    let mut tx = pool.begin().await?;
    if !crate::auth::is_system_admin_locked(&mut tx, actor).await? {
        return Err(ApiError::Forbidden);
    }
    sqlx::query!(
        r#"SELECT _admin_slack_vault_retire_run_started(
                  p_emitter => $1, p_actor => $2, p_revoke_url => $3, p_client_id => $4,
                  p_sealed_before => $5, p_eligible => $6, p_correlation => $7)"#,
        emitter,
        *actor,
        req.revoke_url,
        req.client_id,
        req.sealed_before,
        i32::try_from(eligible).unwrap_or(i32::MAX),
        correlation,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Delete one revoked grant and record it, on its own transaction, asking the admin again under
/// the governance lock. Answers whether the row was deleted: `false` when it was resealed or
/// removed since it was read, or a lock the delete statement needed was held past
/// [`DELETE_LOCK_TIMEOUT`].
async fn delete_retired(
    pool: &PgPool,
    actor: ProfileId,
    emitter: Uuid,
    grant: &slack_grant_vault_service::RetirableGrant,
    req: &RetireRequest<'_>,
    correlation: Uuid,
) -> ApiResult<bool> {
    let mut tx = pool.begin().await?;
    if !crate::auth::is_system_admin_locked(&mut tx, actor).await? {
        return Err(ApiError::Forbidden);
    }
    sqlx::query_scalar!(
        "SELECT set_config('lock_timeout', $1, true)",
        DELETE_LOCK_TIMEOUT
    )
    .fetch_one(&mut *tx)
    .await?;
    let deleted = sqlx::query_scalar!(
        r#"SELECT _admin_slack_vault_retire_grant(
                  p_emitter => $1, p_actor => $2, p_vault_id => $3, p_rt_ciphertext => $4,
                  p_revoke_url => $5, p_client_id => $6, p_sealed_before => $7,
                  p_correlation => $8) AS "deleted!""#,
        emitter,
        *actor,
        grant.id,
        grant.rt_ciphertext,
        req.revoke_url,
        req.client_id,
        req.sealed_before,
        correlation,
    )
    .fetch_one(&mut *tx)
    .await;
    let deleted = match deleted {
        Err(sqlx::Error::Database(e))
            if e.code().as_deref() == Some(crate::error::LOCK_NOT_AVAILABLE) =>
        {
            tracing::warn!(
                vault_row = %grant.id,
                "slack vault retire: a lock was held past the delete's lock timeout; the grant \
                 is kept, and a rerun revokes it again and deletes it"
            );
            return Ok(false);
        }
        deleted => deleted?,
    };
    tx.commit().await?;
    Ok(deleted)
}

#[cfg(all(test, feature = "test-db"))]
mod tests;
