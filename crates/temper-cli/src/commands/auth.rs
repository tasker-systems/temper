//! `temper auth` subcommands: login, logout, status, token, plus the system
//! access gate (request-access / withdraw-request).
//!
//! All subcommands accept `--format json | toon` (auto-detected from TTY
//! when omitted). `login`, `logout`, and `token` are inherently disk-mode
//! operations — they persist credentials to `~/.config/temper/auth.json`.
//! Cloud sessions receive tokens via `TEMPER_TOKEN` and don't invoke these.
//! Under `TEMPER_AUTH=ambient` (the credential is held outside the process) all
//! four refuse: there is no grant here to log in to, store, clear or export, and
//! a disk grant written anyway would never be read.
//!
//! The system access gate lives here (not under `temper team`) because it is an
//! entitlement concern — "am I let into the system at all?" — not a
//! collaboration one. The gating *team* is only its implementation substrate.

use temper_client::auth::{AuthStatus, DiskTokenStore, TokenStore};
use temper_client::error::ClientError;
use temper_client::TemperClient;
use temper_core::types::access_gate::JoinRequestStatus;
use temper_principal::Standing;

use crate::actions::runtime;
use crate::error::Result;
use crate::format::OutputFormat;
use crate::output;

/// Confirmation struct emitted by action commands (login, logout).
///
/// Wire shape: `{ "status": "logged_in" | "logged_out", "profile": <uuid> | null }`.
/// Replaces the ad-hoc JSON literals previously produced by each handler.
///
/// After a login, `profile` is the id the server resolves for the new token, the same source
/// `auth status` uses for its identity. The stored credential cannot supply it: under Auth0 its
/// `profile_id` is always absent, because an Auth0 `sub` is never a UUID. `null` after a login
/// means the server could not be asked, not that the login failed.
#[derive(Debug, serde::Serialize)]
struct AuthAction<'a> {
    status: &'a str,
    profile: Option<String>,
}

/// How long `login` waits for the server to name the profile. The token is already saved by then,
/// so the wait buys only the confirmation's `profile`; the client's own retry budget for a GET runs
/// to minutes, which is far too long to hold a terminal after the browser has said "success".
const LOGIN_PROFILE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// The profile id to print after a login: the server's answer under the new token, or, when the
/// server does not answer within `deadline`, the id the credential itself carries (present in AS
/// mode, absent under Auth0). The miss is said on stderr, so a `null` is never unexplained.
async fn resolve_login_profile(
    client: &TemperClient,
    carried: Option<uuid::Uuid>,
    deadline: std::time::Duration,
) -> Option<String> {
    let why = match tokio::time::timeout(deadline, client.profile().get()).await {
        Ok(Ok(profile)) => return Some(profile.id.to_string()),
        Ok(Err(e)) => e.to_string(),
        Err(_) => format!("no answer within {}s", deadline.as_secs_f32()),
    };
    output::hint(format!(
        "Logged in, but the server did not name your profile ({why}). `temper auth status` asks again."
    ));
    carried.map(|id| id.to_string())
}

/// [`resolve_login_profile`] under the sign-in just saved.
///
/// `login_client` was built before the login and carries the grant it replaced, which the server
/// may no longer accept. A client built now reads the new one; if it cannot be built, the old one
/// still asks. Neither renews: the read runs under a deadline, and a renewal cut off by it would
/// leave the sign-in just saved holding a spent refresh token.
async fn profile_after_login(
    login_client: &TemperClient,
    carried: Option<uuid::Uuid>,
) -> Option<String> {
    let client = runtime::build_config_store_and_client_for_login()
        .map_or_else(|_| login_client.clone(), |(_, _, client)| client)
        .without_renewal();
    resolve_login_profile(&client, carried, LOGIN_PROFILE_DEADLINE).await
}

/// Refuse a command that manages an in-process grant when the credential is ambient.
///
/// `act` completes "there is nothing here to …". A misconfigured ambient contract refuses too
/// (via [`runtime::ambient_auth`]) rather than letting the command touch disk.
///
/// A machine credential in `TEMPER_M2M_*` refuses the same way: the process mints its own token,
/// and a local grant would never be read.
fn refuse_when_ambient(command: &str, act: &str) -> Result<()> {
    if runtime::ambient_auth()?.is_some() {
        return Err(crate::error::TemperError::Config(format!(
            "`temper auth {command}` manages a credential held by this process, but \
             TEMPER_AUTH=ambient says it is held outside the process and attached in transit — \
             there is nothing here to {act}. Unset TEMPER_AUTH to use a local grant."
        )));
    }
    if runtime::machine_credentials()?.is_some() {
        return Err(crate::error::TemperError::Config(format!(
            "`temper auth {command}` manages a local grant, but TEMPER_M2M_* names a machine \
             credential this process mints its own token from — there is nothing here to {act}. \
             Unset TEMPER_M2M_* to use a local grant."
        )));
    }
    Ok(())
}

/// Refuse `login` while `TEMPER_TOKEN` is set: every command reads that token instead of a stored
/// sign-in, so the one this login obtained would not be kept.
fn refuse_login_beside_env_token() -> Result<()> {
    if std::env::var_os("TEMPER_TOKEN").is_none_or(|v| v.is_empty()) {
        return Ok(());
    }
    Err(crate::error::TemperError::Config(
        "TEMPER_TOKEN is set, and temper uses it instead of a stored sign-in, so `temper auth \
         login` would not change what this shell sends. Unset TEMPER_TOKEN and run it again. To \
         keep passing a token, sign in where TEMPER_TOKEN is not set, run `temper auth \
         export-token` there, and set TEMPER_TOKEN to the result."
            .into(),
    ))
}

/// Run the OAuth2 PKCE login flow, persist the token, and print auth status.
pub fn login(fmt: OutputFormat) -> Result<()> {
    refuse_when_ambient("login", "log in to")?;
    refuse_login_beside_env_token()?;
    runtime::with_login_client(move |client| {
        Box::pin(async move {
            let stored = client.auth_login().await.map_err(|e| match e {
                // "Try again shortly" is a retryable class, as at refresh and export-token.
                e @ temper_client::error::ClientError::SignInServerUnreadable { .. } => {
                    runtime::client_err_to_temper(e)
                }
                e => crate::error::TemperError::Config(e.to_string()),
            })?;
            // The token is already saved, so a miss here does not undo the login.
            let profile = profile_after_login(client, stored.profile_id).await;
            let action = AuthAction {
                status: "logged_in",
                profile,
            };
            let rendered = crate::format::render(&action, fmt)?;
            println!("{rendered}");
            Ok(())
        })
    })
}

/// Clear stored credentials and print confirmation.
pub fn logout(fmt: OutputFormat) -> Result<()> {
    refuse_when_ambient("logout", "clear")?;
    temper_client::auth::clear_grant(&DiskTokenStore::default_path())
        .map_err(|e| crate::error::TemperError::Config(e.to_string()))?;
    let action = AuthAction {
        status: "logged_out",
        profile: None,
    };
    let rendered = crate::format::render(&action, fmt)?;
    println!("{rendered}");
    Ok(())
}

