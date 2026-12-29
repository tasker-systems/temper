//! Settings renderer for an instance on temper's own authorization server with an OpenID Connect
//! upstream — pure core (no I/O), the OIDC sibling of `crate::saml`'s `render_env`.
//!
//! One [`OidcSettingsConfig`] derives every issuer-shaped value from one base URL, and the one
//! address that must reach the API itself from the API's own origin. They make up the API project,
//! the UI project and the steward's machine settings, plus the connector row. The result, a
//! [`SettingsBundle`], is then held to [`check`]: the boot rules the API runs
//! (`temper_auth::config::parse_auth_config`), the authorization server's per-client parsers (the
//! twins in [`client_settings`]), and the agreements between projects that no single process can
//! see. [`render_checked`] prints only a bundle that passes.
//!
//! **No secret value is read, generated, accepted or printed.** Unlike `saml provision`, which mints
//! the signing key and reconcile secret, every secret here is listed by name, to be set straight
//! into the deployment's environment. [`check`] refuses a bundle that renders a value under any of
//! those names.

pub mod client_settings;

use std::collections::BTreeMap;

use serde::Serialize;

use client_settings::{parse_client_lifetimes, parse_post_logout_redirects};

/// The authorization server's door the API serves principal resolution at (`RESOLVE_DOOR` in
/// `packages/temper-cloud/src/oauth/reconcile.ts`).
pub const RESOLVE_DOOR: &str = "/internal/principal/resolve";

/// Global lifetimes written into the bundle. Each is the authorization server's own default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalLifetimes {
    pub access_ttl_secs: u64,
    pub refresh_ttl_secs: u64,
    pub refresh_chain_max_secs: u64,
    pub refresh_replay_grace_secs: u64,
}

impl Default for GlobalLifetimes {
    fn default() -> Self {
        Self {
            access_ttl_secs: 900,
            refresh_ttl_secs: 2_592_000,
            refresh_chain_max_secs: 7_776_000,
            refresh_replay_grace_secs: 10,
        }
    }
}

/// The widest replay grace the authorization server honours.
const MAX_REPLAY_GRACE_SECS: u64 = 3600;

/// The upstream OpenID Connect connector, as `temper admin oidc set` writes it. Its provider tag is
/// not an input: it is the deployment's `AUTH_PROVIDER_NAME`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorConfig {
    pub connector_key: String,
    pub issuer: String,
    pub client_id: String,
    pub verified_email_sub_prefixes: Vec<String>,
}

/// One run's inputs. Every issuer-shaped value is derived from `base_url`, the public address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcSettingsConfig {
    /// The instance's issuer, exactly as tokens will carry `iss` (a trailing slash is kept).
    pub base_url: String,
    /// The API's own origin, which is not the public address when the website answers there: the
    /// website forwards `/api`, `/mcp`, `/oauth` and `/.well-known` to the API, and not `/internal`.
    pub api_origin: String,
    /// The UI's own origin. Defaults to the base URL without its trailing slash.
    pub app_url: Option<String>,
    /// `AUTH_PROVIDER_NAME`, which the connector's provider tag must equal.
    pub provider_name: Option<String>,
    pub cli_client_id: String,
    pub ui_client_id: String,
    pub mcp_client_id: String,
    /// Every redirect the MCP client id may use: loopback paths and remote callbacks.
    pub mcp_redirects: Vec<String>,
    pub slack_link_client_id: Option<String>,
    pub desktop_client_id: Option<String>,
    /// Further `AS_CLIENTS` entries, kept as given.
    pub extra_clients: Vec<(String, Vec<String>)>,
    /// `(client_id, field, seconds)` overrides for `AS_CLIENT_LIFETIMES`.
    pub lifetimes: Vec<(String, String, u64)>,
    /// Further `AS_POST_LOGOUT_REDIRECTS` entries. The UI's own is derived.
    pub extra_post_logout: Vec<(String, Vec<String>)>,
    pub globals: GlobalLifetimes,
    /// `MCP_AUDIENCE`, when it is rendered rather than kept.
    pub mcp_audience: Option<String>,
    /// `AUTH_RETIRED_ISSUERS`: the issuers this cutover replaces.
    pub retired_issuers: Vec<String>,
    pub connector: ConnectorConfig,
}

/// A named setting with a value to set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Setting {
    pub name: &'static str,
    pub value: String,
}

/// A setting listed by name only, or a command, with what the operator does with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Named {
    pub name: &'static str,
    pub note: &'static str,
}

/// One project's part of the bundle.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ProjectSettings {
    /// Non-secret values to set.
    pub set: Vec<Setting>,
    /// Secrets, by name: each is generated or copied straight into the environment.
    pub secrets: Vec<Named>,
    /// Non-secret values chosen at cutover, not derivable now.
    pub to_fill: Vec<Named>,
    /// Settings that must stay unset.
    pub leave_unset: Vec<Named>,
    /// Settings already present that stay as they are.
    pub keep: Vec<Named>,
    /// Values set above that this run cannot tell are right, with what to check.
    pub confirm: Vec<Named>,
    /// What changes for this project on a rollback.
    pub on_rollback: Vec<Named>,
}

