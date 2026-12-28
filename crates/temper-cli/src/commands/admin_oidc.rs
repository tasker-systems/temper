//! `temper admin oidc` — list, set and remove the upstream OpenID Connect sign-in connector through
//! the admin door. Each change is a system admin's act, recorded as `oidc_connector_changed`. The
//! upstream client secret is never an argument: it belongs in the deployment's environment.

use temper_core::types::oidc_connector::SetOidcConnectorRequest;

use crate::error::Result;

/// `temper admin oidc list`.
pub async fn list(
    client: &temper_client::TemperClient,
    fmt: crate::format::OutputFormat,
) -> Result<()> {
    let out = client
        .admin()
        .list_oidc_connectors()
        .await
        .map_err(crate::actions::runtime::client_err_to_temper)?;
    println!("{}", crate::format::render(&out, fmt)?);
    Ok(())
}

/// `temper admin oidc set <key>`.
pub async fn set(
    client: &temper_client::TemperClient,
    connector_key: &str,
    body: SetOidcConnectorRequest,
    fmt: crate::format::OutputFormat,
) -> Result<()> {
    let out = client
        .admin()
        .set_oidc_connector(connector_key, &body)
        .await
        .map_err(crate::actions::runtime::client_err_to_temper)?;
    println!("{}", crate::format::render(&out, fmt)?);
    Ok(())
}

/// `temper admin oidc remove <key>`.
pub async fn remove(
    client: &temper_client::TemperClient,
    connector_key: &str,
    fmt: crate::format::OutputFormat,
) -> Result<()> {
    let out = client
        .admin()
        .remove_oidc_connector(connector_key)
        .await
        .map_err(crate::actions::runtime::client_err_to_temper)?;
    println!("{}", crate::format::render(&out, fmt)?);
    Ok(())
}
