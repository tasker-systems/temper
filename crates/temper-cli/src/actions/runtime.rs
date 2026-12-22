//! Shared runtime and client setup for CLI commands that call the cloud API.
//!
//! Eliminates duplicated `tokio::runtime::Runtime::new()` + `build_client()`
//! boilerplate across command modules.
//!
//! Picks a [`temper_client::auth::TokenStore`] based on `TEMPER_TOKEN`
//! presence: set → `MemoryTokenStore` (ephemeral, env-var-backed cloud agent);
//! unset → `DiskTokenStore` at the `TEMPER_AUTH_PATH` / `auth.path` path
//! (`~/.config/temper/auth.json`). Cloud sessions cannot accidentally write
//! to disk because the store itself has no disk knowledge.
//!
//! `TEMPER_AUTH=ambient` is the third custody, checked first: the credential is
//! held outside the process and attached in transit (an egress proxy), so there
//! is no store at all — see [`temper_client::auth::AmbientAuth`].

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temper_client::auth::{AmbientAuth, DiskTokenStore, MemoryTokenStore, TokenStore};
use temper_client::config::{
    auth_path, build_ambient_client_from, build_client_from, load_cloud_config, oauth_config,
};
use temper_client::error::ClientError;
use temper_core::types::config::TemperConfig;

use crate::error::{Result, TemperError};

/// Lift a [`ClientError`] into a [`TemperError`] — **the** lifter; every CLI
/// call site routes here.
///
/// Preserves three things the `to_string()` shortcut destroys:
///
/// 1. **The enriched access-gate 403.** `SystemAccessRequired` carries the
///    caller's email, join-request status and the server-advertised remedy
///    command; `main.rs` matches on that variant to render them. Flattening it
///    to [`TemperError::Api`] leaves the user a bare "system access required"
///    with no way to find out how to request it.
/// 2. **The network/server distinction**, so callers can fall back to local
///    state on an unreachable server without swallowing a legitimate 4xx/5xx.
/// 3. **The kind of refusal.** Every `ClientError` the server raises as a typed
///    refusal lifts to its [`TemperError`] twin, so the JSON error payload's
///    `code` names it (`not-found`, `forbidden`, `conflict`, …) rather than
///    `api`. Every 401 shape lifts to [`TemperError::Unauthorized`] keeping the
///    client's own sentence. What has no twin — a rate limit, a status the
///    client did not classify, a 5xx, a local IO or config failure — stays
///    [`TemperError::Api`]. A *readable* `BAD_REQUEST` arrives typed as
///    [`ClientError::BadRequest`] and lifts to [`TemperError::BadRequest`]
///    (`bad-request`), carrying the server's sentence unchanged. An unreadable
///    `400` (no body the client could read, no code, or a code no arm owns)
///    arrives as `Server { status: 400 }` and stays `api`: it may be a
///    contract mismatch rather than the caller's fault, so the lifter does not
///    call it a bad request.
///
/// There is exactly one lifter. With two, the guidance a user got would depend
/// on which helper a call site imported, and a lifter that dropped (1) would
/// leave the access-gate block unrendered on whichever paths used it.
pub fn client_err_to_temper(e: ClientError) -> TemperError {
    match e {
        ClientError::SystemAccessRequired(details) => TemperError::SystemAccessRequired(details),
        e if e.is_network() => TemperError::Network(e.to_string()),
        ClientError::Gone { message } => TemperError::Gone(message),
        // Core's own variant, not a CLI one: it already renders the server's sentence and
        // carries the `RESOURCE_ERASED` code a JSON caller branches on. `Gone` would hand that
        // caller `gone` — the folded-block code — and `Api` would hand it `api`.
        ClientError::ResourceErased { id } => TemperError::ResourceErased(id),
        ClientError::NotFound { message } => TemperError::NotFound(message),
        ClientError::Forbidden => TemperError::Forbidden,
        ClientError::ForbiddenDetail { message } => TemperError::ForbiddenDetail(message),
        ClientError::Conflict { message } => TemperError::Conflict(message),
        // The server's sentence already reads `Bad request: <cause>`, and core's variant renders
        // that prefix itself, so it is stripped once here: the CLI's message is the server's.
        ClientError::BadRequest { message } => TemperError::BadRequest(
            message
                .strip_prefix("Bad request: ")
                .map_or_else(|| message.clone(), ToOwned::to_owned),
        ),
        ClientError::IngestEnded { message } => TemperError::IngestEnded(message),
        ClientError::ContentIntegrity { message } => TemperError::ContentIntegrity(message),
        // Core's variant carries a fixed sentence that says the same thing: nothing was applied.
        ClientError::ResourceBusy { .. } => TemperError::ResourceBusy,
        ClientError::DataArtifactRefusal { message } => TemperError::DataArtifactRefusal(message),
        ClientError::PlanRefused { refusals } => crate::actions::query::refused(refusals),
        // Core's variant keeps the failed entries, so the JSON payload's `details` carries each
        // key's current value and `main` can print them; `Api` would keep only the key names.
        ClientError::PreconditionFailed { failure } => TemperError::PreconditionFailed(failure),
        // The same lift `temper data-artifact ask` makes: the server could not read the body.
        e @ ClientError::UnreadablePlan { .. } => TemperError::BadRequest(e.to_string()),
        // The client's sentence is kept, so a remedy it names (`temper auth login`, or the secret
        // an ambient environment attaches) reaches the caller.
        e @ (ClientError::NotAuthenticated
        | ClientError::UnauthorizedDetails { .. }
        | ClientError::TokenExpired
        | ClientError::SignInServerChanged
        | ClientError::AmbientRefused { .. }) => TemperError::Unauthorized(e.to_string()),
        // Nothing was sent and trying again may succeed: the same class as an unreachable server.
        e @ ClientError::SignInServerUnreadable { .. } => TemperError::Network(e.to_string()),
        // A 5xx is typed, so `reconcile_hint` can tell a server-side failure (whose write a
        // gateway timeout can hide) from an unclassified one; it renders and codes as `api`.
        ClientError::Server { status, message } if status >= 500 => {
            TemperError::ServerError { status, message }
        }
        e => TemperError::Api(e.to_string()),
    }
}