impl ProjectSettings {
    fn push(&mut self, name: &'static str, value: impl Into<String>) {
        self.set.push(Setting {
            name,
            value: value.into(),
        });
    }

    /// The value set for `name`, if any.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.set
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.value.as_str())
    }

    #[cfg(test)]
    fn set_mut(&mut self, name: &str) -> Option<&mut String> {
        self.set
            .iter_mut()
            .find(|s| s.name == name)
            .map(|s| &mut s.value)
    }
}

/// The connector row, as written through `temper admin oidc set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConnectorRow {
    pub connector_key: String,
    pub issuer: String,
    pub client_id: String,
    pub provider_tag: String,
    pub verified_email_sub_prefixes: Vec<String>,
    pub active: bool,
}

/// Everything one instance's cutover sets, by project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingsBundle {
    pub api: ProjectSettings,
    pub ui: ProjectSettings,
    pub steward: ProjectSettings,
    pub connector: ConnectorRow,
}

/// A bundle [`check`] refuses, naming the setting at fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsRefused {
    pub setting: String,
    pub reason: String,
}

impl std::fmt::Display for SettingsRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.setting, self.reason)
    }
}

impl std::error::Error for SettingsRefused {}

fn refuse(setting: impl Into<String>, reason: impl Into<String>) -> SettingsRefused {
    SettingsRefused {
        setting: setting.into(),
        reason: reason.into(),
    }
}

/// Every secret any project holds. [`check`] refuses a bundle that sets a value under one.
pub const SECRET_NAMES: &[&str] = &[
    "AS_SIGNING_KEY_PKCS8",
    "INTERNAL_RECONCILE_SECRET",
    "AS_OIDC_CLIENT_SECRET",
    "MCP_PROXY_SECRET",
    "SLACK_LINK_SECRET",
    "SLACK_MINT_SECRET",
    "SLACK_VAULT_ENC_KEY",
    "OIDC_CLIENT_SECRET",
    "AUTH0_CLIENT_SECRET",
    "TEMPER_M2M_CLIENT_SECRET",
    "TEMPER_AUDITOR_M2M_CLIENT_SECRET",
];

/// Append `uri` to `client_id`'s entry unless it is already there.
fn add_redirect(clients: &mut BTreeMap<String, Vec<String>>, client_id: &str, uri: &str) {
    let entry = clients.entry(client_id.to_owned()).or_default();
    if !entry.iter().any(|u| u == uri) {
        entry.push(uri.to_owned());
    }
}

fn json(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("a string-keyed map serializes")
}

impl OidcSettingsConfig {
    /// The base URL with its trailing slashes dropped, which every `{base}/…` value is built on.
    fn origin(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }

    fn app_url(&self) -> String {
        self.app_url
            .clone()
            .unwrap_or_else(|| self.origin().to_owned())
    }

    /// The issuer: the base URL verbatim, trailing slash and all.
    fn issuer(&self) -> String {
        self.base_url.clone()
    }

    /// The API audience, `{base}/api`.
    fn audience(&self) -> String {
        format!("{}/api", self.origin())
    }

    fn provider(&self) -> String {
        self.provider_name.clone().unwrap_or_default()
    }

    /// `AS_CLIENTS`: each first-party client's redirect addresses, then the extra clients'.
    fn clients(&self) -> BTreeMap<String, Vec<String>> {
        let origin = self.origin();
        let app_url = self.app_url();
        let cli_callback = format!("{origin}/api/auth/cli-callback");
        let mut clients: BTreeMap<String, Vec<String>> = BTreeMap::new();
        add_redirect(&mut clients, &self.cli_client_id, &cli_callback);
        add_redirect(
            &mut clients,
            &self.ui_client_id,
            &format!("{app_url}/auth/callback"),
        );
        clients.entry(self.mcp_client_id.clone()).or_default();
        for uri in &self.mcp_redirects {
            add_redirect(&mut clients, &self.mcp_client_id, uri);
        }
        if let Some(slack) = &self.slack_link_client_id {
            add_redirect(
                &mut clients,
                slack,
                &format!("{origin}/api/auth/slack/callback"),
            );
        }
        if let Some(desktop) = &self.desktop_client_id {
            add_redirect(&mut clients, desktop, &cli_callback);
        }
        for (client_id, uris) in &self.extra_clients {
            for uri in uris {
                add_redirect(&mut clients, client_id, uri);
            }
        }

        clients
    }

    /// `AS_CLIENT_LIFETIMES`, as `{client_id: {field: seconds}}`.
    fn client_lifetimes(&self) -> BTreeMap<&str, BTreeMap<&str, u64>> {
        let mut lifetimes: BTreeMap<&str, BTreeMap<&str, u64>> = BTreeMap::new();
        for (client_id, field, seconds) in &self.lifetimes {
            lifetimes
                .entry(client_id)
                .or_default()
                .insert(field, *seconds);
        }

        lifetimes
    }