/// Store a JWT directly to `~/.config/temper/auth.json`, reading the JWT
/// from **stdin only**.
///
/// Positional-arg JWT input would leak to shell history, `ps auxww`, and
/// `/proc/<pid>/cmdline`. Stdin-only input closes all three. Typical use:
///
/// ```text
/// temper auth export-token | temper auth token
/// pbpaste | temper auth token
/// ```
///
/// Writes to disk unconditionally — cloud sessions receive tokens via
/// `TEMPER_TOKEN` and don't invoke this command.
pub fn token(provider: &str, fmt: OutputFormat) -> Result<()> {
    refuse_when_ambient("token", "store")?;
    let stdin_content = crate::vault::read_stdin_if_piped();
    if stdin_content.is_none() && std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return Err(crate::error::TemperError::Config(
            "temper auth token reads the JWT from stdin. Usage:\n  \
             temper auth export-token | temper auth token\n  \
             pbpaste | temper auth token"
                .into(),
        ));
    }
    token_from_stdin(stdin_content.as_deref(), provider, fmt)
}

fn token_from_stdin(stdin_content: Option<&str>, provider: &str, fmt: OutputFormat) -> Result<()> {
    let jwt_raw = stdin_content
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            crate::error::TemperError::Config(
                "temper auth token: stdin was empty; pipe a JWT".into(),
            )
        })?;

    let claims = temper_client::auth::parse_jwt_claims(jwt_raw)
        .map_err(|e| crate::error::TemperError::Config(e.to_string()))?;

    let provider_enum =
        temper_client::auth::Provider::try_from_env_value(Some(provider)).map_err(|e| {
            crate::error::TemperError::Config(format!(
                "invalid --provider: {e}. Accepted: \"auth0\" or \"auth0:DOMAIN\""
            ))
        })?;

    let device_id = temper_client::auth::load_or_create_device_id();

    let stored = temper_client::auth::StoredAuth {
        provider: provider_enum,
        access_token: jwt_raw.to_string().into(),
        refresh_token: None,
        expires_at: claims.expires_at,
        profile_id: claims.profile_id,
        device_id: Some(device_id),
    };

    temper_client::auth::replace_grant(&DiskTokenStore::default_path(), &stored)
        .map_err(|e| crate::error::TemperError::Config(e.to_string()))?;

    let status = temper_client::auth::AuthStatus {
        authenticated: true,
        provider: Some(stored.provider),
        expires_at: Some(stored.expires_at),
        profile_id: stored.profile_id,
    };
    let rendered = crate::format::render(&status, fmt)?;
    println!("{rendered}");
    Ok(())
}

/// Export a refreshed access token from the local grant.
///
/// Token goes to stdout (plain, single line — pipeable to `pbcopy`, an
/// agent's secret input, etc.). Security warning goes to stderr.
///
/// Refuses to run in cloud mode — `export-token` reads from the local
/// `DiskTokenStore`; a cloud-mode invocation would have nothing to export
/// (cloud sessions receive their token via `TEMPER_TOKEN`).
pub fn export_token() -> Result<()> {
    refuse_when_ambient("export-token", "export")?;
    // `export-token` reads from the on-disk `DiskTokenStore` grant. A
    // cloud agent session (`TEMPER_TOKEN` set) has no disk grant to
    // export — refuse with a directive to run this on the laptop.
    if std::env::var("TEMPER_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
        .is_some()
    {
        return Err(crate::error::TemperError::Config(
            "temper auth export-token reads the on-disk grant — this \
             session was handed its token via TEMPER_TOKEN and has \
             nothing to export. Run this on your laptop, paste the token \
             into the cloud session's secrets, and the agent reads \
             TEMPER_TOKEN."
                .into(),
        ));
    }

    let config = temper_client::config::load_cloud_config()
        .map_err(|e| crate::error::TemperError::Config(e.to_string()))?;
    let oauth = temper_client::config::oauth_config(&config)
        .map_err(|e| crate::error::TemperError::Config(e.to_string()))?;
    let store = DiskTokenStore::default_path();

    print_export_warning();

    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| crate::error::TemperError::Config(e.to_string()))?;
    let token = rt.block_on(export_token_with_store(&store, &oauth))?;
    println!("{token}");
    Ok(())
}

async fn export_token_with_store(
    store: &dyn TokenStore,
    oauth: &temper_client::login::OAuthConfig,
) -> Result<String> {
    temper_client::auth::get_valid_token_for(store, oauth)
        .await
        .map_err(|e| match e {
            // Each names its own remedy and class: sign in again, or try again shortly.
            e @ (temper_client::error::ClientError::SignInServerChanged
            | temper_client::error::ClientError::SignInServerUnreadable { .. }) => {
                crate::actions::runtime::client_err_to_temper(e)
            }
            e => crate::error::TemperError::Config(e.to_string()),
        })
}

fn print_export_warning() {
    eprintln!("⚠  This access token grants full access to your temper account at");
    eprintln!("   your current permission levels until it expires (~24 hours).");
    eprintln!("   Once issued, the token cannot be revoked early — treat leaked");
    eprintln!("   tokens as live for their full lifetime. Per-session revocation");
    eprintln!("   is coming in Unit D of the cloud-mode goal.");
    eprintln!();
    eprintln!("   Recommended handling:");
    eprintln!("     temper auth export-token | pbcopy          # macOS clipboard");
    eprintln!("     temper auth export-token | wl-copy         # Linux wayland");
    eprintln!("     temper auth export-token | <agent-secret-input>");
    eprintln!("   AVOID:");
    eprintln!("     temper auth export-token > token.txt       # file lands in backups");
    eprintln!(
        "     TEMPER_TOKEN=$(temper auth export-token)   # shell history + /proc/<pid>/environ"
    );
    eprintln!();
}

/// Print the current auth status.
/// **Axis 1 — did we get an answer.**
///
/// Kept strictly separate from what the answer *was*. The shape this replaced had one field
/// carrying both, where `"unknown"` meant "could not reach the server" and `"none"` meant "you have
/// no access" — so a reader could not tell *we could not ask* from *we asked and you are denied*,
/// which are opposite facts with opposite next actions.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum AccessQuery {
    /// The server answered. Axis 2 is present.
    Reachable,
    /// The credential was rejected. Makes an expired token observable from the server side,
    /// independently of the local expiry check on `authenticated`.
    Unauthenticated,
    /// The server could not be reached at all — DNS, connection refused, TLS, timeout.
    Unreachable,
    /// The server was reached and failed to answer (5xx, or anything unclassified).
    Error,
}