/// Returns a stderr-shaped warning message when `stored`'s token is at or
/// past `threshold` of expiry, or already expired. Returns `None` for
/// healthy tokens.
///
/// Pure function; takes `now` explicitly so tests don't depend on
/// wall-clock time. Used by `resolve_token_store`'s `Cloud` branch.
fn token_expiry_warning(
    stored: &temper_client::auth::StoredAuth,
    now: chrono::DateTime<chrono::Utc>,
    threshold: chrono::Duration,
) -> Option<String> {
    let remaining = temper_client::auth::time_until_expiry(stored, now);
    if remaining < chrono::Duration::zero() {
        Some(format!(
            "error: TEMPER_TOKEN expired at {} (~{} ago). \
             Re-run `temper auth export-token` and re-set TEMPER_TOKEN to renew.",
            stored.expires_at.to_rfc3339(),
            humanize_duration(-remaining),
        ))
    } else if remaining <= threshold {
        Some(format!(
            "warning: TEMPER_TOKEN expires at {} (~{} from now). \
             Re-run `temper auth export-token` and re-set TEMPER_TOKEN to renew.",
            stored.expires_at.to_rfc3339(),
            humanize_duration(remaining),
        ))
    } else {
        None
    }
}

/// Render a non-negative `chrono::Duration` in `<N>h<M>m` or `<N>m` form.
/// Sub-minute durations clamp to `0m` — the warning is human-scale, not
/// stopwatch-precise.
fn humanize_duration(d: chrono::Duration) -> String {
    let total_mins = d.num_minutes().max(0);
    if total_mins >= 60 {
        format!("{}h{}m", total_mins / 60, total_mins % 60)
    } else {
        format!("{total_mins}m")
    }
}

/// The ambient credential contract from the environment (`TEMPER_AUTH=ambient`), or `None` for
/// the default custody. A misconfigured contract is a [`TemperError::Config`], never a fallback.
pub(crate) fn ambient_auth() -> Result<Option<AmbientAuth>> {
    AmbientAuth::from_env().map_err(|e| TemperError::Config(e.to_string()))
}

