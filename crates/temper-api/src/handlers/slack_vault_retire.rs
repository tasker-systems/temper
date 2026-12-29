//! `POST /api/admin/slack/vault/retire` — retire the Slack link's vaulted grants after the
//! identity provider they came from is replaced.
//!
//! An admin-only door: a person with system access who is not a system admin, sending a
//! well-formed body, is answered 404 before the request is acted on, with one telemetry line and
//! no ledger record. Authentication, the access gate and the body's parsing (400, 415 or 422)
//! answer first, as at the erasure doors. The service takes the sealed
//! [`SystemAdmin`] proof and asks it again during the run; a caller demoted mid-run is answered
//! the same 404.

use axum::extract::State;
use axum::Json;
use temper_core::types::slack::{SlackVaultRetireRequest, SlackVaultRetireResponse};
use temper_services::auth::SystemAdmin;
use temper_services::error::{ApiError, ApiResult, ErrorBody};
use temper_services::services::slack_vault_retire_service::{self, RetireRequest};
use temper_services::state::AppState;
use temper_workflow::operations::Surface;
use uuid::Uuid;

use crate::middleware::auth::AuthUser;
use crate::middleware::surface::RequestSurface;

/// A refusal for not being a system admin, as the 404 that says nothing about the door. Every
/// other answer passes through unchanged. The whole door answers through this one mapping, so a
/// caller refused at the door and one demoted during a run get the same 404.
fn absent_unless_admin<T>(profile_id: Uuid, answer: ApiResult<T>) -> ApiResult<T> {
    match answer {
        Err(ApiError::Forbidden) => {
            tracing::warn!(
                %profile_id,
                door = "slack.vault.retire",
                "admin-only door refused a caller who is not a system admin; answered 404. A \
                 refusal at the door records nothing; one during an executed run keeps the \
                 records the run appended"
            );
            Err(ApiError::NotFound("not found".to_string()))
        }
        answer => answer,
    }
}

#[utoipa::path(
    post,
    operation_id = "admin_retire_slack_vault",
    summary = "Retire vaulted Slack grants",
    description = "Revokes each vaulted Slack refresh token last sealed before `sealed_before` at the named revocation endpoint, under the named client id, then deletes its vault row. The endpoint must be one the operator approved in the server's `SLACK_VAULT_RETIRE_REVOKE_URLS`, matching the whole URL exactly; any other is refused with 400, on a dry run too, with nothing sent or recorded. An unset or invalid list approves none. The Slack identity bindings are kept, so each person stays linked and authorizes again on their next mention. A dry run (the default) counts and changes nothing. An executed run first records the endpoint, client id and cutoff on the admin ledger, then sends tokens; each deleted grant is recorded too. A revocation the endpoint does not answer with success, or answers with an HTML page, keeps its grant, and a run stops starting revocations before the request time limit, so a rerun finishes the job. The call to the endpoint follows no redirect. Success means only that the endpoint answered success: an endpoint that did not issue a token may answer success for it too (RFC 7009), and the vaulted copy is then deleted while the token stays live. Approve and name only the provider that issued the grants. `sealed_before` may not be later than now. A system admin may run it; a person with system access who is not one, sending a well-formed body, gets 404.",
    path = "/api/admin/slack/vault/retire",
    tag = "Admin",
    request_body = SlackVaultRetireRequest,
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The run's counts; `executed: false` for a dry run", body = SlackVaultRetireResponse),
        (status = 400, description = "The revocation endpoint is not approved in the server's `SLACK_VAULT_RETIRE_REVOKE_URLS` (or that list is unset or invalid), the client id or cutoff is refused, or Slack linking is not configured on this instance; or the body is not JSON (a plain-text rejection, not an ErrorBody)", body = ErrorBody),
        (status = 401, description = "Authentication required", body = ErrorBody),
        (status = 403, description = "Caller lacks system access (`SYSTEM_ACCESS_REQUIRED`), answered by the access gate before the admin check; or the caller is a machine principal (`FORBIDDEN_DETAIL`: this action is not available to a machine principal)", body = ErrorBody),
        (status = 404, description = "Caller is not a system admin", body = ErrorBody),
        (status = 415, description = "The body is not sent as `application/json` (a plain-text rejection, not an ErrorBody)"),
        (status = 422, description = "The body is JSON but not the expected shape, e.g. a missing or unknown field (a plain-text rejection, not an ErrorBody)"),
    )
)]
pub async fn retire(
    State(state): State<AppState>,
    auth: AuthUser,
    RequestSurface(surface): RequestSurface,
    Json(body): Json<SlackVaultRetireRequest>,
) -> ApiResult<Json<SlackVaultRetireResponse>> {
    let deadline = std::time::Instant::now() + slack_vault_retire_service::RUN_BUDGET;
    let answer = match temper_services::auth::require_system_admin(&state.pool, &auth.0).await {
        Ok(admin) => run(&state, &admin, surface, &body, deadline).await,
        Err(refused) => Err(refused),
    };
    absent_unless_admin(auth.0.profile().id, answer).map(Json)
}

/// The run, once the door holds the [`SystemAdmin`] proof.
async fn run(
    state: &AppState,
    admin: &SystemAdmin,
    surface: Surface,
    body: &SlackVaultRetireRequest,
    deadline: std::time::Instant,
) -> ApiResult<SlackVaultRetireResponse> {
    let cfg = state.config.slack_link.as_ref().ok_or_else(|| {
        ApiError::BadRequest(
            "Slack linking is not configured on this instance, so no vaulted grant can be opened"
                .to_string(),
        )
    })?;
    slack_vault_retire_service::retire_vault_grants(
        &state.pool,
        admin,
        surface,
        RetireRequest {
            key: &cfg.vault_key,
            approved: &cfg.vault_retire_revoke_urls,
            revoke_url: &body.revoke_url,
            client_id: &body.client_id,
            sealed_before: body.sealed_before,
            execute: body.execute,
            deadline,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FAILS IF the refusal for not being an admin reaches the caller as anything but the 404, or
    /// if any other answer is mapped, a `ForbiddenDetail` (what a machine is refused with) among
    /// them.
    #[test]
    fn only_the_admin_refusal_becomes_the_404() {
        let refused = absent_unless_admin::<()>(Uuid::nil(), Err(ApiError::Forbidden));
        assert!(
            matches!(&refused, Err(ApiError::NotFound(m)) if m == "not found"),
            "{refused:?}"
        );
        let other = absent_unless_admin::<()>(Uuid::nil(), Err(ApiError::BadRequest("x".into())));
        assert!(matches!(other, Err(ApiError::BadRequest(_))), "{other:?}");
        let machine =
            absent_unless_admin::<()>(Uuid::nil(), Err(ApiError::ForbiddenDetail("m".into())));
        assert!(
            matches!(machine, Err(ApiError::ForbiddenDetail(_))),
            "{machine:?}"
        );
        assert!(matches!(absent_unless_admin(Uuid::nil(), Ok(7)), Ok(7)));
    }
}
