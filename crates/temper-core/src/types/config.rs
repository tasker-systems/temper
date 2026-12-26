use serde::{Deserialize, Serialize};
use validator::Validate;

/// Environment variable that overrides the on-disk auth file location used by
/// `DiskTokenStore`. Resolution precedence (highest to lowest): this env var,
/// `auth.path` in `config.toml`, default (`~/.config/temper/auth.json`).
///
/// Cloud sessions never consult this — they read tokens from `TEMPER_TOKEN`
/// via `MemoryTokenStore` and must not touch disk regardless.
pub const TEMPER_AUTH_PATH_ENV: &str = "TEMPER_AUTH_PATH";

/// Merge policy for conflict resolution within a subscription scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum MergePolicy {
    /// Require explicit resolution by the caller — no auto-merge.
    #[default]
    Manual,
    /// Auto-merge: keep both contributions with section attribution
    Auto,
}

/// A subscription — defines which resources to materialize locally via
/// `temper pull <context>`.
///
/// Subscriptions scope projection pulls to specific contexts, teams, and/or
/// doc types. Resources matching any subscription are included in the
/// local projection. Stored in `config.toml` under `[[sync.subscriptions]]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncSubscription {
    /// Context name to subscribe to (e.g., "temper", "tasker")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Team slug to subscribe to (e.g., "platform-team")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Optional doc type filter (e.g., ["research", "concept"])
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub doc_types: Vec<String>,
    /// Merge policy for conflicts in this subscription scope
    #[serde(default)]
    pub merge: MergePolicy,
}

/// Sync configuration section of config.toml.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncConfig {
    /// Whether to run local-only manifest pre-flight on every temper command
    #[serde(default)]
    pub auto: bool,
    /// Resource subscriptions — what to materialize locally
    #[serde(default)]
    pub subscriptions: Vec<SyncSubscription>,
}

/// Cloud-aware configuration — `~/.config/temper/config.toml`.
///
/// Separate from the vault-local `temper.toml` (which configures vault
/// directories and indexing). This config holds auth, sync, and CLI preferences
/// for the cloud-connected temper experience.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudConfig {
    pub vault: CloudVaultConfig,
    #[serde(default)]
    pub sync: SyncConfig,
}

/// Vault path reference in cloud config.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct CloudVaultConfig {
    /// Path to the local vault directory
    #[validate(length(min = 1, message = "vault path cannot be empty"))]
    pub path: String,
}

/// Sync subscriptions — which contexts are synced.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncSubscriptions {
    #[serde(default)]
    pub contexts: Vec<String>,
}

/// Sync config — which contexts are synced.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnifiedSyncConfig {
    #[serde(default)]
    pub subscriptions: SyncSubscriptions,
}

/// Skill generation config.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct SkillConfig {
    #[serde(default = "default_skill_output")]
    #[validate(length(min = 1, message = "skill output path cannot be empty"))]
    pub output: String,
}

fn default_skill_output() -> String {
    // The vendor-neutral `~/.agents` location — the same default `skill install --target agents`
    // resolves to. An existing config that still names `~/.claude/skills/temper` keeps working;
    // this default only governs machines that never wrote a `[skill]` section.
    "~/.agents/skills/temper".to_string()
}

impl Default for SkillConfig {
    fn default() -> Self {
        Self {
            output: default_skill_output(),
        }
    }
}