/// Resolve the active [`TokenStore`] for this process.
///
/// A cloud agent session is handed its token via the `TEMPER_TOKEN` env
/// var — when that is set, use a [`MemoryTokenStore`]. Otherwise this is
/// an interactive developer machine: read the token from disk via
/// [`DiskTokenStore`], honoring the `TEMPER_AUTH_PATH` / `auth.path`
/// precedence so tests can isolate from `~/.config/temper/auth.json`.
fn resolve_token_store(config: &TemperConfig) -> Result<Arc<dyn TokenStore>> {
    if std::env::var("TEMPER_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
        .is_some()
    {
        let mem = MemoryTokenStore::from_env_required()
            .map_err(|e| TemperError::Config(e.to_string()))?;
        // The env-supplied AT is refresh-less by design (see
        // `stored_auth_from_env`). Warn early when it is near expiry so
        // the user has time to re-export.
        if let Ok(Some(stored)) = mem.load() {
            if let Some(msg) =
                token_expiry_warning(&stored, chrono::Utc::now(), chrono::Duration::hours(1))
            {
                eprintln!("{msg}");
            }
        }
        Ok(Arc::new(mem))
    } else {
        Ok(Arc::new(DiskTokenStore::at(auth_path(config))))
    }
}

/// Refresh the stored grant when its access token is due, before the client captures that token
/// for the rest of the command.
///
/// Only a grant that carries a refresh token is touched — an env-supplied `TEMPER_TOKEN` has none
/// by design. A refresh that fails does not stop the command: it goes on with the token it has,
/// and if that token is expired the server's refusal says to run `temper auth login`, which is the
/// remedy a failed refresh leaves. Two failures the server's refusal would not explain are named
/// on stderr ([`refresh_warning`]).
fn refresh_if_due(config: &TemperConfig, store: &dyn TokenStore) {
    if let Some(warning) = refresh_warning(config, store) {
        eprintln!("{warning}");
    }
}

/// Run a due refresh, returning the warning to print when it was skipped for a reason the
/// server's refusal would not name: the credential came from a sign-in server this instance no
/// longer uses, or the instance's description of its sign-in server could not be read. Any other
/// failure is logged at debug and returns `None`.
fn refresh_warning(config: &TemperConfig, store: &dyn TokenStore) -> Option<String> {
    let Ok(Some(auth)) = store.load() else {
        return None;
    };
    if auth.refresh_token.is_none() || !temper_client::auth::needs_refresh(&auth) {
        return None;
    }
    let oauth = oauth_config(config).ok()?;
    match temper_client::auth::get_valid_token_for_blocking(store, &oauth) {
        Ok(_) => None,
        Err(
            e @ (ClientError::SignInServerChanged | ClientError::SignInServerUnreadable { .. }),
        ) => Some(format!("warning: token not refreshed: {e}")),
        Err(e) => {
            tracing::debug!("token refresh before the command failed: {e}");
            None
        }
    }
}

/// Load config + resolve store + build client, sharing the loaded config so
/// `TEMPER_API_URL` / `TEMPER_AUTH_PATH` resolution and provider selection all
/// see the same `TemperConfig` snapshot. A due refresh runs first ([`refresh_if_due`]).
///
/// `pub(crate)` — shared across the crate so callers can inspect the resolved
/// `TokenStore` alongside the client without rebuilding each independently.
///
/// Under `TEMPER_AUTH=ambient` the returned store is empty — the credential is not
/// in this process — so a caller asking "is there a credential?" asks the client
/// ([`temper_client::TemperClient::is_ambient`]) before the store.
pub(crate) fn build_config_store_and_client() -> Result<(
    TemperConfig,
    Arc<dyn TokenStore>,
    temper_client::TemperClient,
)> {
    build_config_store_and_client_refreshing(true)
}

/// [`build_config_store_and_client`] for `temper auth login`, which replaces the stored grant and
/// so runs no refresh of it first.
pub(crate) fn build_config_store_and_client_for_login() -> Result<(
    TemperConfig,
    Arc<dyn TokenStore>,
    temper_client::TemperClient,
)> {
    build_config_store_and_client_refreshing(false)
}

fn build_config_store_and_client_refreshing(
    refresh: bool,
) -> Result<(
    TemperConfig,
    Arc<dyn TokenStore>,
    temper_client::TemperClient,
)> {
    let config = load_cloud_config().map_err(|e| TemperError::Api(e.to_string()))?;
    // Ambient first, so its refusals (`TEMPER_AUTH=ambient` beside `TEMPER_TOKEN`, an unknown
    // mode) surface before either other custody gets a chance to answer.
    if let Some(ambient) = ambient_auth()? {
        let client = build_ambient_client_from(
            &config,
            &ambient,
            temper_workflow::operations::Surface::CliCloud,
        )
        .map_err(|e| TemperError::Api(e.to_string()))?;
        let store: Arc<dyn TokenStore> = Arc::new(MemoryTokenStore::empty());
        return Ok((config, store, client));
    }
    let store = resolve_token_store(&config)?;
    if refresh {
        refresh_if_due(&config, &*store);
    }
    let client = build_client_from(
        &config,
        store.clone(),
        temper_workflow::operations::Surface::CliCloud,
    )
    .map_err(|e| TemperError::Api(e.to_string()))?;
    Ok((config, store, client))
}

/// Create a tokio runtime and temper client, then execute an async closure.
///
/// The closure receives a reference to the built client. Use this for
/// simple request-response patterns (single API call, no spawned tasks).
pub fn with_client<F, T>(f: F) -> Result<T>
where
    F: FnOnce(&temper_client::TemperClient) -> Pin<Box<dyn Future<Output = Result<T>> + '_>>,
{
    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| TemperError::Api(format!("tokio runtime: {e}")))?;
    let (_config, _store, client) = build_config_store_and_client()?;
    rt.block_on(f(&client))
}

