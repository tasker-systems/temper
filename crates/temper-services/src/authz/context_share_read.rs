//! Who may list the teams a context is shared into: whoever may share or unshare it.
//!
//! The share and unshare acts are gated two-sided ([`super::TwoSidedAuthority`]): administer the
//! context AND manage the target team, or be a system admin outside someone else's personal space.
//! A list has no target team, so the context side is the whole question here, and it is asked by
//! **calling** [`super::ContextAdminAuthority`], whose admitting arms are exactly that side: the
//! object probe `context_service::caller_administers_context`, then the system-admin arm that stops
//! at personal space. Nothing is restated.
//!
//! What differs is the refusal and the principal. Every denial renders the not-found a missing
//! context gets (`CONTEXT_REFUSAL`): the shares name teams, so even a caller who reads the context
//! learns nothing from a refusal, and a system admin stopped at someone else's personal context is
//! not told whose it is. A machine principal is refused, because share and unshare take a person.

use async_trait::async_trait;
use sqlx::PgPool;
use uuid::Uuid;

use super::{ContextAdminAuthority, Principal, ScopedAuthority};
use crate::error::{ApiError, ApiResult};
use crate::services::context_service::CONTEXT_REFUSAL;

/// Who may list a context's team shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextShareReadAuthority {
    /// The profile owner of a personal context, or a caller who `can_manage` its owning team.
    Administers,
    /// A system admin, on any context but someone else's personal one.
    SystemAdmin,
    /// Anyone else, a machine principal included → the missing-context `404`.
    None,
}

#[async_trait]
impl ScopedAuthority for ContextShareReadAuthority {
    type Subject = Uuid;

    async fn resolve(pool: &PgPool, principal: Principal<'_>, context_id: Uuid) -> ApiResult<Self> {
        if matches!(principal, Principal::Machine(_)) {
            return Ok(ContextShareReadAuthority::None);
        }
        Ok(
            match ContextAdminAuthority::resolve(pool, principal, context_id).await? {
                ContextAdminAuthority::Administers => ContextShareReadAuthority::Administers,
                ContextAdminAuthority::SystemAdmin => ContextShareReadAuthority::SystemAdmin,
                ContextAdminAuthority::ReadOnly
                | ContextAdminAuthority::Invisible
                | ContextAdminAuthority::AdminStoppedAtPersonalSpace(_) => {
                    ContextShareReadAuthority::None
                }
            },
        )
    }

    fn is_denial(&self) -> bool {
        matches!(self, ContextShareReadAuthority::None)
    }

    /// The missing-context sentence, byte-identical to `get_visible`'s refusal.
    fn denial() -> ApiError {
        ApiError::NotFound(CONTEXT_REFUSAL.to_string())
    }
}

#[cfg(all(test, feature = "test-db"))]
mod tests {
    use super::*;
    use crate::authz::authorize;
    use crate::test_support::{context, profile};
    use temper_core::types::ids::ProfileId;

    /// The owner of a personal context is admitted; a stranger is refused with the missing-context
    /// refusal, as is a missing context.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_owner_is_admitted_and_a_stranger_reads_not_found(pool: PgPool) {
        let owner = ProfileId::from(profile::insert(&pool, "share-read-owner").await);
        let stranger = ProfileId::from(profile::insert(&pool, "share-read-stranger").await);
        let ctx = context::insert_personal(&pool, *owner, "listed", "listed").await;

        let admitted = authorize::<ContextShareReadAuthority>(&pool, Principal::Bare(owner), ctx)
            .await
            .expect("the owner may list");
        assert_eq!(admitted.authority(), ContextShareReadAuthority::Administers);

        for (who, caller, subject) in [
            ("stranger", stranger, ctx),
            ("missing", owner, Uuid::now_v7()),
        ] {
            match authorize::<ContextShareReadAuthority>(&pool, Principal::Bare(caller), subject)
                .await
            {
                Err(ApiError::NotFound(message)) => assert_eq!(message, CONTEXT_REFUSAL, "{who}"),
                other => panic!("{who}: expected the missing-context refusal, got {other:?}"),
            }
        }
    }
}