    /// `AS_POST_LOGOUT_REDIRECTS`: the UI's `APP_URL`, then the extra addresses.
    fn post_logout_redirects(&self) -> BTreeMap<String, Vec<String>> {
        let app_url = self.app_url();
        let mut post_logout: BTreeMap<String, Vec<String>> = BTreeMap::new();
        add_redirect(&mut post_logout, &self.ui_client_id, &app_url);
        for (client_id, addresses) in &self.extra_post_logout {
            for address in addresses {
                add_redirect(&mut post_logout, client_id, address);
            }
        }

        post_logout
    }

    /// The first-party clients register different addresses under their ids, so two of them sharing
    /// an id would merge one's redirects into the other's entry. The CLI and the desktop app
    /// register the same callback, so they alone may share one. The refusal names the later
    /// client's setting. A further client (`--client`) may not reuse a first-party id either.
    fn check_client_ids(&self) -> Result<(), SettingsRefused> {
        let mut first_party: Vec<(&str, &'static str, &'static str)> = vec![
            (&self.ui_client_id, "ui", "OIDC_CLIENT_ID"),
            (&self.cli_client_id, "cli", "AS_CLIENTS"),
            (&self.mcp_client_id, "mcp", "MCP_CLIENT_ID"),
        ];
        if let Some(slack) = &self.slack_link_client_id {
            first_party.push((slack, "slack", "SLACK_LINK_CLIENT_ID"));
        }
        if let Some(desktop) = &self.desktop_client_id {
            first_party.push((desktop, "desktop", "AS_CLIENTS"));
        }
        for (i, (id, role, setting)) in first_party.iter().enumerate() {
            let shared = first_party[..i].iter().find(|(earlier, earlier_role, _)| {
                earlier == id && !matches!((*earlier_role, *role), ("cli", "desktop"))
            });
            if let Some((_, earlier_role, _)) = shared {
                return Err(refuse(
                    *setting,
                    format!(
                        "the {role} client shares its id with the {earlier_role} client; each \
                         first-party client needs its own AS_CLIENTS entry"
                    ),
                ));
            }
        }
        if let Some((client_id, _)) = self
            .extra_clients
            .iter()
            .find(|(client_id, _)| first_party.iter().any(|(id, _, _)| id == client_id))
        {
            return Err(refuse(
                "AS_CLIENTS",
                format!(
                    "a further client reuses the first-party id {client_id:?}; give it its own id"
                ),
            ));
        }
        Ok(())
    }

    /// Derive the bundle. Derivation never refuses; [`check`] does.
    pub fn derive(&self) -> SettingsBundle {
        SettingsBundle {
            api: self.derive_api(),
            ui: self.derive_ui(),
            steward: self.derive_steward(),
            connector: ConnectorRow {
                connector_key: self.connector.connector_key.clone(),
                issuer: self.connector.issuer.clone(),
                client_id: self.connector.client_id.clone(),
                provider_tag: self.provider(),
                verified_email_sub_prefixes: self.connector.verified_email_sub_prefixes.clone(),
                active: true,
            },
        }
    }