/// **Axis 2 — what the answer was.** Present only when axis 1 is [`AccessQuery::Reachable`].
///
/// Every field here comes from one `GET /api/profile` round trip.
#[derive(Debug, serde::Serialize)]
struct Entitlement {
    /// The caller's own standing, as stored: `denied` · `requested` · `approved` · `revoked` ·
    /// `deactivated`. Absent only when the server predates the field, in which case the boolean
    /// below still carries the access answer.
    ///
    /// `revoked` is reported rather than folded into `denied` because the two carry **different
    /// remedies** — see [`remedy_for`], and `access_gate.rs`, which has always drawn the same
    /// distinction on the refusal path.
    #[serde(skip_serializing_if = "Option::is_none")]
    standing: Option<Standing>,
    /// The `has_system_access` predicate, which reads `kb_principal_standing` — the authoritative
    /// answer, and the one the old implementation failed to ask for.
    system_access: bool,
    is_admin: bool,
    /// The caller's own join request, when the server discloses one. **Absent is normal** — a
    /// principal admitted by any path other than the request queue has no row, which is precisely
    /// the case the old implementation misread as denial.
    #[serde(skip_serializing_if = "Option::is_none")]
    join_request: Option<JoinRequestStatus>,
}

/// System-access summary folded into `auth status`, as two orthogonal axes.
#[derive(Debug, serde::Serialize)]
struct SystemAccessReport {
    query: AccessQuery,
    /// Human context for a non-`reachable` outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    entitlement: Option<Entitlement>,
}

/// Who the server says the caller is.
///
/// Resolved rather than read: the stored credential's `profile_id` is structurally absent under
/// Auth0, so the only source for identity is the server. No extra round trip — `auth status`
/// already had to call out for the access answer, and one `GET /api/profile` carries both.
#[derive(Debug, serde::Serialize)]
struct Identity {
    profile_id: uuid::Uuid,
    /// The `@handle` form, i.e. `'@' + profile.slug`. The same spelling the vault projection and
    /// every context ref use, so it is directly comparable to what the user sees elsewhere.
    handle: String,
}

/// Where a failed profile read lands on the "could the server be asked?" axis, and only there.
fn classify_refusal(err: &ClientError) -> AccessQuery {
    // `is_network` is the client's own predicate for "could not reach the server" — asking it
    // beats restating the match here, which would drift the moment a new transport variant is
    // added.
    if err.is_network() {
        return AccessQuery::Unreachable;
    }
    match err {
        // Every 401 shape: the stock one, the one carrying the API's envelope, the ambient and
        // machine rewrites, and a machine credential its token endpoint refused, plus a sign-in
        // from a server the instance no longer uses. Any of them classified as `error` would
        // report a refused credential as a server fault.
        ClientError::NotAuthenticated
        | ClientError::TokenExpired
        | ClientError::SignInServerChanged
        | ClientError::UnauthorizedDetails { .. }
        | ClientError::AmbientRefused { .. }
        | ClientError::MachineTokenRefused { .. }
        | ClientError::MachineCredentialRefused { .. } => AccessQuery::Unauthenticated,
        _ => AccessQuery::Error,
    }
}

/// One `GET /api/profile`, both answers.
///
/// Returns identity **and** the access report together because they come from the same response;
/// splitting them into two resolvers would double the round trips and let the two disagree.
async fn resolve_access(client: &TemperClient) -> (Option<Identity>, SystemAccessReport) {
    match client.profile().get_with_entitlements().await {
        Ok(p) => {
            let e = p.entitlements;
            (
                Some(Identity {
                    profile_id: p.profile.id,
                    handle: format!("@{}", p.profile.slug),
                }),
                SystemAccessReport {
                    query: AccessQuery::Reachable,
                    detail: None,
                    entitlement: Some(Entitlement {
                        standing: e.standing,
                        system_access: e.system_access,
                        is_admin: e.is_admin,
                        join_request: e.join_request_status,
                    }),
                },
            )
        }
        Err(err) => {
            let (query, detail) = (classify_refusal(&err), Some(err.to_string()));
            (
                None,
                SystemAccessReport {
                    query,
                    detail,
                    entitlement: None,
                },
            )
        }
    }
}

/// Combined `auth status` payload: the local auth state, plus — when authenticated — who the server
/// says we are and what we are entitled to. `AuthStatus` is flattened so the top-level shape
/// (`authenticated`, `provider`, …) is preserved and the resolved fields are simply added.
#[derive(Debug, serde::Serialize)]
struct AuthStatusReport {
    #[serde(flatten)]
    auth: AuthStatus,
    /// Where this CLI sends requests and presents any grant it holds. The stored grant
    /// records no origin of its own, so this is where it will be presented, not where it was minted.
    /// Read off the built client, so it carries the CLI's own precedence (`TEMPER_API_URL`, then
    /// `[cloud] api_url`) without restating it. Present signed in and signed out: it is
    /// configuration, not grant. `null` only for an in-process client, which has no wire origin.
    api_url: Option<String>,
    /// `"ambient"` when the credential is held outside the process (`TEMPER_AUTH=ambient`), and
    /// `"machine"` when this process mints its token from `TEMPER_M2M_*`; absent otherwise, so the
    /// default shape is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    credential: Option<&'static str>,
    /// Absent when not logged in, or when the server could not be asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    identity: Option<Identity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_access: Option<SystemAccessReport>,
}

/// The next action a principal in this standing can actually take, or `None` when there is
/// nothing to say.
///
/// This exists so `auth status` stops being the one surface that knows the state and withholds the
/// remedy. The refusal path has always drawn this distinction — `access_gate.rs` sends `Denied` to
/// `request-access` and `Revoked` to `request-review`, because `Act::RequestReview` is legal from
/// `Revoked` and from nothing else. Reporting `revoked` without the remedy would tell a principal
/// they are stuck when they are not.
///
/// Deliberately a **hint on stderr**, never part of the payload: stdout carries the rendered
/// report and must stay parseable.
fn remedy_for(standing: Standing) -> Option<&'static str> {
    match standing {
        // Born denied, and may ask.
        Standing::Denied => Some(temper_core::types::access_gate::REQUEST_ACCESS_COMMAND),
        // D15's reconsideration channel — the whole reason this state is reported rather than
        // folded into `denied`.
        Standing::Revoked => Some(crate::access_gate::REQUEST_REVIEW_COMMAND),
        // Already asked, or already in. Nothing to do.
        Standing::Requested | Standing::Approved => None,
        // Unreachable here: a deactivated principal fails authentication before any handler runs,
        // so `auth status` reports `authenticated: false` and never resolves entitlements. Matched
        // explicitly rather than by wildcard so a sixth state is a compile error, not a silent None.
        Standing::Deactivated => None,
    }
}

/// Print the current auth status.
pub fn status(fmt: OutputFormat) -> Result<()> {
    runtime::with_client(move |client| {
        Box::pin(async move {
            let report = status_report(client).await?;
            let rendered = crate::format::render(&report, fmt)?;
            println!("{rendered}");
            // Stderr only — stdout is the payload. Emitted after the render so a caller piping
            // stdout still sees the hint on their terminal.
            if let Some(cmd) = report
                .system_access
                .as_ref()
                .and_then(|a| a.entitlement.as_ref())
                .and_then(|e| e.standing)
                .and_then(remedy_for)
            {
                output::hint(format!("  {cmd}"));
            }
            Ok(())
        })
    })
}