/// [`with_client`] for `temper auth login`: no refresh of the grant the login replaces runs first.
pub fn with_login_client<F, T>(f: F) -> Result<T>
where
    F: FnOnce(&temper_client::TemperClient) -> Pin<Box<dyn Future<Output = Result<T>> + '_>>,
{
    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| TemperError::Api(format!("tokio runtime: {e}")))?;
    let (_config, _store, client) = build_config_store_and_client_for_login()?;
    rt.block_on(f(&client))
}

/// Run one client read and render its answer — the shape of every CLI command that is a thin peer
/// of one server read: build the client, send, map the client error, render in the chosen format.
pub fn render_read<T, F>(fmt: crate::format::OutputFormat, read: F) -> Result<()>
where
    T: serde::Serialize + 'static,
    F: 'static
        + for<'c> FnOnce(
            &'c temper_client::TemperClient,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = temper_client::error::Result<T>> + 'c>,
        >,
{
    let value = crate::actions::runtime::with_client(|client| {
        Box::pin(async move {
            read(client)
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)
        })
    })?;
    crate::output::plain(crate::format::render(&value, fmt)?);
    Ok(())
}

/// Create a tokio runtime and temper client pair.
///
/// Use this when you need the runtime and client as separate values —
/// e.g., when the async block needs mutable references to local state
/// that can't be moved into a closure.
pub fn build_runtime_and_client() -> Result<(tokio::runtime::Runtime, temper_client::TemperClient)>
{
    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| TemperError::Api(format!("tokio runtime: {e}")))?;
    let (_config, _store, client) = build_config_store_and_client()?;
    Ok((rt, client))
}

/// Ensure the user's profile exists on the server, returning the resolved
/// `Profile` so callers can reuse fields like `slug` without a second
/// network round-trip.
///
/// Calls `GET /api/profile` which hits the Axum endpoint that auto-provisions
/// profiles for new users. This must be called before any TypeScript-routed
/// endpoints (ingest, sync) which require a pre-existing profile.
pub async fn ensure_profile(
    client: &temper_client::TemperClient,
) -> Result<temper_core::types::Profile> {
    let profile = client.profile().get().await.map_err(client_err_to_temper)?;
    Ok(profile)
}