    fn derive_api(&self) -> ProjectSettings {
        let issuer = self.issuer();
        let origin = self.origin();
        let audience = self.audience();
        let provider = self.provider();
        let clients = self.clients();
        let lifetimes = self.client_lifetimes();
        let post_logout = self.post_logout_redirects();
        let mut api = ProjectSettings::default();
        api.push("AS_ISSUER", issuer.clone());
        api.push("AUTH_ISSUER", issuer);
        api.push("JWKS_URL", format!("{origin}/oauth/jwks"));
        api.push("AS_AUDIENCE", audience.clone());
        api.push("AUTH_AUDIENCE", audience.clone());
        api.push("AUTH_PROVIDER_NAME", provider.clone());
        api.push("MCP_BASE_URL", origin);
        if let Some(mcp_audience) = &self.mcp_audience {
            api.push("MCP_AUDIENCE", mcp_audience.clone());
        }
        api.push("MCP_CLIENT_ID", self.mcp_client_id.clone());
        api.push("PUBLIC_BASE_URL", origin);
        if let Some(slack) = &self.slack_link_client_id {
            api.push("SLACK_LINK_CLIENT_ID", slack.clone());
        }
        api.push("AS_CLIENTS", json(&clients));
        api.push(
            "AS_ACCESS_TTL_SECONDS",
            self.globals.access_ttl_secs.to_string(),
        );
        api.push(
            "AS_REFRESH_TTL_SECONDS",
            self.globals.refresh_ttl_secs.to_string(),
        );
        api.push(
            "AS_REFRESH_CHAIN_MAX_SECONDS",
            self.globals.refresh_chain_max_secs.to_string(),
        );
        api.push(
            "AS_REFRESH_REPLAY_GRACE_SECONDS",
            self.globals.refresh_replay_grace_secs.to_string(),
        );
        if !lifetimes.is_empty() {
            api.push("AS_CLIENT_LIFETIMES", json(&lifetimes));
        }
        api.push("AS_POST_LOGOUT_REDIRECTS", json(&post_logout));
        api.push(
            "INTERNAL_RESOLVE_URL",
            format!("{}{RESOLVE_DOOR}", self.api_origin.trim_end_matches('/')),
        );
        if same_host(&self.api_origin, &self.base_url) {
            api.confirm.push(Named {
                name: "INTERNAL_RESOLVE_URL",
                note: "is on the public address. The API itself must answer there: the website, \
                       under any of its names, does not forward /internal",
            });
        }
        if !self.retired_issuers.is_empty() {
            api.push("AUTH_RETIRED_ISSUERS", self.retired_issuers.join(","));
            api.on_rollback.push(Named {
                name: "AUTH_RETIRED_ISSUERS",
                note: "unset it before rolling back: rolling back makes a listed issuer \
                       AUTH_ISSUER again, and a retired issuer is never the current one",
            });
        }
        api.on_rollback.push(Named {
            name: "MCP_CLIENT_ID",
            note: "put back the client id registered with the previous provider, if it differs",
        });
        if self.slack_link_client_id.is_some() {
            api.on_rollback.push(Named {
                name: "SLACK_LINK_CLIENT_ID",
                note: "put back the client id registered with the previous provider: the Slack \
                       link signs people in at AUTH_ISSUER as this client",
            });
        }
        api.on_rollback.push(Named {
            name: "temper auth login",
            note: "sign in again through the previous provider before running any admin command: \
                   once rolled back, the API refuses the tokens this authorization server issued",
        });
        api.secrets = vec![
            Named {
                name: "AS_SIGNING_KEY_PKCS8",
                note: "generated at cutover straight into the environment, never written down",
            },
            Named {
                name: "INTERNAL_RECONCILE_SECRET",
                note: "generated straight into the environment; one value serves the API and the \
                       authorization server",
            },
            Named {
                name: "AS_OIDC_CLIENT_SECRET",
                note: "the upstream application's client secret, copied straight from the upstream",
            },
        ];
        api.to_fill = vec![Named {
            name: "AS_SIGNING_KID",
            note: "the key id, chosen with the signing key",
        }];
        api.leave_unset = vec![Named {
            name: "AS_DCR_CONNECT_ENABLED",
            note: "Connect-class registration stays closed",
        }];
        api.keep = vec![Named {
            name: "MCP_PROXY_SECRET",
            note: "secret; the rollback path needs it",
        }];
        if self.mcp_audience.is_none() {
            api.keep.push(Named {
                name: "MCP_AUDIENCE",
                note: "copy the present value; unset means AUTH_AUDIENCE",
            });
        }
        if self.slack_link_client_id.is_some() {
            api.keep.extend([
                Named {
                    name: "SLACK_LINK_SECRET",
                    note: "secret",
                },
                Named {
                    name: "SLACK_MINT_SECRET",
                    note: "secret",
                },
                Named {
                    name: "SLACK_VAULT_ENC_KEY",
                    note: "secret",
                },
            ]);
        }

        api
    }

    fn derive_ui(&self) -> ProjectSettings {
        let origin = self.origin();
        let mut ui = ProjectSettings::default();
        ui.push("APP_URL", self.app_url());
        ui.push("OIDC_ISSUER", self.issuer());
        ui.push("OIDC_CLIENT_ID", self.ui_client_id.clone());
        ui.push(
            "OIDC_DISCOVERY_URL",
            format!("{origin}/.well-known/oauth-authorization-server"),
        );
        ui.push("OIDC_AUDIENCE", self.audience());
        ui.push("OIDC_PUBLIC_CLIENT", "true");
        ui.leave_unset = vec![Named {
            name: "OIDC_CLIENT_SECRET",
            note: "the UI is a public PKCE client of the authorization server",
        }];
        ui.keep = [
            "AUTH0_DOMAIN",
            "AUTH0_CLIENT_ID",
            "AUTH0_CLIENT_SECRET",
            "AUTH0_AUDIENCE",
        ]
        .into_iter()
        .map(|name| Named {
            name,
            note: "kept for rollback until retirement; each OIDC_* value takes precedence",
        })
        .collect();
        ui.keep.push(Named {
            name: "API_BASE_URL",
            note: "the API's own origin, the same one INTERNAL_RESOLVE_URL is built on",
        });
        ui.on_rollback = vec![Named {
            name: "OIDC_*",
            note: "put back the previous values, or unset each one set above to fall back to \
                   AUTH0_*: a set OIDC_* value takes precedence",
        }];

        ui
    }

    fn derive_steward(&self) -> ProjectSettings {
        let origin = self.origin();
        let mut steward = ProjectSettings::default();
        let token_url = format!("{origin}/oauth/token");
        steward.push("TEMPER_M2M_TOKEN_URL", token_url.clone());
        steward.push("TEMPER_AUDITOR_M2M_TOKEN_URL", token_url);
        steward.to_fill = vec![
            Named {
                name: "TEMPER_M2M_CLIENT_ID",
                note: "the steward machine's id, from `temper admin machine issue`",
            },
            Named {
                name: "TEMPER_AUDITOR_M2M_CLIENT_ID",
                note: "the auditor machine's id, from `temper admin machine issue`",
            },
        ];
        steward.secrets = vec![
            Named {
                name: "TEMPER_M2M_CLIENT_SECRET",
                note: "from `temper admin machine rotate-secret`, replaced in place, never unset",
            },
            Named {
                name: "TEMPER_AUDITOR_M2M_CLIENT_SECRET",
                note: "from `temper admin machine rotate-secret`, replaced in place, never unset",
            },
        ];

        steward.keep = ["TEMPER_M2M_AUDIENCE", "TEMPER_AUDITOR_M2M_AUDIENCE"]
            .into_iter()
            .map(|name| Named {
                name,
                note: "may stay; the authorization server ignores it",
            })
            .collect();
        steward.on_rollback = vec![Named {
            name: "TEMPER_M2M_*, TEMPER_AUDITOR_M2M_*",
            note: "put back the previous token URLs, client ids and secrets: keep a way to get \
                   the previous secrets before replacing them",
        }];
        steward
    }
}