/// Assemble the `auth status` payload: the local auth state, plus — when there is a credential to
/// ask about — who the server says we are and what we are entitled to.
async fn status_report(client: &TemperClient) -> Result<AuthStatusReport> {
    let mut auth = client
        .auth_status()
        .map_err(|e| crate::error::TemperError::Config(e.to_string()))?;
    let ambient = client.is_ambient();
    // Identity and entitlements both require the server; only consult it when the local
    // credential is usable. An expired token would answer `unauthenticated` on axis 1, but
    // spending a round trip to learn what `authenticated: false` already said is waste.
    // An ambient credential has no local state to check, so the round trip IS the check.
    let (identity, system_access) = if ambient || auth.authenticated {
        let (id, access) = resolve_access(client).await;
        (id, Some(access))
    } else {
        (None, None)
    };
    if ambient {
        // Authenticated means the server named us. Any other answer — unreachable, refused, a
        // server error — leaves the credential unproven, and nothing in this process can vouch
        // for one it never held. `system_access.query` says which it was.
        auth.authenticated = identity.is_some();
    }
    Ok(AuthStatusReport {
        auth,
        api_url: client.base_url().map(str::to_owned),
        credential: if ambient {
            Some("ambient")
        } else if client.mints_own_token() {
            Some("machine")
        } else {
            None
        },
        identity,
        system_access,
    })
}

/// Request system access (the invite_only gate). Reviewed by an admin.
pub fn request_access(message: Option<&str>) -> Result<()> {
    let message = message.map(|s| s.to_string());
    runtime::with_client(|client| {
        Box::pin(async move {
            match client
                .access()
                .create_request(message.as_deref(), "cli", None)
                .await
            {
                Ok(result) => {
                    // Every line here is prose: `request_access` takes no `fmt`
                    // parameter and never calls `format::render`, so there is no
                    // payload on stdout to protect — which means stdout must stay
                    // empty for the parser. The whole block goes to stderr.
                    output::success_err("Access request submitted.");
                    output::plain_err("  You'll gain access once an admin approves your request.");
                    output::hint("  Run `temper auth status` to check.");
                    output::blank_err();
                    output::dim_err(format!("  Request ID: {}", result.id));
                }
                Err(temper_client::error::ClientError::Conflict { .. }) => {
                    output::warning("You already have a pending request.");
                    output::hint("  Run `temper auth status` to check its status.");
                }
                Err(e) => return Err(crate::actions::runtime::client_err_to_temper(e)),
            }
            Ok(())
        })
    })
}

/// What `auth withdraw-request` found and did. Rendered as `{"outcome": …}` in the resolved
/// format; only `Withdrawn` wrote anything.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum WithdrawOutcome {
    /// The pending request was withdrawn.
    Withdrawn,
    /// The caller has no request at all.
    NoRequest,
    /// The caller's request was approved: they already have system access.
    AlreadyApproved,
    /// The caller's request exists but is not pending.
    NoActiveRequest,
}

/// Withdraw a pending system-access request. Prints `{"outcome": …}` in the resolved format; the
/// sentence for a person goes to stderr.
pub fn withdraw_request(fmt: OutputFormat) -> Result<()> {
    runtime::with_client(|client| {
        Box::pin(async move {
            let request = client
                .access()
                .get_own_request()
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)?;

            let outcome = match request {
                None => WithdrawOutcome::NoRequest,
                Some(req) => match req.status {
                    JoinRequestStatus::Pending => {
                        client
                            .access()
                            .withdraw_request()
                            .await
                            .map_err(crate::actions::runtime::client_err_to_temper)?;
                        WithdrawOutcome::Withdrawn
                    }
                    JoinRequestStatus::Approved => WithdrawOutcome::AlreadyApproved,
                    _ => WithdrawOutcome::NoActiveRequest,
                },
            };
            output::plain(crate::format::render(
                &serde_json::json!({ "outcome": outcome }),
                fmt,
            )?);
            Ok(())
        })
    })
}

/// Ask an admin to reconsider a revocation (D15). Does not restore access by itself.
pub fn request_review(message: Option<&str>) -> Result<()> {
    let message = message.map(|s| s.to_string());
    runtime::with_client(|client| {
        Box::pin(async move {
            client
                .access()
                .create_review_request(message.as_deref())
                .await
                .map_err(crate::actions::runtime::client_err_to_temper)?;
            output::success_err("Review request submitted.");
            output::plain_err("  An admin will reconsider the revocation.");
            output::hint("  Run `temper auth status` to check your access.");
            Ok(())
        })
    })
}

