//! A machine principal's credential from `TEMPER_M2M_*`, minted with the `client_credentials`
//! grant.
//!
//! The variables, and where they sit in the order a process's credential is chosen, are the
//! headless contract in `docs/concepts/trust-boundary.md`: `TEMPER_AUTH=ambient` first, then the
//! machine set, then `TEMPER_TOKEN`. [`MachineCredentials::from_env`] reads the set and refuses
//! every ambiguity; [`MachineTokenStore`] holds the minted token and mints again when it is due,
//! so a client over it never presents an expired one.

use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;

use crate::auth::{
    default_auth0_domain, read_env_var, Provider, StoredAuth, TokenStore, TEMPER_TOKEN_ENV,
};
use crate::error::{ClientError, Result};

/// The issuer's token endpoint. Required with the client id and secret.
pub const TEMPER_M2M_TOKEN_URL_ENV: &str = "TEMPER_M2M_TOKEN_URL";
/// The machine principal's client id. Required with the token URL and secret.
pub const TEMPER_M2M_CLIENT_ID_ENV: &str = "TEMPER_M2M_CLIENT_ID";
/// The machine principal's client secret. Required with the token URL and client id.
pub const TEMPER_M2M_CLIENT_SECRET_ENV: &str = "TEMPER_M2M_CLIENT_SECRET";
/// The audience to request. An externally-fronted deployment needs it; Temper's own authorization
/// server ignores it.
pub const TEMPER_M2M_AUDIENCE_ENV: &str = "TEMPER_M2M_AUDIENCE";

const REQUIRED: [&str; 3] = [
    TEMPER_M2M_CLIENT_ID_ENV,
    TEMPER_M2M_CLIENT_SECRET_ENV,
    TEMPER_M2M_TOKEN_URL_ENV,
];
const ALL: [&str; 4] = [
    TEMPER_M2M_CLIENT_ID_ENV,
    TEMPER_M2M_CLIENT_SECRET_ENV,
    TEMPER_M2M_TOKEN_URL_ENV,
    TEMPER_M2M_AUDIENCE_ENV,
];

/// The prefix on a temper-minted client id. A temper-minted secret carries none, so a secret that
/// starts with it is a client id in the secret's place.
const CLIENT_ID_PREFIX: &str = "tmpr_";

/// How long before its expiry a minted token is minted again.
const MINT_SKEW: Duration = Duration::seconds(60);

/// The longest a mint may take.
const MINT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The largest token response read.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// The `TEMPER_M2M_*` variables that are set, in contract order.
pub(crate) fn machine_variables_set() -> Result<Vec<&'static str>> {
    let mut set = Vec::new();
    for name in ALL {
        if read_env_var(name)?.is_some() {
            set.push(name);
        }
    }
    Ok(set)
}

/// A machine principal's client credentials.
#[derive(Clone)]
pub struct MachineCredentials {
    token_url: String,
    client_id: String,
    client_secret: SecretString,
    audience: Option<String>,
}

impl std::fmt::Debug for MachineCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineCredentials")
            .field("token_url", &self.token_url)
            .field("client_id", &self.client_id)
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

impl MachineCredentials {
    /// Client credentials for `token_url`, refused as the matching `TEMPER_M2M_*` variable would
    /// be: the token URL must be https (plaintext only to loopback) with no userinfo, query or
    /// fragment; no value may carry whitespace or control characters; and a secret starting with
    /// `tmpr_` is a client id in the secret's place.
    pub fn new(
        token_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        audience: Option<String>,
    ) -> Result<Self> {
        let token_url = token_url.into();
        let client_id = client_id.into();
        let client_secret = client_secret.into();
        crate::endpoint::validate_endpoint(&token_url, TEMPER_M2M_TOKEN_URL_ENV)?;
        require_opaque(&client_id, TEMPER_M2M_CLIENT_ID_ENV)?;
        require_opaque(&client_secret, TEMPER_M2M_CLIENT_SECRET_ENV)?;
        if client_secret.starts_with(CLIENT_ID_PREFIX) {
            return Err(ClientError::NotConfigured(format!(
                "{TEMPER_M2M_CLIENT_SECRET_ENV} starts with `{CLIENT_ID_PREFIX}`, the prefix on a \
                 temper client id; {TEMPER_M2M_CLIENT_ID_ENV} and {TEMPER_M2M_CLIENT_SECRET_ENV} \
                 look swapped"
            )));
        }
        if let Some(audience) = &audience {
            require_opaque(audience, TEMPER_M2M_AUDIENCE_ENV)?;
        }
        Ok(Self {
            token_url,
            client_id,
            client_secret: client_secret.into(),
            audience,
        })
    }