/// Memory index projection — the rendered file a harness auto-loads. **Absent means the
/// feature is off** — this is `Option` rather than `#[serde(default)]` precisely so
/// "not configured" and "configured empty" stay distinguishable.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[validate(schema(function = "validate_memory_config"))]
pub struct MemoryConfig {
    /// Contexts whose memories reach EVERY project on this machine.
    #[serde(default)]
    pub shared_contexts: Vec<String>,
    /// Contexts for this project. A list — a project may legitimately span contexts.
    #[serde(default)]
    pub project_contexts: Vec<String>,
    /// Where the rendered index is written. Under a split (see
    /// [`shared_index_path`](Self::shared_index_path)) this file carries the
    /// `project_contexts` cohort only.
    #[validate(length(min = 1, message = "memory index_path cannot be empty"))]
    pub index_path: String,
    /// Where the **shared cohort's** index is written — the file that reaches every project
    /// on this machine. `None` is the pre-split shape: every configured context renders
    /// into [`index_path`](Self::index_path), byte-for-byte what earlier versions wrote.
    ///
    /// **Set, the render splits along the context lists rather than growing a second code
    /// path**: `shared_contexts` renders here, `project_contexts` render into `index_path`.
    /// What is deliberately NOT this field's job is the harness half — which file a session
    /// auto-loads, and how the file is registered (an instructions entry, a session hook).
    /// The projection writes files; the harness config decides what reads them. Keeping the
    /// two independent is what lets the same emitted index serve a family of harnesses
    /// instead of one, and is why this field is a path rather than a target name.
    #[validate(length(min = 1, message = "memory shared_index_path cannot be empty"))]
    pub shared_index_path: Option<String>,
    /// Days after which a memory's `verified` date is rendered as UNEXAMINED.
    #[serde(default = "default_stale_after_days")]
    pub stale_after_days: u32,
    /// How many distinct `open_meta.reinforced` dates a memory needs before the index renders it
    /// on its own line. Below it, the memory is **collapsed into a per-section tail line** —
    /// demoted, never dropped.
    ///
    /// **`None` is not "off by default", it is the only honest starting value, and it must stay
    /// undefaulted.** A threshold is a number that can only be set from months of real
    /// reinforcement data; picking one here would be a constant with no evidence behind it, and
    /// every machine would inherit the guess. So this is `Option` with **no** `#[serde(default)]`
    /// — deliberately unlike [`stale_after_days`](Self::stale_after_days) directly above, whose 90
    /// is a rendering nicety rather than a claim about which memories matter.
    ///
    /// Absent means the index renders exactly what it rendered before this key existed, which
    /// `render::tests::an_absent_threshold_renders_byte_for_byte_what_it_rendered_before` asserts
    /// against the whole string.
    pub reinforced_min: Option<u32>,
}

fn default_stale_after_days() -> u32 {
    90
}

impl MemoryConfig {
    /// Every context this machine renders for this project, shared first, deduped — a context
    /// named in both `shared_contexts` and `project_contexts` is fetched and rendered exactly
    /// once. Order is preserved (shared first, then project) so which list "wins" a duplicate is
    /// always the shared entry.
    pub fn all_contexts(&self) -> Vec<&str> {
        let mut seen = std::collections::HashSet::new();
        self.shared_contexts
            .iter()
            .chain(self.project_contexts.iter())
            .map(String::as_str)
            .filter(|ctx| seen.insert(*ctx))
            .collect()
    }
}

fn validate_memory_config(cfg: &MemoryConfig) -> Result<(), validator::ValidationError> {
    if cfg.shared_contexts.is_empty() && cfg.project_contexts.is_empty() {
        return Err(validator::ValidationError::new("memory_no_contexts"));
    }
    // A shared index over no shared contexts is not an empty file that says so — registered
    // with a harness it is a file auto-loaded into EVERY session on the machine that carries
    // no memories and reports no error. Fail the config instead; the split is opt-in and a
    // misconfigured opt-in must refuse to start, not render a stub.
    if cfg.shared_index_path.is_some() && cfg.shared_contexts.is_empty() {
        return Err(validator::ValidationError::new(
            "memory_shared_index_without_shared_contexts",
        ));
    }
    Ok(())
}

/// A single auth provider entry. Stored in `[[auth.providers]]` arrays in TOML.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct AuthProvider {
    /// Provider name — referenced by `auth.provider` to pick the active entry.
    #[validate(length(min = 1, message = "provider name cannot be empty"))]
    pub name: String,
    #[validate(url(message = "authorize_url must be a valid URL"))]
    pub authorize_url: String,
    #[validate(url(message = "token_url must be a valid URL"))]
    pub token_url: String,
    #[validate(length(min = 1, message = "client_id cannot be empty"))]
    pub client_id: String,
    #[validate(url(message = "audience must be a valid URL"))]
    pub audience: String,
    #[serde(default = "default_callback_url")]
    pub callback_url: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// The deployment's registration of the **desktop's own** OAuth public
    /// client — an Auth0 application for the hosted instance, an `AS_CLIENTS`
    /// entry for self-hosted. The CLI never sends this id. Absence is
    /// meaningful: a desktop sign-in with no registration here refuses rather
    /// than falling back to `client_id`, whose registered redirect this
    /// client does not share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_client_id: Option<String>,
    /// Read the sign-in server from the instance at `cloud.api_url` (its
    /// `/.well-known/oauth-authorization-server` document) at every login and
    /// refresh. When that document describes the instance's own authorization
    /// server, its endpoints are used; otherwise this provider's
    /// `authorize_url` and `token_url` are. `temper init`'s hosted preset sets
    /// it; a provider whose `client_id` and `cloud.api_url` are exactly the
    /// hosted instance's reads the document without it. The document is read
    /// at `{cloud.api_url}/.well-known/oauth-authorization-server` only; the
    /// RFC 8414 location for an issuer with a path (the path after the
    /// well-known segment) is not tried.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub discover: bool,
}