/// `https`, or `http` on a loopback host, parsed as the authorization server parses addresses.
fn is_https_or_loopback(url: &url::Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")),
        _ => false,
    }
}

/// A value with no surrounding whitespace, read whole.
fn exact<'a>(project: &'a ProjectSettings, name: &'static str) -> Result<&'a str, SettingsRefused> {
    let value = project
        .get(name)
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| refuse(name, "is not set"))?;
    if value.trim() != value {
        return Err(refuse(name, "has surrounding whitespace"));
    }
    Ok(value)
}

/// An origin: `https` (or `http` on a loopback host), no credentials, path, query or fragment.
/// `allow_trailing_slash` admits the issuer's form, which keeps a trailing slash verbatim.
fn origin_url(
    name: &'static str,
    value: &str,
    allow_trailing_slash: bool,
) -> Result<(), SettingsRefused> {
    let url = url::Url::parse(value).map_err(|_| refuse(name, "is not an absolute URL"))?;
    if !is_https_or_loopback(&url) {
        return Err(refuse(name, "must be https (http only on a loopback host)"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(refuse(name, "must not carry credentials"));
    }
    if url.path() != "/" || url.query().is_some() || value.contains('#') {
        return Err(refuse(
            name,
            "must be an origin, with no path, query or fragment",
        ));
    }
    // Every derived value is built on the text as written, so it must already be the text a URL
    // parser reads: lowercase scheme and host, no default port, no dot segment or backslash.
    let written = value.strip_suffix('/').unwrap_or(value);
    if url.as_str() != format!("{written}/") {
        return Err(refuse(
            name,
            "must be written as a URL parser reads it: lowercase scheme and host, no default \
             port, no dot segment or backslash",
        ));
    }
    if !allow_trailing_slash && value.ends_with('/') {
        return Err(refuse(name, "must not end with a slash"));
    }
    Ok(())
}

/// The registered `AS_CLIENTS`, refused unless it is `{clientId: string[]}` of acceptable URIs.
fn as_clients(api: &ProjectSettings) -> Result<BTreeMap<String, Vec<String>>, SettingsRefused> {
    let raw = exact(api, "AS_CLIENTS")?;
    let clients: BTreeMap<String, Vec<String>> = serde_json::from_str(raw)
        .map_err(|_| refuse("AS_CLIENTS", "must be JSON {clientId: string[]}"))?;
    for (client_id, uris) in &clients {
        if uris.is_empty() {
            return Err(refuse(
                "AS_CLIENTS",
                format!("client {client_id} registers no redirect"),
            ));
        }
        for uri in uris {
            let ok = !uri.contains('#')
                && url::Url::parse(uri).is_ok_and(|u| is_https_or_loopback(&u))
                && uri.trim() == uri;
            if !ok {
                return Err(refuse(
                    "AS_CLIENTS",
                    format!(
                        "client {client_id} lists a redirect that is not an absolute https \
                         address (http only on a loopback host) without a fragment"
                    ),
                ));
            }
        }
    }
    Ok(clients)
}

/// Whether two absolute URLs name one host and port.
fn same_host(a: &str, b: &str) -> bool {
    let host = |raw: &str| {
        let url = url::Url::parse(raw).ok()?;
        Some((url.host_str()?.to_owned(), url.port_or_known_default()))
    };
    host(a).is_some_and(|a| Some(a) == host(b))
}

fn whole_seconds(
    api: &ProjectSettings,
    name: &'static str,
    min: u64,
    max: u64,
) -> Result<(), SettingsRefused> {
    let ok = exact(api, name)?
        .parse::<u64>()
        .is_ok_and(|n| (min..=max).contains(&n));
    if ok {
        Ok(())
    } else {
        Err(refuse(
            name,
            format!("must be a whole number of seconds from {min} to {max}"),
        ))
    }
}

/// `AUTH_RETIRED_ISSUERS`: http(s) issuer URLs, none of them `AUTH_ISSUER` once trailing slashes
/// are dropped. Checked ahead of the API's own boot gate, so the refusal names this setting.
fn check_retired_issuers(api: &ProjectSettings, auth_issuer: &str) -> Result<(), SettingsRefused> {
    let Some(raw) = api.get("AUTH_RETIRED_ISSUERS") else {
        return Ok(());
    };
    for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let is_issuer_url = url::Url::parse(entry)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some());
        if !is_issuer_url {
            return Err(refuse(
                "AUTH_RETIRED_ISSUERS",
                "lists an entry that is not an http(s) issuer URL",
            ));
        }
        if entry.trim_end_matches('/') == auth_issuer.trim_end_matches('/') {
            return Err(refuse(
                "AUTH_RETIRED_ISSUERS",
                "lists AUTH_ISSUER, which this instance still trusts; a retired issuer is never \
                 the current one",
            ));
        }
    }
    Ok(())
}

