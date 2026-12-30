//! The key that makes a repeated body append safe: what counts as the same request, and the record
//! of the appends that landed (`kb_body_append_keys`).
//!
//! Both queries run in the update's own transaction, under the resource's writer lock, so two sends
//! of one key never both find it unused.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use temper_core::error::TemperError;
use temper_core::types::ids::{ProfileId, ResourceId};

use super::db_backend::api_err;
use crate::commands::UpdateResource;

/// A second, different request under a key that already landed.
pub const KEY_REUSED: &str =
    "idempotency_key was already used on this resource for a different update; nothing was \
     written. Mint a new key for a new append";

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
        let request = json!({
            "key": key,
            "text": body.content,
            "sources": body.sources,
            "title": title,
            "slug": slug,
            "managed_meta": managed_meta,
            "open_meta": open_meta,
            "open_meta_add": open_meta_add,
            "goal": goal,
            "move_to": move_to,
            "context_ref": context_ref,
        });
        Ok(Some(Self {
            key,
            request_hash: hash(&request),
        }))
    }

    /// The token this key's append answered, if it already landed; [`KEY_REUSED`] if the key landed
    /// with a different request.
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
        match row {
            None => Ok(None),
            Some(row) if row.request_hash == self.request_hash => Ok(Some(row.body_token)),
            Some(_) => Err(TemperError::Conflict(KEY_REUSED.to_owned())),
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

fn hash(request: &Value) -> String {
    Sha256::digest(request.to_string().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
