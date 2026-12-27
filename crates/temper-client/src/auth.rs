use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{ClientError, Result};

/// Environment variable names honored by cloud-mode / ephemeral sessions.
///
/// See `temper-artifacts:specs/2026-04-18-cloud-mode-and-portable-memory-design.md`
/// for the design rationale.
pub const TEMPER_TOKEN_ENV: &str = "TEMPER_TOKEN";
pub const TEMPER_PROVIDER_ENV: &str = "TEMPER_PROVIDER";
pub const TEMPER_DEVICE_ID_ENV: &str = "TEMPER_DEVICE_ID";
/// Names where this process's credential lives. Unset means the default custody
/// (`TEMPER_TOKEN`, then disk); [`AMBIENT_AUTH_MODE`] is the one other value.
pub const TEMPER_AUTH_ENV: &str = "TEMPER_AUTH";
/// The `TEMPER_AUTH` value for a credential held outside this process.
pub const AMBIENT_AUTH_MODE: &str = "ambient";

// ---------------------------------------------------------------------------
// TokenStore — abstracts over "where does the auth state live"
// ---------------------------------------------------------------------------
//
// DiskTokenStore  — ~/.config/temper/auth.json (local CLI default).
// MemoryTokenStore — ephemeral, populated from env vars at session start
//                    (cloud mode / agent runners with no writable $HOME).
//
// Every function that previously called the free `load_auth` / `save_auth`
// functions must move to accepting `&dyn TokenStore` so the caller chooses
// the backing storage explicitly. Agent / cloud sessions MUST use
// MemoryTokenStore; `DiskTokenStore` reaching such a session would write
// refreshed tokens to the agent's $HOME.

pub trait TokenStore: Send + Sync {
    fn load(&self) -> Result<Option<StoredAuth>>;
    fn save(&self, auth: &StoredAuth) -> Result<()>;
    fn clear(&self) -> Result<()>;

    /// Take the lock that serializes refreshes of this store's grant, blocking until it is free.
    /// The refresh is released when the returned guard drops.
    ///
    /// The authorization server rotates refresh tokens and ends the whole chain when a spent one
    /// is presented again (#787), so two refreshers that load the same grant must not both present
    /// it — the second must wait, re-load, and find the first one's successor. `None` means this
    /// store's state cannot be shared beyond one process, so there is no one to wait for.
    fn lock_refresh(&self) -> Result<Option<RefreshLock>> {
        Ok(None)
    }

    /// Whether [`load`](Self::load) itself obtains a fresh credential when the one held is due,
    /// as [`crate::m2m::MachineTokenStore`] does. A client over such a store reads it for every
    /// request rather than capturing one token for its lifetime.
    fn mints_on_load(&self) -> bool {
        false
    }
}

/// An exclusive hold on a store's refresh lock; dropping it releases the lock.
#[derive(Debug)]
pub struct RefreshLock {
    _file: fs::File,
}

/// Store a grant that replaces the current one outright — a login, not a refresh.
///
/// Taken under the store's refresh lock, so a refresh already in flight lands before this write and
/// never after it: otherwise the successor of the old grant would overwrite the new login.
pub fn replace_grant(store: &dyn TokenStore, auth: &StoredAuth) -> Result<()> {
    let _refresh_lock = store.lock_refresh()?;
    store.save(auth)
}

/// Remove the stored grant — a logout.
///
/// Taken under the store's refresh lock, so a refresh already in flight cannot write a live grant
/// back after the logout; one that starts later re-loads under the lock and finds nothing.
pub fn clear_grant(store: &dyn TokenStore) -> Result<()> {
    let _refresh_lock = store.lock_refresh()?;
    store.clear()
}

/// Disk-backed token store — the local CLI default. Wraps the existing
/// `load_auth_from` / `save_auth_to` / `clear_auth_at` helpers with a
/// configurable path (default: `auth_json_path()`).
#[derive(Debug, Clone)]
pub struct DiskTokenStore {
    path: std::path::PathBuf,
}

impl DiskTokenStore {
    /// Use the resolved auth path — `TEMPER_AUTH_PATH` env, then
    /// `config.auth.path`, then `~/.config/temper/auth.json`. See
    /// [`resolve_auth_path`] for the full precedence.
    pub fn default_path() -> Self {
        Self {
            path: resolve_auth_path(),
        }
    }

    /// Use an explicit path (tests, non-default installs, or callers that
    /// already resolved the path via [`crate::config::auth_path`]).
    pub fn at(path: std::path::PathBuf) -> Self {
        Self { path }
    }
}

impl TokenStore for DiskTokenStore {
    fn load(&self) -> Result<Option<StoredAuth>> {
        // Env-var path takes precedence even for DiskTokenStore — matches
        // current `load_auth()` semantics. Callers in cloud mode should use
        // MemoryTokenStore; this fallback exists for backward compatibility
        // with any tool that instantiates DiskTokenStore without checking
        // the session mode.
        if let Some(stored) = stored_auth_from_env()? {
            return Ok(Some(stored));
        }
        load_auth_from(&self.path)
    }

    fn save(&self, auth: &StoredAuth) -> Result<()> {
        save_auth_to(auth, &self.path)
    }

    fn clear(&self) -> Result<()> {
        clear_auth_at(&self.path)
    }

    /// An OS file lock on `<auth path>.lock` — every process sharing this `auth.json` contends for
    /// the same file. The lock lives on a sibling rather than on `auth.json` itself because
    /// [`save_auth_to`] replaces that file by rename, and a lock held on a replaced inode guards
    /// nothing.
    fn lock_refresh(&self) -> Result<Option<RefreshLock>> {
        let mut lock_path = self.path.clone().into_os_string();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
        file.lock()?;
        Ok(Some(RefreshLock { _file: file }))
    }
}

/// Ephemeral, in-memory token store. Constructed once at session start —
/// typically from `TEMPER_TOKEN` via [`MemoryTokenStore::from_env()`]. Saves
/// stay in memory only; [`clear`](TokenStore::clear) wipes the slot.
/// Deliberately does NOT derive `Serialize` — prevents future "log the whole
/// client state as JSON" accidents.
///
/// Cloning this store produces a second handle to the **same** underlying
/// slot — saves through one handle are visible to all clones.
#[derive(Clone)]
pub struct MemoryTokenStore {
    inner: std::sync::Arc<std::sync::RwLock<Option<StoredAuth>>>,
}

impl MemoryTokenStore {
    /// Empty store — for tests, or when the caller will `save()` immediately.
    pub fn empty() -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// Pre-populated from [`StoredAuth`].
    pub fn with_auth(auth: StoredAuth) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::RwLock::new(Some(auth))),
        }
    }

    /// Initialize from env vars (`TEMPER_TOKEN` + `TEMPER_PROVIDER` +
    /// `TEMPER_DEVICE_ID`). Returns `Ok(None)` when `TEMPER_TOKEN` is unset
    /// — caller should fall back to disk or error based on the session mode. Returns
    /// `Err(_)` when the env is set but malformed.
    ///
    /// Unlike [`stored_auth_from_env`], this reads the env **once**; later
    /// [`load`](TokenStore::load) calls return the in-memory state, not a
    /// fresh env read.
    pub fn from_env() -> Result<Option<Self>> {
        match stored_auth_from_env()? {
            Some(auth) => Ok(Some(Self::with_auth(auth))),
            None => Ok(None),
        }
    }

    /// Like [`from_env`](Self::from_env), but errors when `TEMPER_TOKEN` is
    /// unset — the expected shape for cloud-mode dispatch where no disk
    /// fallback is valid. Centralizes the canonical error message so it
    /// can't drift across call sites.
    pub fn from_env_required() -> Result<Self> {
        Self::from_env()?.ok_or_else(|| {
            ClientError::Other(
                "TEMPER_TOKEN is not set (or empty) — required for a cloud agent session".into(),
            )
        })
    }
}

impl std::fmt::Debug for MemoryTokenStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state: &dyn std::fmt::Debug = match self.inner.read() {
            Ok(g) => &g.is_some(),
            Err(_) => &"<poisoned>",
        };
        f.debug_struct("MemoryTokenStore")
            .field("populated", state)
            .finish()
    }
}

impl TokenStore for MemoryTokenStore {
    // Poison recovery: a panic in an unrelated thread (OOM, agent-runner
    // SIGSEGV, etc.) will poison the RwLock, but the token itself is still
    // valid. The invariant here is "single `Option<StoredAuth>` cell" — a
    // poisoned lock just means a previous guard was dropped during a panic.
    // `PoisonError::into_inner()` returns the guard regardless, so we recover
    // rather than killing every subsequent call. No dedicated unit test for
    // this path: simulating a panic-poisoned RwLock in a test is fiddly and
    // low-value relative to the existing happy-path coverage.
    fn load(&self) -> Result<Option<StoredAuth>> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.clone())
    }

    fn save(&self, auth: &StoredAuth) -> Result<()> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        *guard = Some(auth.clone());
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        *guard = None;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Ambient auth — the credential is held outside this process
// ---------------------------------------------------------------------------

/// A credential held outside this process and attached to requests in transit — by an
/// egress proxy that adds the `Authorization` header for the API host. Selected with
/// `TEMPER_AUTH=ambient`.
///
/// There is no token here to parse, refresh, store, export or send: that is the point. Requests
/// leave this process with no `Authorization` header at all. Identity comes from the server
/// (`GET /api/profile`), exactly as it already does under Auth0, whose tokens never carry a
/// profile id.
#[derive(Debug, Clone, Default)]
pub struct AmbientAuth {
    device_id: Option<String>,
}

impl AmbientAuth {
    pub fn new(device_id: Option<String>) -> Self {
        Self { device_id }
    }

    /// `TEMPER_DEVICE_ID`, or none. Not a fresh id per process, as the `TEMPER_TOKEN` path
    /// mints: every invocation in an ambient session would register as a new device, and
    /// the server treats the header as optional.
    pub fn device_id(&self) -> Option<&str> {
        self.device_id.as_deref()
    }

