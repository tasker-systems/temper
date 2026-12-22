//! The upstream OpenID Connect sign-in connector doors: list, set and remove a `kb_oidc_idp` row,
//! each write a system admin's recorded act.
//!
//! The active connector decides who may sign in to an instance running its own authorization
//! server: which upstream `iss` is trusted, under which provider tag its subjects resolve, and whose
//! upstream email assertions are believed. So both writes follow the admin re-check pattern: the
//! [`SystemAdmin`] proof is minted on the pool by the caller, and asked again under the governance
//! lock on the write's own transaction before the write (`auth::is_system_admin_locked`). A
//! demotion committed since the proof refuses; one in flight waits for the act.
//!
//! The row change and its `oidc_connector_changed` record are one statement,
//! `_admin_oidc_connector_write` (migration `20261222000010`), which also holds the one-active rule
//! to commit under its table lock. This module validates what the writer would refuse less
//! legibly, checks the provider tag against the deployment, and maps the writer's named outcomes
//! to the wire.

use sqlx::PgPool;
use temper_workflow::operations::Surface;

use temper_core::types::oidc_connector::{
    OidcConnector, OidcConnectors, RemoveOidcConnectorOutcome, SetOidcConnectorOutcome,
    SetOidcConnectorRequest,
};

use crate::auth::SystemAdmin;
use crate::error::{ApiError, ApiResult};

/// What the writer answers. Only `changed` wrote anything.
#[derive(serde::Deserialize)]
struct WriteAnswer {
    outcome: String,
    #[serde(default)]
    connector: Option<OidcConnector>,
    #[serde(default)]
    active_key: Option<String>,
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::BadRequest(msg.into())
}

/// A connector key: lowercase letters, digits and hyphens, starting with a letter or digit, at most
/// 63 characters. The table's CHECK holds the same rule.
fn refuse_bad_key(key: &str) -> ApiResult<()> {
    let ok = !key.is_empty()
        && key.len() <= 63
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !key.starts_with('-');
    if ok {
        Ok(())
    } else {
        Err(bad(
            "connector_key must be 1 to 63 lowercase letters, digits or hyphens, not starting \
             with a hyphen",
        ))
    }
}

/// A value carried byte for byte to the upstream or compared byte for byte with one: non-empty and
/// free of whitespace.
fn refuse_blank(name: &str, value: &str) -> ApiResult<()> {
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return Err(bad(format!(
            "{name} must be non-empty and contain no whitespace"
        )));
    }
    Ok(())
}

/// The issuer is compared byte for byte with every upstream `id_token`'s `iss`, and discovery is
/// fetched from it, so it must be an `https://` URL with a host and no query or fragment.
fn refuse_bad_issuer(issuer: &str) -> ApiResult<()> {
    refuse_blank("issuer", issuer)?;
    let host = issuer.strip_prefix("https://").unwrap_or("");
    if host.is_empty() || host.starts_with('/') || issuer.contains(['?', '#']) {
        return Err(bad(
            "issuer must be an https:// URL with a host and no query or fragment, exactly as the \
             upstream's id_tokens carry it in `iss`",
        ));
    }
    Ok(())
}

fn validate(key: &str, req: &SetOidcConnectorRequest, deployment_provider: &str) -> ApiResult<()> {
    refuse_bad_key(key)?;
    refuse_bad_issuer(&req.issuer)?;
    refuse_blank("client_id", &req.client_id)?;
    refuse_blank("provider_tag", &req.provider_tag)?;
    for prefix in &req.verified_email_sub_prefixes {
        refuse_blank("each verified_email_sub_prefixes entry", prefix)?;
    }
    // The API resolves a token's `sub` under its `AUTH_PROVIDER_NAME`, and sign-in through the
    // connector is refused unless the tag equals it. Refusing here as well puts a mismatch in
    // front of the operator who wrote it, rather than in front of the first member to sign in.
    if req.provider_tag != deployment_provider {
        return Err(bad(format!(
            "provider_tag `{}` does not equal this deployment's AUTH_PROVIDER_NAME `{}`; sign-in \
             through the connector would be refused. Nothing was written",
            req.provider_tag, deployment_provider
        )));
    }
    Ok(())
}

/// Every connector, by key. Empty means sign-in goes to the SAML upstream.
pub async fn list(pool: &PgPool, _admin: &SystemAdmin) -> ApiResult<OidcConnectors> {
    let connectors = sqlx::query_as!(
        OidcConnector,
        r#"SELECT connector_key, is_active, issuer, client_id, provider_tag,
                  verified_email_sub_prefixes, created, updated
             FROM kb_oidc_idp ORDER BY connector_key"#
    )
    .fetch_all(pool)
    .await?;
    Ok(OidcConnectors { connectors })
}

async fn write(
    pool: &PgPool,
    admin: &SystemAdmin,
    surface: Surface,
    act: &str,
    key: &str,
    req: Option<&SetOidcConnectorRequest>,
) -> ApiResult<(WriteAnswer, sqlx::Transaction<'static, sqlx::Postgres>)> {
    let mut tx = pool.begin().await?;
    if !crate::auth::is_system_admin_locked(&mut tx, admin.actor()).await? {
        return Err(ApiError::Forbidden);
    }
    let emitter =
        temper_substrate::writes::resolve_emitter(&mut *tx, admin.actor(), surface.marker())
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    let raw = sqlx::query_scalar!(
        r#"SELECT _admin_oidc_connector_write(
                  p_emitter => $1, p_actor => $2, p_act => $3, p_key => $4, p_issuer => $5,
                  p_client_id => $6, p_provider_tag => $7, p_prefixes => $8,
                  p_active => $9) AS "w!""#,
        emitter.uuid(),
        *admin.actor(),
        act,
        key,
        req.map(|r| r.issuer.as_str()),
        req.map(|r| r.client_id.as_str()),
        req.map(|r| r.provider_tag.as_str()),
        req.map(|r| r.verified_email_sub_prefixes.as_slice()),
        req.map(|r| r.active),
    )
    .fetch_one(&mut *tx)
    .await?;
    let answer: WriteAnswer = serde_json::from_value(raw)
        .map_err(|e| ApiError::Internal(format!("_admin_oidc_connector_write: {e}")))?;
    Ok((answer, tx))
}