fn default_callback_url() -> String {
    // No baked-in host. `temper init` always writes an explicit callback_url
    // (derived from the instance URL); this fallback only applies to a
    // hand-edited config that omits the field, where empty surfaces a clear
    // "callback not configured" failure rather than silently using temperkb.
    String::new()
}

/// Auth configuration.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct AuthConfig {
    #[serde(default = "default_auth_provider")]
    pub provider: String,
    #[serde(default)]
    #[validate(nested)]
    pub providers: Vec<AuthProvider>,
    /// Override for the on-disk auth file path. Tilde-expanded at resolution
    /// time. When `None`, falls back to `~/.config/temper/auth.json`. Has
    /// lower precedence than the `TEMPER_AUTH_PATH` env var.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

fn default_auth_provider() -> String {
    "none".to_string()
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            provider: default_auth_provider(),
            providers: Vec::new(),
            path: None,
        }
    }
}

/// LLM provider type — used to route to the correct backend.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "web-api", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum LlmProviderType {
    #[default]
    Ollama,
    Claude,
    OpenAiCompatible,
}

/// LLM configuration section.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct LlmConfig {
    /// Which LLM backend to use.
    #[serde(default)]
    pub provider: LlmProviderType,
    /// Base URL for the LLM API (e.g. `http://localhost:11434` for ollama).
    /// Defaults to `http://localhost:11434` for ollama-compatible providers.
    #[serde(default)]
    pub url: String,
    /// Model identifier (e.g. `llama3.2:latest`, `claude-sonnet-4-5`).
    /// Defaults vary by provider.
    #[serde(default)]
    pub model: String,
    /// API key — read from `TEMPER_LLM_API_KEY` env var at call site when None.
    /// Only set this field if you want the key in the config file (not recommended).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// HTTP request timeout in seconds for LLM provider calls.
    /// Reasoning / large cloud models may need longer than the default.
    #[serde(default = "default_llm_timeout_secs")]
    pub request_timeout_secs: u64,
}

fn default_llm_timeout_secs() -> u64 {
    300
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: LlmProviderType::default(),
            url: "http://localhost:11434".to_string(),
            model: "llama3.2:latest".to_string(),
            api_key: None,
            request_timeout_secs: default_llm_timeout_secs(),
        }
    }
}

impl LlmConfig {
    /// Load LLM config with env-var precedence over defaults.
    ///
    /// Precedence (highest to lowest):
    /// 1. `TEMPER_LLM_*` env vars override everything
    /// 2. Config file values
    /// 3. Provider-specific defaults (ollama: localhost:11434 / llama3.2:latest)
    ///
    /// This should be called **after** loading the config file, so that
    /// `file_config` contains the parsed file values and env vars can override them.
    pub fn load(file_config: &LlmConfig) -> Self {
        Self {
            provider: std::env::var("TEMPER_LLM_PROVIDER")
                .ok()
                .and_then(|s| serde_json::from_str::<LlmProviderType>(&format!("\"{s}\"")).ok())
                .unwrap_or(file_config.provider),
            url: std::env::var("TEMPER_LLM_URL")
                .ok()
                .unwrap_or_else(|| file_config.url.clone()),
            model: std::env::var("TEMPER_LLM_MODEL")
                .ok()
                .unwrap_or_else(|| file_config.model.clone()),
            api_key: std::env::var("TEMPER_LLM_API_KEY").ok(),
            request_timeout_secs: file_config.request_timeout_secs,
        }
    }
}

/// CLI output-presentation defaults, stored under `[cli]` in config.toml.
///
/// These fields supply the config-file layer of the resolution precedence
/// chain for CLI output settings. Resolution order (highest to lowest):
/// `flag → env → config → tty-default`. That resolution logic lives in
/// the CLI (temper-cli); this struct is intentionally free-form (no
/// `#[validate(...)]` constraints) so the CLI decides what constitutes a
/// valid value and can fall through to defaults when given garbage input.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, Serialize, Deserialize, Validate)]
pub struct CliSection {
    /// Default output format: `"json"` | `"toon"`. `None` when unset.
    #[serde(default)]
    pub format: Option<String>,
    /// Default color choice: `"auto"` | `"always"` | `"never"`. `None` when unset.
    #[serde(default)]
    pub color: Option<String>,
    /// How many recent sessions `temper warmup` surfaces as pointers. `None` when unset.
    #[serde(default)]
    pub warmup_sessions: Option<usize>,
    /// How many active goals `temper warmup` lists. `None` when unset. A cap here is
    /// never silent — the primer always reports the true active total alongside.
    #[serde(default)]
    pub warmup_goals: Option<usize>,
}

