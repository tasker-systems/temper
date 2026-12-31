//! The key that makes a repeated body append safe: what counts as the same request, and the record
//! of the appends that landed (`kb_body_append_keys`).
//!
//! Both queries run in the update's own transaction, under the resource's writer lock, so two sends
//! of one key never both find it unused.

use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use temper_core::error::TemperError;
use temper_core::types::ids::{ProfileId, ResourceId};
use temper_core::types::provenance::ProvenanceSource;
use temper_workflow::types::managed_meta::ManagedMeta;

use super::db_backend::api_err;
use crate::commands::{GoalPatch, MoveSpec, UpdateResource};

/// A second, different request under a key that already landed.
pub const KEY_REUSED: &str =
    "idempotency_key was already used on this resource for a different update; nothing was \
     written. Mint a new key for a new append";

/// A key that landed on a resource whose block history, or a field of it, was scrubbed since, or whose
/// text a person erasure emptied. What it was sent with is no longer known, so a repeat cannot be told
/// from a different request: it is refused, never sent on to append again.
pub const KEY_CLEARED: &str =
    "idempotency_key was already used on this resource, and the record of what it added has since \
     been scrubbed; nothing was written now. Read the body to see what is there, and mint a new key \
     for a new append";

/// What a key stands for, as it is hashed. A field added here changes every hash, so a retry sent
/// across that deploy is refused as a different request; leave a new field out when it is absent.
#[derive(Serialize)]
struct KeyedRequest<'a> {
    key: Uuid,
    text: &'a str,
    sources: &'a [ProvenanceSource],
    title: &'a Option<String>,
    slug: &'a Option<String>,
    managed_meta: &'a Option<ManagedMeta>,
    open_meta: &'a Option<serde_json::Value>,
    open_meta_add: &'a Option<serde_json::Value>,
    goal: &'a Option<GoalPatch>,
    move_to: &'a Option<MoveSpec>,
    context_ref: &'a Option<String>,
}

/// A keyed append: its key, and the hash of the request the key stands for.
pub(crate) struct AppendKey {
    key: Uuid,
    request_hash: String,
}

impl AppendKey {
    /// The key `cmd` appends under, or `None` when it appends without one or does not append.
    pub(crate) fn of(cmd: &UpdateResource) -> Result<Option<Self>, TemperError> {
        let Some(body) = cmd.body.as_ref() else {
            return Ok(None);
        };
        let Some(key) = body.append.as_ref().and_then(|a| a.idempotency_key) else {
            return Ok(None);
        };
        // Everything the update would write. Left out: `expect` and `if_match`, since a repeat is
        // often sent with a fresher token, and the act, which says who and why, not what.
        let UpdateResource {
            resource: _,
            title,
            slug,
            body: _,
            managed_meta,
            open_meta,
            open_meta_add,
            goal,
            move_to,
            context_ref,
            expect: _,
            if_match: _,
            act: _,
            origin: _,
        } = cmd;
        let request = serde_json::to_value(KeyedRequest {
            key,
            text: &body.content,
            sources: &body.sources,
            title,
            slug,
            managed_meta,
            open_meta,
            open_meta_add,
            goal,
            move_to,
            context_ref,
        })
        .map_err(api_err)?;
        Ok(Some(Self {
            key,
            // Canonical, so that the same metadata in another key order is the same request.
            request_hash: temper_core::hash::hash_canonical_json(&request),
        }))
    }

    /// Hold the caller's profile row to the end of the transaction, so that erasing the caller waits
    /// for the append or the append for it. [`Self::record`]'s foreign key takes the same lock, but
    /// after the append's events have locked the caller's entity, which an erasure locks after the
    /// profile: the two would deadlock.
    pub(crate) async fn hold_caller(
        &self,
        conn: &mut PgConnection,
        caller: ProfileId,
    ) -> Result<(), TemperError> {
        sqlx::query_scalar!(
            "SELECT id FROM kb_profiles WHERE id = $1 FOR KEY SHARE",
            caller.uuid(),
        )
        .fetch_optional(conn)
        .await
        .map_err(api_err)?;
        Ok(())
    }

    /// The token this key's append answered, if it already landed; [`KEY_REUSED`] if the key landed
    /// with a different request, or [`KEY_CLEARED`] if what it landed with was scrubbed.
    pub(crate) async fn landed(
        &self,
        conn: &mut PgConnection,
        resource: ResourceId,
        caller: ProfileId,
    ) -> Result<Option<String>, TemperError> {
        let row = sqlx::query!(
            "SELECT request_hash, body_token
               FROM kb_body_append_keys
              WHERE resource_id = $1 AND profile_id = $2 AND idempotency_key = $3",
            resource.uuid(),
            caller.uuid(),
            self.key,
        )
        .fetch_optional(conn)
        .await
        .map_err(api_err)?;
        let Some(row) = row else {
            return Ok(None);
        };
        match (row.request_hash, row.body_token) {
            (Some(hash), Some(token)) if hash == self.request_hash => Ok(Some(token)),
            (Some(_), _) => Err(TemperError::Conflict(KEY_REUSED.to_owned())),
            (None, _) => Err(TemperError::Conflict(KEY_CLEARED.to_owned())),
        }
    }

    /// Record that this key's append landed and left the body `body_token` names.
    pub(crate) async fn record(
        &self,
        conn: &mut PgConnection,
        resource: ResourceId,
        caller: ProfileId,
        body_token: &str,
    ) -> Result<(), TemperError> {
        sqlx::query!(
            "INSERT INTO kb_body_append_keys
                 (resource_id, profile_id, idempotency_key, request_hash, body_token)
             VALUES ($1, $2, $3, $4, $5)",
            resource.uuid(),
            caller.uuid(),
            self.key,
            self.request_hash,
            body_token,
        )
        .execute(conn)
        .await
        .map_err(api_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