/// Hold the API project to its boot rules and to the authorization server's parsers.
fn check_api(api: &ProjectSettings) -> Result<BTreeMap<String, Vec<String>>, SettingsRefused> {
    let as_issuer = exact(api, "AS_ISSUER")?;
    let auth_issuer = exact(api, "AUTH_ISSUER")?;
    if auth_issuer != as_issuer {
        return Err(refuse(
            "AUTH_ISSUER",
            "differs from AS_ISSUER; the API matches the `iss` the authorization server mints \
             byte for byte",
        ));
    }
    origin_url("AS_ISSUER", as_issuer, true)?;
    let origin = as_issuer.trim_end_matches('/');

    check_retired_issuers(api, auth_issuer)?;

    // The API's own boot gate, run on exactly what will be deployed.
    let lookup = |name: &str| api.get(name).map(str::to_owned);
    temper_auth::config::parse_auth_config(lookup)
        .map_err(|e| refuse("API boot rules", e.to_string()))?;

    let provider = exact(api, "AUTH_PROVIDER_NAME")?;
    if !is_token(provider) {
        return Err(refuse(
            "AUTH_PROVIDER_NAME",
            "must not contain whitespace or control characters",
        ));
    }

    for name in ["MCP_BASE_URL", "PUBLIC_BASE_URL"] {
        if exact(api, name)? != origin {
            return Err(refuse(name, "must be AS_ISSUER without its trailing slash"));
        }
    }

    let clients = as_clients(api)?;
    let registered: Vec<&str> = clients.keys().map(String::as_str).collect();

    let mcp = exact(api, "MCP_CLIENT_ID")?;
    if !clients.contains_key(mcp) {
        return Err(refuse(
            "MCP_CLIENT_ID",
            "is not an AS_CLIENTS client id, so the MCP surface refuses to boot",
        ));
    }

    whole_seconds(
        api,
        "AS_ACCESS_TTL_SECONDS",
        1,
        client_settings::MAX_LIFETIME_SECONDS,
    )?;
    whole_seconds(
        api,
        "AS_REFRESH_TTL_SECONDS",
        1,
        client_settings::MAX_LIFETIME_SECONDS,
    )?;
    whole_seconds(
        api,
        "AS_REFRESH_CHAIN_MAX_SECONDS",
        1,
        client_settings::MAX_LIFETIME_SECONDS,
    )?;
    whole_seconds(
        api,
        "AS_REFRESH_REPLAY_GRACE_SECONDS",
        0,
        MAX_REPLAY_GRACE_SECS,
    )?;

    parse_client_lifetimes(api.get("AS_CLIENT_LIFETIMES"), &registered)
        .map_err(|e| refuse("AS_CLIENT_LIFETIMES", e.to_string()))?;

    if api
        .get("INTERNAL_RESOLVE_URL")
        .is_none_or(|v| v.trim().is_empty())
    {
        return Err(refuse(
            "INTERNAL_RESOLVE_URL",
            "is not set, so refresh chains would be minted with no owner an administrator can end",
        ));
    }
    let resolve = exact(api, "INTERNAL_RESOLVE_URL")?;
    // Whitespace on the text as written, because a URL parser percent-encodes a space in a path.
    let resolve_ok = !resolve.contains(char::is_whitespace)
        && url::Url::parse(resolve).is_ok_and(|u| {
            is_https_or_loopback(&u)
                && u.username().is_empty()
                && u.password().is_none()
                && u.path().ends_with(RESOLVE_DOOR)
        });
    if !resolve_ok {
        return Err(refuse(
            "INTERNAL_RESOLVE_URL",
            format!(
                "must be an https URL (http only on a loopback host) with no credentials, whose \
                 path ends with {RESOLVE_DOOR}"
            ),
        ));
    }

    if api.get("AS_DCR_CONNECT_ENABLED").is_some() {
        return Err(refuse(
            "AS_DCR_CONNECT_ENABLED",
            "must be left unset, so Connect-class registration stays closed",
        ));
    }

    Ok(clients)
}

/// Whether a rendered value holds a control character, as text or, when it is JSON, inside one of
/// its strings, where rendering writes it as an escape. As text a newline would split the
/// `NAME=value` line; in either form the deployment would read a value nobody meant to give.
fn holds_control(value: &str) -> bool {
    fn in_json(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(s) => s.contains(char::is_control),
            serde_json::Value::Array(items) => items.iter().any(in_json),
            serde_json::Value::Object(map) => map
                .iter()
                .any(|(key, value)| key.contains(char::is_control) || in_json(value)),
            _ => false,
        }
    }
    value.contains(char::is_control) || serde_json::from_str(value).is_ok_and(|v| in_json(&v))
}