/// Cloud API section of the configuration.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct CloudSection {
    /// API base URL (overridden by `TEMPER_API_URL` environment variable).
    /// Empty means "unconfigured" — set by `temper init`.
    #[serde(default = "default_api_url")]
    #[validate(custom(function = "validate_optional_api_url"))]
    pub api_url: String,
}

impl Default for CloudSection {
    fn default() -> Self {
        Self {
            api_url: default_api_url(),
        }
    }
}

fn default_api_url() -> String {
    String::new()
}

/// Allow an empty `api_url` (the unconfigured default) while still rejecting a
/// non-empty value that isn't a valid URL. validator 0.20 exposes
/// `ValidateUrl::validate_url` for `&str`.
fn validate_optional_api_url(value: &str) -> Result<(), validator::ValidationError> {
    use validator::ValidateUrl;
    if value.is_empty() || value.validate_url() {
        Ok(())
    } else {
        Err(validator::ValidationError::new("api_url_invalid"))
    }
}

/// Canonical temper config — `~/.config/temper/config.toml`.
///
/// Single config file replacing the old split model (global config + vault temper.toml).
/// Imported by temper-cli, temper-client, temper-mcp, and any future crate.
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
pub struct TemperConfig {
    #[validate(nested)]
    pub vault: CloudVaultConfig,
    #[serde(default)]
    pub sync: UnifiedSyncConfig,
    #[serde(default)]
    #[validate(nested)]
    pub skill: SkillConfig,
    #[serde(default)]
    #[validate(nested)]
    pub auth: AuthConfig,
    #[serde(default)]
    #[validate(nested)]
    pub cloud: CloudSection,
    #[serde(default)]
    #[validate(nested)]
    pub llm: LlmConfig,
    #[serde(default)]
    #[validate(nested)]
    pub cli: CliSection,
    /// Memory index projection. `None` = feature off.
    #[serde(default)]
    #[validate(nested)]
    pub memory: Option<MemoryConfig>,
}

impl Default for TemperConfig {
    fn default() -> Self {
        Self {
            vault: CloudVaultConfig {
                path: "~/Documents/temper-vault".to_string(),
            },
            sync: Default::default(),
            skill: Default::default(),
            auth: Default::default(),
            cloud: Default::default(),
            llm: Default::default(),
            cli: Default::default(),
            memory: None,
        }
    }
}

/// Backward-compatible alias for `TemperConfig`.
pub type UnifiedConfig = TemperConfig;

// ---------------------------------------------------------------------------
// Shared config path resolution and loading
// ---------------------------------------------------------------------------

/// Expand a leading `~/` to the user's home directory.
pub fn expand_tilde(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if path == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    std::path::PathBuf::from(path)
}

/// Path to the global config file.
///
/// Resolution order:
/// 1. `TEMPER_GLOBAL_CONFIG` env var
/// 2. `~/.config/temper/config.toml`
pub fn global_config_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("TEMPER_GLOBAL_CONFIG") {
        if !p.is_empty() {
            return std::path::PathBuf::from(p);
        }
    }
    expand_tilde("~/.config/temper/config.toml")
}

/// Load and parse the global config from the config file.
///
/// Returns `TemperConfig` with defaults when file is absent.
/// Returns an error only if the file exists but cannot be parsed.
pub fn load_config() -> Result<TemperConfig, String> {
    load_config_from(&global_config_path())
}