    /// Read the ambient contract from the environment: `Ok(None)` when `TEMPER_AUTH` is
    /// unset or empty.
    ///
    /// Fails closed on every ambiguity rather than picking a custody:
    /// - an unknown `TEMPER_AUTH` value — a typo must not fall back to disk;
    /// - `TEMPER_AUTH=ambient` beside a non-empty `TEMPER_TOKEN`, or beside any `TEMPER_M2M_*`
    ///   variable — two custody claims;
    /// - a value that is not UTF-8 — unreadable must not read as unset.
    ///
    /// An unknown mode is echoed only when it looks like a mode name: an operator who put a
    /// token in `TEMPER_AUTH` instead of `TEMPER_TOKEN` must not see it printed into stderr, a
    /// JSON payload, or an agent transcript.
    pub fn from_env() -> Result<Option<Self>> {
        let mode = read_env_var(TEMPER_AUTH_ENV)?;
        match mode.as_deref() {
            None => Ok(None),
            Some(AMBIENT_AUTH_MODE) => {
                if read_env_var(TEMPER_TOKEN_ENV)?.is_some() {
                    return Err(ClientError::NotConfigured(format!(
                        "{TEMPER_AUTH_ENV}={AMBIENT_AUTH_MODE} says the credential is held \
                         outside this process, but {TEMPER_TOKEN_ENV} is also set — unset one"
                    )));
                }
                let machine = crate::m2m::machine_variables_set()?;
                if !machine.is_empty() {
                    return Err(ClientError::NotConfigured(format!(
                        "{TEMPER_AUTH_ENV}={AMBIENT_AUTH_MODE} says the credential is held \
                         outside this process, but {} {} also set — unset one",
                        machine.join(", "),
                        if machine.len() == 1 { "is" } else { "are" }
                    )));
                }
                Ok(Some(Self::new(read_env_var(TEMPER_DEVICE_ID_ENV)?)))
            }
            Some(other) => {
                let shown = if looks_like_a_mode_name(other) {
                    format!("{other:?}")
                } else {
                    "<withheld: not a mode name>".to_owned()
                };
                Err(ClientError::NotConfigured(format!(
                    "{TEMPER_AUTH_ENV}={shown} is not a credential mode — the one value is \
                     `{AMBIENT_AUTH_MODE}`; unset it for the default (TEMPER_TOKEN, then disk)"
                )))
            }
        }
    }
}

/// `TEMPER_DEVICE_ID`: `None` when unset or empty, refused when it is not UTF-8.
pub fn device_id_from_env() -> Result<Option<String>> {
    read_env_var(TEMPER_DEVICE_ID_ENV)
}

/// A variable of the ambient contract: `None` when unset or empty, refused when it is not
/// UTF-8. `std::env::var(..).ok()` would read an unreadable value as unset, and unset means
/// "fall back to the default custody" — the one outcome a misconfiguration must not reach.
pub(crate) fn read_env_var(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(v) if v.is_empty() => Ok(None),
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(ClientError::NotConfigured(format!(
            "{name} is set but is not valid UTF-8 — fix or unset it"
        ))),
    }
}

/// Short and shaped like an identifier: safe to echo back in an error. Anything else may be a
/// secret pasted into the wrong variable.
fn looks_like_a_mode_name(value: &str) -> bool {
    value.len() <= 32
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Fallback Auth0 tenant domain for the `Provider::Auth0` metadata tag when no
/// explicit domain is supplied via `TEMPER_PROVIDER` and none is derived from
/// config. Empty by default: the OSS binary bakes in no tenant — the instance
/// and provider are configured via `temper init` (hosted preset or self-hosted).
/// This value is informational metadata stored in `auth.json`; live OAuth
/// endpoints always come from the `[[auth.providers]]` config block, never from
/// this tag (`Provider::domain()` has no live call sites).
const DEFAULT_AUTH0_DOMAIN: &str = "";

/// Expose the default Auth0 domain for consumers that need to construct a
/// `Provider::Auth0` without re-reading config.
pub fn default_auth0_domain() -> String {
    DEFAULT_AUTH0_DOMAIN.to_string()
}

/// Which identity provider issued the stored credentials.
///
/// One variant today; the enum shape is the change — a second variant
/// (hypothetical `SelfHosted`, etc.) is a separate design question and is
/// NOT speculatively built. Extending the enum later is a minor refactor;
/// extending a stringly-typed field is a breaking API change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Provider {
    Auth0 { domain: String },
}

impl Provider {
    /// Convenience constructor for the common case.
    pub fn auth0(domain: impl Into<String>) -> Self {
        Self::Auth0 {
            domain: domain.into(),
        }
    }

    /// Expose the provider's domain (e.g. `temper.us.auth0.com`) for OAuth
    /// endpoint construction. The domain is informational on the token side
    /// — actual OAuth endpoints come from `config.toml`'s `[[auth.providers]]`.
    pub fn domain(&self) -> &str {
        match self {
            Provider::Auth0 { domain } => domain,
        }
    }

    /// Short identifier used in status displays (`temper auth status`).
    pub fn kind(&self) -> &'static str {
        match self {
            Provider::Auth0 { .. } => "auth0",
        }
    }

    /// Parse the `TEMPER_PROVIDER` env-var value, treating unknown/invalid
    /// values as a fallback to the default Auth0 tenant. Prefer
    /// [`try_from_env_value`](Self::try_from_env_value) when unknown values
    /// should surface as an error instead.
    ///
    /// Accepted shapes:
    /// - `None` / empty / `"auth0"` → `Auth0 { default_auth0_domain() }`
    /// - `"auth0:DOMAIN"` → `Auth0 { DOMAIN }`
    /// - anything else → falls back to the default Auth0 tenant
    pub fn from_env_value(raw: Option<&str>) -> Self {
        Self::try_from_env_value(raw).unwrap_or_else(|_| Self::auth0(default_auth0_domain()))
    }

    /// Strict parse of `TEMPER_PROVIDER`: unknown shapes return an error so
    /// the CLI can surface a clear message rather than silently defaulting.
    pub fn try_from_env_value(raw: Option<&str>) -> Result<Self> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("auth0") => Ok(Self::auth0(default_auth0_domain())),
            Some(s) if s.starts_with("auth0:") => {
                Ok(Self::auth0(s.trim_start_matches("auth0:").to_string()))
            }
            Some(other) => Err(ClientError::Other(format!(
                "unsupported TEMPER_PROVIDER value: {other}"
            ))),
        }
    }
}

/// Persisted auth state written to `~/.config/temper/auth.json`.
///
/// `device_id` is a UUIDv7 generated on first login, identifying this machine.
/// It is sent as `X-Temper-Device-Id` on every API request and used for
/// per-device sync state and vault config overrides.
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredAuth {
    pub provider: Provider,
    #[serde(with = "secrecy_serde")]
    pub access_token: secrecy::SecretString,
    #[serde(default, with = "secrecy_serde_opt")]
    pub refresh_token: Option<secrecy::SecretString>,
    pub expires_at: DateTime<Utc>,
    pub profile_id: Option<uuid::Uuid>,
    /// Per-device identity — generated once on first login, stable across re-auth.
    #[serde(default)]
    pub device_id: Option<String>,
}

impl StoredAuth {
    /// Whether this credential is past its expiry.
    ///
    /// The comparison lived inline in three places (token resolution in `http.rs`, the refresh
    /// path below, and — missing entirely — `auth_status`). Naming it is what makes the third
    /// site's absence visible rather than a thing you have to notice.
    pub fn is_expired(&self) -> bool {
        self.expires_at <= Utc::now()
    }
}

impl std::fmt::Debug for StoredAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredAuth")
            .field("provider", &self.provider)
            .field("access_token", &"<REDACTED>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<REDACTED>"),
            )
            .field("expires_at", &self.expires_at)
            .field("profile_id", &self.profile_id)
            .field("device_id", &self.device_id)
            .finish()
    }
}

/// Serde helper: serialize/deserialize `SecretString` as its underlying
/// string. The JSON layer is trusted because `auth.json` is chmod 0o600
/// and the env-var path never reaches serde at all.
mod secrecy_serde {
    use secrecy::{ExposeSecret, SecretString};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(s: &SecretString, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(s.expose_secret())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SecretString, D::Error> {
        String::deserialize(d).map(SecretString::from)
    }
}

mod secrecy_serde_opt {
    use secrecy::{ExposeSecret, SecretString};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(s: &Option<SecretString>, ser: S) -> Result<S::Ok, S::Error> {
        match s {
            Some(v) => ser.serialize_some(v.expose_secret()),
            None => ser.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SecretString>, D::Error> {
        Option::<String>::deserialize(d).map(|o| o.map(SecretString::from))
    }
}

/// Summary returned by `auth_status` — safe to display without exposing tokens.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthStatus {
    pub authenticated: bool,
    pub provider: Option<Provider>,
    pub expires_at: Option<DateTime<Utc>>,
    /// The profile id **as carried by the stored credential**, which under an Auth0-fronted
    /// instance is always absent: it is populated only when the JWT `sub` parses as a UUID, and an
    /// Auth0 `sub` (`google-oauth2|103079…`) never does.
    ///
    /// Omitted from the rendered output when absent rather than printed as `null`. A permanent
    /// `profile_id: null` beside a resolved identity reads as *"we do not know who you are"* when
    /// the caller is fully identified — the field is not a signal about the session, only about
    /// which issuer minted the token. Identity itself is resolved from the server; see
    /// `GET /api/profile`.
    ///
    /// `default` is paired with the skip so the round trip still holds: a value this skips on the
    /// way out must deserialize on the way back in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<uuid::Uuid>,
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// Returns `~/.config/temper/`.
pub fn auth_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("~"))
        .join(".config")
        .join("temper")
}

/// Returns the bare default `~/.config/temper/auth.json` path.
///
/// Most callers should use [`resolve_auth_path`] (or `config::auth_path` when
/// they have a [`temper_core::types::config::TemperConfig`] in scope) — those
/// honor the full `TEMPER_AUTH_PATH` env / `auth.path` config / default
/// precedence. This function exposes only the lowest-precedence fallback for
/// callers that intentionally want the home-relative default.
pub fn auth_json_path() -> PathBuf {
    auth_dir().join("auth.json")
}

/// Resolve the on-disk auth file path applying full precedence.
///
/// Single source of truth for "which file does `auth.json` live in":
/// 1. `TEMPER_AUTH_PATH` env var (when set and non-empty)
/// 2. `auth.path` field in the loaded `TemperConfig` (tilde-expanded)
/// 3. Default: [`auth_json_path`]
///
/// `config` is `Option` because some callers already have a loaded
/// [`temper_core::types::config::TemperConfig`] (preferred — passes through
/// without a re-read), while the no-arg convenience layer (`load_auth`,
/// `DiskTokenStore::default_path`) passes `None` and this function loads
/// config internally.
///
/// The env-var branch is checked **first** even when `config` is `Some`,
/// so per-test env overrides win regardless of who supplies the config.
pub fn auth_path_with(config: Option<&temper_core::types::config::TemperConfig>) -> PathBuf {
    // 1. Env override — wins regardless of config presence.
    if let Ok(p) = std::env::var(temper_core::types::config::TEMPER_AUTH_PATH_ENV) {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    // 2. config.auth.path: use caller-provided config if available, else
    // load (and on parse error, fall through to default rather than panic).
    let from_config: Option<String> = match config {
        Some(c) => c.auth.path.clone(),
        None => temper_core::types::config::load_config()
            .ok()
            .and_then(|c| c.auth.path),
    };
    if let Some(p) = from_config {
        if !p.is_empty() {
            return temper_core::types::config::expand_tilde(&p);
        }
    }
    // 3. Default.
    auth_json_path()
}

/// No-arg wrapper around [`auth_path_with`] — used by [`load_auth`] and
/// [`DiskTokenStore::default_path`] so the no-arg convenience layer honors
/// the same precedence as [`crate::config::auth_path`].
pub fn resolve_auth_path() -> PathBuf {
    auth_path_with(None)
}

// ---------------------------------------------------------------------------
// Load / save / clear — path-parameterised for testability
// ---------------------------------------------------------------------------

/// Load stored auth from an explicit path.
pub fn load_auth_from(path: &Path) -> Result<Option<StoredAuth>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    let auth: StoredAuth = serde_json::from_slice(&bytes)?;
    Ok(Some(auth))
}

/// Save auth to an explicit path, creating parent dirs and setting mode 0o600 on Unix.
///
/// Written to a sibling temp file and renamed into place, so a concurrent reader sees the old grant
/// or the new one, never a truncated file — a refresh in one process now lands while other
/// commands are loading. On unix the temp file is created `0600`, so the token is never readable
/// beyond its owner, even for the moment before the rename.
pub fn save_auth_to(auth: &StoredAuth, path: &Path) -> Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(auth)?;
    let path = &write_target(path);