/// Require a device_id or return a clear auth error.
pub fn require_device_id() -> Result<String> {
    crate::config::load_device_id().ok_or_else(|| {
        TemperError::Config("not authenticated — run `temper auth login` first".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_require_device_id_returns_error_when_not_logged_in() {
        // Isolate from a real login (auth.json) and from a leaked TEMPER_TOKEN in the dev shell:
        // point the auth file at a nonexistent path and clear the token so the not-authenticated
        // path is genuinely exercised. (The prior `is_ok() || is_err()` was a tautology — always
        // true for any Result — giving zero coverage of the contract this test names.)
        let dir = tempfile::tempdir().unwrap();
        let missing_auth = dir.path().join("nonexistent-auth.json");
        temp_env::with_vars(
            [
                ("TEMPER_TOKEN", None::<&str>),
                ("TEMPER_AUTH", None),
                ("TEMPER_AUTH_PATH", Some(missing_auth.to_str().unwrap())),
            ],
            || {
                let result = require_device_id();
                assert!(
                    matches!(result, Err(TemperError::Config(_))),
                    "expected Config error when not logged in, got: {result:?}"
                );
            },
        );
    }

    #[test]
    fn with_client_errors_when_temper_token_set_but_invalid() {
        // When TEMPER_TOKEN is present (non-empty), resolve_token_store routes
        // to MemoryTokenStore::from_env_required. A malformed JWT causes that
        // to fail early with a Config error (JWT parse failure).
        temp_env::with_vars([("TEMPER_TOKEN", Some("not-a-valid-jwt"))], || {
            let result = with_client(|_client| Box::pin(async { Ok(()) }));
            let err = result.unwrap_err();
            assert!(
                matches!(err, TemperError::Config(_)),
                "expected Config error for malformed TEMPER_TOKEN: {err}"
            );
        });
    }

    /// Pin the ambient-relevant environment for `f`: the API URL and an auth file that holds a
    /// live-looking grant, so a test can tell "ambient ignored disk" from "there was nothing on
    /// disk to read".
    fn with_ambient_env<R>(vars: &[(&str, &str)], f: impl FnOnce() -> R) -> R {
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        DiskTokenStore::at(auth_path.clone())
            .save(&temper_client::auth::StoredAuth {
                provider: temper_client::auth::Provider::auth0("test.auth0.com"),
                access_token: "tok_on_disk".to_string().into(),
                refresh_token: None,
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
                profile_id: None,
                device_id: Some("disk-device".to_string()),
            })
            .unwrap();
        let missing_config = dir.path().join("no-config.toml");
        let mut pinned: Vec<(&str, Option<String>)> = vec![
            ("TEMPER_TOKEN", None),
            ("TEMPER_AUTH", None),
            ("TEMPER_DEVICE_ID", None),
            ("TEMPER_API_URL", Some("https://api.example.com".to_owned())),
            (
                "TEMPER_AUTH_PATH",
                Some(auth_path.to_str().unwrap().to_owned()),
            ),
            (
                "TEMPER_GLOBAL_CONFIG",
                Some(missing_config.to_str().unwrap().to_owned()),
            ),
        ];
        for (k, v) in vars {
            pinned.retain(|(name, _)| name != k);
            pinned.push((k, Some((*v).to_owned())));
        }
        temp_env::with_vars(pinned, f)
    }

    // FAILS IF: ambient selection falls through to disk custody — moved after
    // `resolve_token_store`, the store returned would hold the seeded disk grant. What reaches the
    // wire is pinned in temper-client's `ambient_client_test.rs`.
    #[test]
    fn ambient_builds_a_storeless_client_and_never_reads_disk() {
        with_ambient_env(&[("TEMPER_AUTH", "ambient")], || {
            let (_config, store, client) = build_config_store_and_client().expect("builds");
            assert!(client.is_ambient());
            assert!(
                store.load().unwrap().is_none(),
                "the disk grant must not be loaded under TEMPER_AUTH=ambient"
            );
        });
    }

    // FAILS IF: the default custody changes when TEMPER_AUTH is unset.
    #[test]
    fn without_temper_auth_the_disk_grant_is_used() {
        with_ambient_env(&[], || {
            let (_config, store, client) = build_config_store_and_client().expect("builds");
            assert!(!client.is_ambient());
            assert!(store.load().unwrap().is_some());
        });
    }

    #[test]
    fn ambient_beside_temper_token_is_a_config_error() {
        with_ambient_env(
            &[("TEMPER_AUTH", "ambient"), ("TEMPER_TOKEN", "a.b.c")],
            || {
                let Err(err) = build_config_store_and_client() else {
                    panic!("two custody claims must be refused");
                };
                assert!(matches!(err, TemperError::Config(_)), "got {err:?}");
            },
        );
    }

    // FAILS IF: a mistyped TEMPER_AUTH falls back to the disk grant.
    #[test]
    fn an_unknown_temper_auth_is_a_config_error() {
        with_ambient_env(&[("TEMPER_AUTH", "ambeint")], || {
            let Err(err) = build_config_store_and_client() else {
                panic!("an unknown mode must fail closed");
            };
            assert!(matches!(err, TemperError::Config(_)), "got {err:?}");
        });
    }

    /// The erasure survives the lift as core's own variant, so the JSON payload's code is
    /// `RESOURCE_ERASED` — not `gone` (the folded block) or `api`. FAILS IF the arm is removed
    /// (the catch-all would lift it to `Api`).
    #[test]
    fn an_erased_client_error_lifts_to_cores_erased_variant() {
        let id = temper_core::types::ids::ResourceId::from(uuid::Uuid::now_v7());
        let lifted = client_err_to_temper(ClientError::ResourceErased { id });
        assert!(
            matches!(lifted, TemperError::ResourceErased(got) if got == id),
            "got {lifted:?}"
        );
        assert_eq!(lifted.code(), temper_core::error::RESOURCE_ERASED_CODE);
    }

    /// The `code` a JSON caller reads off the stdout error payload `main` prints for `e`.
    fn payload_code(e: &TemperError) -> String {
        let payload: serde_json::Value =
            serde_json::from_str(&crate::error::render_error_payload(e, None)).expect("valid JSON");
        payload["code"].as_str().expect("a string code").to_owned()
    }

    /// Lift `client`, assert it landed on its twin, and that the payload code is `code` — the
    /// variant's own code, never `api`.
    fn assert_lifts(client: ClientError, is_twin: fn(&TemperError) -> bool, code: &str) {
        let shown = format!("{client:?}");
        let lifted = client_err_to_temper(client);
        assert!(is_twin(&lifted), "{shown} lifted to {lifted:?}");
        assert_eq!(lifted.code(), code, "{shown}");
        assert_eq!(payload_code(&lifted), code, "{shown}");
    }

    /// Each typed refusal reaches the JSON caller under its own code. FAILS IF any arm is removed:
    /// the catch-all would lift that variant to `Api`, and its payload code to `api`.
    #[test]
    fn each_typed_refusal_lifts_to_its_twin_and_keeps_its_code() {
        assert_lifts(
            ClientError::NotFound {
                message: "context not found".into(),
            },
            |e| matches!(e, TemperError::NotFound(m) if m == "context not found"),
            "not-found",
        );
        assert_lifts(
            ClientError::Forbidden,
            |e| matches!(e, TemperError::Forbidden),
            "forbidden",
        );
        assert_lifts(
            ClientError::ForbiddenDetail {
                message: "you may not write this map".into(),
            },
            |e| matches!(e, TemperError::ForbiddenDetail(m) if m == "you may not write this map"),
            temper_core::error::FORBIDDEN_DETAIL_CODE,
        );
        assert_lifts(
            ClientError::Conflict {
                message: "already exists".into(),
            },
            |e| matches!(e, TemperError::Conflict(m) if m == "already exists"),
            "conflict",
        );
        assert_lifts(
            ClientError::IngestEnded {
                message: "the ingest has ended".into(),
            },
            |e| matches!(e, TemperError::IngestEnded(m) if m == "the ingest has ended"),
            temper_core::error::INGEST_ENDED_CODE,
        );
        assert_lifts(
            ClientError::ContentIntegrity {
                message: "hash mismatch".into(),
            },
            |e| matches!(e, TemperError::ContentIntegrity(m) if m == "hash mismatch"),
            "content-integrity",
        );
        assert_lifts(
            ClientError::ResourceBusy {
                message: "busy".into(),
                retry_after: std::time::Duration::from_secs(2),
            },
            |e| matches!(e, TemperError::ResourceBusy),
            temper_core::error::RESOURCE_BUSY_CODE,
        );
        assert_lifts(
            ClientError::DataArtifactRefusal {
                message: "no such namespace".into(),
            },
            |e| matches!(e, TemperError::DataArtifactRefusal(m) if m == "no such namespace"),
            temper_core::error::DATA_ARTIFACT_REFUSAL_CODE,
        );
        assert_lifts(
            ClientError::PlanRefused {
                refusals: vec![temper_core::types::query::validate::PlanRefusal {
                    stage: None,
                    reason: temper_core::types::query::disposition::RefusalReason::NoReturns,
                    detail: "outcome.returns is empty".to_string(),
                    teaches: None,
                }],
            },
            |e| matches!(e, TemperError::PlanRefused { refusals, .. } if refusals.len() == 1),
            "project",
        );
        assert_lifts(
            ClientError::PreconditionFailed {
                failure: temper_core::types::precondition::PreconditionFailure {
                    failed: vec![temper_core::types::precondition::FailedExpectation {
                        tier: temper_core::types::precondition::PreconditionTier::Open,
                        key: Some("claim_id".into()),
                        expected: serde_json::Value::Null,
                        current: serde_json::json!("theirs"),
                    }],
                },
            },
            |e| {
                matches!(e, TemperError::PreconditionFailed(f)
                    if f.failed.len() == 1 && f.failed[0].current == "theirs")
            },
            temper_core::error::PRECONDITION_FAILED_CODE,
        );
        assert_lifts(
            ClientError::UnreadablePlan {
                message: "expected a map".into(),
            },
            |e| matches!(e, TemperError::BadRequest(m) if m.contains("expected a map")),
            "bad-request",
        );
    }

    /// A readable `BAD_REQUEST` lifts to `BadRequest`, and the payload's message is the server's
    /// sentence exactly: the prefix the server wrote is not doubled by core's `Display`. FAILS IF
    /// the arm is removed (the refusal surfaces as `api`, the flattening this arm ends).
    #[test]
    fn a_readable_bad_request_lifts_to_bad_request_with_the_servers_sentence() {
        let sentence =
            "Bad request: invalid open_meta shape: /descriptor: 42 is not of type \"string\"";
        let lifted = client_err_to_temper(ClientError::BadRequest {
            message: sentence.into(),
        });
        assert_eq!(payload_code(&lifted), "bad-request", "{lifted:?}");
        assert_eq!(lifted.to_string(), sentence);
    }

    /// Every 401 shape lifts to `Unauthorized` and keeps the client's sentence, so the remedy it
    /// names still reaches the caller. FAILS IF a 401 arm is removed (it would surface as `api`) or
    /// the lift swaps in a sentence of its own.
    #[test]
    fn every_unauthorized_shape_lifts_to_unauthorized_with_its_remedy() {
        for client in [
            ClientError::NotAuthenticated,
            ClientError::UnauthorizedDetails {
                message: "profile deactivated".into(),
            },
            ClientError::TokenExpired,
            ClientError::AmbientRefused { message: None },
        ] {
            let sentence = client.to_string();
            let lifted = client_err_to_temper(client);
            assert!(
                matches!(lifted, TemperError::Unauthorized(ref m) if *m == sentence),
                "{sentence:?} lifted to {lifted:?}"
            );
            assert_eq!(payload_code(&lifted), "unauthorized", "{sentence:?}");
        }
    }

    /// What has no twin stays `Api`: a rate limit, an untyped 400 (a body the client could not read
    /// as a `BAD_REQUEST` refusal) and a server fault. FAILS IF any is lifted to a refusal kind
    /// it is not — a contract mismatch or a 5xx reported as the caller's error.
    #[test]
    fn a_rate_limit_an_untyped_400_and_a_server_fault_stay_api() {
        for client in [
            ClientError::RateLimited {
                retry_after: std::time::Duration::from_secs(5),
                retry_after_named: true,
                budget_refusal: true,
            },
            ClientError::Server {
                status: 400,
                message: "server sent PLAN_REFUSED with a payload this client could not parse"
                    .into(),
            },
        ] {
            let shown = format!("{client:?}");
            let lifted = client_err_to_temper(client);
            assert!(
                matches!(lifted, TemperError::Api(_)),
                "{shown} → {lifted:?}"
            );
            assert_eq!(payload_code(&lifted), "api", "{shown}");
        }
    }

    /// FAILS IF a 5xx stops arriving typed (the key-naming hint reads its status), or stops
    /// rendering and coding as the `api` it always was.
    #[test]
    fn a_server_5xx_lifts_typed_and_still_reads_as_api() {
        let client = ClientError::Server {
            status: 503,
            message: "unavailable".into(),
        };
        let sentence = format!("API error: {client}");
        let lifted = client_err_to_temper(client);
        assert!(
            matches!(lifted, TemperError::ServerError { status: 503, .. }),
            "{lifted:?}"
        );
        assert_eq!(payload_code(&lifted), "api");
        assert_eq!(lifted.to_string(), sentence);
    }
}

#[cfg(test)]
mod expiry_warning_tests {
    use super::*;
    use chrono::{DateTime, Duration, Utc};
    use temper_client::auth::{Provider, StoredAuth};

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-05-09T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn auth_expiring_at(when: DateTime<Utc>) -> StoredAuth {
        StoredAuth {
            provider: Provider::auth0("temperkb.us.auth0.com"),
            access_token: "tok".to_string().into(),
            refresh_token: None,
            expires_at: when,
            profile_id: None,
            device_id: None,
        }
    }

    #[test]
    fn warns_when_token_within_threshold() {
        let now = fixed_now();
        let auth = auth_expiring_at(now + Duration::minutes(30));
        let msg = token_expiry_warning(&auth, now, Duration::hours(1))
            .expect("expected warning for 30-min-out token");
        assert!(msg.starts_with("warning:"), "got: {msg}");
        assert!(msg.contains("30m"), "got: {msg}");
        assert!(msg.contains("temper auth export-token"), "got: {msg}");
    }

    #[test]
    fn silent_when_token_healthy() {
        let now = fixed_now();
        let auth = auth_expiring_at(now + Duration::hours(2));
        assert!(token_expiry_warning(&auth, now, Duration::hours(1)).is_none());
    }

    #[test]
    fn errors_when_token_expired() {
        let now = fixed_now();
        let auth = auth_expiring_at(now - Duration::minutes(30));
        let msg = token_expiry_warning(&auth, now, Duration::hours(1))
            .expect("expected error-shaped warning for expired token");
        assert!(msg.starts_with("error:"), "got: {msg}");
        assert!(msg.contains("expired"), "got: {msg}");
    }

    /// #1010: a command run after the access token's expiry refreshes the stored grant first and
    /// sends the successor — not the expired token, which the server refuses as "not
    /// authenticated". FAILS IF the bootstrap stops refreshing: the API mock only answers the
    /// refreshed bearer, and the token endpoint must see exactly one grant.
    #[test]
    fn a_command_after_expiry_sends_the_refreshed_token() {
        use temper_client::auth::{Provider, StoredAuth};
        use wiremock::matchers::{body_string_contains, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .and(body_string_contains("refresh_token=rtok_old"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "tok_new",
                    "refresh_token": "rtok_new",
                    "expires_in": 86400,
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(header("authorization", "Bearer tok_new"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                .expect(1)
                .mount(&server)
                .await;
            server
        });

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                r#"
[vault]
path = "{vault}"

[cloud]
api_url = "{api}"

[auth]
provider = "test"

[[auth.providers]]
name          = "test"
authorize_url = "{api}/authorize"
token_url     = "{api}/oauth/token"
client_id     = "test-client"
audience      = "https://api.example.com"
"#,
                vault = dir.path().join("vault").display(),
                api = server.uri(),
            ),
        )
        .unwrap();
        let auth_path = dir.path().join("auth.json");
        DiskTokenStore::at(auth_path.clone())
            .save(&StoredAuth {
                provider: Provider::auth0("test.auth0.com"),
                access_token: "tok_expired".to_string().into(),
                refresh_token: Some("rtok_old".to_string().into()),
                expires_at: chrono::Utc::now() - chrono::Duration::hours(1),
                profile_id: None,
                device_id: Some("test-device".to_string()),
            })
            .unwrap();

        temp_env::with_vars(
            [
                ("TEMPER_TOKEN", None::<&str>),
                ("TEMPER_AUTH", None),
                ("TEMPER_API_URL", None),
                ("TEMPER_AUTH_PATH", Some(auth_path.to_str().unwrap())),
                ("TEMPER_GLOBAL_CONFIG", Some(config_path.to_str().unwrap())),
            ],
            || {
                let (_config, _store, client) = build_config_store_and_client().unwrap();
                rt.block_on(client.contexts().list())
                    .expect("the refreshed bearer is accepted");
            },
        );
        rt.block_on(server.verify());
    }

    /// Runs `f` with a config whose provider is marked `discover = true` on an instance served by
    /// `server`, and a stored grant, expired, whose access token names `iss`.
    fn with_expired_grant<T>(server: &wiremock::MockServer, iss: &str, f: impl FnOnce() -> T) -> T {
        use base64::Engine;
        use temper_client::auth::{Provider, StoredAuth};

        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let claims = serde_json::json!({ "iss": iss, "exp": 1 });
        let access = format!("e30.{}.sig", engine.encode(claims.to_string()));
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                r#"
[vault]
path = "{vault}"

[cloud]
api_url = "{api}"

[auth]
provider = "test"

[[auth.providers]]
name          = "test"
authorize_url = "{api}/configured/authorize"
token_url     = "{api}/configured/token"
client_id     = "test-client"
audience      = "https://api.example.com"
discover      = true
"#,
                vault = dir.path().join("vault").display(),
                api = server.uri(),
            ),
        )
        .unwrap();
        let auth_path = dir.path().join("auth.json");
        DiskTokenStore::at(auth_path.clone())
            .save(&StoredAuth {
                provider: Provider::auth0("test.auth0.com"),
                access_token: access.into(),
                refresh_token: Some("rtok_old".to_string().into()),
                expires_at: chrono::Utc::now() - chrono::Duration::hours(1),
                profile_id: None,
                device_id: Some("test-device".to_string()),
            })
            .unwrap();

        temp_env::with_vars(
            [
                ("TEMPER_TOKEN", None::<&str>),
                ("TEMPER_AUTH", None),
                ("TEMPER_API_URL", None),
                ("TEMPER_AUTH_PATH", Some(auth_path.to_str().unwrap())),
                ("TEMPER_GLOBAL_CONFIG", Some(config_path.to_str().unwrap())),
            ],
            f,
        )
    }

    /// The warning the pre-command refresh prints for the grant in place.
    fn pre_command_warning() -> Option<String> {
        let config = load_cloud_config().unwrap();
        let store = resolve_token_store(&config).unwrap();
        refresh_warning(&config, &*store)
    }

    /// An instance that issues its own tokens, refusing every POST it is sent.
    async fn switched_instance() -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let base = server.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/oauth-authorization-server"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": base,
                "authorization_endpoint": format!("{base}/oauth/authorize"),
                "token_endpoint": format!("{base}/oauth/token"),
                "jwks_uri": format!("{base}/oauth/jwks"),
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        server
    }

    /// After the instance starts issuing its own tokens, a command holding a credential from the
    /// old sign-in server says to sign in again, sends its refresh token nowhere, and goes on.
    #[test]
    fn a_command_with_a_credential_from_a_retired_sign_in_server_says_to_sign_in_again() {
        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        let server = rt.block_on(switched_instance());

        let warning = with_expired_grant(&server, "https://retired.example/", || {
            build_config_store_and_client().expect("the command goes on");
            pre_command_warning()
        })
        .expect("a warning");

        assert!(
            warning.contains("the sign-in server for this instance has changed"),
            "{warning}"
        );
        assert!(warning.contains("temper auth login"), "{warning}");
        rt.block_on(server.verify());
    }

    /// `temper auth login` runs no refresh first, so a credential from a retired sign-in server
    /// does not stand between the person and the remedy it names.
    #[test]
    fn login_runs_no_refresh_of_the_grant_it_replaces() {
        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        let server = rt.block_on(switched_instance());

        with_expired_grant(&server, "https://retired.example/", || {
            build_config_store_and_client_for_login().map(|_| ())
        })
        .expect("login's client builds");

        let requests = rt.block_on(server.received_requests()).unwrap_or_default();
        assert!(requests.is_empty(), "nothing is sent: {requests:?}");
    }

    /// An instance whose description cannot be read leaves the command to go on with the token it
    /// has, sending its refresh token nowhere, and says so naming the URL.
    #[test]
    fn an_unreadable_sign_in_server_leaves_the_command_its_token() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(503))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&server)
                .await;
            server
        });

        let warning = with_expired_grant(&server, "https://retired.example/", || {
            build_config_store_and_client().expect("the command goes on");
            pre_command_warning()
        })
        .expect("a warning");

        assert!(
            warning.contains(&format!(
                "{}/.well-known/oauth-authorization-server",
                server.uri()
            )),
            "{warning}"
        );
        rt.block_on(server.verify());
    }
}
