//! Cloud configuration loaded from `~/.config/temper/config.toml`.
//!
//! Uses the canonical [`TemperConfig`] from `temper-core` as the single source
//! of truth. Path resolution, default construction, and parsing all live in
//! `temper_core::types::config`. This module re-exports the core helpers and
//! adds client-specific conveniences (API URL resolution, OAuth config, and
//! building a fully-configured client).

use temper_core::types::config::{AuthProvider, TemperConfig};

// ---------------------------------------------------------------------------
// Load / resolve  (delegated to temper-core)
// ---------------------------------------------------------------------------

/// Load cloud config from `~/.config/temper/config.toml`.
///
/// Returns a [`TemperConfig`] with defaults when the file does not exist.
/// Returns an error only if the file exists but cannot be parsed.
pub fn load_cloud_config() -> crate::error::Result<TemperConfig> {
    temper_core::types::config::load_config().map_err(crate::error::ClientError::Other)
}

/// Load cloud config from an explicit path (used in tests).
pub fn load_cloud_config_from(path: &std::path::Path) -> crate::error::Result<TemperConfig> {
    temper_core::types::config::load_config_from(path).map_err(crate::error::ClientError::Other)
}

/// Return the API base URL, letting `TEMPER_API_URL` take priority.
pub fn api_url(config: &TemperConfig) -> String {
    std::env::var("TEMPER_API_URL").unwrap_or_else(|_| config.cloud.api_url.clone())
}

/// Resolve the on-disk auth file path for this session.
///
/// Thin wrapper over [`crate::auth::auth_path_with`] (the single source of
/// truth for auth-path precedence) — passes the caller-provided config so
/// the `auth.path` field is honored without an internal re-load.
///
/// Precedence (highest to lowest):
/// 1. `TEMPER_AUTH_PATH` env var
/// 2. `auth.path` field in `config.toml` (tilde-expanded)
/// 3. Default: `~/.config/temper/auth.json`
///
/// Cloud sessions never call this — they read tokens from `TEMPER_TOKEN`
/// via [`crate::auth::MemoryTokenStore`] and never touch disk.
pub fn auth_path(config: &TemperConfig) -> std::path::PathBuf {
    crate::auth::auth_path_with(Some(config))
}

/// Build an [`OAuthConfig`](crate::login::OAuthConfig) from the active provider.
///
/// Returns an error when the named provider is not present in the config,
/// or when `auth.provider` is set to `"none"` (cloud sync disabled).
pub fn oauth_config(config: &TemperConfig) -> crate::error::Result<crate::login::OAuthConfig> {
    let provider: &AuthProvider = config
        .auth
        .providers
        .iter()
        .find(|p| p.name == config.auth.provider)
        .ok_or_else(|| {
            let msg = if config.auth.provider == "none" || config.auth.providers.is_empty() {
                "cloud sync is disabled for this vault — run `temper config edit` and set \
                 `auth.provider` to a configured provider, or re-run `temper init` and \
                 pick an auth provider"
                    .to_string()
            } else {
                format!(
                    "auth provider '{}' not found in [[auth.providers]] — run \
                     `temper config edit` to fix",
                    config.auth.provider
                )
            };
            crate::error::ClientError::Other(msg)
        })?;
    let instance = api_url(config);
    Ok(crate::login::OAuthConfig {
        authorize_url: provider.authorize_url.clone(),
        token_url: provider.token_url.clone(),
        client_id: provider.client_id.clone(),
        audience: Some(provider.audience.clone()),
        callback_url: provider.callback_url.clone(),
        scopes: provider.scopes.clone(),
        instance_url: crate::discovery::reads_sign_in_server(
            provider.discover,
            &instance,
            &provider.client_id,
        )
        .then_some(instance),
    })
}