    // Unique per write, not per process: two threads saving at once must not share a temp file.
    static SAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SAVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tmp_path = path.to_path_buf().into_os_string();
    tmp_path.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp_path = PathBuf::from(tmp_path);

    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&tmp_path).and_then(|mut f| {
        f.write_all(json.as_bytes())?;
        f.sync_all()
    });
    if let Err(e) = written.and_then(|()| fs::rename(&tmp_path, path)) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o600);
        fs::set_permissions(path, perms)?;
    }

    Ok(())
}

/// The file a save should replace: `path` itself, or — when `path` is a symlink — the file it points
/// at. A rename onto the link would replace the link, silently detaching it from wherever the user
/// pointed it; writing to the target keeps the link, as `fs::write` always did.
fn write_target(path: &Path) -> PathBuf {
    let is_link = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    if !is_link {
        return path.to_path_buf();
    }
    fs::canonicalize(path).unwrap_or_else(|_| {
        // A dangling link: its target does not exist yet, so the save creates it.
        let target = fs::read_link(path).unwrap_or_else(|_| path.to_path_buf());
        path.parent()
            .map_or(target.clone(), |dir| dir.join(&target))
    })
}

/// Remove auth file at an explicit path (no-op if absent).
pub fn clear_auth_at(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Convenience wrappers using the default path
// ---------------------------------------------------------------------------

/// Load stored auth, preferring `TEMPER_TOKEN` when set, falling back to
/// the resolved on-disk auth file.
///
/// The disk path is resolved via [`resolve_auth_path`] so this function
/// honors the same `TEMPER_AUTH_PATH` env / `auth.path` config precedence
/// as [`DiskTokenStore::default_path`] and [`crate::config::auth_path`].
/// All auth readers see the same path.
///
/// Read-only; safe in cloud mode. Writers must go through [`TokenStore`] so
/// `MemoryTokenStore` sessions cannot accidentally persist to disk — see
/// module-level comment.
///
/// When `TEMPER_TOKEN` is set, the token is parsed into an in-memory
/// [`StoredAuth`] without touching disk — the primary bootstrap path for
/// ephemeral cloud agent sessions. A malformed `TEMPER_TOKEN` surfaces as an
/// error rather than silently falling through to disk auth; an explicit env
/// var is an explicit instruction.
pub fn load_auth() -> Result<Option<StoredAuth>> {
    if let Some(stored) = stored_auth_from_env()? {
        return Ok(Some(stored));
    }
    load_auth_from(&resolve_auth_path())
}

/// Return a lightweight status struct (no token values exposed).
///
/// Accepts a [`TokenStore`] so cloud sessions (backed by
/// [`MemoryTokenStore`]) report the in-memory auth and disk sessions report
/// `~/.config/temper/auth.json`. There is deliberately no `auth_status()`
/// free function that hardcodes the disk path.
pub fn auth_status(store: &dyn TokenStore) -> Result<AuthStatus> {
    match store.load()? {
        None => Ok(AuthStatus {
            authenticated: false,
            provider: None,
            expires_at: None,
            profile_id: None,
        }),
        Some(a) => Ok(AuthStatus {
            // A credential on disk is not a session. `authenticated` answers "can this be
            // used", and an expired token cannot — every real call rejects it with
            // `TokenExpired`, which made `auth status` the one surface disagreeing with all
            // the others. `expires_at` is still reported below, so a `false` here explains
            // itself rather than looking like "never logged in".
            authenticated: !a.is_expired(),
            provider: Some(a.provider),
            expires_at: Some(a.expires_at),
            profile_id: a.profile_id,
        }),
    }
}

// ---------------------------------------------------------------------------
// JWT parsing + env-var bootstrap
// ---------------------------------------------------------------------------

/// Claims extracted from a JWT payload — only the fields we care about for
/// building a [`StoredAuth`].
#[derive(Debug, Clone)]
pub struct JwtClaims {
    pub expires_at: DateTime<Utc>,
    /// Only populated when `sub` parses as a UUID (our issuer's profile id).
    /// Unit D tokens issued via Auth0 Management API may have non-UUID
    /// subjects (e.g., `auth0|abc123`); use `sub` for the raw value.
    pub profile_id: Option<uuid::Uuid>,
    /// The raw `sub` claim as a string, regardless of format. Preserved
    /// for downstream callers (tracing, Unit D session-id extraction) that
    /// need to distinguish "sub missing" from "sub present but not a UUID".
    pub sub: Option<String>,
}

/// Decode a JWT payload (base64url → JSON) and extract `exp` and `sub` claims.
///
/// The signature is not verified — the client does not hold the signing key.
/// Signature verification happens at the API, which is the authoritative trust
/// boundary. The client's interest in the JWT is strictly mechanical: learn
/// when the token expires and which profile it belongs to.
pub fn parse_jwt_claims(jwt: &str) -> Result<JwtClaims> {
    let parts: Vec<&str> = jwt.split('.').collect();
    if parts.len() != 3 {
        return Err(ClientError::Other(
            "invalid JWT format — expected header.payload.signature".into(),
        ));
    }

    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let payload_bytes = engine
        .decode(parts[1])
        .map_err(|e| ClientError::Other(format!("JWT decode error: {e}")))?;
    let payload: serde_json::Value = serde_json::from_slice(&payload_bytes)
        .map_err(|e| ClientError::Other(format!("JWT payload parse error: {e}")))?;

    let exp = payload
        .get("exp")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| ClientError::Other("JWT missing 'exp' claim".into()))?;

    let expires_at = DateTime::from_timestamp(exp, 0)
        .ok_or_else(|| ClientError::Other("invalid 'exp' timestamp in JWT".into()))?;

    let sub = payload
        .get("sub")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let profile_id = sub.as_deref().and_then(|s| uuid::Uuid::parse_str(s).ok());

    Ok(JwtClaims {
        expires_at,
        profile_id,
        sub,
    })
}

/// If `TEMPER_TOKEN` is set, build an in-memory [`StoredAuth`] from it.
///
/// Returns `Ok(None)` when `TEMPER_TOKEN` is unset or empty — the caller
/// then falls back to disk-backed auth. Returns `Err(_)` when the env var
/// is set but malformed.
///
/// Provider defaults to `"auth0"` when `TEMPER_PROVIDER` is unset (matches
/// the out-of-box config default). Device id is taken from `TEMPER_DEVICE_ID`
/// when set; otherwise a fresh UUIDv7 is generated for this session — per
/// the cloud-mode design, the session is ephemeral and a fresh device id
/// is acceptable.
///
/// **Refresh-less by design.** The returned [`StoredAuth`] has
/// `refresh_token: None` because env-var auth deliberately does not carry
/// a refresh token. Per Unit B.4 §Q1/W1
/// (`temper-artifacts:specs/2026-04-19-cloud-mode-auth0-design.md`),
/// exporting a refresh token to a cloud session would entangle it with the
/// user's local Auth0 grant under refresh-token rotation: the first side
/// to refresh invalidates the other's RT, and the next refresh triggers
/// reuse-detection that kills the entire grant family. The only safe
/// contract is access-token-only export with the Auth0-default 24h AT TTL
/// as the ceiling. Users re-export via `temper auth export-token` to renew.
///
/// **Where this fits.** This is the parsing primitive shared by
/// [`MemoryTokenStore::from_env`] (the user-facing cloud-mode API) and
/// [`DiskTokenStore::load`]'s env fallback. The cloud-mode bootstrap in
/// `temper-cli/src/actions/runtime.rs` emits a stderr warning when an
/// env-var token is within an hour of expiry; on actual expiry, callers
/// receive `ClientError::TokenExpired` and must re-export.
pub fn stored_auth_from_env() -> Result<Option<StoredAuth>> {
    let jwt = match std::env::var(TEMPER_TOKEN_ENV) {
        Ok(v) if !v.is_empty() => v,
        _ => return Ok(None),
    };

    let claims = parse_jwt_claims(&jwt)?;

    let provider_env = std::env::var(TEMPER_PROVIDER_ENV).ok();
    let provider = Provider::try_from_env_value(provider_env.as_deref())?;

    let device_id = std::env::var(TEMPER_DEVICE_ID_ENV)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());

    Ok(Some(StoredAuth {
        provider,
        access_token: jwt.into(),
        refresh_token: None,
        expires_at: claims.expires_at,
        profile_id: claims.profile_id,
        device_id: Some(device_id),
    }))
}

