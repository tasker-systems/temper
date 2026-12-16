//! Who may list the teams a context is shared into: whoever may share or unshare it.
//!
//! The share and unshare acts are gated two-sided ([`super::TwoSidedAuthority`]): administer the
//! context AND manage the target team, or be a system admin outside someone else's personal space.
//! A list has no target team, so the context side is the whole question here, and it is asked by
//! **calling** [`super::ContextAdminAuthority`], whose admitting arms are exactly that side: the
//! object probe `context_service::caller_administers_context`, then the system-admin arm that stops
//! at personal space. Nothing is restated. The admin arm admits by authority rather than by the
//! row, so it also asks `context_service::context_exists`, the probe share and unshare run after
//! their gate: a missing id is refused here as it is there.
//!
//! What differs is the refusal. Every denial renders the not-found a missing context gets
//! (`CONTEXT_REFUSAL`): the shares name teams, so even a caller who reads the context learns
//! nothing from a refusal, and a system admin stopped at someone else's personal context is not
//! told whose it is. Its one caller, `context_service::list_shares`, takes a person, as share and
//! unshare do.

use async_trait::async_trait;
use sqlx::PgPool;
use uuid::Uuid;

use super::{ContextAdminAuthority, Principal, ScopedAuthority};
use crate::error::{ApiError, ApiResult};
use crate::services::context_service::{self, CONTEXT_REFUSAL};

/// Who may list a context's team shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextShareReadAuthority {
    /// The profile owner of a personal context, or a caller who `can_manage` its owning team.
    Administers,
    /// A system admin, on any existing context but someone else's personal one.
    SystemAdmin,
    /// Anyone else → the missing-context `404`.
    None,
}

#[async_trait]
impl ScopedAuthority for ContextShareReadAuthority {
    type Subject = Uuid;

    async fn resolve(pool: &PgPool, principal: Principal<'_>, context_id: Uuid) -> ApiResult<Self> {
        Ok(
            match ContextAdminAuthority::resolve(pool, principal, context_id).await? {
                ContextAdminAuthority::Administers => ContextShareReadAuthority::Administers,
                // The admin arm admits by authority, not by the row: an id with no context behind
                // it would otherwise be answered as shared into nothing.
                ContextAdminAuthority::SystemAdmin => {
                    if context_service::context_exists(pool, context_id).await? {
                        ContextShareReadAuthority::SystemAdmin
                    } else {
                        ContextShareReadAuthority::None
                    }
                }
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
mod tests;