/// Load config from a specific path (useful for tests).
pub fn load_config_from(path: &std::path::Path) -> Result<TemperConfig, String> {
    if !path.exists() {
        return Ok(TemperConfig::default());
    }
    let content = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    let cfg: TemperConfig = toml::from_str(&content)
        .map_err(|e| format!("config parse error in {}: {}", path.display(), e))?;
    if let Err(e) = cfg.validate() {
        tracing::warn!(
            path = %path.display(),
            error = %e,
            "config at {} has validation issues — run `temper config edit` to fix",
            path.display()
        );
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_policy_default() {
        assert_eq!(MergePolicy::default(), MergePolicy::Manual);
    }

    #[test]
    fn test_merge_policy_serde() {
        assert_eq!(
            serde_json::to_string(&MergePolicy::Auto).unwrap(),
            "\"auto\""
        );
        assert_eq!(
            serde_json::to_string(&MergePolicy::Manual).unwrap(),
            "\"manual\""
        );
    }

    #[test]
    fn test_cloud_config_toml_roundtrip() {
        let toml_str = r#"
[vault]
path = "~/projects/knowledge"

[sync]
auto = false

[[sync.subscriptions]]
context = "temper"
merge = "manual"

[[sync.subscriptions]]
team = "platform-team"
doc_types = ["research", "concept"]
merge = "auto"
"#;
        let config: CloudConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.vault.path, "~/projects/knowledge");
        assert!(!config.sync.auto);
        assert_eq!(config.sync.subscriptions.len(), 2);
        assert_eq!(
            config.sync.subscriptions[0].context.as_deref(),
            Some("temper")
        );
        assert_eq!(config.sync.subscriptions[0].merge, MergePolicy::Manual);
        assert_eq!(
            config.sync.subscriptions[1].team.as_deref(),
            Some("platform-team")
        );
        assert_eq!(config.sync.subscriptions[1].merge, MergePolicy::Auto);
        assert_eq!(
            config.sync.subscriptions[1].doc_types,
            vec!["research", "concept"]
        );
    }

    #[test]
    fn test_cloud_config_minimal_toml() {
        let toml_str = r#"
[vault]
path = "~/vault"
"#;
        let config: CloudConfig = toml::from_str(toml_str).unwrap();
        assert!(!config.sync.auto);
        assert!(config.sync.subscriptions.is_empty());
    }

    #[test]
    fn stale_cli_section_and_skill_framework_parse_without_error() {
        // Forward-compat guarantee: configs with unknown fields inside `[cli]`
        // (e.g. `progress`) and unknown fields inside `[skill]` (e.g.
        // `framework`) must still parse without error.
        //
        // This works because none of the config structs use
        // `#[serde(deny_unknown_fields)]` — serde's default behavior is to
        // ignore unknown fields within each section. If a future contributor
        // adds that attribute to TemperConfig or CliSection, this test will
        // fail as the signal that forward compat broke and the attribute
        // should come back off or a migration is needed.
        let toml_str = r#"
[vault]
path = "~/Documents/temper-vault"

[cli]
progress = "bar"

[skill]
output = "~/.claude/skills/temper"
framework = "superpowers"
"#;
        let cfg: TemperConfig = toml::from_str(toml_str).expect("stale config must parse");
        assert_eq!(cfg.vault.path, "~/Documents/temper-vault");
        assert_eq!(cfg.skill.output, "~/.claude/skills/temper");
    }

    #[test]
    fn cli_section_parses_format_and_color() {
        let toml_str = r#"
[vault]
path = "~/vault"

[cli]
format = "json"
color = "never"
"#;
        let cfg: TemperConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.cli.format, Some("json".to_string()));
        assert_eq!(cfg.cli.color, Some("never".to_string()));
    }

    #[test]
    fn cli_section_absent_yields_none_fields() {
        let toml_str = r#"
[vault]
path = "~/vault"
"#;
        let cfg: TemperConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.cli.format, None);
        assert_eq!(cfg.cli.color, None);
    }

    #[test]
    fn cli_section_default_has_none_fields() {
        let cli = CliSection::default();
        assert_eq!(cli.format, None);
        assert_eq!(cli.color, None);
    }

    #[test]
    fn temper_config_default_cli_has_none_fields() {
        let cfg = TemperConfig::default();
        assert_eq!(cfg.cli.format, None);
        assert_eq!(cfg.cli.color, None);
    }

    #[test]
    fn test_subscription_context_only() {
        let sub = SyncSubscription {
            context: Some("temper".to_string()),
            team: None,
            doc_types: vec![],
            merge: MergePolicy::Manual,
        };
        let json = serde_json::to_string(&sub).unwrap();
        assert!(!json.contains("team"));
        assert!(!json.contains("doc_types"));
    }

    use validator::Validate;

    // --- new auth provider shape ---

    #[test]
    fn auth_providers_parse_as_array_of_tables() {
        let toml_str = r#"
[vault]
path = "~/projects/kb-vault"

[sync.subscriptions]
contexts = ["temper"]

[skill]
output = "~/.claude/skills/temper"

[auth]
provider = "auth0"

[[auth.providers]]
name = "auth0"
authorize_url = "https://temperkb.us.auth0.com/authorize"
token_url = "https://temperkb.us.auth0.com/oauth/token"
client_id = "mWp8znLw2MUJNCiZNl8wwBv6SPJI2mfF"
audience = "https://temperkb.io/api"
scopes = ["openid", "profile", "email", "offline_access"]

[cloud]
api_url = "https://temperkb.io"
"#;
        let cfg: TemperConfig = toml::from_str(toml_str).expect("should parse");
        assert_eq!(cfg.vault.path, "~/projects/kb-vault");
        assert_eq!(cfg.auth.provider, "auth0");
        assert_eq!(cfg.auth.providers.len(), 1);
        assert_eq!(cfg.auth.providers[0].name, "auth0");
        assert_eq!(
            cfg.auth.providers[0].authorize_url,
            "https://temperkb.us.auth0.com/authorize"
        );
    }

    // --- desktop_client_id: the desktop's own OAuth client registration ---

    #[test]
    fn auth_provider_without_desktop_client_id_parses_with_none() {
        // A config written before the field existed must keep loading, with
        // absence observable as `None` — the desktop's signal to refuse
        // sign-in rather than fall back to the CLI's `client_id`.
        let toml_str = r#"
[vault]
path = "~/projects/kb-vault"

[auth]
provider = "auth0"

[[auth.providers]]
name = "auth0"
authorize_url = "https://temperkb.us.auth0.com/authorize"
token_url = "https://temperkb.us.auth0.com/oauth/token"
client_id = "mWp8znLw2MUJNCiZNl8wwBv6SPJI2mfF"
audience = "https://temperkb.io/api"
callback_url = "https://temperkb.io/api/auth/cli-callback"
scopes = ["openid", "profile", "email", "offline_access"]
"#;
        let cfg: TemperConfig = toml::from_str(toml_str).expect("old config must parse");
        assert_eq!(cfg.auth.providers.len(), 1);
        assert!(cfg.auth.providers[0].desktop_client_id.is_none());
    }

    #[test]
    fn auth_provider_desktop_client_id_round_trips_through_toml() {
        let toml_str = r#"
[vault]
path = "~/projects/kb-vault"

[auth]
provider = "auth0"

[[auth.providers]]
name = "auth0"
authorize_url = "https://temperkb.us.auth0.com/authorize"
token_url = "https://temperkb.us.auth0.com/oauth/token"
client_id = "mWp8znLw2MUJNCiZNl8wwBv6SPJI2mfF"
audience = "https://temperkb.io/api"
callback_url = "https://temperkb.io/api/auth/cli-callback"
desktop_client_id = "desktop-client-abc"
scopes = ["openid", "profile", "email", "offline_access"]
"#;
        let cfg: TemperConfig = toml::from_str(toml_str).expect("should parse");
        assert_eq!(
            cfg.auth.providers[0].desktop_client_id.as_deref(),
            Some("desktop-client-abc")
        );
        let rendered = toml::to_string(&cfg.auth).expect("auth section serializes");
        assert!(rendered.contains("desktop_client_id"));
        let back: AuthConfig = toml::from_str(&rendered).expect("re-parses");
        assert_eq!(
            back.providers[0].desktop_client_id.as_deref(),
            Some("desktop-client-abc")
        );
    }

    #[test]
    fn config_with_desktop_client_id_loads_without_the_field() {
        // The forward-skew direction, verified rather than assumed: a reader
        // compiled before the field existed (an older published temperkb-core)
        // parses a newer config because serde ignores unknown fields —
        // `AuthProvider` deliberately carries no `deny_unknown_fields`. The
        // mirror below is the pre-field field set; it must accept a payload
        // that carries the key.
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct ProviderWithoutDesktopClientId {
            name: String,
            authorize_url: String,
            token_url: String,
            client_id: String,
            audience: String,
            callback_url: String,
            scopes: Vec<String>,
        }

        let provider = AuthProvider {
            name: "auth0".to_string(),
            authorize_url: "https://temperkb.us.auth0.com/authorize".to_string(),
            token_url: "https://temperkb.us.auth0.com/oauth/token".to_string(),
            client_id: "mWp8znLw2MUJNCiZNl8wwBv6SPJI2mfF".to_string(),
            audience: "https://temperkb.io/api".to_string(),
            callback_url: "https://temperkb.io/api/auth/cli-callback".to_string(),
            scopes: vec!["openid".to_string()],
            desktop_client_id: Some("desktop-client-abc".to_string()),
            discover: false,
        };
        let payload = toml::to_string(&provider).expect("provider serializes");
        assert!(payload.contains("desktop_client_id"));
        let legacy: ProviderWithoutDesktopClientId =
            toml::from_str(&payload).expect("a reader without the field tolerates it");
        assert_eq!(legacy.name, "auth0");
    }

    #[test]
    fn default_config_is_unconfigured_for_cloud() {
        // No baked-in default: a fresh binary must not point at the hosted SaaS.
        let config = TemperConfig::default();
        assert_eq!(config.auth.provider, "none");
        assert!(
            config.auth.providers.is_empty(),
            "default config must ship with no auth providers"
        );
        assert_eq!(config.cloud.api_url, "", "api_url must be unset by default");
    }

    #[test]
    fn default_config_validates() {
        // The unconfigured default (empty api_url) must still pass validation,
        // so commands that load-then-validate don't choke before `temper init`.
        use validator::Validate;
        TemperConfig::default()
            .validate()
            .expect("unconfigured default config must validate");
    }

    #[test]
    fn default_vault_path_is_documents_temper_vault() {
        let cfg = TemperConfig::default();
        assert_eq!(cfg.vault.path, "~/Documents/temper-vault");
    }

    #[test]
    fn test_temper_config_minimal() {
        let toml_str = r#"
[vault]
path = "~/vault"
"#;
        let config: TemperConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.vault.path, "~/vault");
        assert!(config.sync.subscriptions.contexts.is_empty());
        // When `[auth]` is omitted entirely, `AuthConfig::default()` is used → unconfigured.
        assert_eq!(config.auth.provider, "none");
        assert!(config.auth.providers.is_empty());
        // Cloud section defaults to unconfigured — no baked-in host.
        assert_eq!(config.cloud.api_url, "");
    }

    // --- validator rules ---

    #[test]
    fn validate_accepts_default_config() {
        let cfg = TemperConfig::default();
        cfg.validate().expect("default config should validate");
    }

    #[test]
    fn validate_rejects_empty_vault_path() {
        let mut cfg = TemperConfig::default();
        cfg.vault.path = String::new();
        let err = cfg.validate().unwrap_err();
        let s = format!("{err}");
        assert!(s.contains("vault") || s.contains("path"), "got: {s}");
    }

    #[test]
    fn validate_rejects_malformed_api_url() {
        let mut cfg = TemperConfig::default();
        cfg.cloud.api_url = "not a url".to_string();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_malformed_authorize_url_in_provider_vec() {
        let mut cfg = TemperConfig::default();
        cfg.auth.providers.push(AuthProvider {
            name: "example".to_string(),
            authorize_url: "nope".to_string(), // invalid — should fail
            token_url: "https://example.com/oauth/token".to_string(),
            client_id: "test-client-id".to_string(),
            audience: "https://example.com/api".to_string(),
            callback_url: "https://example.com/callback".to_string(),
            scopes: vec![],
            desktop_client_id: None,
            discover: false,
        });
        let err = cfg.validate().unwrap_err();
        let s = format!("{err}");
        assert!(
            s.contains("authorize_url") || s.contains("provider"),
            "got: {s}"
        );
    }

    #[test]
    fn validate_rejects_empty_provider_client_id() {
        let mut cfg = TemperConfig::default();
        cfg.auth.providers.push(AuthProvider {
            name: "example".to_string(),
            authorize_url: "https://example.com/authorize".to_string(),
            token_url: "https://example.com/oauth/token".to_string(),
            client_id: String::new(), // empty — should fail validation
            audience: "https://example.com/api".to_string(),
            callback_url: "https://example.com/callback".to_string(),
            scopes: vec![],
            desktop_client_id: None,
            discover: false,
        });
        assert!(cfg.validate().is_err());
    }

    // --- memory section ---

    #[test]
    fn memory_section_is_absent_by_default() {
        let cfg: TemperConfig = toml::from_str(
            r#"
            [vault]
            path = "~/x"
        "#,
        )
        .expect("parses");
        assert!(
            cfg.memory.is_none(),
            "absent [memory] must mean the feature is OFF, not defaulted on"
        );
    }

    #[test]
    fn memory_section_parses_context_lists() {
        let cfg: TemperConfig = toml::from_str(
            r#"
            [vault]
            path = "~/x"
            [memory]
            shared_contexts = ["@me/working-agreements"]
            project_contexts = ["@me/temper", "@me/knowledge"]
            index_path = "~/.claude/projects/p/memory/MEMORY.md"
        "#,
        )
        .expect("parses");
        let m = cfg.memory.expect("present");
        assert_eq!(m.shared_contexts, vec!["@me/working-agreements"]);
        assert_eq!(m.project_contexts, vec!["@me/temper", "@me/knowledge"]);
        assert_eq!(m.stale_after_days, 90, "default staleness threshold");
    }

    /// **The acceptance criterion, guarded at the source.** A reinforcement threshold decides
    /// which memories stop rendering on their own line, and no such number can be honestly chosen
    /// until months of real reinforcement data exist. So the key must arrive absent and stay
    /// absent — this fails the moment anyone gives it a `#[serde(default = …)]` the way
    /// `stale_after_days` two lines above legitimately has one.
    ///
    /// Note what this does NOT rely on: it parses a `[memory]` section that names every other key
    /// and omits this one, so it is a statement about the deserializer's behaviour on a real
    /// config file rather than about a struct literal a test wrote itself.
    #[test]
    fn a_memory_section_omitting_the_threshold_leaves_it_absent_never_defaulted() {
        let cfg: TemperConfig = toml::from_str(
            r#"
            [vault]
            path = "~/x"
            [memory]
            project_contexts = ["@me/temper"]
            index_path = "~/x/MEMORY.md"
            stale_after_days = 90
        "#,
        )
        .expect("parses");
        let m = cfg.memory.expect("present");
        assert_eq!(
            m.reinforced_min, None,
            "the tail threshold has no defensible default; absent must stay absent"
        );
    }

    /// The converse, so the guard above cannot be satisfied by deleting the field: a machine that
    /// HAS months of data must be able to set one, and it must arrive as written.
    #[test]
    fn a_configured_threshold_is_read_as_written() {
        let cfg: TemperConfig = toml::from_str(
            r#"
            [vault]
            path = "~/x"
            [memory]
            project_contexts = ["@me/temper"]
            index_path = "~/x/MEMORY.md"
            reinforced_min = 2
        "#,
        )
        .expect("parses");
        assert_eq!(cfg.memory.expect("present").reinforced_min, Some(2));
    }

    #[test]
    fn all_contexts_dedupes_a_context_named_in_both_lists_preserving_order() {
        let cfg = MemoryConfig {
            shared_contexts: vec![
                "@me/working-agreements".to_string(),
                "@me/temper".to_string(),
            ],
            project_contexts: vec!["@me/temper".to_string(), "@me/knowledge".to_string()],
            index_path: "~/x/MEMORY.md".to_string(),
            shared_index_path: None,
            stale_after_days: 90,
            reinforced_min: None,
        };
        assert_eq!(
            cfg.all_contexts(),
            vec!["@me/working-agreements", "@me/temper", "@me/knowledge"],
            "a context named in both lists must be fetched/rendered once, shared-first order preserved"
        );
    }

    #[test]
    fn memory_section_requires_at_least_one_context() {
        let cfg: TemperConfig = toml::from_str(
            r#"
            [vault]
            path = "~/x"
            [memory]
            shared_contexts = []
            project_contexts = []
            index_path = "~/x/MEMORY.md"
        "#,
        )
        .expect("parses");
        assert!(
            cfg.validate().is_err(),
            "an opted-in section naming no context renders an empty index silently"
        );
    }

    #[test]
    fn a_shared_index_path_is_read_as_written() {
        let cfg: TemperConfig = toml::from_str(
            r#"
            [vault]
            path = "~/x"
            [memory]
            shared_contexts = ["@me/working-agreements"]
            project_contexts = ["@me/temper"]
            index_path = "~/x/project/MEMORY.md"
            shared_index_path = "~/x/shared/MEMORY.md"
        "#,
        )
        .expect("parses");
        assert!(
            cfg.validate().is_ok(),
            "a well-formed split config is valid"
        );
        let mem = cfg.memory.expect("present");
        assert_eq!(
            mem.shared_index_path.as_deref(),
            Some("~/x/shared/MEMORY.md"),
            "the split is opt-in by presence: the field must arrive exactly as written"
        );
    }

    #[test]
    fn an_absent_shared_index_path_parses_as_none() {
        let cfg: TemperConfig = toml::from_str(
            r#"
            [vault]
            path = "~/x"
            [memory]
            project_contexts = ["@me/temper"]
            index_path = "~/x/MEMORY.md"
        "#,
        )
        .expect("parses");
        assert!(
            cfg.memory.expect("present").shared_index_path.is_none(),
            "the pre-split shape must keep parsing: absence is the single-index behavior, \
             never a default"
        );
    }

    #[test]
    fn a_shared_index_path_without_shared_contexts_is_refused() {
        let cfg: TemperConfig = toml::from_str(
            r#"
            [vault]
            path = "~/x"
            [memory]
            shared_contexts = []
            project_contexts = ["@me/temper"]
            index_path = "~/x/MEMORY.md"
            shared_index_path = "~/x/shared/MEMORY.md"
        "#,
        )
        .expect("parses");
        let err = cfg.validate().expect_err("must refuse");
        assert!(
            format!("{err}").contains("shared"),
            "the error must name the misconfigured half, not a generic memory failure: {err}"
        );
    }
}