// ---------------------------------------------------------------------------
// Device ID helper
// ---------------------------------------------------------------------------

/// Load an existing device_id from the given store, or generate a new UUIDv7.
///
/// The store handed in decides the custody: `login()` passes the caller's
/// store, so a [`MemoryTokenStore`] session resolves the device id from
/// memory and never from the global CLI auth file — the disk contamination
/// the `TokenStore` seam exists to prevent. A non-empty stored id wins
/// (re-login keeps the machine's identity); a store with nothing usable —
/// no stored auth, no id, an empty id, or an unreadable one — mints fresh,
/// and the caller's `save` persists it.
pub fn load_or_create_device_id_from(store: &dyn TokenStore) -> String {
    if let Ok(Some(auth)) = store.load() {
        if let Some(id) = auth.device_id {
            if !id.is_empty() {
                return id;
            }
        }
    }
    uuid::Uuid::now_v7().to_string()
}

/// Load an existing device_id from the default disk store, or generate a new
/// UUIDv7.
///
/// Disk-custody convenience for callers whose store *is* the global auth
/// file (the CLI's `auth token` import). Reads the same env-then-disk
/// precedence [`load_auth`] does; callers holding a non-disk store must use
/// [`load_or_create_device_id_from`] instead.
pub fn load_or_create_device_id() -> String {
    load_or_create_device_id_from(&DiskTokenStore::default_path())
}

/// Load the device_id from auth.json.
///
/// Returns `None` if not authenticated or if the stored auth predates
/// the device_id field.
pub fn load_device_id() -> Option<String> {
    let auth = load_auth().ok()??;
    auth.device_id.filter(|id| !id.is_empty())
}

// ---------------------------------------------------------------------------
// Current token helper
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Token refresh
// ---------------------------------------------------------------------------

/// Returns `true` when the token expires within 5 minutes (or is already expired).
pub fn needs_refresh(auth: &StoredAuth) -> bool {
    Utc::now() + Duration::minutes(5) >= auth.expires_at
}

/// Returns the duration until `stored`'s token expires, relative to `now`.
///
/// Negative when the token has already expired. Use the sign to distinguish
/// "expired" from "expiring soon" at call sites — see
/// `temper-cli/src/actions/runtime.rs` for the cloud-mode bootstrap warning
/// that consumes this.
pub fn time_until_expiry(stored: &StoredAuth, now: DateTime<Utc>) -> Duration {
    stored.expires_at - now
}

/// The longest a refresh-token grant may take before it is abandoned.
const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// OAuth2 token response shape — only the fields we care about.
#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

/// POST a refresh-token grant and persist the updated [`StoredAuth`] via
/// the provided [`TokenStore`].
///
/// Takes a store rather than writing to the disk path directly — a cloud
/// session using [`MemoryTokenStore`] refreshes into memory, a local
/// session refreshes to `~/.config/temper/auth.json`. There is no
/// `refresh_token` free function that hardcodes disk — structural, not
/// discipline-based.
pub async fn refresh_token(
    store: &dyn TokenStore,
    auth: &StoredAuth,
    token_url: &str,
    client_id: &str,
) -> Result<StoredAuth> {
    use secrecy::ExposeSecret;

    // The refresh token goes on the wire to this URL, so the scheme is checked
    // before any network attempt — the same rule `HttpClient::new` applies to
    // the base URL, at the one place a secret meets this endpoint.
    crate::endpoint::validate_endpoint(token_url, "token_url")?;

    let refresh = auth
        .refresh_token
        .as_ref()
        .ok_or(ClientError::TokenExpired)?;

    // Bounded: a refresher holds the store's refresh lock across this request, and every other
    // command sharing the grant waits on that lock. No redirects: a 307/308 would resend this form,
    // refresh token and all, to wherever it points — `validate_endpoint` vetted only `token_url`.
    let client = reqwest::Client::builder()
        .timeout(REFRESH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let resp = client
        .post(token_url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.expose_secret()),
            ("client_id", client_id),
        ])
        .send()
        .await?;

    if !resp.status().is_success() {
        return Err(ClientError::TokenExpired);
    }

    let tr: TokenResponse = resp.json().await?;

    let expires_at = Utc::now() + Duration::seconds(tr.expires_in.unwrap_or(3600) as i64);

    let updated = StoredAuth {
        provider: auth.provider.clone(),
        access_token: tr.access_token.into(),
        refresh_token: tr
            .refresh_token
            .map(Into::into)
            .or_else(|| auth.refresh_token.clone()),
        expires_at,
        profile_id: auth.profile_id,
        device_id: auth.device_id.clone(),
    };

    store.save(&updated)?;
    Ok(updated)
}

/// Load auth from the store, refresh if needed, and return a valid access
/// token string.
///
/// The store is the single source of truth for where tokens live — cloud
/// sessions use [`MemoryTokenStore`], local sessions use [`DiskTokenStore`].
/// Callers never reach for the disk path directly.
///
/// Refreshes at `token_url` as given and never reads the instance, so for a provider whose
/// sign-in server is read from the instance it can send a refresh token to a sign-in server that
/// did not issue it. Use [`get_valid_token_for`].
#[deprecated(note = "use get_valid_token_for, which reads the instance's sign-in server")]
pub async fn get_valid_token(
    store: &dyn TokenStore,
    token_url: &str,
    client_id: &str,
) -> Result<String> {
    valid_token(store, token_url, client_id, None).await
}

/// Load auth from the store, refresh if needed, and return a valid access token string, for a
/// configured provider whose sign-in server may be read from the instance ([`crate::discovery`]).
///
/// When it is, a due refresh first reads the instance's document, and the refresh token goes only
/// to the sign-in server that issued the stored credential:
///
/// * the instance issues its own tokens — refreshed at its token endpoint when the stored access
///   token names it as issuer; otherwise [`ClientError::SignInServerChanged`] and nothing is sent;
/// * the instance is fronted by an external provider — refreshed at the configured endpoint,
///   unless the stored access token names the instance itself as issuer, which is
///   [`ClientError::SignInServerChanged`] and nothing is sent.
///
/// The issuer is read from the access token without verifying it; it chooses where a refresh
/// token may go and is trusted for nothing else. A document that cannot be read is
/// [`ClientError::SignInServerUnreadable`]: nothing is sent and the stored credential is untouched.
pub async fn get_valid_token_for(
    store: &dyn TokenStore,
    oauth: &crate::login::OAuthConfig,
) -> Result<String> {
    valid_token(
        store,
        &oauth.token_url,
        &oauth.client_id,
        oauth.instance_url.as_deref(),
    )
    .await
}

async fn valid_token(
    store: &dyn TokenStore,
    token_url: &str,
    client_id: &str,
    instance_url: Option<&str>,
) -> Result<String> {
    use secrecy::ExposeSecret;

    let mut auth = store.load()?.ok_or(ClientError::NotAuthenticated)?;
    // A store that mints answered with a live token, and holds no refresh token to use.
    if store.mints_on_load() {
        return Ok(auth.access_token.expose_secret().to_string());
    }

    // Held until return, so the refresh below happens under it. Taking it blocks the calling
    // thread for at most one other refresher's discovery and grant, which the discovery timeout
    // and `REFRESH_TIMEOUT` bound.
    let _refresh_lock;
    if needs_refresh(&auth) {
        _refresh_lock = store.lock_refresh()?;
        // Whoever held the lock may have refreshed already; its successor is what must be
        // presented, never the token this process loaded before it waited.
        auth = store.load()?.ok_or(ClientError::NotAuthenticated)?;
    }

    if needs_refresh(&auth) {
        let token_url = match instance_url {
            // A grant with no refresh token has nothing to send; `refresh_token` says so.
            Some(instance_url) if auth.refresh_token.is_some() => {
                refresh_endpoint(&auth, instance_url, token_url).await?
            }
            _ => token_url.to_string(),
        };
        let refreshed = refresh_token(store, &auth, &token_url, client_id).await?;
        return Ok(refreshed.access_token.expose_secret().to_string());
    }

    if auth.is_expired() {
        return Err(ClientError::TokenExpired);
    }

    Ok(auth.access_token.expose_secret().to_string())
}

/// Renew a stored grant whose access token the API answered `401`, whatever its expiry says.
///
/// `refused` is the access token the refused request carried. Returns the token to send instead,
/// or `None` when this store has none to offer. A stored token that is no longer `refused` was
/// replaced by another command: it is returned as it is when it names the same issuer and
/// subject, and is not offered otherwise, so a request is never sent again as someone else.
///
/// Stricter than [`get_valid_token_for`] about where the refresh token goes. A `401` can come from
/// an instance that never issued the credential, so it is sent only to the origin the access token
/// names as its issuer. A credential from a sign-in server the instance no longer uses is
/// [`ClientError::SignInServerChanged`].
pub(crate) async fn renew_refused(
    store: &dyn TokenStore,
    oauth: &crate::login::OAuthConfig,
    refused: &str,
) -> Result<Option<String>> {
    use secrecy::ExposeSecret;

    let _refresh_lock = store.lock_refresh()?;
    let Some(auth) = store.load()? else {
        return Ok(None);
    };
    let stored = auth.access_token.expose_secret();
    if stored != refused {
        let same_person = match (unverified_claims(stored), unverified_claims(refused)) {
            (Some(a), Some(b)) => a.iss.is_some() && a.sub.is_some() && a == b,
            _ => false,
        };
        return Ok((same_person && !auth.is_expired()).then(|| stored.to_string()));
    }
    if auth.refresh_token.is_none() {
        return Ok(None);
    }
    let token_url = match oauth.instance_url.as_deref() {
        Some(instance_url) => refresh_endpoint(&auth, instance_url, &oauth.token_url).await?,
        None => oauth.token_url.clone(),
    };
    if !unverified_issuer(stored).is_some_and(|iss| same_origin(&iss, &token_url)) {
        return Ok(None);
    }
    let renewed = refresh_token(store, &auth, &token_url, &oauth.client_id).await?;
    Ok(Some(renewed.access_token.expose_secret().to_string()))
}