/// Build client from explicit config and an explicit [`crate::auth::TokenStore`].
///
/// When the store resolves a current [`crate::auth::StoredAuth`], its access
/// token is set as a request-path override on the underlying `HttpClient`,
/// except over a store that mints ([`crate::auth::TokenStore::mints_on_load`]),
/// which the client reads for every request instead. A stored grant that carries
/// a refresh token is renewed once when the API refuses its access token, and
/// the refused request is sent again. The store is still held
/// for refresh / logout / status, so cloud sessions never reach for a disk
/// fallback.
pub fn build_client_from(
    config: &TemperConfig,
    store: std::sync::Arc<dyn crate::auth::TokenStore>,
    surface: temper_workflow::operations::Surface,
) -> crate::error::Result<crate::TemperClient> {
    let url = validated_api_url(config)?;
    let auth = store.load()?;
    let device_id = auth.as_ref().and_then(|a| a.device_id.clone());

    let renewable = !store.mints_on_load()
        && auth
            .as_ref()
            .is_some_and(|auth| auth.refresh_token.is_some());

    // A store that mints is read for every request, so a token it re-mints reaches the wire.
    let client = if store.mints_on_load() {
        crate::TemperClient::new(&url, device_id, surface, store)?
    } else if let Some(auth) = auth {
        crate::TemperClient::with_token(
            &url,
            device_id,
            surface,
            secrecy::ExposeSecret::expose_secret(&auth.access_token).to_string(),
            store,
        )?
    } else {
        crate::TemperClient::new(&url, device_id, surface, store)?
    };

    let client = match oauth_config(config) {
        Ok(oauth) if renewable => client.with_oauth(oauth).renewing_refused_tokens(),
        Ok(oauth) => client.with_oauth(oauth),
        Err(e) => {
            tracing::debug!("OAuth config not available: {e}");
            client
        }
    };

    Ok(client)
}

/// Build an ambient [`TemperClient`](crate::TemperClient) — the credential is held outside
/// this process — against the configured API URL.
///
/// The [`build_client_from`] counterpart for `TEMPER_AUTH=ambient`, with the same URL
/// validation under the operator-facing name. No OAuth config is attached: there is no grant
/// here to log in to or refresh.
pub fn build_ambient_client_from(
    config: &TemperConfig,
    auth: &crate::auth::AmbientAuth,
    surface: temper_workflow::operations::Surface,
) -> crate::error::Result<crate::TemperClient> {
    let url = validated_api_url(config)?;
    crate::TemperClient::ambient(&url, surface, auth)
}

/// The configured API URL, validated under the operator-facing name — `TEMPER_API_URL` /
/// `cloud.api_url` — so a refusal names the variable the caller can fix.
///
/// The empty case is deliberately left to `HttpClient::new`, whose message names the fix
/// ("run `temper init`") rather than the parse failure. `TemperClient::new` re-validates as
/// `base_url` for direct constructors; a URL that passes here passes there.
fn validated_api_url(config: &TemperConfig) -> crate::error::Result<String> {
    let url = api_url(config);
    if !url.is_empty() {
        crate::endpoint::validate_endpoint(&url, "api_url")?;
    }
    Ok(url)
}

/// Convenience: load config and build a fully-configured [`TemperClient`](crate::TemperClient)
/// with an explicit [`crate::auth::TokenStore`].
///
/// Callers choose the store (typically `DiskTokenStore::default_path()` for
/// local CLI sessions, `MemoryTokenStore::from_env_required()` for cloud).
/// There is no "default store" here — store selection belongs at the CLI entry
/// point, not the client builder.
pub fn build_client(
    store: std::sync::Arc<dyn crate::auth::TokenStore>,
    surface: temper_workflow::operations::Surface,
) -> crate::error::Result<crate::TemperClient> {
    let config = load_cloud_config()?;
    build_client_from(&config, store, surface)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    use temper_core::types::config::{AuthConfig, CloudSection};

    /// Find a provider in the Vec by name (test convenience).
    fn find_provider<'a>(config: &'a TemperConfig, name: &str) -> &'a AuthProvider {
        config
            .auth
            .providers
            .iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("provider {name} not found"))
    }

    // --- load_cloud_config ---

    #[test]
    fn default_config_has_no_usable_provider() {
        let config = TemperConfig::default();
        assert_eq!(config.auth.provider, "none");
        assert!(config.auth.providers.is_empty());
        assert_eq!(config.cloud.api_url, "");
    }

    #[test]
    fn returns_unconfigured_defaults_when_file_absent() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let config = load_cloud_config_from(&path).unwrap();
        assert_eq!(config.auth.provider, "none");
        assert!(config.auth.providers.is_empty());
        assert_eq!(config.cloud.api_url, "");
    }

    #[test]
    fn parses_valid_config_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let toml = r#"