/// `temper auth settings` — the deployment's public access settings (access mode, terms).
pub fn settings(fmt: crate::format::OutputFormat) -> Result<()> {
    crate::actions::runtime::render_read(fmt, move |client| {
        Box::pin(async move { client.access().get_settings().await })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER_PROFILE: &str = "01900000-0000-7000-8000-000000000001";

    /// A client whose every request is answered by `status` + `body` after `delay`, through the
    /// in-process door.
    fn client_answering(
        status: axum::http::StatusCode,
        body: String,
        delay: std::time::Duration,
    ) -> TemperClient {
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            let body = body.clone();
            async move {
                tokio::time::sleep(delay).await;
                (status, body)
            }
        }));
        TemperClient::in_process_with_token(
            app,
            temper_workflow::operations::Surface::CliCloud,
            "tok".to_owned(),
            std::sync::Arc::new(temper_client::auth::MemoryTokenStore::empty()),
        )
        .expect("in-process client builds")
    }

    fn profile_body() -> String {
        serde_json::json!({
            "id": SERVER_PROFILE,
            "display_name": "Test Person",
            "slug": "test-person",
            "email": "test@example.com",
            "avatar_url": null,
            "preferences": {},
            "vault_config": {},
            "created": "2026-01-01T00:00:00Z",
            "updated": "2026-01-01T00:00:00Z"
        })
        .to_string()
    }

    // FAILS IF: a 401 carrying the API's envelope is reported as a server fault. Under ambient
    // mode `auth status` derives `authenticated` from this round trip, so the arm matters.
    #[tokio::test]
    async fn an_enveloped_401_is_unauthenticated_not_an_error() {
        let client = client_answering(
            axum::http::StatusCode::UNAUTHORIZED,
            r#"{"error":{"code":"UNAUTHORIZED","message":"Missing Authorization header"}}"#
                .to_string(),
            std::time::Duration::ZERO,
        );
        let (identity, report) = resolve_access(&client).await;
        assert!(identity.is_none());
        assert!(
            matches!(report.query, AccessQuery::Unauthenticated),
            "got {:?}",
            report.query
        );
    }

    // FAILS IF: a sign-in from a server the instance no longer uses is reported as a server fault.
    #[test]
    fn a_changed_sign_in_server_is_unauthenticated_not_an_error() {
        let err = ClientError::SignInServerChanged;
        assert!(matches!(
            classify_refusal(&err),
            AccessQuery::Unauthenticated
        ));
    }

    // FAILS IF: an auth subcommand that manages an in-process grant runs under ambient mode.
    //
    // The auth path is pinned to a seeded grant in a tempdir: if the logout refusal regressed,
    // `clear_grant` would otherwise delete the developer's real `auth.json`. The grant surviving
    // is the assertion that nothing touched disk.
    #[test]
    fn grant_commands_refuse_under_ambient_mode() {
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        DiskTokenStore::at(auth_path.clone())
            .save(&temper_client::auth::StoredAuth {
                provider: temper_client::auth::Provider::auth0("test.auth0.com"),
                access_token: "tok_on_disk".to_string().into(),
                refresh_token: None,
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
                profile_id: None,
                device_id: None,
            })
            .unwrap();
        temp_env::with_vars(
            [
                ("TEMPER_AUTH", Some("ambient")),
                ("TEMPER_TOKEN", None::<&str>),
                ("TEMPER_AUTH_PATH", Some(auth_path.to_str().unwrap())),
            ],
            || {
                for result in [
                    login(OutputFormat::Json),
                    logout(OutputFormat::Json),
                    export_token(),
                ] {
                    let err = result.expect_err("refused under ambient");
                    let msg = err.to_string();
                    assert!(msg.contains("TEMPER_AUTH=ambient"), "{msg}");
                }
                let err = refuse_when_ambient("token", "store").expect_err("refused");
                assert!(err.to_string().contains("nothing here to store"), "{err}");
            },
        );
        assert!(
            DiskTokenStore::at(auth_path).load().unwrap().is_some(),
            "the disk grant must survive every refused command"
        );
    }

    // FAILS IF: an auth subcommand that manages a local grant runs while TEMPER_M2M_* names a
    // machine credential. Same seeded-grant guard as the ambient test above.
    #[test]
    fn grant_commands_refuse_under_a_machine_credential() {
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        DiskTokenStore::at(auth_path.clone())
            .save(&temper_client::auth::StoredAuth {
                provider: temper_client::auth::Provider::auth0("test.auth0.com"),
                access_token: "tok_on_disk".to_string().into(),
                refresh_token: None,
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
                profile_id: None,
                device_id: None,
            })
            .unwrap();
        temp_env::with_vars(
            [
                ("TEMPER_AUTH", None::<&str>),
                ("TEMPER_TOKEN", None),
                ("TEMPER_M2M_CLIENT_ID", Some("tmpr_client")),
                ("TEMPER_M2M_CLIENT_SECRET", Some("secret")),
                (
                    "TEMPER_M2M_TOKEN_URL",
                    Some("https://issuer.example.com/oauth/token"),
                ),
                ("TEMPER_M2M_AUDIENCE", None),
                ("TEMPER_AUTH_PATH", Some(auth_path.to_str().unwrap())),
            ],
            || {
                for result in [
                    login(OutputFormat::Json),
                    logout(OutputFormat::Json),
                    export_token(),
                ] {
                    let err = result.expect_err("refused under a machine credential");
                    let msg = err.to_string();
                    assert!(msg.contains("Unset TEMPER_M2M_*"), "{msg}");
                }
                let err = refuse_when_ambient("token", "store").expect_err("refused");
                assert!(err.to_string().contains("nothing here to store"), "{err}");
            },
        );
        assert!(
            DiskTokenStore::at(auth_path).load().unwrap().is_some(),
            "the disk grant must survive every refused command"
        );
    }

    /// An ambient client against a real server answering `GET /api/profile` with `status`, and
    /// that server's URI.
    async fn ambient_status_against(
        status: u16,
        body: serde_json::Value,
    ) -> (AuthStatusReport, String) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/api/profile"))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        let client = TemperClient::ambient(
            &server.uri(),
            temper_workflow::operations::Surface::CliCloud,
            &temper_client::auth::AmbientAuth::default(),
        )
        .expect("loopback validates");
        let report = status_report(&client).await.expect("status assembles");
        (report, server.uri())
    }

    // FAILS IF: ambient status skips the round trip (the local store is empty, so without it the
    // report would say `authenticated: false` for a credential the server accepts).
    #[tokio::test]
    async fn ambient_status_is_authenticated_when_the_server_names_us() {
        let mut body: serde_json::Value = serde_json::from_str(&profile_body()).unwrap();
        // `auth status` reads the profile with its entitlements, the shape the server sends.
        body["entitlements"] = serde_json::json!({
            "system_access": true,
            "is_admin": false,
            "join_request_status": null,
            "standing": "approved"
        });
        let (report, _) = ambient_status_against(200, body).await;
        assert!(report.auth.authenticated);
        assert_eq!(report.credential, Some("ambient"));
        assert_eq!(
            report.identity.as_ref().map(|i| i.handle.as_str()),
            Some("@test-person")
        );
    }

    #[tokio::test]
    async fn ambient_status_is_unauthenticated_when_the_server_refuses() {
        let body = serde_json::json!({"error": {"code": "UNAUTHORIZED", "message": "Missing Authorization header"}});
        let (report, _) = ambient_status_against(401, body).await;
        assert!(!report.auth.authenticated);
        assert_eq!(report.credential, Some("ambient"));
        assert!(report.identity.is_none());
        assert!(matches!(
            report.system_access.as_ref().map(|a| &a.query),
            Some(AccessQuery::Unauthenticated)
        ));
    }

    /// `auth status` assembled through the CLI's own config → store → client path, signed out
    /// (an empty auth path, no `TEMPER_TOKEN`), with the global config pinned to a tempdir.
    fn signed_out_status_with(api_url_env: Option<&str>) -> AuthStatusReport {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let mut config = temper_core::types::config::TemperConfig::default();
        config.cloud.api_url = "http://127.0.0.1:9/from-config".to_owned();
        std::fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
        let auth_path = dir.path().join("auth.json");
        temp_env::with_vars(
            [
                ("TEMPER_GLOBAL_CONFIG", Some(config_path.to_str().unwrap())),
                ("TEMPER_AUTH_PATH", Some(auth_path.to_str().unwrap())),
                ("TEMPER_AUTH", None),
                ("TEMPER_M2M_CLIENT_ID", None),
                ("TEMPER_M2M_CLIENT_SECRET", None),
                ("TEMPER_M2M_TOKEN_URL", None),
                ("TEMPER_M2M_AUDIENCE", None),
                ("TEMPER_TOKEN", None),
                ("TEMPER_API_URL", api_url_env),
            ],
            || {
                let (_config, _store, client) =
                    crate::actions::runtime::build_config_store_and_client()
                        .expect("client builds signed out");
                tokio::runtime::Runtime::new()
                    .unwrap()
                    .block_on(status_report(&client))
                    .expect("status assembles")
            },
        )
    }

    // FAILS IF: signed-out status omits the origin, or reads it from anywhere but the config the
    // CLI's requests would use.
    #[test]
    fn signed_out_status_reports_the_configured_api_url() {
        let report = signed_out_status_with(None);
        assert!(!report.auth.authenticated);
        assert_eq!(
            report.api_url.as_deref(),
            Some("http://127.0.0.1:9/from-config")
        );
        let out = crate::format::render(&report, OutputFormat::Json).expect("json render");
        assert!(
            out.contains("\"api_url\": \"http://127.0.0.1:9/from-config\""),
            "json: {out}"
        );
    }

    // FAILS IF: `TEMPER_API_URL` does not outrank `[cloud] api_url` in what status reports.
    #[test]
    fn status_reports_the_temper_api_url_override() {
        let report = signed_out_status_with(Some("http://127.0.0.1:9/from-env"));
        assert_eq!(
            report.api_url.as_deref(),
            Some("http://127.0.0.1:9/from-env")
        );
    }

    // FAILS IF: signed-in status drops the origin the grant is presented to.
    #[tokio::test]
    async fn signed_in_status_reports_the_api_url_requests_go_to() {
        let mut body: serde_json::Value = serde_json::from_str(&profile_body()).unwrap();
        body["entitlements"] = serde_json::json!({
            "system_access": true,
            "is_admin": false,
            "join_request_status": null,
            "standing": "approved"
        });
        let (report, uri) = ambient_status_against(200, body).await;
        assert!(report.auth.authenticated, "the server named us");
        assert_eq!(report.api_url.as_deref(), Some(uri.as_str()));
    }

    #[test]
    fn grant_commands_are_not_refused_by_default() {
        temp_env::with_vars(
            [
                ("TEMPER_AUTH", None::<&str>),
                ("TEMPER_M2M_CLIENT_ID", None),
                ("TEMPER_M2M_CLIENT_SECRET", None),
                ("TEMPER_M2M_TOKEN_URL", None),
                ("TEMPER_M2M_AUDIENCE", None),
            ],
            || refuse_when_ambient("login", "log in to").expect("default custody"),
        );
    }

    // FAILS IF: `auth status` under a machine set does not say the credential is minted here.
    #[test]
    fn a_machine_credential_is_named_in_the_status_payload() {
        use crate::actions::runtime::machine_credential_tests::{
            fixed_token_endpoint, with_machine_env,
        };
        let (rt, server) = fixed_token_endpoint();
        let report = with_machine_env(&server, &[], || {
            let (_config, _store, client) =
                runtime::build_config_store_and_client().expect("builds");
            rt.block_on(status_report(&client)).expect("a report")
        });
        assert_eq!(report.credential, Some("machine"));
        assert!(report.auth.authenticated);
    }

    // FAILS IF: a minted token the API refuses is reported as a server fault.
    #[test]
    fn a_refused_machine_token_is_unauthenticated_in_the_status_payload() {
        use crate::actions::runtime::machine_credential_tests::with_machine_env;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "tok", "token_type": "Bearer", "expires_in": 3600
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                    "error": {"code": "UNAUTHORIZED", "message": "token not accepted"}
                })))
                .mount(&server)
                .await;
            server
        });
        let report = with_machine_env(&server, &[], || {
            let (_config, _store, client) =
                runtime::build_config_store_and_client().expect("builds");
            rt.block_on(status_report(&client)).expect("a report")
        });
        assert!(matches!(
            report.system_access.as_ref().map(|a| &a.query),
            Some(AccessQuery::Unauthenticated)
        ));
    }

    #[test]
    fn the_ambient_credential_is_named_in_the_status_payload() {
        let report = AuthStatusReport {
            auth: make_auth_status(false),
            api_url: None,
            credential: Some("ambient"),
            identity: None,
            system_access: None,
        };
        let out = crate::format::render(&report, OutputFormat::Json).expect("json render");
        assert!(out.contains("\"credential\": \"ambient\""), "json: {out}");

        let default = AuthStatusReport {
            credential: None,
            ..report
        };
        let out = crate::format::render(&default, OutputFormat::Json).expect("json render");
        assert!(
            !out.contains("credential"),
            "default shape unchanged: {out}"
        );
    }

    // FAILS IF: login prints the credential's own id (always absent under Auth0) when the server
    // can name the profile.
    #[tokio::test]
    async fn login_prints_the_profile_the_server_resolves() {
        let client = client_answering(
            axum::http::StatusCode::OK,
            profile_body(),
            std::time::Duration::ZERO,
        );
        let got = resolve_login_profile(&client, None, LOGIN_PROFILE_DEADLINE).await;
        assert_eq!(got.as_deref(), Some(SERVER_PROFILE));
    }

    // FAILS IF: the profile is asked for under the grant the login replaced, which a server that
    // has changed its signing key or its sign-in server refuses.
    #[test]
    fn login_reads_the_profile_under_the_new_sign_in() {
        use wiremock::matchers::{header, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(header("authorization", "Bearer tok_new"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(profile_body(), "application/json"),
                )
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(header("authorization", "Bearer tok_old"))
                .respond_with(ResponseTemplate::new(401))
                .mount(&server)
                .await;
            server
        });
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        let sign_in = |token: &str| {
            DiskTokenStore::at(auth_path.clone())
                .save(&temper_client::auth::StoredAuth {
                    provider: temper_client::auth::Provider::auth0("test.auth0.com"),
                    access_token: token.to_string().into(),
                    refresh_token: None,
                    expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
                    profile_id: None,
                    device_id: None,
                })
                .unwrap();
        };
        sign_in("tok_old");
        let missing_config = dir.path().join("no-config.toml");
        let got = temp_env::with_vars(
            [
                ("TEMPER_AUTH", None::<&str>),
                ("TEMPER_TOKEN", None),
                ("TEMPER_DEVICE_ID", None),
                ("TEMPER_M2M_CLIENT_ID", None),
                ("TEMPER_M2M_CLIENT_SECRET", None),
                ("TEMPER_M2M_TOKEN_URL", None),
                ("TEMPER_M2M_AUDIENCE", None),
                ("TEMPER_API_URL", Some(server.uri().as_str())),
                ("TEMPER_AUTH_PATH", Some(auth_path.to_str().unwrap())),
                (
                    "TEMPER_GLOBAL_CONFIG",
                    Some(missing_config.to_str().unwrap()),
                ),
            ],
            || {
                let (_config, _store, login_client) =
                    runtime::build_config_store_and_client_for_login().expect("builds");
                sign_in("tok_new");
                rt.block_on(profile_after_login(&login_client, None))
            },
        );
        assert_eq!(got.as_deref(), Some(SERVER_PROFILE));
    }

    // FAILS IF: the profile read after a login renews the sign-in just saved. The read is under a
    // deadline, and a renewal it cut off would leave a spent refresh token on disk.
    #[test]
    fn the_profile_read_after_login_never_renews() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(401))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "e30.e30.sig", "refresh_token": "rtok_2", "expires_in": 3600
                })))
                .mount(&server)
                .await;
            server
        });
        let api = server.uri();
        // The token names the origin its refresh token may go to, so only the client's own choice
        // keeps it from being sent.
        let access = {
            use base64::Engine;
            let claims = serde_json::json!({ "iss": api, "exp": 4_102_444_800_i64 });
            let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
            format!("e30.{}.sig", engine.encode(claims.to_string()))
        };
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
token_url     = "{api}/token"
client_id     = "test-client"
audience      = "https://api.example.com"
"#,
                vault = dir.path().join("vault").display(),
            ),
        )
        .unwrap();
        let auth_path = dir.path().join("auth.json");
        DiskTokenStore::at(auth_path.clone())
            .save(&temper_client::auth::StoredAuth {
                provider: temper_client::auth::Provider::auth0("test.auth0.com"),
                access_token: access.into(),
                refresh_token: Some("rtok_1".to_string().into()),
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
                profile_id: None,
                device_id: None,
            })
            .unwrap();
        let posts = || {
            rt.block_on(server.received_requests())
                .unwrap()
                .iter()
                .filter(|r| r.method.as_str() == "POST")
                .count()
        };
        temp_env::with_vars(
            [
                ("TEMPER_AUTH", None::<&str>),
                ("TEMPER_TOKEN", None),
                ("TEMPER_DEVICE_ID", None),
                ("TEMPER_API_URL", None),
                ("TEMPER_M2M_CLIENT_ID", None),
                ("TEMPER_M2M_CLIENT_SECRET", None),
                ("TEMPER_M2M_TOKEN_URL", None),
                ("TEMPER_M2M_AUDIENCE", None),
                ("TEMPER_AUTH_PATH", Some(auth_path.to_str().unwrap())),
                ("TEMPER_GLOBAL_CONFIG", Some(config_path.to_str().unwrap())),
            ],
            || {
                let (_config, _store, client) =
                    runtime::build_config_store_and_client_for_login().expect("builds");
                assert_eq!(rt.block_on(profile_after_login(&client, None)), None);
                assert_eq!(posts(), 0, "no refresh token was sent");
                // The same client left as built does renew, so the count above can fail.
                let _ = rt.block_on(client.profile().get());
                assert_eq!(posts(), 1, "an ordinary read renews");
            },
        );
    }

    // FAILS IF: a login runs, and reports success, while TEMPER_TOKEN stands in for what it stores.
    #[test]
    fn login_refuses_beside_temper_token() {
        temp_env::with_vars(
            [
                ("TEMPER_AUTH", None::<&str>),
                ("TEMPER_TOKEN", Some("a.b.c")),
                ("TEMPER_M2M_CLIENT_ID", None),
                ("TEMPER_M2M_CLIENT_SECRET", None),
                ("TEMPER_M2M_TOKEN_URL", None),
                ("TEMPER_M2M_AUDIENCE", None),
            ],
            || {
                let msg = login(OutputFormat::Json).expect_err("refused").to_string();
                assert!(msg.contains("Unset TEMPER_TOKEN"), "{msg}");
            },
        );
        temp_env::with_var("TEMPER_TOKEN", Some(""), || {
            refuse_login_beside_env_token().expect("an empty value is unset");
        });
    }

    // FAILS IF: a server error after a successful login loses the id the credential carries.
    #[tokio::test]
    async fn a_server_error_falls_back_to_the_carried_id() {
        let client = client_answering(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "{}".to_string(),
            std::time::Duration::ZERO,
        );
        let carried = uuid::Uuid::now_v7();
        let got = resolve_login_profile(&client, Some(carried), LOGIN_PROFILE_DEADLINE).await;
        assert_eq!(got, Some(carried.to_string()));
        assert_eq!(
            resolve_login_profile(&client, None, LOGIN_PROFILE_DEADLINE).await,
            None
        );
    }

    // FAILS IF: a server that never answers holds the terminal past the deadline.
    #[tokio::test]
    async fn a_slow_server_is_abandoned_at_the_deadline() {
        let client = client_answering(
            axum::http::StatusCode::OK,
            profile_body(),
            std::time::Duration::from_secs(30),
        );
        let started = std::time::Instant::now();
        let got = resolve_login_profile(&client, None, std::time::Duration::from_millis(50)).await;
        assert_eq!(got, None);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "waited {:?}",
            started.elapsed()
        );
    }
    use temper_client::auth::{AuthStatus, Provider};

    fn make_auth_status(authenticated: bool) -> AuthStatus {
        if authenticated {
            AuthStatus {
                authenticated: true,
                provider: Some(Provider::auth0("test.auth0.com")),
                expires_at: Some(
                    chrono::DateTime::parse_from_rfc3339("2026-12-31T23:59:59Z")
                        .unwrap()
                        .with_timezone(&chrono::Utc),
                ),
                profile_id: Some(
                    uuid::Uuid::parse_str("01900000-0000-7000-8000-000000000001").unwrap(),
                ),
            }
        } else {
            AuthStatus {
                authenticated: false,
                provider: None,
                expires_at: None,
                profile_id: None,
            }
        }
    }

    #[test]
    fn render_auth_status_json_serializes() {
        let status = make_auth_status(true);
        let out =
            crate::format::render(&status, crate::format::OutputFormat::Json).expect("json render");
        assert!(
            out.contains("\"authenticated\""),
            "json should include authenticated field: {out}"
        );
        assert!(
            out.contains("\"profile_id\""),
            "json should include profile_id field: {out}"
        );
    }

    #[test]
    fn render_auth_status_json_unauthenticated() {
        let status = make_auth_status(false);
        let out =
            crate::format::render(&status, crate::format::OutputFormat::Json).expect("json render");
        assert!(out.contains("\"authenticated\": false"), "json: {out}");
    }

    #[test]
    fn render_auth_status_toon_contains_field_name() {
        let status = make_auth_status(true);
        let out =
            crate::format::render(&status, crate::format::OutputFormat::Toon).expect("toon render");
        assert!(!out.is_empty(), "toon should not be empty: {out}");
    }

    #[test]
    fn render_auth_action_json_includes_status_key() {
        let action = AuthAction {
            status: "logged_in",
            profile: Some("alice".to_string()),
        };
        let out =
            crate::format::render(&action, crate::format::OutputFormat::Json).expect("json render");
        assert!(out.contains("\"status\": \"logged_in\""), "json: {out}");
        assert!(out.contains("\"profile\": \"alice\""), "json: {out}");
    }

    #[test]
    fn render_auth_action_logout_no_profile() {
        let action = AuthAction {
            status: "logged_out",
            profile: None,
        };
        let out =
            crate::format::render(&action, crate::format::OutputFormat::Json).expect("json render");
        assert!(out.contains("\"status\": \"logged_out\""), "json: {out}");
        assert!(
            out.contains("null"),
            "logout profile should serialize null: {out}"
        );
    }

    #[test]
    fn token_from_stdin_errors_when_empty() {
        let err = token_from_stdin(Some(""), "auth0", OutputFormat::Json).unwrap_err();
        assert!(
            format!("{err}").contains("stdin"),
            "expected empty-stdin error"
        );
    }

    #[test]
    fn token_from_stdin_errors_when_none() {
        let err = token_from_stdin(None, "auth0", OutputFormat::Json).unwrap_err();
        assert!(
            format!("{err}").contains("stdin"),
            "expected empty-stdin error"
        );
    }

    /// A provider whose sign-in server is not read from the instance.
    fn unread_oauth() -> temper_client::login::OAuthConfig {
        temper_client::login::OAuthConfig {
            authorize_url: "https://example/authorize".into(),
            token_url: "https://example/token".into(),
            client_id: "cid".into(),
            audience: None,
            callback_url: "https://example/callback".into(),
            scopes: vec![],
            instance_url: None,
        }
    }

    /// FAILS IF: export-token reports an unreadable sign-in server as a configuration error rather
    /// than the retryable class its "try again shortly" names.
    #[tokio::test]
    async fn export_token_reports_an_unreadable_sign_in_server_as_retryable() {
        use temper_client::auth::{MemoryTokenStore, Provider, StoredAuth};
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

        let instance = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&instance)
            .await;
        let store = MemoryTokenStore::with_auth(StoredAuth {
            provider: Provider::auth0("test.auth0.com"),
            access_token: "at_due".to_string().into(),
            refresh_token: Some("rt".to_string().into()),
            expires_at: chrono::Utc::now(),
            profile_id: None,
            device_id: None,
        });
        let oauth = temper_client::login::OAuthConfig {
            instance_url: Some(instance.uri()),
            ..unread_oauth()
        };

        let err = export_token_with_store(&store, &oauth)
            .await
            .expect_err("unreadable");

        assert!(
            matches!(err, crate::error::TemperError::Network(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn export_token_with_store_errors_when_unauthenticated() {
        use temper_client::auth::MemoryTokenStore;
        let store = MemoryTokenStore::empty();
        // No token URL / client_id reachable matters — store has no auth.
        let err = export_token_with_store(&store, &unread_oauth())
            .await
            .expect_err("empty store must error");
        assert!(matches!(err, crate::error::TemperError::Config(_)));
    }

    #[tokio::test]
    async fn export_token_with_store_returns_token_when_fresh() {
        use temper_client::auth::{MemoryTokenStore, Provider, StoredAuth};
        let store = MemoryTokenStore::with_auth(StoredAuth {
            provider: Provider::auth0("test.auth0.com"),
            access_token: "at_fresh".to_string().into(),
            refresh_token: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            profile_id: None,
            device_id: None,
        });
        let token = export_token_with_store(&store, &unread_oauth())
            .await
            .expect("fresh token returns");
        assert_eq!(token, "at_fresh");
    }

    #[test]
    fn token_from_stdin_errors_on_invalid_provider() {
        // Use a placeholder JWT; provider validation happens before JWT parse?
        // Actually JWT parses first. Use a well-formed JWT that will fail
        // later — then check we surface the provider error.
        // Simpler: validate provider check path independently.
        let fake_jwt = "aGVhZGVy.cGF5bG9hZA.c2ln"; // "header.payload.sig" base64url
        let err = token_from_stdin(Some(fake_jwt), "github", OutputFormat::Json).unwrap_err();
        // Either JWT parse fails (likely) or provider parse fails. Both are
        // Config errors — we just want the end-to-end to refuse.
        assert!(matches!(err, crate::error::TemperError::Config(_)));
    }

    /// Verify that `auth token` routes through `render()` — the AuthStatus
    /// struct is what the token handler emits; test that json|toon both
    /// produce non-empty, valid output for the authenticated shape.
    #[test]
    fn render_auth_token_status_json_passthrough() {
        let status = make_auth_status(true);
        let out =
            crate::format::render(&status, crate::format::OutputFormat::Json).expect("json render");
        assert!(
            out.contains("\"authenticated\": true"),
            "token render must include authenticated: {out}"
        );
        assert!(
            out.contains("\"expires_at\""),
            "token render must include expires_at: {out}"
        );
    }

    #[test]
    fn render_auth_token_status_toon_is_non_empty() {
        let status = make_auth_status(true);
        let out =
            crate::format::render(&status, crate::format::OutputFormat::Toon).expect("toon render");
        assert!(
            !out.is_empty(),
            "token toon render should not be empty: {out}"
        );
    }

    // -----------------------------------------------------------------------------------------
    // The two-axes report.
    //
    // These are SHAPE tests, and saying so matters: they cannot fail against the code this task
    // replaced, because the types they name did not exist there. The witness that actually bites —
    // a revoked principal's surviving `approved` join request, suppressed — lives in
    // `temper-services/tests/entitlements_disclosure_test.rs`, where it was bite-probed by removing
    // the suppression. What these pin is the property that decides whether a *reader* can act on
    // the output: that "we could not ask" and "we asked and you are denied" never render alike.
    // -----------------------------------------------------------------------------------------

    fn reachable(standing: Option<Standing>, system_access: bool) -> SystemAccessReport {
        SystemAccessReport {
            query: AccessQuery::Reachable,
            detail: None,
            entitlement: Some(Entitlement {
                standing,
                system_access,
                is_admin: false,
                join_request: None,
            }),
        }
    }

    #[test]
    fn could_not_ask_and_asked_and_denied_do_not_render_alike() {
        // The bug the two axes exist to prevent: one field carrying both, where `"unknown"`
        // (transport) and `"none"` (entitlement) sat side by side and a reader could not tell
        // which had happened.
        let unreachable = SystemAccessReport {
            query: AccessQuery::Unreachable,
            detail: Some("network error".into()),
            entitlement: None,
        };
        let denied = reachable(Some(Standing::Denied), false);

        let a = crate::format::render(&unreachable, crate::format::OutputFormat::Json).unwrap();
        let b = crate::format::render(&denied, crate::format::OutputFormat::Json).unwrap();

        assert_ne!(a, b, "the two must be distinguishable");
        assert!(a.contains("unreachable"), "{a}");
        assert!(
            !a.contains("entitlement"),
            "axis 2 must be absent when axis 1 is not reachable: {a}"
        );
        assert!(b.contains("reachable"), "{b}");
        assert!(
            b.contains("entitlement"),
            "axis 2 must be present when reachable: {b}"
        );
    }

    #[test]
    fn an_absent_join_request_is_omitted_rather_than_reported_as_denial() {
        // The shape half of this task's original complaint: an approved principal who never filed
        // a request has nothing in the queue, and that absence must not read as a refusal.
        let out = crate::format::render(
            &reachable(Some(Standing::Approved), true),
            crate::format::OutputFormat::Json,
        )
        .unwrap();

        assert!(out.contains("\"system_access\": true"), "{out}");
        assert!(
            !out.contains("join_request"),
            "an absent join request must be omitted, not rendered: {out}"
        );
    }

    #[test]
    fn a_null_profile_id_is_omitted_rather_than_rendered() {
        // Under Auth0 the stored `profile_id` is structurally absent. Rendering it as `null` beside
        // a resolved identity reads as "we do not know who you are" when we do.
        let out =
            crate::format::render(&make_auth_status(false), crate::format::OutputFormat::Json)
                .unwrap();
        assert!(!out.contains("profile_id"), "{out}");
    }
}