fn answered_connector(answer: &mut WriteAnswer) -> ApiResult<OidcConnector> {
    answer.connector.take().ok_or_else(|| {
        ApiError::Internal(format!(
            "_admin_oidc_connector_write answered {} without the connector",
            answer.outcome
        ))
    })
}

/// Set (create or replace) the connector `key`. `deployment_provider` is this deployment's
/// `AUTH_PROVIDER_NAME`; a `provider_tag` that differs is refused (`400`, nothing written).
/// Activating a connector while another is active is refused (`409`, naming the active one); the
/// operator deactivates or removes that one first, so two connectors never serve sign-in at once.
/// The same values again answer `changed: false` and record nothing. `surface` is the surface the
/// act arrived on, recorded as its emitter.
pub async fn set(
    pool: &PgPool,
    admin: &SystemAdmin,
    surface: Surface,
    key: &str,
    req: &SetOidcConnectorRequest,
    deployment_provider: &str,
) -> ApiResult<SetOidcConnectorOutcome> {
    validate(key, req, deployment_provider)?;
    let (mut answer, tx) = write(pool, admin, surface, "set", key, Some(req)).await?;
    let changed = match answer.outcome.as_str() {
        "changed" => true,
        "noop" => false,
        "another_active" => {
            let other = answer.active_key.as_deref().unwrap_or("another connector");
            return Err(ApiError::Conflict(format!(
                "connector `{other}` is active; deactivate or remove it before activating `{key}`. \
                 Nothing was written"
            )));
        }
        other => {
            return Err(ApiError::Internal(format!(
                "_admin_oidc_connector_write answered {other}"
            )))
        }
    };
    let connector = answered_connector(&mut answer)?;
    tx.commit().await?;
    Ok(SetOidcConnectorOutcome { connector, changed })
}

/// Remove the connector `key`. `404` when there is none. Removing the active connector returns
/// sign-in to the SAML upstream at the next authorize request. `surface` is recorded as the act's
/// emitter.
pub async fn remove(
    pool: &PgPool,
    admin: &SystemAdmin,
    surface: Surface,
    key: &str,
) -> ApiResult<RemoveOidcConnectorOutcome> {
    refuse_bad_key(key)?;
    let (mut answer, tx) = write(pool, admin, surface, "removed", key, None).await?;
    match answer.outcome.as_str() {
        "changed" => {}
        "absent" => {
            return Err(ApiError::NotFound(format!(
                "no OIDC connector has connector_key `{key}`"
            )))
        }
        other => {
            return Err(ApiError::Internal(format!(
                "_admin_oidc_connector_write answered {other}"
            )))
        }
    }
    let removed = answered_connector(&mut answer)?;
    tx.commit().await?;
    Ok(RemoveOidcConnectorOutcome { removed })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(issuer: &str, tag: &str, prefixes: &[&str]) -> SetOidcConnectorRequest {
        SetOidcConnectorRequest {
            issuer: issuer.to_string(),
            client_id: "upstream-app".to_string(),
            provider_tag: tag.to_string(),
            verified_email_sub_prefixes: prefixes.iter().map(|p| p.to_string()).collect(),
            active: true,
        }
    }

    #[test]
    fn a_well_formed_connector_passes() {
        validate(
            "auth0",
            &req(
                "https://tenant.example.com/",
                "neon_auth",
                &["google-oauth2|"],
            ),
            "neon_auth",
        )
        .expect("valid");
    }

    #[test]
    fn a_provider_tag_other_than_the_deployments_is_refused() {
        let err = validate(
            "auth0",
            &req("https://tenant.example.com/", "auth0", &[]),
            "neon_auth",
        )
        .unwrap_err();
        assert!(
            matches!(&err, ApiError::BadRequest(m) if m.contains("AUTH_PROVIDER_NAME")),
            "{err:?}"
        );
    }

    #[test]
    fn an_issuer_that_is_not_https_with_a_host_is_refused() {
        for issuer in [
            "http://tenant.example.com/",
            "https://",
            "https:///path",
            "https://tenant.example.com/?x=1",
            "https://tenant.example.com/#f",
            "https://tenant example.com/",
        ] {
            assert!(
                validate("auth0", &req(issuer, "neon_auth", &[]), "neon_auth").is_err(),
                "{issuer} should be refused"
            );
        }
    }

    #[test]
    fn an_empty_prefix_which_would_believe_every_subject_is_refused() {
        assert!(validate(
            "auth0",
            &req("https://tenant.example.com/", "neon_auth", &[""]),
            "neon_auth"
        )
        .is_err());
    }

    #[test]
    fn a_malformed_key_is_refused() {
        for key in ["", "-a", "Auth0", "a b", &"a".repeat(64)] {
            assert!(refuse_bad_key(key).is_err(), "{key:?} should be refused");
        }
    }
}