[vault]
path = "~/projects/knowledge"

[auth]
provider = "my_provider"

[[auth.providers]]
name          = "my_provider"
authorize_url = "https://example.com/auth"
token_url     = "https://example.com/token"
client_id     = "abc123"
audience      = "https://example.com/api"
scopes        = ["openid", "profile"]

[cloud]
api_url = "https://api.example.com"
"#;
        fs::write(&path, toml).unwrap();
        let config = load_cloud_config_from(&path).unwrap();
        assert_eq!(config.auth.provider, "my_provider");
        assert_eq!(config.cloud.api_url, "https://api.example.com");
        let p = find_provider(&config, "my_provider");
        assert_eq!(p.client_id, "abc123");
        assert_eq!(p.scopes, vec!["openid", "profile"]);
    }

    #[test]
    fn returns_error_on_invalid_toml() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[[[ not valid toml").unwrap();
        assert!(load_cloud_config_from(&path).is_err());
    }

    // --- api_url ---

    #[test]
    fn api_url_env_var_takes_priority() {
        let mut config = TemperConfig::default();
        config.cloud.api_url = "https://config-host.example.com".to_string();
        let url = temp_env::with_var(
            "TEMPER_API_URL",
            Some("https://env-host.example.com"),
            || api_url(&config),
        );
        assert_eq!(url, "https://env-host.example.com");
        let url = temp_env::with_var("TEMPER_API_URL", None::<&str>, || api_url(&config));
        assert_eq!(url, "https://config-host.example.com");
    }

    // --- auth_path ---

    #[test]
    fn auth_path_falls_back_to_default_when_neither_env_nor_config_set() {
        let config = TemperConfig::default();
        let path = temp_env::with_var("TEMPER_AUTH_PATH", None::<&str>, || auth_path(&config));
        assert_eq!(path, crate::auth::auth_json_path());
    }

    #[test]
    fn auth_path_uses_config_field_when_env_unset() {
        let mut config = TemperConfig::default();
        config.auth.path = Some("/tmp/custom/auth.json".to_string());
        let path = temp_env::with_var("TEMPER_AUTH_PATH", None::<&str>, || auth_path(&config));
        assert_eq!(path, std::path::PathBuf::from("/tmp/custom/auth.json"));
    }

    #[test]
    fn auth_path_env_var_takes_priority_over_config() {
        let mut config = TemperConfig::default();
        config.auth.path = Some("/tmp/from-config/auth.json".to_string());
        let path = temp_env::with_var("TEMPER_AUTH_PATH", Some("/tmp/from-env/auth.json"), || {
            auth_path(&config)
        });
        assert_eq!(path, std::path::PathBuf::from("/tmp/from-env/auth.json"));
    }

    #[test]
    fn auth_path_ignores_empty_env_var() {
        let mut config = TemperConfig::default();
        config.auth.path = Some("/tmp/from-config/auth.json".to_string());
        let path = temp_env::with_var("TEMPER_AUTH_PATH", Some(""), || auth_path(&config));
        assert_eq!(path, std::path::PathBuf::from("/tmp/from-config/auth.json"));
    }

    // --- oauth_config ---

    #[test]
    fn oauth_config_success() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let toml = r#"
[vault]
path = "~/vault"

[auth]
provider = "neon_auth"

[[auth.providers]]
name          = "neon_auth"
authorize_url = "https://id.example.com/auth"
token_url     = "https://id.example.com/token"
client_id     = "client_xyz"
audience      = "https://id.example.com/api"
scopes        = ["openid"]
"#;
        fs::write(&path, toml).unwrap();
        let config = load_cloud_config_from(&path).unwrap();
        let oauth = oauth_config(&config).unwrap();
        assert_eq!(oauth.client_id, "client_xyz");
        assert_eq!(oauth.scopes, vec!["openid"]);
        assert_eq!(
            oauth.audience,
            Some("https://id.example.com/api".to_string())
        );
    }

    /// The instance URL `oauth_config` reads the sign-in server from, for a config whose one
    /// provider has `client_id` and `discover`, and whose `cloud.api_url` is `api_url`.
    fn reads_from(api_url: &str, client_id: &str, discover: bool) -> Option<String> {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let marker = if discover { "discover = true\n" } else { "" };
        let toml = format!(
            r#"
[vault]
path = "~/vault"

[auth]
provider = "auth0"

[[auth.providers]]
name          = "auth0"
authorize_url = "https://idp.example.com/authorize"
token_url     = "https://idp.example.com/oauth/token"
client_id     = "{client_id}"
audience      = "https://temperkb.io/api"
{marker}
[cloud]
api_url = "{api_url}"
"#
        );
        fs::write(&path, toml).unwrap();
        let config = load_cloud_config_from(&path).unwrap();
        temp_env::with_var("TEMPER_API_URL", None::<&str>, || {
            oauth_config(&config).unwrap().instance_url
        })
    }

    #[test]
    fn a_hosted_config_written_before_the_marker_reads_the_instance() {
        use crate::discovery::{HOSTED_API_URL, HOSTED_CLIENT_ID};
        assert_eq!(
            reads_from(HOSTED_API_URL, HOSTED_CLIENT_ID, false).as_deref(),
            Some(HOSTED_API_URL)
        );
    }

    #[test]
    fn the_marker_reads_the_instance_at_any_api_url() {
        assert_eq!(
            reads_from("https://rehearsal.example.com", "any-client", true).as_deref(),
            Some("https://rehearsal.example.com")
        );
    }

    #[test]
    fn any_other_config_reads_nothing_from_the_instance() {
        use crate::discovery::{HOSTED_API_URL, HOSTED_CLIENT_ID};
        assert_eq!(
            reads_from("https://temper.acme.com", "acme-cli", false),
            None
        );
        assert_eq!(reads_from(HOSTED_API_URL, "acme-cli", false), None);
        assert_eq!(
            reads_from("https://temper.acme.com", HOSTED_CLIENT_ID, false),
            None
        );
    }

    #[test]
    fn oauth_config_missing_provider_returns_error() {
        let config = TemperConfig {
            vault: temper_core::types::config::CloudVaultConfig {
                path: "~/vault".to_string(),
            },
            sync: Default::default(),
            skill: Default::default(),
            auth: AuthConfig {
                provider: "nonexistent".to_string(),
                providers: Vec::new(),
                path: None,
            },
            cloud: CloudSection::default(),
            llm: Default::default(),
            cli: Default::default(),
            memory: None,
        };
        let err = oauth_config(&config).unwrap_err();
        let msg = err.to_string();
        // With empty providers, the helpful error guides the user
        assert!(
            msg.contains("cloud sync is disabled") || msg.contains("temper config edit"),
            "expected helpful guidance, got: {msg}"
        );
    }

    #[test]
    fn oauth_config_none_provider_returns_disabled_hint() {
        let config = TemperConfig {
            vault: temper_core::types::config::CloudVaultConfig {
                path: "~/vault".to_string(),
            },
            sync: Default::default(),
            skill: Default::default(),
            auth: AuthConfig {
                provider: "none".to_string(),
                providers: Vec::new(),
                path: None,
            },
            cloud: CloudSection::default(),
            llm: Default::default(),
            cli: Default::default(),
            memory: None,
        };
        let err = oauth_config(&config).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("cloud sync is disabled"),
            "expected disabled hint, got: {msg}"
        );
    }

    #[test]
    fn oauth_config_errors_for_unconfigured_default() {
        // A fresh, unconfigured vault cannot build an OAuth config — the caller
        // is told to run `temper init`.
        let config = TemperConfig::default();
        let err = oauth_config(&config).expect_err("unconfigured config has no provider");
        let msg = err.to_string();
        assert!(
            msg.contains("cloud sync is disabled") || msg.contains("temper init"),
            "expected a 'run temper init' style error, got: {msg}"
        );
    }

    #[test]
    fn config_file_overrides_defaults() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let toml = r#"
