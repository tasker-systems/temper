//! `temper admin oidc render-env` — the I/O shell around the pure `crate::oidc_settings` core.
//!
//! Reads only its flags, none of which takes a secret, and writes the checked bundle to stdout. It
//! needs no sign-in and changes nothing: the operator sets each value where the bundle says.

use crate::cli::AdminOidcRenderEnvArgs;
use crate::commands::admin_saml::{parse_clients, parse_grouped_pairs};
use crate::error::{Result, TemperError};
use crate::oidc_settings::{self, ConnectorConfig, GlobalLifetimes, OidcSettingsConfig};
use crate::output;

/// Parse repeated `client_id:field=seconds` entries.
fn parse_lifetimes(raw: &[String]) -> Result<Vec<(String, String, u64)>> {
    raw.iter()
        .map(|entry| {
            let shaped = entry.split_once('=').and_then(|(key, seconds)| {
                let (client_id, field) = key.rsplit_once(':')?;
                let seconds = seconds.trim().parse::<u64>().ok()?;
                let (client_id, field) = (client_id.trim(), field.trim());
                (!client_id.is_empty() && !field.is_empty())
                    .then(|| (client_id.to_owned(), field.to_owned(), seconds))
            });
            shaped.ok_or_else(|| {
                TemperError::Config(format!(
                    "--lifetime '{entry}' must be client_id:field=seconds"
                ))
            })
        })
        .collect()
}

/// Build the run's config from its flags. Shape errors in a flag are refused here; whether the
/// values cohere is the core's `check`.
pub fn config_from_args(args: AdminOidcRenderEnvArgs) -> Result<OidcSettingsConfig> {
    Ok(OidcSettingsConfig {
        base_url: args.base_url,
        api_origin: args.api_origin,
        app_url: args.app_url,
        provider_name: args.provider_name,
        cli_client_id: args.cli_client_id,
        ui_client_id: args.ui_client_id,
        mcp_client_id: args.mcp_client_id,
        mcp_redirects: args.mcp_redirects,
        slack_link_client_id: args.slack_link_client_id,
        desktop_client_id: args.desktop_client_id,
        extra_clients: parse_clients(&args.clients)?,
        lifetimes: parse_lifetimes(&args.lifetimes)?,
        extra_post_logout: parse_grouped_pairs(
            &args.post_logout,
            "--post-logout",
            "client_id=address",
        )?,
        globals: GlobalLifetimes {
            access_ttl_secs: args.access_ttl,
            refresh_ttl_secs: args.refresh_ttl,
            refresh_chain_max_secs: args.refresh_chain_max,
            refresh_replay_grace_secs: args.refresh_replay_grace,
        },
        mcp_audience: args.mcp_audience,
        retired_issuers: args.retired_issuers,
        connector: ConnectorConfig {
            connector_key: args.connector_key,
            issuer: args.upstream_issuer,
            client_id: args.upstream_client_id,
            verified_email_sub_prefixes: args.verified_email_prefixes,
        },
    })
}

/// `temper admin oidc render-env`: print the checked bundle, or refuse naming the setting.
pub fn render_env(args: AdminOidcRenderEnvArgs) -> Result<()> {
    let config = config_from_args(args)?;
    let text = oidc_settings::render_checked(&config)
        .map_err(|refused| TemperError::Config(format!("refused: {refused}")))?;
    print!("{text}");
    output::hint(
        "Run the connector command first, before the API is promoted with these settings. Set \
         each value in the project named above it, and each secret straight into that project's \
         environment.",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn the_api_origin_is_required_and_never_assumed_from_the_base_url() {
        let args = [
            "temper",
            "admin",
            "oidc",
            "render-env",
            "--base-url=https://temper.example.org/",
            "--cli-client-id=cli",
            "--ui-client-id=ui",
            "--mcp-client-id=mcp",
            "--connector-key=idp",
            "--upstream-issuer=https://idp.example.com/",
            "--upstream-client-id=upstream",
        ];
        let Err(refused) = crate::cli::Cli::try_parse_from(args) else {
            panic!("a run without --api-origin must be refused");
        };
        assert!(refused.to_string().contains("--api-origin"), "{refused}");

        let given = args
            .into_iter()
            .chain(["--api-origin=https://api.temper.example.org"]);
        assert!(crate::cli::Cli::try_parse_from(given).is_ok());
    }

    #[test]
    fn lifetimes_parse_as_client_field_and_seconds() {
        let parsed = parse_lifetimes(&[
            "cli-0001:access_ttl_seconds=86400".to_owned(),
            " web:0002 : refresh_ttl_seconds = 60 ".to_owned(),
        ])
        .expect("valid");
        assert_eq!(
            parsed,
            vec![
                (
                    "cli-0001".to_owned(),
                    "access_ttl_seconds".to_owned(),
                    86_400
                ),
                ("web:0002".to_owned(), "refresh_ttl_seconds".to_owned(), 60),
            ]
        );
        for bad in [
            "cli=60",
            "cli:access_ttl_seconds",
            ":access_ttl_seconds=1",
            "c:f=1d",
        ] {
            assert!(parse_lifetimes(&[bad.to_owned()]).is_err(), "{bad}");
        }
    }
}