/// Whether two URLs share a scheme, host and port; `false` when either cannot be read.
fn same_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin().is_tuple() && a.origin() == b.origin(),
        _ => false,
    }
}

/// Where `auth`'s refresh token may go, read from the instance at `instance_url`.
async fn refresh_endpoint(
    auth: &StoredAuth,
    instance_url: &str,
    configured_token_url: &str,
) -> Result<String> {
    use crate::discovery::{same_issuer, SignInServer};
    use secrecy::ExposeSecret;

    let issued_by = unverified_issuer(auth.access_token.expose_secret());
    match crate::discovery::discover(instance_url).await? {
        // An unreadable issuer is not the instance's, so it is not sent there.
        SignInServer::Instance {
            issuer, token_url, ..
        } => match issued_by {
            Some(iss) if same_issuer(&iss, &issuer) => Ok(token_url),
            _ => Err(ClientError::SignInServerChanged),
        },
        // Only a positive match stops a refresh here: an unreadable issuer refreshes as it always
        // has, so nobody is signed out by a token this client cannot read.
        SignInServer::External { issuer } => match issued_by {
            Some(iss) if same_issuer(&iss, &issuer) || same_issuer(&iss, instance_url) => {
                Err(ClientError::SignInServerChanged)
            }
            _ => Ok(configured_token_url.to_string()),
        },
    }
}

/// The `iss` claim of `jwt`, read without verifying the token; `None` when it cannot be read.
fn unverified_issuer(jwt: &str) -> Option<String> {
    unverified_claims(jwt)?.iss
}

/// Who issued a token and to whom, as the token itself says.
#[derive(Deserialize, PartialEq, Eq)]
struct UnverifiedClaims {
    iss: Option<String>,
    sub: Option<String>,
}