/// Hold a bundle to every rule the deployment will apply to it, and to the agreements between its
/// projects. The first refusal is returned, naming its setting.
pub fn check(bundle: &SettingsBundle) -> Result<(), SettingsRefused> {
    for project in [&bundle.api, &bundle.ui, &bundle.steward] {
        if let Some(s) = project.set.iter().find(|s| SECRET_NAMES.contains(&s.name)) {
            return Err(refuse(s.name, "is a secret and is never rendered"));
        }
        if let Some(s) = project.set.iter().find(|s| holds_control(&s.value)) {
            return Err(refuse(s.name, "contains a control character"));
        }
    }

    let api = &bundle.api;
    let clients = check_api(api)?;
    let issuer = exact(api, "AS_ISSUER")?;
    let origin = issuer.trim_end_matches('/');

    let ui = &bundle.ui;
    let app_url = exact(ui, "APP_URL")?;
    origin_url("APP_URL", app_url, false)?;
    if same_host(exact(api, "INTERNAL_RESOLVE_URL")?, app_url) {
        return Err(refuse(
            "INTERNAL_RESOLVE_URL",
            "is on the website's host (APP_URL), and the website does not forward /internal, so \
             the call would be answered 404 and refresh chains would have no owner. Give \
             --api-origin the API's own origin, the value of the website's API_BASE_URL. If the \
             API itself answers there, give the website's address as --app-url",
        ));
    }
    if exact(ui, "OIDC_ISSUER")? != issuer {
        return Err(refuse("OIDC_ISSUER", "differs from AS_ISSUER"));
    }
    let ui_id = exact(ui, "OIDC_CLIENT_ID")?;
    let ui_callback = format!("{app_url}/auth/callback");
    if !clients.get(ui_id).is_some_and(|u| u.contains(&ui_callback)) {
        return Err(refuse(
            "OIDC_CLIENT_ID",
            "is not an AS_CLIENTS client id registering APP_URL/auth/callback",
        ));
    }
    if exact(ui, "OIDC_DISCOVERY_URL")?
        != format!("{origin}/.well-known/oauth-authorization-server")
    {
        return Err(refuse(
            "OIDC_DISCOVERY_URL",
            "must be the authorization server's metadata, \
             AS_ISSUER/.well-known/oauth-authorization-server",
        ));
    }
    if Some(exact(ui, "OIDC_AUDIENCE")?) != api.get("AS_AUDIENCE") {
        return Err(refuse("OIDC_AUDIENCE", "differs from AS_AUDIENCE"));
    }
    if exact(ui, "OIDC_PUBLIC_CLIENT")? != "true" {
        return Err(refuse(
            "OIDC_PUBLIC_CLIENT",
            "must be true: the UI holds no client secret for the authorization server",
        ));
    }

    // The UI signs out to APP_URL, so that is the one address registered for it.
    let registered: Vec<&str> = clients.keys().map(String::as_str).collect();
    let post_logout = parse_post_logout_redirects(api.get("AS_POST_LOGOUT_REDIRECTS"), &registered)
        .map_err(|e| refuse("AS_POST_LOGOUT_REDIRECTS", e.to_string()))?;
    let ui_addresses = post_logout.get(ui_id).map(Vec::as_slice).unwrap_or(&[]);
    if ui_addresses.is_empty() || ui_addresses.iter().any(|a| a != app_url) {
        return Err(refuse(
            "AS_POST_LOGOUT_REDIRECTS",
            "must register exactly the UI's APP_URL for the UI's client id",
        ));
    }

    if let Some(slack) = api.get("SLACK_LINK_CLIENT_ID") {
        if slack == ui_id {
            return Err(refuse(
                "SLACK_LINK_CLIENT_ID",
                "equals the UI's client id; the Slack link needs its own AS_CLIENTS entry, \
                 since lifetimes are set per client id",
            ));
        }
        let callback = format!("{}/api/auth/slack/callback", exact(api, "PUBLIC_BASE_URL")?);
        if clients.get(slack).map(Vec::as_slice) != Some(std::slice::from_ref(&callback)) {
            return Err(refuse(
                "AS_CLIENTS",
                "the Slack link client's entry must hold only PUBLIC_BASE_URL/api/auth/slack/callback",
            ));
        }
    }

    let token_url = format!("{origin}/oauth/token");
    for name in ["TEMPER_M2M_TOKEN_URL", "TEMPER_AUDITOR_M2M_TOKEN_URL"] {
        if exact(&bundle.steward, name)? != token_url {
            return Err(refuse(name, "must be AS_ISSUER/oauth/token"));
        }
    }

    check_connector(&bundle.connector, exact(api, "AUTH_PROVIDER_NAME")?)
}