[vault]
path = "~/vault"

[auth]
provider = "keycloak"

[[auth.providers]]
name          = "keycloak"
authorize_url = "https://sso.example.com/auth"
token_url     = "https://sso.example.com/token"
client_id     = "custom-client"
audience      = "custom-api"
scopes        = ["openid", "profile"]
"#;
        fs::write(&path, toml).unwrap();
        let config = load_cloud_config_from(&path).unwrap();
        assert_eq!(config.auth.provider, "keycloak");
        let p = find_provider(&config, "keycloak");
        assert_eq!(p.audience, "custom-api");
    }

    // --- build_client smoke test ---

    #[test]
    fn build_client_without_configuration_names_the_fix() {
        // Point TEMPER_GLOBAL_CONFIG at a non-existent path inside a temp dir
        // so load_config() falls back to TemperConfig::default() instead of
        // reading the developer's real ~/.config/temper/config.toml (which
        // might be in any format at any time).
        //
        // `[amended]` The old contract — construction succeeds with an empty
        // api_url and the refusal fires at first request — moved to
        // construction when endpoint validation landed: every request puts
        // the bearer token on that URL, so the scheme and the emptiness are
        // checked at the same seam. Same error, same message, earlier.
        let dir = TempDir::new().unwrap();
        let nonexistent = dir.path().join("no-such-config.toml");
        let store: std::sync::Arc<dyn crate::auth::TokenStore> =
            std::sync::Arc::new(crate::auth::MemoryTokenStore::empty());
        let result = temp_env::with_vars(
            [
                ("TEMPER_GLOBAL_CONFIG", Some(nonexistent.to_str().unwrap())),
                ("TEMPER_API_URL", None),
            ],
            || build_client(store, temper_workflow::operations::Surface::CliCloud),
        );
        let err = result.expect_err("empty api_url must be refused at construction");
        assert!(
            matches!(err, crate::error::ClientError::NotConfigured(ref msg)
                if msg.contains("temper init")),
            "expected an actionable NotConfigured, got {err:?}"
        );
    }

    // --- build_client_from ---

    #[test]
    fn build_client_from_refuses_a_plaintext_non_loopback_api_url() {
        // The refusal must surface here — at the builder, before any network
        // attempt — naming the variable and the one fix (https). `api_url()`
        // reads the environment, so pin it unset.
        temp_env::with_var("TEMPER_API_URL", None::<&str>, || {
            let config = TemperConfig {
                cloud: CloudSection {
                    api_url: "http://temper.example.com".to_string(),
                },
                ..TemperConfig::default()
            };
            let store: std::sync::Arc<dyn crate::auth::TokenStore> =
                std::sync::Arc::new(crate::auth::MemoryTokenStore::empty());
            let err = build_client_from(
                &config,
                store,
                temper_workflow::operations::Surface::CliCloud,
            )
            .expect_err("plaintext non-loopback must be refused");
            assert!(
                matches!(err, crate::error::ClientError::NotConfigured(_)),
                "expected NotConfigured, got {err:?}"
            );
            let msg = err.to_string();
            assert!(msg.contains("api_url"), "names the variable: {msg}");
            assert!(msg.contains("use https"), "names the fix: {msg}");
        });
    }

    #[test]
    fn build_client_from_allows_loopback_plaintext() {
        temp_env::with_var("TEMPER_API_URL", None::<&str>, || {
            let store: std::sync::Arc<dyn crate::auth::TokenStore> =
                std::sync::Arc::new(crate::auth::MemoryTokenStore::empty());

            // Loopback plaintext is the dev workflow, not a refusal.
            let loopback = TemperConfig {
                cloud: CloudSection {
                    api_url: "http://127.0.0.1:9966".to_string(),
                },
                ..TemperConfig::default()
            };
            build_client_from(
                &loopback,
                store.clone(),
                temper_workflow::operations::Surface::CliCloud,
            )
            .expect("loopback plaintext is allowed");
        });
    }

    #[test]
    fn build_client_from_uses_config_api_url() {
        let config = TemperConfig {
            cloud: CloudSection {
                api_url: "https://test.example.com".to_string(),
            },
            ..TemperConfig::default()
        };
        let auth = crate::auth::StoredAuth {
            provider: crate::auth::Provider::auth0("test.auth0.com"),
            access_token: "test-token".to_string().into(),
            refresh_token: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            profile_id: None,
            device_id: Some("test-device".to_string()),
        };
        let store: std::sync::Arc<dyn crate::auth::TokenStore> =
            std::sync::Arc::new(crate::auth::MemoryTokenStore::with_auth(auth));
        let client = build_client_from(
            &config,
            store,
            temper_workflow::operations::Surface::CliCloud,
        )
        .unwrap();
        // Client was constructed without reading disk — verify it exists
        assert!(format!("{:?}", client).contains("test.example.com"));
    }
}