    /// The machine set from the environment: `Ok(None)` when no `TEMPER_M2M_*` variable is set.
    ///
    /// Refused, naming variables and never a value: a partial set (naming every missing variable),
    /// the set beside `TEMPER_TOKEN` or beside `TEMPER_AUTH` (each two custody claims), a value
    /// that is not UTF-8, and any value [`Self::new`] refuses. An empty value is unset.
    pub fn from_env() -> Result<Option<Self>> {
        let set = machine_variables_set()?;
        if set.is_empty() {
            return Ok(None);
        }
        let missing: Vec<&str> = REQUIRED
            .into_iter()
            .filter(|name| !set.contains(name))
            .collect();
        if !missing.is_empty() {
            let verb = if missing.len() == 1 { "is" } else { "are" };
            return Err(ClientError::NotConfigured(format!(
                "incomplete machine credential: TEMPER_M2M_* is partly set and {} {verb} \
                 missing; the client id, client secret and token URL are required together",
                missing.join(", ")
            )));
        }
        if read_env_var(TEMPER_TOKEN_ENV)?.is_some() {
            return Err(ClientError::NotConfigured(format!(
                "TEMPER_M2M_* and {TEMPER_TOKEN_ENV} are both set, two credentials for one \
                 process — unset one"
            )));
        }
        if read_env_var(crate::auth::TEMPER_AUTH_ENV)?.is_some() {
            return Err(ClientError::NotConfigured(format!(
                "TEMPER_M2M_* and {} are both set, two credentials for one process — unset one",
                crate::auth::TEMPER_AUTH_ENV
            )));
        }
        let read = |name| read_env_var(name).map(Option::unwrap_or_default);
        Self::new(
            read(TEMPER_M2M_TOKEN_URL_ENV)?,
            read(TEMPER_M2M_CLIENT_ID_ENV)?,
            read(TEMPER_M2M_CLIENT_SECRET_ENV)?,
            read_env_var(TEMPER_M2M_AUDIENCE_ENV)?,
        )
        .map(Some)
    }

    /// Mint an access token with the `client_credentials` grant.
    pub async fn mint(&self) -> Result<(String, DateTime<Utc>)> {
        let mut form = vec![
            ("grant_type", "client_credentials"),
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.expose_secret()),
        ];
        if let Some(audience) = &self.audience {
            form.push(("audience", audience.as_str()));
        }
        // No redirects: a 307/308 would resend the form, secret and all, to wherever it points.
        let client = reqwest::Client::builder()
            .timeout(MINT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let mut response = client.post(&self.token_url).form(&form).send().await?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(minted(status, "the response is too large"));
            }
            body.extend_from_slice(&chunk);
        }
        match status {
            200..=299 => parse_token_response(status, &body),
            300..=399 => Err(minted(
                status,
                "it redirected, and a mint follows no redirect",
            )),
            400..=499 => {
                #[derive(Deserialize)]
                struct OauthError {
                    error: Option<String>,
                }
                // RFC 6749 §5.2's `error` is a fixed vocabulary; its description is left unread.
                let code = serde_json::from_slice::<OauthError>(&body)
                    .ok()
                    .and_then(|e| e.error)
                    .filter(|code| code.len() <= 64 && code.bytes().all(|b| b.is_ascii_graphic()));
                Err(ClientError::MachineCredentialRefused { status, code })
            }
            _ => Err(minted(status, "the token endpoint failed")),
        }
    }
}