/// The claims of `jwt`, read without verifying the token; `None` when it cannot be read.
fn unverified_claims(jwt: &str) -> Option<UnverifiedClaims> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Run `fut` to completion on its own thread with its own runtime, so a caller already on a
/// runtime — where `block_on` would panic — gets the same answer as one that is not.
fn block_on_own_thread<F>(fut: F) -> Result<String>
where
    F: std::future::Future<Output = Result<String>> + Send,
{
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(fut)
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// [`get_valid_token`] for a synchronous caller, inside a tokio runtime or not.
#[deprecated(note = "use get_valid_token_for_blocking, which reads the instance's sign-in server")]
pub fn get_valid_token_blocking(
    store: &dyn TokenStore,
    token_url: &str,
    client_id: &str,
) -> Result<String> {
    block_on_own_thread(valid_token(store, token_url, client_id, None))
}

/// [`get_valid_token_for`] for a synchronous caller, inside a tokio runtime or not.
///
/// The grant runs on its own thread with its own runtime and this thread waits for it, so a caller
/// already on a runtime — where `block_on` would panic — gets the same answer as one that is not.
pub fn get_valid_token_for_blocking(
    store: &dyn TokenStore,
    oauth: &crate::login::OAuthConfig,
) -> Result<String> {
    block_on_own_thread(get_valid_token_for(store, oauth))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::ExposeSecret;
    use tempfile::TempDir;

    /// A provider refreshing at `token_url`, whose sign-in server is not read from the instance.
    fn unread(token_url: &str) -> crate::login::OAuthConfig {
        crate::login::OAuthConfig {
            authorize_url: "https://unused.example.com/authorize".into(),
            token_url: token_url.into(),
            client_id: "test-client".into(),
            audience: None,
            callback_url: "https://unused.example.com/callback".into(),
            scopes: vec![],
            instance_url: None,
        }
    }

    fn make_auth(expires_at: DateTime<Utc>) -> StoredAuth {
        StoredAuth {
            provider: Provider::auth0("test.auth0.com"),
            access_token: "tok_test".to_owned().into(),
            refresh_token: Some("rtok_test".to_owned().into()),
            expires_at,
            profile_id: None,
            device_id: Some("test-device-id".to_owned()),
        }
    }

    // --- refresh serialization: a rotated refresh token is presented once (#787) ---

    /// Two commands that find the same expired grant must not both present its refresh token: the
    /// authorization server rotates it on first use and ends the whole chain on a second. The token
    /// endpoint answers slowly here, so without the lock both refreshers load the grant before
    /// either has saved the successor, and the spent token goes out twice.
    #[test]
    fn concurrent_refreshers_present_the_grant_once() {
        use wiremock::matchers::{body_string_contains, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .and(body_string_contains("refresh_token=rtok_test"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_millis(300))
                        .set_body_json(serde_json::json!({
                            "access_token": "tok_new",
                            "refresh_token": "rtok_new",
                            "expires_in": 86400,
                        })),
                )
                .expect(1)
                .mount(&server)
                .await;
            server
        });
        let token_url = format!("{}/oauth/token", server.uri());

        let dir = TempDir::new().unwrap();
        let store = DiskTokenStore::at(dir.path().join("auth.json"));
        store
            .save(&make_auth(Utc::now() - Duration::minutes(1)))
            .unwrap();

        let tokens = temp_env::with_var(TEMPER_TOKEN_ENV, None::<&str>, || {
            std::thread::scope(|scope| {
                let refreshers: Vec<_> = (0..2)
                    .map(|_| {
                        scope.spawn(|| get_valid_token_for_blocking(&store, &unread(&token_url)))
                    })
                    .collect();
                refreshers
                    .into_iter()
                    .map(|r| r.join().unwrap().expect("both refreshers get a token"))
                    .collect::<Vec<_>>()
            })
        });

        assert_eq!(tokens, ["tok_new", "tok_new"]);
        let saved = load_auth_from(&dir.path().join("auth.json"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.refresh_token.unwrap().expose_secret(), "rtok_new");
        rt.block_on(server.verify());
    }

    /// A token endpoint answering 307 must not move the refresh grant: following it would resend
    /// the refresh token to a host `validate_endpoint` never saw.
    #[test]
    fn refresh_follows_no_redirect() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        let (redirector, elsewhere) = rt.block_on(async {
            let elsewhere = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&elsewhere)
                .await;
            let redirector = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(307)
                        .insert_header("location", format!("{}/oauth/token", elsewhere.uri())),
                )
                .mount(&redirector)
                .await;
            (redirector, elsewhere)
        });
        let token_url = format!("{}/oauth/token", redirector.uri());
        let dir = TempDir::new().unwrap();
        let store = DiskTokenStore::at(dir.path().join("auth.json"));

        let result = rt.block_on(refresh_token(
            &store,
            &make_auth(Utc::now() - Duration::minutes(1)),
            &token_url,
            "test-client",
        ));

        assert!(result.is_err(), "a 307 is not a successful refresh");
        rt.block_on(elsewhere.verify());
    }

    /// Run a refresh against a token endpoint that answers in 300ms, and `during` 100ms into it —
    /// while the refresher holds the lock and has not yet saved the successor. Returns the
    /// directory holding `auth.json` once both are done.
    fn while_a_refresh_is_in_flight(during: impl FnOnce(&DiskTokenStore) + Send) -> TempDir {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_millis(300))
                        .set_body_json(serde_json::json!({
                            "access_token": "tok_refreshed",
                            "refresh_token": "rtok_refreshed",
                            "expires_in": 86400,
                        })),
                )
                .mount(&server)
                .await;
            server
        });
        let token_url = format!("{}/oauth/token", server.uri());

        let dir = TempDir::new().unwrap();
        let store = DiskTokenStore::at(dir.path().join("auth.json"));
        store
            .save(&make_auth(Utc::now() - Duration::minutes(1)))
            .unwrap();

        temp_env::with_var(TEMPER_TOKEN_ENV, None::<&str>, || {
            std::thread::scope(|scope| {
                let refresher =
                    scope.spawn(|| get_valid_token_for_blocking(&store, &unread(&token_url)));
                std::thread::sleep(std::time::Duration::from_millis(100));
                during(&store);
                let _ = refresher.join().unwrap();
            });
        });
        dir
    }

    /// A logout during a refresh must stay a logout: the refresh's successor may not be written
    /// back after the grant is cleared.
    #[test]
    fn a_logout_during_a_refresh_stays_logged_out() {
        let dir = while_a_refresh_is_in_flight(|store| clear_grant(store).unwrap());
        assert!(
            load_auth_from(&dir.path().join("auth.json"))
                .unwrap()
                .is_none(),
            "the refresh wrote a grant back after the logout"
        );
    }

    /// A login during a refresh must not be overwritten by the successor of the grant it replaced.
    #[test]
    fn a_login_during_a_refresh_is_not_overwritten() {
        let dir = while_a_refresh_is_in_flight(|store| {
            let mut login = make_auth(Utc::now() + Duration::hours(24));
            login.access_token = "tok_login".to_owned().into();
            replace_grant(store, &login).unwrap();
        });
        let saved = load_auth_from(&dir.path().join("auth.json"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.access_token.expose_secret(), "tok_login");
    }

    /// A user who points `auth.json` at a file elsewhere keeps the link: the save writes the
    /// target, where a rename onto the path would replace the link with a regular file.
    #[cfg(unix)]
    #[test]
    fn save_writes_through_a_symlinked_auth_path() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("dotfiles-auth.json");
        let link = dir.path().join("auth.json");
        save_auth_to(&make_auth(Utc::now()), &target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut updated = make_auth(Utc::now() + Duration::hours(1));
        updated.access_token = "tok_updated".to_owned().into();
        save_auth_to(&updated, &link).unwrap();

        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let through_target = load_auth_from(&target).unwrap().unwrap();
        assert_eq!(through_target.access_token.expose_secret(), "tok_updated");
    }

    /// The CLI bootstrap reaches this from async fns as well as sync ones; a `block_on` on the
    /// caller's thread would panic inside a runtime.
    #[test]
    fn get_valid_token_for_blocking_answers_from_inside_a_runtime() {
        let store = MemoryTokenStore::with_auth(make_auth(Utc::now() + Duration::hours(1)));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime");
        let token = rt.block_on(async {
            get_valid_token_for_blocking(&store, &unread("https://unused.example.com/token"))
        });
        assert_eq!(token.unwrap(), "tok_test");
    }

    // --- needs_refresh ---

    #[test]
    fn needs_refresh_false_when_expires_in_10_minutes() {
        let auth = make_auth(Utc::now() + Duration::minutes(10));
        assert!(!needs_refresh(&auth));
    }

    // --- refresh_token: the scheme refusal fires before any network attempt ---

    #[test]
    fn refresh_token_refuses_a_plaintext_non_loopback_token_url() {
        let auth = make_auth(Utc::now() - Duration::minutes(1));
        let store = crate::auth::MemoryTokenStore::empty();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime");
        // No server is started: the refusal must happen before any network
        // attempt, so a would-be listener port is never reached.
        let err = rt
            .block_on(refresh_token(
                &store,
                &auth,
                "http://idp.example.com/oauth/token",
                "test-client",
            ))
            .expect_err("plaintext non-loopback token_url must be refused");
        assert!(
            matches!(err, ClientError::NotConfigured(_)),
            "expected NotConfigured, got {err:?}"
        );
        assert!(
            err.to_string().contains("token_url"),
            "names the variable: {err}"
        );
    }

    #[test]
    fn needs_refresh_true_when_expires_in_3_minutes() {
        let auth = make_auth(Utc::now() + Duration::minutes(3));
        assert!(needs_refresh(&auth));
    }

    #[test]
    fn needs_refresh_true_when_already_expired() {
        let auth = make_auth(Utc::now() - Duration::minutes(1));
        assert!(needs_refresh(&auth));
    }

    // --- save / load / clear roundtrip ---

    #[test]
    fn save_load_roundtrip() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("auth.json");
        let original = make_auth(Utc::now() + Duration::hours(1));

        save_auth_to(&original, &path).unwrap();

        let loaded = load_auth_from(&path).unwrap().expect("should be Some");
        assert_eq!(loaded.provider, original.provider);
        assert_eq!(
            loaded.access_token.expose_secret(),
            original.access_token.expose_secret()
        );
        assert_eq!(
            loaded.refresh_token.as_ref().map(|s| s.expose_secret()),
            original.refresh_token.as_ref().map(|s| s.expose_secret())
        );
    }

    #[test]
    fn load_returns_none_when_file_absent() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nonexistent.json");
        let result = load_auth_from(&path).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn clear_auth_removes_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("auth.json");
        let auth = make_auth(Utc::now() + Duration::hours(1));

        save_auth_to(&auth, &path).unwrap();
        assert!(path.exists());

        clear_auth_at(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn clear_auth_no_op_when_file_absent() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("no_such_file.json");
        // Must not return an error.
        clear_auth_at(&path).unwrap();
    }

    // --- auth_path_with: the unified resolver ---
    //
    // Mirrors the api_url precedence pattern. `temp_env::with_var(s)` scopes the
    // env overrides to each closure, restores the prior value (or unsets it) on
    // return — even on panic — and serializes against other env-mutating tests
    // via its own internal mutex.

    #[test]
    fn auth_path_with_env_var_takes_priority_over_config() {
        let mut config = temper_core::types::config::TemperConfig::default();
        config.auth.path = Some("/tmp/from-config/auth.json".to_string());

        let path = temp_env::with_var("TEMPER_AUTH_PATH", Some("/tmp/from-env/auth.json"), || {
            auth_path_with(Some(&config))
        });
        assert_eq!(path, std::path::PathBuf::from("/tmp/from-env/auth.json"));
    }

    #[test]
    fn auth_path_with_uses_config_field_when_env_unset() {
        let mut config = temper_core::types::config::TemperConfig::default();
        config.auth.path = Some("/tmp/custom/auth.json".to_string());

        let path = temp_env::with_var("TEMPER_AUTH_PATH", None::<&str>, || {
            auth_path_with(Some(&config))
        });
        assert_eq!(path, std::path::PathBuf::from("/tmp/custom/auth.json"));
    }

    #[test]
    fn auth_path_with_falls_back_to_default_when_neither_set() {
        let config = temper_core::types::config::TemperConfig::default();

        let path = temp_env::with_var("TEMPER_AUTH_PATH", None::<&str>, || {
            auth_path_with(Some(&config))
        });
        assert_eq!(path, auth_json_path());
    }

    #[test]
    fn auth_path_with_loads_config_when_none_passed() {
        // Point TEMPER_GLOBAL_CONFIG at a config.toml that sets auth.path,
        // then call auth_path_with(None) so the resolver loads config itself.
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            "[vault]\npath = \"~/vault\"\n[auth]\npath = \"/tmp/loaded-from-toml/auth.json\"\n",
        )
        .unwrap();

        let path = temp_env::with_vars(
            [
                ("TEMPER_AUTH_PATH", None),
                ("TEMPER_GLOBAL_CONFIG", Some(cfg_path.to_str().unwrap())),
            ],
            || auth_path_with(None),
        );
        assert_eq!(
            path,
            std::path::PathBuf::from("/tmp/loaded-from-toml/auth.json")
        );
    }

    #[test]
    fn resolve_auth_path_honors_env_override() {
        // resolve_auth_path is the no-arg path used by load_auth and
        // DiskTokenStore::default_path — must honor the env var even
        // without a TemperConfig in scope.
        let path = temp_env::with_var(
            "TEMPER_AUTH_PATH",
            Some("/tmp/resolve-test/auth.json"),
            resolve_auth_path,
        );
        assert_eq!(
            path,
            std::path::PathBuf::from("/tmp/resolve-test/auth.json")
        );
    }

    // --- auth_status when no file ---
    // We test via the path-parameterised helpers since the default path may
    // already exist on a developer machine.

    // `auth_status` is called for real here rather than simulated. The test this replaces
    // rebuilt `AuthStatus` inline with `authenticated: stored.is_some()`, so it asserted its
    // own copy of the logic and could not have caught the expiry bug below no matter what
    // `auth_status` did.

    #[test]
    fn status_reports_not_authenticated_for_an_expired_token() {
        let store = MemoryTokenStore::with_auth(make_auth(Utc::now() - Duration::hours(1)));
        let status = auth_status(&store).unwrap();

        // The bite: this returned `true` for any token file that merely loaded, while every
        // real call was already failing with `TokenExpired`.
        assert!(
            !status.authenticated,
            "an expired credential is not a session"
        );
    }

    #[test]
    fn status_still_reports_the_expiry_that_made_it_unauthenticated() {
        let expired_at = Utc::now() - Duration::hours(1);
        let store = MemoryTokenStore::with_auth(make_auth(expired_at));
        let status = auth_status(&store).unwrap();

        // Otherwise `authenticated: false` is indistinguishable from never having logged in,
        // and the reader has nothing to act on.
        assert_eq!(status.expires_at, Some(expired_at));
        assert!(status.provider.is_some());
    }

    #[test]
    fn status_reports_authenticated_for_a_live_token() {
        let store = MemoryTokenStore::with_auth(make_auth(Utc::now() + Duration::hours(1)));
        assert!(auth_status(&store).unwrap().authenticated);
    }

    #[test]
    fn status_unauthenticated_when_no_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("auth.json");
        // No file written — load_auth_from should return None.
        let stored = load_auth_from(&path).unwrap();
        assert!(stored.is_none());

        let status = auth_status(&MemoryTokenStore::empty()).unwrap();
        assert!(!status.authenticated);
        assert!(status.provider.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_has_mode_0o600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("auth.json");
        let auth = make_auth(Utc::now() + Duration::hours(1));

        save_auth_to(&auth, &path).unwrap();

        let meta = std::fs::metadata(&path).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "auth.json should be owner-read/write only");
    }

    // --- device id: custody resolves from the passed store ---

    /// The env slice for the device-id custody tests: the cloud-mode vars
    /// cleared (via [`cleared_env`]) plus `TEMPER_AUTH_PATH` pointed at the
    /// given path, so the global auth file the no-arg disk read would have
    /// used is pinned to a fixture the test controls.
    fn custody_env(global_path: &Path) -> Vec<(&'static str, Option<&str>)> {
        let mut vars: Vec<(&'static str, Option<&str>)> = cleared_env().to_vec();
        vars.push((
            temper_core::types::config::TEMPER_AUTH_PATH_ENV,
            Some(global_path.to_str().unwrap()),
        ));
        vars
    }

    #[test]
    fn device_id_from_empty_memory_store_mints_uuidv7_and_no_global_file() {
        // login() resolves the device id from the store it is handed. An
        // empty MemoryTokenStore must mint fresh — and nothing may appear at
        // the global auth path, the disk this session's store does not own.
        let dir = TempDir::new().unwrap();
        let global = dir.path().join("auth.json");
        temp_env::with_vars(custody_env(&global), || {
            let id = load_or_create_device_id_from(&MemoryTokenStore::empty());
            let uuid = uuid::Uuid::parse_str(&id).expect("minted id parses as a UUID");
            assert_eq!(uuid.get_version_num(), 7, "minted ids are UUIDv7");
        });
        assert!(
            !global.exists(),
            "device-id resolution must not create the global auth file"
        );
    }

    #[test]
    fn device_id_from_prepopulated_store_preserves_the_stored_id() {
        // Re-login (or any resolution against a store that already carries a
        // device id) keeps the id — per-device identity is stable across
        // re-auth because it lives in the caller's custody.
        let store = MemoryTokenStore::with_auth(make_auth(Utc::now() + Duration::hours(1)));
        let id = load_or_create_device_id_from(&store);
        assert_eq!(id, "test-device-id");
    }

    #[test]
    fn device_id_ignores_an_empty_stored_id() {
        // A stored id must be non-empty to win — carried from the pre-store
        // helper's rule, so a legacy `device_id = ""` mints rather than sticks.
        let mut auth = make_auth(Utc::now() + Duration::hours(1));
        auth.device_id = Some(String::new());
        let store = MemoryTokenStore::with_auth(auth);
        let id = load_or_create_device_id_from(&store);
        let uuid = uuid::Uuid::parse_str(&id).expect("minted id parses as a UUID");
        assert_eq!(uuid.get_version_num(), 7);
    }

    #[test]
    fn device_id_from_memory_store_ignores_the_global_auth_file() {
        // The custody rule this seam exists for: a caller holding a
        // MemoryTokenStore must not inherit a device id from the global CLI
        // auth file even when TEMPER_AUTH_PATH points at a populated one —
        // the disk contamination the TokenStore seam names.
        let dir = TempDir::new().unwrap();
        let global = dir.path().join("auth.json");
        let mut disk_auth = make_auth(Utc::now() + Duration::hours(1));
        disk_auth.device_id = Some("from-global-disk".to_string());
        save_auth_to(&disk_auth, &global).unwrap();
        let disk_bytes = std::fs::read(&global).unwrap();

        temp_env::with_vars(custody_env(&global), || {
            let store = MemoryTokenStore::empty();
            let id = load_or_create_device_id_from(&store);
            assert_ne!(id, "from-global-disk", "the disk id must not leak in");
            let uuid = uuid::Uuid::parse_str(&id).expect("minted id parses as a UUID");
            assert_eq!(uuid.get_version_num(), 7);

            // The login tail: the resolved id rides the StoredAuth through
            // the passed store's save, and reads back from that store only.
            let mut stored = make_auth(Utc::now() + Duration::hours(1));
            stored.device_id = Some(id);
            store.save(&stored).unwrap();
            assert_eq!(
                store.load().unwrap().unwrap().device_id,
                stored.device_id,
                "the minted id is persisted through the passed store"
            );
        });

        assert_eq!(
            std::fs::read(&global).unwrap(),
            disk_bytes,
            "the global auth file is neither consumed nor rewritten"
        );
    }

    // --- JWT parsing + env-var bootstrap ---

    /// Build a fake JWT with the given JSON claims object as payload. The
    /// signature is ignored by the parser so we use a placeholder string.
    fn fake_jwt(claims: &serde_json::Value) -> String {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = engine.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = engine.encode(claims.to_string().as_bytes());
        format!("{header}.{payload}.sig")
    }

    /// The three cloud-mode env vars these tests mutate, all cleared (`None`).
    /// Spread into a `temp_env::with_vars` slice so a test starts from a known
    /// "no env auth" baseline, then overrides individual vars with `Some(..)`.
    /// `temp_env` scopes every entry to the closure and restores prior values
    /// (or unsets them) on return — even on panic — and serializes env-mutating
    /// tests via its own internal mutex, so no explicit lock is needed.
    fn cleared_env() -> [(&'static str, Option<&'static str>); 3] {
        [
            (TEMPER_TOKEN_ENV, None),
            (TEMPER_PROVIDER_ENV, None),
            (TEMPER_DEVICE_ID_ENV, None),
        ]
    }

    #[test]
    fn parse_jwt_extracts_exp_and_sub() {
        let exp = (Utc::now() + Duration::hours(1)).timestamp();
        let sub = uuid::Uuid::now_v7();
        let jwt = fake_jwt(&serde_json::json!({
            "exp": exp,
            "sub": sub.to_string(),
        }));

        let claims = parse_jwt_claims(&jwt).unwrap();
        assert_eq!(claims.expires_at.timestamp(), exp);
        assert_eq!(claims.profile_id, Some(sub));
    }

    #[test]
    fn parse_jwt_profile_id_none_when_sub_not_uuid() {
        let exp = (Utc::now() + Duration::hours(1)).timestamp();
        let jwt = fake_jwt(&serde_json::json!({
            "exp": exp,
            "sub": "not-a-uuid",
        }));

        let claims = parse_jwt_claims(&jwt).unwrap();
        assert!(claims.profile_id.is_none());
    }

    /// Plan-named alias over `fake_jwt`: kept distinct so future changes to
    /// the "payload shaped test JWT" signature don't ripple into fake_jwt's
    /// call sites. Both helpers delegate to the same base64url encoding.
    fn make_test_jwt_with_payload(payload: &serde_json::Value) -> String {
        fake_jwt(payload)
    }

    #[test]
    fn parse_jwt_claims_preserves_non_uuid_sub() {
        // Issuer pattern "auth0|abc123" — not a UUID.
        let payload = serde_json::json!({
            "exp": (Utc::now() + Duration::hours(1)).timestamp(),
            "sub": "auth0|6123abcdef"
        });
        let jwt = make_test_jwt_with_payload(&payload);

        let claims = parse_jwt_claims(&jwt).expect("parse");
        assert!(
            claims.profile_id.is_none(),
            "non-UUID sub: profile_id stays None"
        );
        assert_eq!(
            claims.sub.as_deref(),
            Some("auth0|6123abcdef"),
            "raw sub must be preserved for downstream (Unit D) callers"
        );
    }

    #[test]
    fn parse_jwt_claims_uuid_sub_populates_both_fields() {
        let uuid = uuid::Uuid::now_v7();
        let payload = serde_json::json!({
            "exp": (Utc::now() + Duration::hours(1)).timestamp(),
            "sub": uuid.to_string()
        });
        let jwt = make_test_jwt_with_payload(&payload);

        let claims = parse_jwt_claims(&jwt).expect("parse");
        assert_eq!(claims.profile_id, Some(uuid));
        assert_eq!(claims.sub.as_deref(), Some(uuid.to_string().as_str()));
    }

    #[test]
    fn parse_jwt_rejects_wrong_part_count() {
        let err = parse_jwt_claims("only.two").unwrap_err();
        assert!(
            matches!(err, ClientError::Other(ref s) if s.contains("expected header.payload.signature"))
        );
    }

    #[test]
    fn parse_jwt_rejects_missing_exp() {
        let jwt = fake_jwt(&serde_json::json!({
            "sub": "anything",
        }));
        let err = parse_jwt_claims(&jwt).unwrap_err();
        assert!(matches!(err, ClientError::Other(ref s) if s.contains("'exp'")));
    }

    #[test]
    fn env_bootstrap_none_when_token_unset() {
        let result = temp_env::with_vars(cleared_env(), stored_auth_from_env).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn env_bootstrap_none_when_token_empty() {
        let result = temp_env::with_vars(
            [
                (TEMPER_TOKEN_ENV, Some("")),
                (TEMPER_PROVIDER_ENV, None),
                (TEMPER_DEVICE_ID_ENV, None),
            ],
            stored_auth_from_env,
        )
        .unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn env_bootstrap_builds_in_memory_auth() {
        let exp = (Utc::now() + Duration::hours(2)).timestamp();
        let sub = uuid::Uuid::now_v7();
        let jwt = fake_jwt(&serde_json::json!({
            "exp": exp,
            "sub": sub.to_string(),
        }));

        let stored = temp_env::with_vars(
            [
                (TEMPER_TOKEN_ENV, Some(jwt.as_str())),
                (TEMPER_PROVIDER_ENV, Some("auth0:test.auth0.com")),
                (TEMPER_DEVICE_ID_ENV, Some("fixed-device")),
            ],
            stored_auth_from_env,
        )
        .unwrap()
        .expect("env should produce auth");

        assert_eq!(stored.access_token.expose_secret(), jwt);
        assert_eq!(stored.provider, Provider::auth0("test.auth0.com"));
        assert_eq!(stored.device_id.as_deref(), Some("fixed-device"));
        assert_eq!(stored.profile_id, Some(sub));
        assert!(
            stored.refresh_token.is_none(),
            "env-var auth is refresh-less"
        );
    }

    #[test]
    fn env_bootstrap_defaults_provider_and_generates_device_id() {
        let exp = (Utc::now() + Duration::hours(1)).timestamp();
        let jwt = fake_jwt(&serde_json::json!({
            "exp": exp,
            "sub": uuid::Uuid::now_v7().to_string(),
        }));

        let stored = temp_env::with_vars(
            [
                (TEMPER_TOKEN_ENV, Some(jwt.as_str())),
                (TEMPER_PROVIDER_ENV, None),
                (TEMPER_DEVICE_ID_ENV, None),
            ],
            stored_auth_from_env,
        )
        .unwrap()
        .expect("env should produce auth");

        assert_eq!(stored.provider, Provider::auth0(default_auth0_domain()));
        let device_id = stored.device_id.expect("device_id should be generated");
        uuid::Uuid::parse_str(&device_id).expect("generated device_id should parse as UUID");
    }

    #[test]
    fn env_bootstrap_surfaces_malformed_token_as_error() {
        let result = temp_env::with_vars(
            [
                (TEMPER_TOKEN_ENV, Some("this.is.not-valid")),
                (TEMPER_PROVIDER_ENV, None),
                (TEMPER_DEVICE_ID_ENV, None),
            ],
            stored_auth_from_env,
        );
        assert!(
            result.is_err(),
            "malformed TEMPER_TOKEN must error, not fall through"
        );
    }

    #[test]
    fn disk_token_store_round_trips_stored_auth() {
        // `DiskTokenStore::load` intentionally prefers `TEMPER_TOKEN` from the
        // environment over the on-disk token. A developer shell that exports
        // `TEMPER_TOKEN` would otherwise make `load()` return that token
        // instead of the one this test just saved — so the whole body runs
        // with the env cleared via `temp_env`.
        temp_env::with_vars(cleared_env(), || {
            let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
            let store = DiskTokenStore::at(tmp.path().to_path_buf());

            let auth = StoredAuth {
                provider: Provider::auth0(default_auth0_domain()),
                access_token: "at_test".to_string().into(),
                refresh_token: Some("rt_test".to_string().into()),
                expires_at: Utc::now() + Duration::hours(1),
                profile_id: Some(uuid::Uuid::now_v7()),
                device_id: Some(uuid::Uuid::now_v7().to_string()),
            };

            store.save(&auth).expect("save");
            let loaded = store.load().expect("load").expect("some");
            assert_eq!(
                loaded.access_token.expose_secret(),
                auth.access_token.expose_secret()
            );
            assert_eq!(
                loaded.refresh_token.as_ref().map(|s| s.expose_secret()),
                auth.refresh_token.as_ref().map(|s| s.expose_secret())
            );
            assert_eq!(loaded.provider, auth.provider);

            store.clear().expect("clear");
            let after_clear = store.load().expect("load after clear");
            // TEMPER_TOKEN is unset inside this closure, so load() must fall
            // through to the (now-cleared) disk store.
            assert!(after_clear.is_none());
        });
    }

    #[test]
    fn stored_auth_debug_redacts_tokens() {
        let auth = StoredAuth {
            provider: Provider::auth0(default_auth0_domain()),
            access_token: secrecy::SecretString::from("at_sensitive"),
            refresh_token: Some(secrecy::SecretString::from("rt_sensitive")),
            expires_at: Utc::now(),
            profile_id: None,
            device_id: None,
        };
        let rendered = format!("{auth:?}");
        assert!(
            !rendered.contains("at_sensitive"),
            "access_token must not appear in Debug output: {rendered}"
        );
        assert!(
            !rendered.contains("rt_sensitive"),
            "refresh_token must not appear in Debug output: {rendered}"
        );
        assert!(
            rendered.contains("provider"),
            "structural fields still present: {rendered}"
        );
    }

    #[test]
    fn memory_token_store_returns_what_was_saved_not_env() {
        temp_env::with_vars(cleared_env(), || {
            let store = MemoryTokenStore::empty();
            assert!(store.load().expect("load").is_none());

            let auth = StoredAuth {
                provider: Provider::auth0(default_auth0_domain()),
                access_token: secrecy::SecretString::from("at_v1"),
                refresh_token: None,
                expires_at: Utc::now() + Duration::hours(1),
                profile_id: None,
                device_id: None,
            };
            store.save(&auth).expect("save");

            let loaded = store.load().expect("load").expect("some");
            assert_eq!(loaded.access_token.expose_secret(), "at_v1");

            store.clear().expect("clear");
            assert!(store.load().expect("load after clear").is_none());
        });
    }

    #[test]
    fn memory_token_store_from_env_reads_token_once() {
        let exp = (Utc::now() + Duration::hours(1)).timestamp();
        let sub = uuid::Uuid::now_v7();
        let jwt = fake_jwt(&serde_json::json!({
            "exp": exp,
            "sub": sub.to_string(),
        }));

        temp_env::with_vars(
            [
                (TEMPER_TOKEN_ENV, Some(jwt.as_str())),
                (TEMPER_PROVIDER_ENV, None),
                (TEMPER_DEVICE_ID_ENV, None),
            ],
            || {
                let store = MemoryTokenStore::from_env()
                    .expect("from_env")
                    .expect("some");

                // Mutate env after construction — store must NOT re-read. This
                // inner override is itself scoped and restored by temp_env.
                temp_env::with_var(TEMPER_TOKEN_ENV, Some("junk_not_a_jwt"), || {
                    let loaded = store.load().expect("load").expect("some");
                    // Token came from the initial parse, not from the junk env.
                    assert_eq!(loaded.provider, Provider::auth0(default_auth0_domain()));
                    assert_eq!(loaded.access_token.expose_secret(), jwt);
                });
            },
        );
    }

    #[test]
    fn memory_token_store_from_env_required_errors_without_token() {
        let err =
            temp_env::with_vars(cleared_env(), MemoryTokenStore::from_env_required).unwrap_err();
        assert!(
            matches!(err, ClientError::Other(_)),
            "expected ClientError::Other, got {err:?}"
        );
        let msg = format!("{err}");
        assert!(
            msg.contains("TEMPER_TOKEN"),
            "error mentions TEMPER_TOKEN: {msg}"
        );
    }

    #[test]
    fn provider_auth0_serializes_as_tagged_enum() {
        let p = Provider::Auth0 {
            domain: "temperkb.us.auth0.com".to_string(),
        };
        let json = serde_json::to_string(&p).expect("to_string");
        assert!(json.contains("\"kind\":\"auth0\""), "tag present: {json}");
        assert!(
            json.contains("\"domain\":\"temperkb.us.auth0.com\""),
            "domain present: {json}"
        );

        let round: Provider = serde_json::from_str(&json).expect("from_str");
        assert_eq!(round, p);
    }

    #[test]
    fn provider_parses_from_env_shapes() {
        assert_eq!(
            Provider::from_env_value(None),
            Provider::auth0(default_auth0_domain())
        );
        assert_eq!(
            Provider::from_env_value(Some("")),
            Provider::auth0(default_auth0_domain())
        );
        assert_eq!(
            Provider::from_env_value(Some("auth0")),
            Provider::auth0(default_auth0_domain())
        );
        assert_eq!(
            Provider::from_env_value(Some("auth0:my.domain.com")),
            Provider::auth0("my.domain.com")
        );
        assert!(
            Provider::from_env_value(Some("github")) == Provider::auth0(default_auth0_domain())
                || Provider::try_from_env_value(Some("github")).is_err()
        );
    }

    #[test]
    fn load_auth_prefers_env_over_disk() {
        // Build env-var JWT with a recognizable profile_id.
        let env_profile = uuid::Uuid::now_v7();
        let exp = (Utc::now() + Duration::hours(1)).timestamp();
        let jwt = fake_jwt(&serde_json::json!({
            "exp": exp,
            "sub": env_profile.to_string(),
        }));

        let loaded = temp_env::with_vars(
            [
                (TEMPER_TOKEN_ENV, Some(jwt.as_str())),
                (TEMPER_PROVIDER_ENV, None),
                (TEMPER_DEVICE_ID_ENV, None),
            ],
            || load_auth().unwrap().expect("should load env-var auth"),
        );

        // Env-var path is distinguishable by refresh_token=None and matching JWT.
        assert_eq!(loaded.access_token.expose_secret(), jwt);
        assert_eq!(loaded.profile_id, Some(env_profile));
        assert!(loaded.refresh_token.is_none());
    }

    #[test]
    fn time_until_expiry_positive_for_future() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-05-09T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let auth = make_auth(
            chrono::DateTime::parse_from_rfc3339("2026-05-09T14:30:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        );
        assert_eq!(time_until_expiry(&auth, now).num_minutes(), 150);
    }

    #[test]
    fn time_until_expiry_negative_for_expired() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-05-09T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let auth = make_auth(
            chrono::DateTime::parse_from_rfc3339("2026-05-09T11:30:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        );
        assert!(time_until_expiry(&auth, now).num_seconds() < 0);
    }

    // ---- AmbientAuth::from_env — the ambient contract fails closed on every ambiguity ----

    /// Run `f` with exactly these ambient-relevant variables set; every other one unset, so a
    /// developer shell's `TEMPER_TOKEN` cannot leak into the assertion.
    fn with_ambient_env<R>(vars: &[(&str, &str)], f: impl FnOnce() -> R) -> R {
        let names = [TEMPER_AUTH_ENV, TEMPER_TOKEN_ENV, TEMPER_DEVICE_ID_ENV];
        let pinned: Vec<(&str, Option<&str>)> = names
            .iter()
            .map(|n| (*n, vars.iter().find(|(k, _)| k == n).map(|(_, v)| *v)))
            .collect();
        temp_env::with_vars(pinned, f)
    }

    #[test]
    fn ambient_is_off_when_temper_auth_is_unset_or_empty() {
        with_ambient_env(&[], || {
            assert!(AmbientAuth::from_env().unwrap().is_none());
        });
        with_ambient_env(&[(TEMPER_AUTH_ENV, "")], || {
            assert!(AmbientAuth::from_env().unwrap().is_none());
        });
    }

    #[test]
    fn ambient_reads_device_id() {
        with_ambient_env(
            &[
                (TEMPER_AUTH_ENV, "ambient"),
                (TEMPER_DEVICE_ID_ENV, "dev-1"),
            ],
            || {
                let auth = AmbientAuth::from_env().unwrap().expect("ambient selected");
                assert_eq!(auth.device_id(), Some("dev-1"));
            },
        );
    }

    /// No device id is minted: a fresh one per process would register every invocation of an
    /// ambient session as a new device.
    #[test]
    fn ambient_without_a_device_id_mints_none() {
        with_ambient_env(&[(TEMPER_AUTH_ENV, "ambient")], || {
            let auth = AmbientAuth::from_env().unwrap().expect("ambient selected");
            assert!(auth.device_id().is_none());
        });
    }

    #[test]
    fn ambient_beside_temper_token_is_refused() {
        with_ambient_env(
            &[(TEMPER_AUTH_ENV, "ambient"), (TEMPER_TOKEN_ENV, "a.b.c")],
            || {
                let err = AmbientAuth::from_env().expect_err("two custody claims");
                assert!(
                    matches!(&err, ClientError::NotConfigured(m) if m.contains(TEMPER_TOKEN_ENV)),
                    "got {err:?}"
                );
            },
        );
    }

    #[test]
    fn an_unknown_temper_auth_value_is_refused() {
        with_ambient_env(&[(TEMPER_AUTH_ENV, "ambeint")], || {
            let err = AmbientAuth::from_env().expect_err("a typo must not fall back to disk");
            assert!(
                matches!(&err, ClientError::NotConfigured(m) if m.contains("ambeint")),
                "got {err:?}"
            );
        });
    }

    // FAILS IF: a token pasted into TEMPER_AUTH is echoed into the error.
    #[test]
    fn an_unknown_mode_that_could_be_a_secret_is_not_echoed() {
        let secret = "eyJhbGciOiJSUzI1NiJ9.payload.signature";
        with_ambient_env(&[(TEMPER_AUTH_ENV, secret)], || {
            let err = AmbientAuth::from_env().expect_err("not a mode");
            let msg = err.to_string();
            assert!(!msg.contains("payload"), "{msg}");
            assert!(msg.contains("withheld"), "{msg}");
        });
    }

    // FAILS IF: an unreadable TEMPER_AUTH reads as unset and falls back to disk.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_temper_auth_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let bad = std::ffi::OsStr::from_bytes(b"amb\xffient");
        with_ambient_env(&[], || {
            temp_env::with_var(TEMPER_AUTH_ENV, Some(bad), || {
                let err = AmbientAuth::from_env().expect_err("unreadable is not unset");
                assert!(
                    matches!(&err, ClientError::NotConfigured(m) if m.contains("UTF-8")),
                    "got {err:?}"
                );
            });
        });
    }
}