fn is_connector_key(key: &str) -> bool {
    let mut chars = key.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    first_ok
        && key.len() <= 63
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn check_connector(row: &ConnectorRow, provider: &str) -> Result<(), SettingsRefused> {
    if row.provider_tag != provider {
        return Err(refuse(
            "connector provider_tag",
            "differs from AUTH_PROVIDER_NAME, so the authorization server refuses the login",
        ));
    }
    if !is_connector_key(&row.connector_key) {
        return Err(refuse(
            "connector connector_key",
            "must be lowercase letters, digits and hyphens, starting with a letter or digit, at \
             most 63 characters",
        ));
    }
    if !is_bare_https_issuer(&row.issuer) {
        return Err(refuse(
            "connector issuer",
            "must be an https:// URL with a bare host, an optional numeric port, no userinfo, no \
             backslash and no query or fragment, exactly as the upstream's id_tokens carry `iss`",
        ));
    }
    if !is_token(&row.client_id) {
        return Err(refuse(
            "connector client_id",
            "must be non-empty, with no whitespace or control characters",
        ));
    }
    if !row.verified_email_sub_prefixes.iter().all(|p| is_token(p)) {
        return Err(refuse(
            "connector verified_email_sub_prefixes",
            "a prefix must be non-empty, with no whitespace or control characters",
        ));
    }
    Ok(())
}

/// Non-empty, with no whitespace or control characters: the connector's rule for its text fields.
fn is_token(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The connector's issuer rule, on the raw text: `https://`, then a bare host with an optional
/// numeric port, no userinfo or brackets, and no query, fragment or backslash anywhere.
fn is_bare_https_issuer(issuer: &str) -> bool {
    if !is_token(issuer) {
        return false;
    }
    let Some(rest) = issuer.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    !host.is_empty()
        && port_ok
        && !host.contains(['@', '[', ']', ':'])
        && !issuer.contains(['?', '#', '\\'])
}

fn render_names(out: &mut String, heading: &str, names: &[Named]) {
    if names.is_empty() {
        return;
    }
    out.push_str(&format!("# {heading}\n"));
    for n in names {
        out.push_str(&format!("#   {} — {}\n", n.name, n.note));
    }
}

/// A section heading padded with rules to a fixed width.
fn render_heading(out: &mut String, heading: &str) {
    let rule = 72usize.saturating_sub(heading.chars().count() + 6).max(2);
    out.push_str(&format!("# ── {heading} {}\n", "─".repeat(rule)));
}

fn render_project(out: &mut String, heading: &str, project: &ProjectSettings) {
    render_heading(out, heading);
    for s in &project.set {
        out.push_str(&format!("{}={}\n", s.name, s.value));
    }
    render_names(out, "Confirm before setting:", &project.confirm);
    render_names(
        out,
        "Secrets, by name only. Set each straight into the environment:",
        &project.secrets,
    );
    render_names(out, "To fill at cutover (not secret):", &project.to_fill);
    render_names(out, "Leave unset:", &project.leave_unset);
    render_names(out, "Keep as they are:", &project.keep);
    render_names(out, "On rollback:", &project.on_rollback);
}

/// The bundle as text: the connector row as the `temper admin oidc set` command that writes it, then
/// `NAME=value` lines per project, with names-only lists as comments.
pub fn render(bundle: &SettingsBundle) -> String {
    let mut out = String::new();
    render_connector(&mut out, &bundle.connector);
    render_project(
        &mut out,
        "API project (temper-api + authorization server)",
        &bundle.api,
    );
    render_project(&mut out, "UI project (temper-ui)", &bundle.ui);
    render_project(
        &mut out,
        "Steward project (machine settings)",
        &bundle.steward,
    );
    out
}

/// The connector section, first because it is the one step that must be done before the API is
/// promoted: afterwards nobody can sign in until it exists, and writing it needs a sign-in.
fn render_connector(out: &mut String, row: &ConnectorRow) {
    let mut args = vec![
        "temper".to_owned(),
        "admin".to_owned(),
        "oidc".to_owned(),
        "set".to_owned(),
        row.connector_key.clone(),
        "--issuer".to_owned(),
        row.issuer.clone(),
        "--client-id".to_owned(),
        row.client_id.clone(),
        "--provider-tag".to_owned(),
        row.provider_tag.clone(),
    ];
    for prefix in &row.verified_email_sub_prefixes {
        args.push("--verified-email-prefix".to_owned());
        args.push(prefix.clone());
    }
    if row.active {
        args.push("--active".to_owned());
    }
    render_heading(out, "Connector row (first, before the API is promoted)");
    out.push_str(
        "# Run this signed in through the present provider, before the API is promoted with the\n\
         # settings below. Once it is, sign-in fails until an active connector exists, and the\n\
         # present provider's token is refused, so this command could no longer be run.\n\
         # If AS_ISSUER is already set on the running API, this switches sign-in at once: set\n\
         # AS_OIDC_CLIENT_SECRET there and redeploy first.\n",
    );
    out.push_str(&shell_words::join(args));
    out.push('\n');
}

/// Derive, check and render: the text of a bundle that passes, or the refusal naming its setting.
pub fn render_checked(config: &OidcSettingsConfig) -> Result<String, SettingsRefused> {
    config.check_client_ids()?;
    let bundle = config.derive();
    check(&bundle)?;
    Ok(render(&bundle))
}

#[cfg(test)]
mod tests;