/// The token and its expiry from a `200` token response.
fn parse_token_response(status: u16, body: &[u8]) -> Result<(String, DateTime<Utc>)> {
    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: Option<String>,
        token_type: Option<String>,
        expires_in: Option<serde_json::Number>,
    }
    let response: TokenResponse = serde_json::from_slice(body)
        .map_err(|_| minted(status, "the response is not a JSON token response"))?;
    let token = response
        .access_token
        .filter(|t| !t.is_empty())
        .ok_or_else(|| minted(status, "the response carried no access_token"))?;
    // It becomes an `Authorization` header and came off the network.
    if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(minted(
            status,
            "the access_token contains whitespace or control characters",
        ));
    }
    if let Some(kind) = response.token_type {
        if !kind.eq_ignore_ascii_case("bearer") {
            return Err(minted(status, "the token_type is not Bearer"));
        }
    }
    // A whole number of seconds, or a fractional one rounded down; anything the clock cannot add
    // is refused rather than trusted.
    let expires_at = response
        .expires_in
        .and_then(|n| {
            n.as_i64()
                .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
        })
        .filter(|s| *s > 0)
        .and_then(Duration::try_seconds)
        .and_then(|lifetime| Utc::now().checked_add_signed(lifetime))
        .ok_or_else(|| minted(status, "the response carried no usable expires_in"))?;
    Ok((token, expires_at))
}

fn minted(status: u16, detail: &str) -> ClientError {
    ClientError::MachineCredentialUnusable {
        status,
        detail: detail.to_string(),
    }
}

/// Refuse whitespace and control characters in a value that goes on the wire as-is.
fn require_opaque(value: &str, name: &str) -> Result<()> {
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ClientError::NotConfigured(format!(
            "{name} contains whitespace or control characters; a trailing newline from a file is \
             the usual cause"
        )));
    }
    Ok(())
}

/// A [`TokenStore`] over [`MachineCredentials`]: [`load`](TokenStore::load) mints when no token is
/// held or the held one is within a minute of expiry, so every caller gets a live one.
///
/// Nothing is written anywhere but this process's memory, and the grant carries no refresh token.
/// A client over it ([`crate::TemperClient::new`]) reads it for every request and attempt, and on
/// a `401` clears it and mints once more.
///
/// [`load`](TokenStore::load) is synchronous, as the trait is: a mint blocks the calling thread
/// for up to 30 seconds, on a thread and runtime of its own, and other callers wait on the held
/// token meanwhile. A token endpoint served by the caller's own single-threaded runtime cannot
/// answer it; serve it from another runtime or process.
#[derive(Debug)]
pub struct MachineTokenStore {
    credentials: MachineCredentials,
    device_id: Option<String>,
    held: Mutex<Option<StoredAuth>>,
}

impl MachineTokenStore {
    /// A store that mints from `credentials`. `device_id` is returned on every token, and so sent
    /// as `X-Temper-Device-Id` by a client built through [`crate::config::build_client_from`].
    pub fn new(credentials: MachineCredentials, device_id: Option<String>) -> Self {
        Self {
            credentials,
            device_id,
            held: Mutex::new(None),
        }
    }

    fn mint_blocking(&self) -> Result<StoredAuth> {
        let (token, expires_at) = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(self.credentials.mint())
                })
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })?;
        let profile_id = crate::auth::parse_jwt_claims(&token)
            .ok()
            .and_then(|claims| claims.profile_id);
        Ok(StoredAuth {
            provider: Provider::auth0(default_auth0_domain()),
            access_token: token.into(),
            refresh_token: None,
            expires_at,
            profile_id,
            device_id: self.device_id.clone(),
        })
    }
}

impl TokenStore for MachineTokenStore {
    fn load(&self) -> Result<Option<StoredAuth>> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(auth) = held.as_ref() {
            if Utc::now() + MINT_SKEW < auth.expires_at {
                return Ok(Some(auth.clone()));
            }
        }
        let auth = self.mint_blocking()?;
        *held = Some(auth.clone());
        Ok(Some(auth))
    }

    fn save(&self, auth: &StoredAuth) -> Result<()> {
        *self.held.lock().unwrap_or_else(|e| e.into_inner()) = Some(auth.clone());
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        *self.held.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }

    fn mints_on_load(&self) -> bool {
        true
    }
}
