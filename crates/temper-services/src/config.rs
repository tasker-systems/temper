use crate::auth_config::{parse_auth_config, AuthConfig, ConfigError};
use crate::broker::VercelConnectConfig;
use crate::services::grant_crypto::VaultKey;
use crate::services::slack_grant_vault_service::RetiredKeys;
use crate::services::slack_vault_retire_service::{ApprovedRevokeUrls, APPROVED_REVOKE_URLS_VAR};
use crate::transport::VERCEL_REQUEST_BODY_CAP_BYTES;
use std::env;
use temper_auth::config::shared_secret;

/// The instance's whole configuration.
///
/// `Debug` is hand-written to REDACT `internal_reconcile_secret`, `embed_dispatch_secret`,
/// `slack_mint_secret`, `mcp_service_secret` and `sensitivity_sweep_salt` — the plaintext shared
/// secrets behind the signature and relay-trust gates, the last of the gates being what lets a
/// caller claim MCP provenance at the ledger, and the key to every hash the sensitivity sweep
/// stores. A derived `Debug` would print them verbatim wherever an
/// `ApiConfig` is formatted. This is the same reasoning already spelled out on
/// [`SlackLinkConfig`] below ("would print it verbatim wherever this or the enclosing
/// `ApiConfig` is formatted") — the nested config got the treatment before its parent did.
///
/// Redaction is PRESENCE-PRESERVING: each secret prints as `Some("redacted")` or `None`, because
/// *whether* a secret is configured is exactly the operational fact a config dump is read for
/// (each `None` disables an endpoint), while its value is exactly the fact that must never reach
/// a log sink.
#[derive(Clone)]
pub struct ApiConfig {
    pub database_url: String,
    /// This instance's verified auth identity — issuer, JWKS, the one audience, and the mode.
    ///
    /// Replaces the old `auth_issuer` / `auth_audience` / `jwks_url` trio. That `auth_audience` was
    /// an `Option<String>`, and a `None` reached `JwksKeyStore::validation`, which answered it by
    /// setting `validate_aud = false` — so an unset or empty `AUTH_AUDIENCE` silently switched
    /// audience validation off. There is no `None` to hand it any more.
    pub auth: AuthConfig,
    pub auth_provider_name: String,
    pub cors_origins: Vec<String>,
    pub port: u16,
    pub enable_swagger: bool,
    /// Shared secret gating the internal SAML reconcile endpoint. `None` disables the endpoint.
    pub internal_reconcile_secret: Option<String>,
    /// Shared secret gating the internal embed-dispatch drain endpoint (issue #299), called by the
    /// Vercel cron. `None` disables the endpoint (a deployment with no drain configured).
    pub embed_dispatch_secret: Option<String>,
    /// The one host the cron doors (the `CronSecret` tier) answer on: this deployment's own
    /// generated URL, which Vercel exposes as `VERCEL_URL` and which Vercel Cron invokes. Every
    /// other host — the public production alias, a custom domain, the UI's `/api` proxy — gets the
    /// uniform pre-identity 401 before the bearer is examined, so on a Vercel deployment exposing its system environment
    /// variables the secret is not the only control between the internet and a door that drains
    /// erasure deletes.
    ///
    /// The generated URL sits behind Vercel Authentication, which Vercel Cron bypasses, so the
    /// host this pins to is not publicly reachable. `None` off Vercel, where the bearer is the
    /// gate on its own, as it always was. Read from the platform rather than configured, so the
    /// pin cannot drift from the deployment it describes.
    pub cron_host: Option<String>,
    /// Shared secret validating the MCP relay's forwarded calls (the network door's
    /// service-to-service credential — design §D2, ruling 6). `None` is a quiet degrade at the
    /// API: the attribution carrier is never trusted and direct callers are unaffected. Never
    /// shared with any other secret — `check_secret_distinctness` refuses the boot on a
    /// collision, because sharing would let every holder of the other key forge relay trust.
    pub mcp_service_secret: Option<String>,
    /// The key every hash the sensitivity sweep stores is computed under (sensitivity-sweep spec
    /// D11, Q34, Q44): passed to `sensitivity_sweep_tick` as a bind parameter and never written to
    /// the database. `None` is not quiet: every tick then records a failed run (`salt_missing`) and
    /// the door raises an error event, so an unconfigured deployment reports itself.
    ///
    /// Its own variable rather than derived from `EMBED_DISPATCH_SECRET` (Q44). Every holder of the
    /// cron bearer could compute a derived salt, and with it confirm a guessed SSN against a stored
    /// fingerprint. Rotating the bearer would also re-key every stored hash.
    pub sensitivity_sweep_salt: Option<String>,
    /// Whether this deployment's operator opted it into the sensitivity sweep (sweep Q52, Q53).
    /// Off unless `SENSITIVITY_SWEEP_ENABLED` is `true` or `1`: the door then answers without
    /// claiming or ticking, runs only erasure's digest expiry, and raises none of the sweep's
    /// error events. A deploy
    /// never turns the sweep on; an operator does.
    pub sensitivity_sweep_enabled: bool,
    /// Vercel Connect broker credentials. `None` when the four env vars are not all
    /// set — the deployment then has a `NullBroker` and mints fail clearly. Never
    /// hardcoded; a self-hosted operator sets their own.
    pub vercel_connect: Option<VercelConnectConfig>,
    /// The GitHub App's webhook secret (`GITHUB_WEBHOOK_SECRET`): the value set on the App and on
    /// its Connect connector. With it, each verified GitHub receipt logs whether the forwarded
    /// `X-Hub-Signature-256` verifies over the bytes received. It gates nothing. `None` logs only
    /// whether the header arrived. Its own variable, not a field on [`VercelConnectConfig`], so it
    /// never depends on that config's all-or-nothing parse.
    pub github_webhook_secret: Option<String>,
    /// Slack account-link configuration. `None` when the three env vars are not all
    /// set — the link flow's endpoints are then disabled rather than half-configured.
    pub slack_link: Option<SlackLinkConfig>,
    /// Shared secret gating the internal **mint** endpoint (`/internal/slack/mint`), which vends
    /// an act-as-the-human access token to the Slack mention agent. `None` disables that endpoint.
    ///
    /// DELIBERATELY NOT a field on [`SlackLinkConfig`], for two independent reasons:
    ///
    /// 1. **Privilege asymmetry.** `SLACK_LINK_SECRET` gates an endpoint that answers *"is this
    ///    principal linked?"*. This one gates an endpoint that hands back **a token acting as any
    ///    linked human, with that human's full reach**. The existing two-secret split
    ///    (`INTERNAL_RECONCILE_SECRET` vs `SLACK_LINK_SECRET`) exists so neither principal can
    ///    forge the other's calls; the same reasoning applies with far more force here, because
    ///    the endpoint that *confers reach* must not share a key with one that merely answers a
    ///    question. Compromising the low-privilege secret must not yield act-as-any-user.
    /// 2. **`parse_slack_link` is all-or-nothing.** Folding this in would mean a deploy that has
    ///    not yet set `SLACK_MINT_SECRET` silently disables the *entire* link flow — which is
    ///    live in production today. Additive and independent keeps that from being a cliff: an
    ///    unset mint secret disables minting only, and the link flow is untouched.
    pub slack_mint_secret: Option<String>,
    /// Per-route rate limits (the seam in [`crate::rate_limit`]). `None` when no door's
    /// limit pair is set — the shipped default: the seam exists in the tree, the
    /// enforcement does not, and every door is unlimited until an operator chooses
    /// numbers. Parse rules (all-or-nothing per pair, validated values) live in
    /// [`crate::rate_limit::parse_rate_limit`], because a limit is the one config whose
    /// half-presence is worse than its absence.
    pub rate_limit: Option<crate::rate_limit::RateLimitConfig>,
    /// Blob provider + policy configuration (spec: binary blobs, 2026-09-01 — D7/D9).
    /// `None` when no credential is configured: the blob endpoints are then disabled
    /// rather than half-configured (the `parse_vercel_connect` precedent).
    pub blob: Option<BlobConfig>,
    /// The explicit opt-OUT posture: `true` only when `BLOB_ENABLED` actively closed the
    /// flow (`false`/`0`, or an unrecognized value — fail closed, loudly). A deployment
    /// with credentials in the environment can then own "unavailable" as a decision
    /// rather than an omission; the doors' refusal names `BLOB_ENABLED` in this posture
    /// and the credential vocabulary in the plain-unconfigured one.
    pub blob_disabled_by_policy: bool,
}

/// Blob provider credentials + the D9 policy vocabularies the SQL wrapper's refusals
/// teach from. `Debug` is hand-written to REDACT `read_write_token` — a derived `Debug`
/// would print a long-lived provider credential verbatim wherever this or the enclosing
/// `ApiConfig` is formatted. (The OIDC credential is never held here at all: it rotates,
/// so it is re-read at request time through [`BlobConfig::oidc_token_source`].)
#[derive(Clone)]
pub struct BlobConfig {
    /// The bare store id (any `store_` prefix stripped, as the provider API requires).
    /// Sent as `x-vercel-blob-store-id` on every provider call and used to build the
    /// private-storage read host.
    pub store_id: String,
    /// The long-lived static token — the off-Vercel fallback (local dev, self-host).
    /// `None` under OIDC-first resolution when `BLOB_STORE_ID` is set.
    pub read_write_token: Option<String>,
    /// Credential posture: `Oidc` re-reads `VERCEL_OIDC_TOKEN` per request (the provider's
    /// documented default on connected projects — the token rotates, so it must never be
    /// cached); `Token` uses [`Self::read_write_token`]. Resolution order matches the
    /// provider SDK: explicit store id wins, then the read-write token.
    pub credential_mode: BlobCredentialMode,
    /// How the OIDC token is fetched at request time. Production points this at the
    /// environment; tests inject a closure, so the rotation contract is testable without
    /// env-var races.
    pub oidc_token_source: std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// The D9 per-blob size cap — the vocabulary a declined commit teaches from.
    /// Default 64 MB (`BLOB_MAX_BYTES`).
    ///
    /// The default rests on a stated memory posture (ruled 2026-09-24, task
    /// 01a0723f-283c-7dd3-b047-d3d077520839): peak resident during a segmented
    /// finalize is ~1.2× the cap argued from the code path — `assemble_body`
    /// materializes the whole once (segment rows + the assembled vec overlap
    /// transiently), `Bytes::from` moves it, the provider `put` consumes it by
    /// value, and the only clones are `Bytes` refcount bumps. At 64 MB that is
    /// ~80 MB per concurrent finalize; the deployed function holds 3009 MB, so
    /// roughly 30+ concurrent finalizes compose before memory pressure, with
    /// head-room for concurrent non-upload traffic and allocator overhead.
    pub max_bytes: i64,
    /// The D9 content-type allowlist — same passage as `max_bytes`.
    /// Default the spec's six (`BLOB_CONTENT_TYPE_ALLOWLIST`, comma-separated).
    pub allowlist: Vec<String>,
    /// The D7 single-request upload threshold: bodies at or under this ride one request;
    /// beyond it, segmented upload. Deliberately under the platform's hard 4.5 MB
    /// request-body cap so the threshold is the vocabulary and the platform cap is
    /// never the thing a user discovers. Default 4 MB (`BLOB_SINGLE_REQUEST_MAX_BYTES`).
    pub single_request_max_bytes: usize,
}

/// The credential posture decided at parse time.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BlobCredentialMode {
    /// OIDC-first: `VERCEL_OIDC_TOKEN` re-read per request. On-Vercel default.
    Oidc,
    /// Static token fallback: off-Vercel runs (local dev, CI, self-host).
    Token,
}

impl std::fmt::Debug for BlobConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobConfig")
            .field("store_id", &self.store_id)
            .field(
                "read_write_token",
                &self.read_write_token.as_ref().map(|_| "redacted"),
            )
            .field("credential_mode", &self.credential_mode)
            .field("max_bytes", &self.max_bytes)
            .field("allowlist", &self.allowlist)
            .field("single_request_max_bytes", &self.single_request_max_bytes)
            .finish()
    }
}

impl BlobConfig {
    /// Resolve the bearer token for one provider call: the current OIDC token under
    /// `Oidc`, the static token under `Token`. `Err` under `Oidc` when the environment
    /// holds none — the caller surfaces it as a provider-configured-wrongly refusal,
    /// never a silent fallthrough.
    pub fn bearer_token(&self) -> anyhow::Result<String> {
        match self.credential_mode {
            BlobCredentialMode::Oidc => (self.oidc_token_source)()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .ok_or_else(|| anyhow::anyhow!(
                    "blob store is configured for OIDC auth but VERCEL_OIDC_TOKEN is absent right now \
                     (the token rotates; a blank value is treated as absent)"
                )),
            BlobCredentialMode::Token => self
                .read_write_token
                .clone()
                .ok_or_else(|| anyhow::anyhow!("blob store is configured for token auth but no token is set")),
        }
    }
}

/// Slack account-link configuration. `None` when the three values are not all present —
/// a partial set is treated as unconfigured, so the endpoints are disabled rather than
/// half-configured (the `parse_vercel_connect` precedent).
///
/// `Debug` is hand-written to REDACT `hmac_secret` (a plain `String` shared secret) — a derived
/// `Debug` would print it verbatim wherever this or the enclosing `ApiConfig` is formatted.
/// `vault_key` is already redacted by its own `Debug`.
#[derive(Clone)]
pub struct SlackLinkConfig {
    /// The OAuth client the link flow authorizes as. Its redirect_uri must be registered:
    /// Auth0's Allowed Callback URLs, or `AS_CLIENTS` on an AS instance.
    pub client_id: String,
    /// Shared with the mention agent; gates `POST /internal/slack/link-intents`.
    /// Distinct from `INTERNAL_RECONCILE_SECRET`: a different principal gets a different secret.
    pub hmac_secret: String,
    /// This instance's public origin, used to build the callback redirect_uri.
    pub public_base_url: String,
    /// The AEAD key the grant vault (T3) seals each per-user refresh token under. REQUIRED: an
    /// instance that can link accounts but cannot vault the grant is one whose links are inert
    /// (nothing can act as the human at mention time), so the flow is on only when the vault is
    /// too. Parsed once from `SLACK_VAULT_ENC_KEY` (32 bytes, base64) — a malformed key disables
    /// the whole link flow rather than half-configuring it.
    pub vault_key: VaultKey,
    /// Keys an operator has deliberately retired, named by fingerprint in
    /// `SLACK_VAULT_RETIRED_KEY_FINGERPRINTS`. A vault row sealed under one of them that no longer
    /// opens is a refusal with a re-link URL rather than a 500. Not secret. Empty unless set.
    pub retired_vault_keys: RetiredKeys,
    /// The revocation endpoints `POST /api/admin/slack/vault/retire` may send vaulted tokens to,
    /// from `SLACK_VAULT_RETIRE_REVOKE_URLS`. Unset approves none and a malformed list closes it:
    /// either way that door refuses every run, and the rest of the Slack flow is unaffected.
    pub vault_retire_revoke_urls: ApprovedRevokeUrls,
}

impl std::fmt::Debug for ApiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `.as_ref().map(|_| "redacted")` rather than a flat `&"redacted"`: it keeps the
        // Some/None distinction (which endpoint is enabled) while dropping the value.
        f.debug_struct("ApiConfig")
            .field("database_url", &self.database_url)
            .field("auth", &self.auth)
            .field("auth_provider_name", &self.auth_provider_name)
            .field("cors_origins", &self.cors_origins)
            .field("port", &self.port)
            .field("enable_swagger", &self.enable_swagger)
            .field(
                "internal_reconcile_secret",
                &self.internal_reconcile_secret.as_ref().map(|_| "redacted"),
            )
            .field(
                "embed_dispatch_secret",
                &self.embed_dispatch_secret.as_ref().map(|_| "redacted"),
            )
            .field("cron_host", &self.cron_host)
            .field(
                "mcp_service_secret",
                &self.mcp_service_secret.as_ref().map(|_| "redacted"),
            )
            .field(
                "sensitivity_sweep_salt",
                &self.sensitivity_sweep_salt.as_ref().map(|_| "redacted"),
            )
            .field("sensitivity_sweep_enabled", &self.sensitivity_sweep_enabled)
            .field("vercel_connect", &self.vercel_connect)
            .field(
                "github_webhook_secret",
                &self.github_webhook_secret.as_ref().map(|_| "redacted"),
            )
            .field("slack_link", &self.slack_link)
            .field(
                "slack_mint_secret",
                &self.slack_mint_secret.as_ref().map(|_| "redacted"),
            )
            .field("rate_limit", &self.rate_limit)
            .field("blob", &self.blob)
            .field("blob_disabled_by_policy", &self.blob_disabled_by_policy)
            .finish()
    }
}

impl std::fmt::Debug for SlackLinkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlackLinkConfig")
            .field("client_id", &self.client_id)
            .field("hmac_secret", &"redacted")
            .field("public_base_url", &self.public_base_url)
            .field("vault_key", &self.vault_key)
            .field("retired_vault_keys", &self.retired_vault_keys)
            .field("vault_retire_revoke_urls", &self.vault_retire_revoke_urls)
            .finish()
    }
}

impl ApiConfig {
    /// Load from the process environment. Refuses to produce a config an instance cannot serve on.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|key| env::var(key).ok())
    }

    /// Load from an arbitrary lookup rather than the process environment.
    ///
    /// Private: the injectable seam that tests actually use is [`parse_auth_config`], which owns
    /// every rule worth testing. Exposing this would be test-only machinery in the public API that
    /// no test even calls.
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let auth = parse_auth_config(&lookup)?;

        // The mode is not consulted after parsing. It is logged because an operator who cannot tell
        // which mode their instance is in is exactly the operator who mis-sets these variables.
        tracing::info!(mode = %auth.mode, "auth configured");

        // Auth identity first, then secret hygiene (distinctness, then strength), then
        // everything that merely has to be present.
        check_secret_distinctness(&lookup)?;
        check_shared_secret_strength(&lookup)?;

        let cors_origins = crate::cors::parse_cors_origins(&lookup);

        let enable_swagger = lookup("ENABLE_SWAGGER")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

        if enable_swagger {
            tracing::info!("Swagger UI enabled at /api-docs/ui");
        }

        let (blob, blob_disabled_by_policy) = parse_blob(&lookup);

        // Parsed before the struct so the boot event reports exactly what this instance holds.
        let rate_limit = crate::rate_limit::parse_rate_limit(&lookup)?;
        crate::rate_limit::emit_boot_event(rate_limit.as_ref());

        Ok(Self {
            database_url: lookup("DATABASE_URL").ok_or(ConfigError::Missing("DATABASE_URL"))?,
            auth,
            auth_provider_name: lookup("AUTH_PROVIDER_NAME").unwrap_or_else(|| "auth0".to_string()),
            cors_origins,
            port: lookup("PORT").and_then(|p| p.parse().ok()).unwrap_or(3000),
            enable_swagger,
            internal_reconcile_secret: shared_secret(&lookup, "INTERNAL_RECONCILE_SECRET"),
            embed_dispatch_secret: shared_secret(&lookup, "EMBED_DISPATCH_SECRET"),
            cron_host: parse_cron_host(&lookup),
            mcp_service_secret: shared_secret(&lookup, "TEMPER_MCP_SERVICE_SECRET"),
            sensitivity_sweep_salt: shared_secret(&lookup, "SENSITIVITY_SWEEP_SALT"),
            sensitivity_sweep_enabled: parse_sensitivity_sweep_enabled(&lookup),
            vercel_connect: parse_vercel_connect(&lookup),
            github_webhook_secret: shared_secret(&lookup, "GITHUB_WEBHOOK_SECRET"),
            slack_link: parse_slack_link(&lookup),
            slack_mint_secret: shared_secret(&lookup, "SLACK_MINT_SECRET"),
            rate_limit,
            blob,
            blob_disabled_by_policy,
        })
    }
}

/// Read the sweep's opt-in (sweep Q52, Q53). Unset, empty, `false` or `0` leave it off. An
/// unrecognised value leaves it off too, loudly: an operator who meant to opt in learns why the
/// sweep is not running, and one who did not is never opted in by a typo.
fn parse_sensitivity_sweep_enabled(lookup: impl Fn(&str) -> Option<String>) -> bool {
    let Some(raw) = lookup("SENSITIVITY_SWEEP_ENABLED").filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => true,
        "false" | "0" => false,
        // The value is never echoed: a secret pasted into the wrong variable would reach the log.
        other => {
            tracing::error!(
                "SENSITIVITY_SWEEP_ENABLED is set to an unrecognized value ({} characters; \
                 expected true/false/1/0): the sensitivity sweep stays off",
                other.chars().count()
            );
            false
        }
    }
}

/// Read the host the cron doors are pinned to (see [`ApiConfig::cron_host`]). Vercel sets
/// `VERCEL_URL` to the deployment's generated host, without a scheme. Any port is dropped, as it
/// is on the request side. Unset or blank is off Vercel, and the pin does not apply.
///
/// On Vercel, a missing `VERCEL_URL` means the project stopped exposing system environment
/// variables, and the pin silently falls away. That leaves the bearer as the only gate, which is
/// where the doors stood before the pin, so the boot does not refuse. It does say so, once.
fn parse_cron_host(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    let host = lookup("VERCEL_URL")
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .map(|v| match v.split_once(':') {
            Some((name, _port)) => name.to_string(),
            None => v,
        });
    if host.is_none() && lookup("VERCEL_ENV").is_some_and(|v| !v.trim().is_empty()) {
        tracing::warn!(
            "VERCEL_ENV is set but VERCEL_URL is not: the cron doors are not pinned to this \
             deployment's host, and their bearer secret is their only gate. Enable \"Automatically \
             expose System Environment Variables\" on the Vercel project."
        );
    }
    host
}

/// Build the blob config from env — `Some` only when a credential is resolvable (spec:
/// binary blobs, D7/D9; the values were pulled from the Vercel plan numbers, not assumed:
/// the single-request threshold sits under the platform's hard 4.5 MB request-body cap,
/// and the default per-blob cap is Vercel's own multipart-guidance boundary). A threshold
/// set ABOVE that cap is honored, not refused — self-hosted proxies may admit more — but
/// parse_blob warns, naming the cliff, so the platform cap is never what an operator
/// discovers in production.
///
/// Credential resolution is OIDC-first with token fallback, mirroring the provider SDK's
/// documented order: `BLOB_STORE_ID` set ⇒ OIDC (the token is re-read per request — it
/// rotates); else `BLOB_READ_WRITE_TOKEN` ⇒ static token, whose 4th `_`-delimited segment
/// carries the store id the same way the SDK parses it.
///
/// A malformed numeric cap or an unparseable token DISABLES the flow with a loud error
/// (the `parse_slack_link` precedent): the D9 vocabulary must never half-exist.
///
/// Returns `(config, disabled_by_policy)`. The flag is `true` only when `BLOB_ENABLED`
/// actively closed the flow — the explicit opt-out (2026-09-03 posture ruling): an
/// operator with credentials in the environment can own "unavailable" as a decision,
/// not an omission. Unset or `true` falls through to credential resolution; `false`/`0`
/// closes the doors; an unrecognized value closes them too, loudly (fail closed).
/// Misconfigured CREDENTIALS (unparseable token, bad caps) are never "policy" — those
/// keep the plain-unconfigured vocabulary.
///
/// Public because the MCP server reads the same posture at its own boot, without an `ApiConfig`:
/// the door it advertises must be the door the API serves, so the two parse it once.
pub fn parse_blob(lookup: impl Fn(&str) -> Option<String>) -> (Option<BlobConfig>, bool) {
    let get = |k| lookup(k).filter(|s: &String| !s.is_empty());

    if let Some(raw) = get("BLOB_ENABLED") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => {}
            "false" | "0" => {
                tracing::error!(
                    "BLOB_ENABLED={} — the blob flow is disabled by configuration; remove the \
                     setting or set BLOB_ENABLED=true to enable it",
                    raw
                );
                return (None, true);
            }
            other => {
                tracing::error!(
                    "BLOB_ENABLED is set to an unrecognized value ({other}; expected \
                     true/false/1/0) — the blob flow is disabled by configuration (fail \
                     closed); set BLOB_ENABLED=true to enable it"
                );
                return (None, true);
            }
        }
    }

    let store_id: String;
    let credential_mode;
    let read_write_token;
    if let Some(raw) = get("BLOB_STORE_ID") {
        store_id = raw.strip_prefix("store_").unwrap_or(&raw).to_string();
        credential_mode = BlobCredentialMode::Oidc;
        read_write_token = None;
    } else {
        let Some(token) = get("BLOB_READ_WRITE_TOKEN") else {
            return (None, false);
        };
        // The token embeds the store id as its 4th `_`-delimited segment (the SDK's
        // `parseStoreIdFromReadWriteToken`). Unparseable ⇒ disabled, loudly.
        let Some(parsed) = token.split('_').nth(3).filter(|s| !s.is_empty()) else {
            tracing::error!(
                "BLOB_READ_WRITE_TOKEN is set but its store id is unreadable; the blob flow is disabled. \
                 Expected the provider's vercel_blob_rw_…_<store-id>_… shape, or set BLOB_STORE_ID."
            );
            return (None, false);
        };
        store_id = parsed.to_string();
        credential_mode = BlobCredentialMode::Token;
        read_write_token = Some(token);
    }

    // The store id is interpolated into the read hostname (`blob_provider::read_url`)
    // and parsed into a request header. A stray `/` or `.` in a hand-pasted id is not
    // an injection — the pathname is content-hash-derived and header parsing rejects
    // control characters — but it silently redirects reads to a host that was never
    // the operator's store. Validated at parse time, fail-closed per the misconfig
    // precedent (disabled + loud, and never policy: the knob did not close it).
    if !store_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        tracing::error!(
            "BLOB_STORE_ID (or the id embedded in BLOB_READ_WRITE_TOKEN) is set to \
             {store_id:?}; a store id is [A-Za-z0-9-] only. The blob flow is disabled."
        );
        return (None, false);
    }

    let max_bytes = match lookup("BLOB_MAX_BYTES") {
        None => 64 * 1024 * 1024,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) if n > 0 => n,
            _ => {
                tracing::error!(
                    "BLOB_MAX_BYTES is set but unparseable ({raw}); the blob flow is disabled."
                );
                return (None, false);
            }
        },
    };

    let allowlist = lookup("BLOB_CONTENT_TYPE_ALLOWLIST")
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| {
            vec![
                "image/png".into(),
                "image/jpeg".into(),
                "image/webp".into(),
                "image/svg+xml".into(),
                "image/gif".into(),
                "application/pdf".into(),
            ]
        });
    if allowlist.is_empty() {
        tracing::error!("BLOB_CONTENT_TYPE_ALLOWLIST is set but empty; the blob flow is disabled.");
        return (None, false);
    }

    let single_request_max_bytes = match lookup("BLOB_SINGLE_REQUEST_MAX_BYTES") {
        None => 4 * 1024 * 1024,
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(n) if n > 0 => n,
            _ => {
                tracing::error!(
                    "BLOB_SINGLE_REQUEST_MAX_BYTES is set but unparseable ({raw}); the blob flow is disabled."
                );
                return (None, false);
            }
        },
    };
    // Surface the platform cliff without owning it (B-C5, dispositioned WARN): a larger
    // threshold is legitimate where a proxy admits it; the operator just hears about
    // the cap before a request finds it the hard way.
    if single_request_max_bytes > VERCEL_REQUEST_BODY_CAP_BYTES {
        tracing::warn!(
            "BLOB_SINGLE_REQUEST_MAX_BYTES={single_request_max_bytes} exceeds the platform's \
             ~4.5 MB request-body cap ({VERCEL_REQUEST_BODY_CAP_BYTES}); single-request \
             requests above the cap will be refused by the platform, not by this service"
        );
    }

    (
        Some(BlobConfig {
            store_id,
            read_write_token,
            credential_mode,
            oidc_token_source: std::sync::Arc::new(|| env::var("VERCEL_OIDC_TOKEN").ok()),
            max_bytes,
            allowlist,
            single_request_max_bytes,
        }),
        false,
    )
}

/// Build the Vercel Connect config from env — `Some` only when all four values are
/// present and non-empty. A partial set is treated as unconfigured (the safer
/// default: a `NullBroker` that fails mints loudly, not a half-configured one that
/// fails obscurely at request time).
fn parse_vercel_connect(lookup: impl Fn(&str) -> Option<String>) -> Option<VercelConnectConfig> {
    let get = |k| lookup(k).filter(|s: &String| !s.is_empty());
    Some(VercelConnectConfig {
        access_token: get("VERCEL_CONNECT_ACCESS_TOKEN")?,
        project_id: get("VERCEL_CONNECT_PROJECT_ID")?,
        team_id: get("VERCEL_CONNECT_TEAM_ID")?,
        team_slug: get("VERCEL_CONNECT_TEAM_SLUG")?,
        enforce_attestation_binding: parse_enforce_flag(
            lookup("VERCEL_CONNECT_ENFORCE_ATTESTATION_BINDING").as_deref(),
        ),
    })
}

/// `VERCEL_CONNECT_ENFORCE_ATTESTATION_BINDING`, read so that a mistyped value never quietly means
/// "observe". Unset or empty is off, the documented default. `true`/`1`/`yes`/`on` and
/// `false`/`0`/`no`/`off` are read in any case, trimmed. Anything else is a value someone set
/// meaning *something*, and the safe reading of an unreadable security switch is on: it enforces,
/// and says so.
fn parse_enforce_flag(raw: Option<&str>) -> bool {
    let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return false;
    };
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        _ => {
            tracing::error!(
                value,
                "VERCEL_CONNECT_ENFORCE_ATTESTATION_BINDING is not a recognised boolean; \
                 enforcing the attestation binding"
            );
            true
        }
    }
}

/// Build the Slack link config from env — `Some` only when all FOUR values are present, non-empty,
/// AND the vault key parses (the `parse_vercel_connect` all-or-nothing precedent, extended to
/// T3's required key). A malformed `SLACK_VAULT_ENC_KEY` disables the flow with a loud error
/// rather than booting a link flow whose vault writes would fail at the callback seam.
fn parse_slack_link(lookup: impl Fn(&str) -> Option<String>) -> Option<SlackLinkConfig> {
    let get = |k| lookup(k).filter(|s: &String| !s.is_empty());

    let raw_key = get("SLACK_VAULT_ENC_KEY")?;
    let vault_key = match VaultKey::from_base64(&raw_key) {
        Ok(k) => k,
        Err(e) => {
            tracing::error!(
                "SLACK_VAULT_ENC_KEY is set but invalid ({e}); the Slack link flow is disabled. \
                 Expected 32 bytes, base64 (generate with `openssl rand -base64 32`)."
            );
            return None;
        }
    };

    let client_id = get("SLACK_LINK_CLIENT_ID")?;
    let hmac_secret = get("SLACK_LINK_SECRET")?;
    let public_base_url = get("PUBLIC_BASE_URL")?;

    let fingerprint = vault_key.fingerprint();
    // The value an operator copies into SLACK_VAULT_RETIRED_KEY_FINGERPRINTS when this key is
    // later rotated out, and compares against `kb_slack_grant_vault.key_fingerprint`. Not secret.
    tracing::info!(
        key_fingerprint = %fingerprint,
        "slack vault key fingerprint: {fingerprint}"
    );
    let retired_vault_keys =
        parse_retired_vault_keys(get("SLACK_VAULT_RETIRED_KEY_FINGERPRINTS"), &vault_key);
    let vault_retire_revoke_urls = parse_vault_retire_revoke_urls(get(APPROVED_REVOKE_URLS_VAR));

    Some(SlackLinkConfig {
        client_id,
        hmac_secret,
        public_base_url,
        vault_key,
        retired_vault_keys,
        vault_retire_revoke_urls,
    })
}

/// Parse `SLACK_VAULT_RETIRE_REVOKE_URLS`, failing CLOSED: any malformed entry refuses every vault
/// retirement, here with an error in the log and at the door with a message naming the variable.
/// It does not refuse the boot, because the list serves one admin door and nothing else reads it.
fn parse_vault_retire_revoke_urls(raw: Option<String>) -> ApprovedRevokeUrls {
    let approved = ApprovedRevokeUrls::parse(raw.as_deref().unwrap_or_default());
    if let Some(entry) = approved.malformed_entry() {
        tracing::error!(
            entry,
            "SLACK_VAULT_RETIRE_REVOKE_URLS is invalid; every Slack vault retirement is refused \
             until it is corrected. Expected a comma separated list of https URLs (http only on a \
             loopback host) with no credentials, query or fragment."
        );
    }
    approved
}

/// Parse `SLACK_VAULT_RETIRED_KEY_FINGERPRINTS`, failing SAFE: any malformed entry discards the
/// whole list with an error, rather than disabling the Slack flow or applying half of it.
///
/// A retirement is a remedy, not part of the key. Without it, a row sealed under a retired key is a
/// 500, which is the failure the vault had before retirements existed. With a wrong one, users are
/// offered a re-link that overwrites their grant. So the safe direction is to ignore the list.
fn parse_retired_vault_keys(raw: Option<String>, current: &VaultKey) -> RetiredKeys {
    let Some(raw) = raw else {
        return RetiredKeys::default();
    };
    match RetiredKeys::parse(&raw, current.fingerprint()) {
        Ok(retired) => retired,
        Err(e) => {
            tracing::error!(
                "SLACK_VAULT_RETIRED_KEY_FINGERPRINTS is invalid ({e}); it is ignored, so rows \
                 sealed under a retired key keep answering the mint with a 500. Expected a comma \
                 separated list of 16-hex-character fingerprints, or `unstamped`."
            );
            RetiredKeys::default()
        }
    }
}

/// Every variable whose plaintext value is a standalone credential: hold the string, exercise the
/// capability. Most gate a surface; the vault key decrypts what one of them protects; the salt keys
/// the sensitivity sweep's stored hashes; the edge-proxy marker exempts a request from the edge
/// firewall's per-IP rules. The API never reads the marker, but it is in this process's
/// environment, so it is held here to the same distinctness. The GitHub webhook secret is the key
/// GitHub signs deliveries with, and it is also stored in the GitHub App and the Connect connector.
///
/// | Variable                    | Capability it confers                                          |
/// | --------------------------- | -------------------------------------------------------------- |
/// | `INTERNAL_RECONCILE_SECRET` | call `/internal/saml/reconcile`                                  |
/// | `EMBED_DISPATCH_SECRET`     | call the embed drain crons, the `/api/erasure/drain` byte-delete fence, the `/api/sensitivity/sweep` tick and the `/api/shape/reconcile` drain |
/// | `SLACK_LINK_SECRET`         | ask `/internal/slack/link-state` *"is this principal linked?"*    |
/// | `SLACK_MINT_SECRET`         | mint a token acting as **any linked human, with their full reach**|
/// | `BLOB_READ_WRITE_TOKEN`     | write to the provider blob store                                  |
/// | `SLACK_VAULT_ENC_KEY`       | decrypt **every** vaulted refresh token                           |
/// | `SENSITIVITY_SWEEP_SALT`    | confirm a guessed value against any stored sensitivity fingerprint |
/// | `TEMPER_EDGE_PROXY_SECRET`  | skip the edge firewall's per-IP rate limits on the API's host     |
/// | `GITHUB_WEBHOOK_SECRET`     | sign a body as the GitHub App                                     |
///
/// The order is load-bearing only in that it fixes which pair a multi-way collision reports, so the
/// error is deterministic rather than dependent on iteration order.
///
/// `SLACK_VAULT_ENC_KEY` is in this list even though it is an AEAD key rather than a gate secret,
/// and it is the most dangerous member. `SLACK_LINK_SECRET` and `SLACK_MINT_SECRET` are **shared
/// with the Slack mention agent**, which runs as a separate Vercel deployment; the vault key never
/// leaves temper-api. If the vault key equals either of them, the agent holds the key to every
/// stored grant. And `openssl rand -base64 32` is the documented generator for the vault key
/// (`parse_slack_link` above says so), which makes "generate once, paste everywhere" the exact
/// operator error this guards.
const SHARED_SECRET_VARS: [&str; 10] = [
    "INTERNAL_RECONCILE_SECRET",
    "EMBED_DISPATCH_SECRET",
    "SLACK_LINK_SECRET",
    "SLACK_MINT_SECRET",
    "BLOB_READ_WRITE_TOKEN",
    "SLACK_VAULT_ENC_KEY",
    "TEMPER_MCP_SERVICE_SECRET",
    "SENSITIVITY_SWEEP_SALT",
    "TEMPER_EDGE_PROXY_SECRET",
    "GITHUB_WEBHOOK_SECRET",
];

/// The gate secrets this process reads, each held to `temper_auth::config`'s strength floor.
/// Only the secrets in this arc's scope are refused — the e2e harness's `e2e-mcp-relay-service-
/// credential` constant is excluded from every check by being a *harness* constant, but
/// a production deployment pasting it would now refuse to boot, as it should.
const STRENGTH_CHECKED_SECRETS: [&str; 6] = [
    "TEMPER_MCP_SERVICE_SECRET",
    "INTERNAL_RECONCILE_SECRET",
    "EMBED_DISPATCH_SECRET",
    "SLACK_MINT_SECRET",
    "TEMPER_EDGE_PROXY_SECRET",
    "GITHUB_WEBHOOK_SECRET",
];

fn check_shared_secret_strength(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<(), ConfigError> {
    temper_auth::config::check_shared_secret_strength(lookup, &STRENGTH_CHECKED_SECRETS)?;
    if let Some(salt) = shared_secret(lookup, "SENSITIVITY_SWEEP_SALT") {
        if salt.chars().count() < MIN_SWEEP_SALT_CHARS {
            return Err(ConfigError::WeakSweepSalt);
        }
    }
    Ok(())
}

/// Refuse to boot when two shared secrets hold the same value.
///
/// **This is the value-level twin of a structural check that already exists.**
/// `.github/scripts/audit-signature-secrets.sh` asserts each signature gate reads a distinct config
/// *field* — a property of the source. It is satisfied by two gates reading two differently-named
/// env vars, whatever those vars happen to contain. Nothing looked at the deployed *values*, so an
/// operator wiring a new instance by copy-paste could collapse the privilege split silently: every
/// gate still passes, nothing logs, and the security property the split exists for is simply untrue
/// of that deployment. A test cannot catch it either — a test can only tell two secrets apart in an
/// environment that already has them distinct.
///
/// Checked over the **raw environment**, not over the parsed [`ApiConfig`], and that is deliberate.
/// `parse_slack_link` is all-or-nothing, so a `SLACK_LINK_SECRET` colliding with the mint secret
/// would be invisible to a config-level check whenever some *other* Slack variable happens to be
/// unset. That collision is latent, not absent: it goes live the moment the operator fills in the
/// missing variable, and boot is the last moment anyone is looking. The property being asserted is
/// about the values an operator sets, so the environment is the honest place to assert it.
///
/// Only [`ApiConfig::from_lookup`] runs this, so the in-process test harnesses that build an
/// `ApiConfig` by struct literal are unaffected — correctly, since they are not deployments.
/// The sensitivity sweep's salt has a higher floor than the gate secrets (Q48). A gate secret is
/// guessed online, one request at a time. The salt is attacked offline: any reader of the database
/// holds a matched value beside its stored fingerprint, and can test candidate salts at hash speed.
const MIN_SWEEP_SALT_CHARS: usize = 32;

fn check_secret_distinctness(lookup: impl Fn(&str) -> Option<String>) -> Result<(), ConfigError> {
    // Empty is absent (the `.filter(|s| !s.is_empty())` convention every field above uses). Two
    // unset variables both reading "" are not a collision — they are two disabled endpoints.
    // Comparison is over TRIMMED values (see `shared_secret`): the consumption gates compare
    // against what a holder's PROCESS env contains; two values equal only after trimming are
    // the same secret with whitespace paste skew, and their holders cross-authenticate.
    let present: Vec<(&'static str, String)> = SHARED_SECRET_VARS
        .iter()
        .filter_map(|&name| shared_secret(&lookup, name).map(|v| (name, v)))
        .collect();

    for (i, (a_name, a_value)) in present.iter().enumerate() {
        for (b_name, b_value) in &present[i + 1..] {
            if a_value == b_value {
                return Err(ConfigError::SecretCollision(a_name, b_name));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_enforce_flag_reads_any_spelling_and_fails_closed_on_nonsense() {
        assert!(!super::parse_enforce_flag(None));
        assert!(!super::parse_enforce_flag(Some("")));
        assert!(!super::parse_enforce_flag(Some("  ")));
        for on in ["true", "TRUE", " True ", "1", "yes", "On"] {
            assert!(super::parse_enforce_flag(Some(on)), "{on:?} enforces");
        }
        for off in ["false", "FALSE", "0", "no", " off "] {
            assert!(!super::parse_enforce_flag(Some(off)), "{off:?} observes");
        }
        assert!(
            super::parse_enforce_flag(Some("ture")),
            "an unreadable security switch reads as on"
        );
    }
    use super::*;
    use std::collections::HashMap;

    /// Build a lookup from pairs. Absent keys return None. (The `auth_config::tests` helper,
    /// which this module cannot reach across the `mod` boundary.)
    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    /// The minimum a real instance needs to get past every *other* check in `from_lookup` — so a
    /// failure in these tests is the distinctness check and nothing else.
    fn bootable() -> Vec<(&'static str, &'static str)> {
        vec![
            ("DATABASE_URL", "postgresql://localhost/temper_test"),
            ("AUTH_ISSUER", "https://tenant.auth0.com/"),
            ("JWKS_URL", "https://tenant.auth0.com/.well-known/jwks.json"),
            ("AUTH_AUDIENCE", "https://temperkb.io/api"),
        ]
    }

    /// A distinct value per secret — the correct configuration.
    fn distinct_secrets() -> Vec<(&'static str, String)> {
        SHARED_SECRET_VARS
            .iter()
            .enumerate()
            .map(|(i, &name)| {
                (
                    name,
                    format!("secret-value-number-{i}-long-enough-for-the-salt"),
                )
            })
            .collect()
    }

    fn with_secrets(secrets: &[(&'static str, String)]) -> Vec<(String, String)> {
        bootable()
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .chain(secrets.iter().map(|(k, v)| ((*k).to_string(), v.clone())))
            .collect()
    }

    fn lookup_of(pairs: &[(String, String)]) -> impl Fn(&str) -> Option<String> + '_ {
        let refs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        env(&refs)
    }

    // --- the invariant, over the whole pair space ---

    // FAILS IF: any two shared secrets may hold the same value. Exhaustive over the pairs rather
    // than hand-listing them, so a new entry in SHARED_SECRET_VARS is covered against every
    // incumbent the moment it is added — with no test edit, which is exactly the edit that would
    // be forgotten. (A hand-written pair list is also how you end up asserting the pair you already
    // thought of and none of the ones you didn't.)
    #[test]
    fn every_pair_of_shared_secrets_must_differ() {
        for (i, &a) in SHARED_SECRET_VARS.iter().enumerate() {
            for &b in &SHARED_SECRET_VARS[i + 1..] {
                let mut secrets = distinct_secrets();
                // Collapse b onto a's value — the copy-paste an operator actually makes.
                let a_value = secrets
                    .iter()
                    .find(|(n, _)| *n == a)
                    .map(|(_, v)| v.clone())
                    .expect("a is in SHARED_SECRET_VARS");
                for entry in secrets.iter_mut() {
                    if entry.0 == b {
                        entry.1 = a_value.clone();
                    }
                }

                assert_eq!(
                    check_secret_distinctness(env(&secrets
                        .iter()
                        .map(|(k, v)| (*k, v.as_str()))
                        .collect::<Vec<_>>())),
                    Err(ConfigError::SecretCollision(a, b)),
                    "{a} and {b} were allowed to hold the same value",
                );
            }
        }
    }

    // FAILS IF: the check fires on a correct configuration. The other half of the pair — a guard
    // that rejects everything is not a guard, and this is the assertion that would catch it.
    #[test]
    fn all_distinct_secrets_are_accepted() {
        let secrets = distinct_secrets();
        let pairs: Vec<(&str, &str)> = secrets.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(check_secret_distinctness(env(&pairs)), Ok(()));
    }

    // FAILS IF: absence is read as collision. Two unset secrets both look like "" and are NOT the
    // same credential — they are two disabled endpoints, which is a supported deployment (every
    // e2e harness but one leaves `embed_dispatch_secret: None`).
    #[test]
    fn unset_and_empty_secrets_do_not_collide() {
        assert_eq!(check_secret_distinctness(env(&[])), Ok(()));
        assert_eq!(
            check_secret_distinctness(env(&[
                ("SLACK_LINK_SECRET", ""),
                ("SLACK_MINT_SECRET", ""),
                ("EMBED_DISPATCH_SECRET", ""),
            ])),
            Ok(())
        );
    }

    // FAILS IF: the list is not read from its variable, or a malformed one approves an endpoint or
    // takes the rest of the Slack flow down with it.
    #[test]
    fn the_vault_retire_list_is_read_and_a_malformed_one_closes_only_itself() {
        let link = |list: Option<&'static str>| {
            let mut vars = vec![
                (
                    "SLACK_VAULT_ENC_KEY",
                    "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                ),
                ("SLACK_LINK_CLIENT_ID", "client"),
                ("SLACK_LINK_SECRET", "link-secret"),
                ("PUBLIC_BASE_URL", "https://temper.example"),
            ];
            vars.extend(list.map(|list| (APPROVED_REVOKE_URLS_VAR, list)));
            parse_slack_link(env(&vars))
                .expect("the Slack flow stays configured")
                .vault_retire_revoke_urls
        };
        const LISTED: &str = "https://idp.example.org/oauth/revoke";
        assert_eq!(link(None), ApprovedRevokeUrls::parse(""));
        assert_eq!(link(Some(LISTED)), ApprovedRevokeUrls::parse(LISTED));
        assert_ne!(link(Some(LISTED)), link(None));
        let malformed = link(Some("https://idp.example.org/oauth/revoke,idp.example.org"));
        assert_eq!(malformed.malformed_entry(), Some(2));
    }

    // FAILS IF: only ONE of a colliding pair is set — that is a single secret, not a shared one.

    #[test]
    fn a_lone_secret_never_collides() {
        assert_eq!(
            check_secret_distinctness(env(&[("SLACK_MINT_SECRET", "only-one-set")])),
            Ok(())
        );
    }

    // FAILS IF: two secrets differing only by surrounding whitespace pass the gate.
    // Each consumption gate compares a holder PRESENTATION against the stored value —
    // and a presentation trimmed on one side of the wire means `"X"` and `"X␣"` are
    // the same secret with paste skew: their holders cross-authenticate, which is the
    // exact operator error this gate exists to refuse.
    #[test]
    fn whitespace_skewed_values_are_one_secret() {
        assert_eq!(
            check_secret_distinctness(env(&[
                ("TEMPER_MCP_SERVICE_SECRET", "shared-secret "),
                ("INTERNAL_RECONCILE_SECRET", "shared-secret"),
            ])),
            // The pair's report order is the iteration order of SHARED_SECRET_VARS —
            // the file's own comment pins that as the deterministic property.
            Err(ConfigError::SecretCollision(
                "INTERNAL_RECONCILE_SECRET",
                "TEMPER_MCP_SERVICE_SECRET"
            )),
            "the distinctness gate must compare trimmed values"
        );
        // Whitespace-only is as absent as empty (the e2e harness's None case).
        assert_eq!(
            check_secret_distinctness(env(&[("EMBED_DISPATCH_SECRET", "   ")])),
            Ok(())
        );
    }

    // FAILS IF: a gate secret stored by the API keeps its surrounding whitespace — a
    // trailing newline from `$(cat /run/secrets/…)` would make the stored value differ
    // from the value the other function (which trims at parse) presents, silently
    // failing every presentation of an otherwise-correct secret.
    #[test]
    fn the_mcp_service_secret_is_stored_trimmed_like_its_presentation() {
        assert_eq!(
            shared_secret(
                &env(&[("TEMPER_MCP_SERVICE_SECRET", "  relay-secret\n")]),
                "TEMPER_MCP_SERVICE_SECRET"
            ),
            Some("relay-secret".to_string())
        );
    }

    // FAILS IF: a header-compared shared secret under the length floor boots. The
    // committed test constant is the canonical trip: 16 chars is the smallest value a
    // holder cannot guess, and anything shorter — a paste placeholder most of all —
    // collapses the relay gate into a guessable door the distinctness gate cannot see.
    #[test]
    fn a_short_shared_secret_refuses_to_boot() {
        let pairs = with_secrets(&[("TEMPER_MCP_SERVICE_SECRET", "too-short".to_string())]);
        assert_eq!(
            check_shared_secret_strength(&lookup_of(&pairs)),
            Err(ConfigError::Auth(
                crate::auth_config::AuthConfigError::WeakSharedSecret("TEMPER_MCP_SERVICE_SECRET")
            )),
        );
    }

    // FAILS IF: a short edge-proxy marker boots, or the refusal quotes it. The marker is the
    // value an operator copies into firewall rules by hand, and the one most likely to be pasted
    // short; the boot must say which variable and never what it holds.
    #[test]
    fn a_short_edge_proxy_secret_refuses_to_boot_without_quoting_it() {
        let pairs = with_secrets(&[("TEMPER_EDGE_PROXY_SECRET", "short-marker".to_string())]);
        let err = check_shared_secret_strength(&lookup_of(&pairs)).unwrap_err();
        assert_eq!(
            err,
            ConfigError::Auth(crate::auth_config::AuthConfigError::WeakSharedSecret(
                "TEMPER_EDGE_PROXY_SECRET"
            ))
        );
        let msg = err.to_string();
        assert!(msg.contains("TEMPER_EDGE_PROXY_SECRET"), "{msg}");
        assert!(
            !msg.contains("short-marker"),
            "must NEVER print a secret: {msg}"
        );
    }

    // FAILS IF: the edge-proxy marker may share a value with the relay's service credential.
    // The marker is copied into firewall configuration, where the credential must never be.
    #[test]
    fn an_edge_proxy_secret_equal_to_the_service_secret_refuses_to_boot() {
        let shared = "a-real-32-char-random-value-here";
        assert_eq!(
            check_secret_distinctness(env(&[
                ("TEMPER_MCP_SERVICE_SECRET", shared),
                ("TEMPER_EDGE_PROXY_SECRET", shared),
            ])),
            Err(ConfigError::SecretCollision(
                "TEMPER_MCP_SERVICE_SECRET",
                "TEMPER_EDGE_PROXY_SECRET"
            )),
        );
    }

    // FAILS IF: the floor trips on a correct configuration. The distinctness pair's
    // negative mirror: a guard that refuses everything is not a guard.
    #[test]
    fn strong_or_absent_shared_secrets_boot() {
        assert_eq!(
            check_shared_secret_strength(&lookup_of(&with_secrets(&[]))),
            Ok(()),
            "absent is configured-off, not weak"
        );
        let pairs = with_secrets(&[(
            "TEMPER_MCP_SERVICE_SECRET",
            "a-real-32-char-random-value!".to_string(),
        )]);
        assert_eq!(check_shared_secret_strength(&lookup_of(&pairs)), Ok(()));
    }

    // FAILS IF: a dictionary-length salt boots (Q48). The value is 16+ characters, so it would pass
    // the gate secrets' floor: only the salt's own floor refuses it.
    #[test]
    fn a_salt_under_thirty_two_characters_refuses_to_boot() {
        let pairs = with_secrets(&[(
            "SENSITIVITY_SWEEP_SALT",
            "changemechangeme-salt".to_string(),
        )]);
        assert_eq!(
            check_shared_secret_strength(&lookup_of(&pairs)),
            Err(ConfigError::WeakSweepSalt),
        );
        let pairs = with_secrets(&[(
            "SENSITIVITY_SWEEP_SALT",
            "Zb4qY0m8Vt1kP6sR2wX9nL3cH7jD5fGa".to_string(),
        )]);
        assert_eq!(check_shared_secret_strength(&lookup_of(&pairs)), Ok(()));
    }

    // FAILS IF: a deployment scans without its operator opting in (Q52). Unset, an explicit no and
    // a value the parser does not know all leave the sweep off; only `true` and `1` opt in.
    #[test]
    fn the_sweep_is_off_unless_the_operator_opts_in() {
        let boots = |extra: &[(&'static str, String)]| {
            ApiConfig::from_lookup(lookup_of(&with_secrets(extra)))
                .expect("boots")
                .sensitivity_sweep_enabled
        };
        assert!(!boots(&[]), "unset opted the deployment in");
        for off in ["", "false", "0", "FALSE", "yes", "on", "enabled"] {
            assert!(
                !boots(&[("SENSITIVITY_SWEEP_ENABLED", off.to_string())]),
                "SENSITIVITY_SWEEP_ENABLED={off:?} opted the deployment in"
            );
        }
        for on in ["true", "1", "TRUE", " true "] {
            assert!(
                boots(&[("SENSITIVITY_SWEEP_ENABLED", on.to_string())]),
                "SENSITIVITY_SWEEP_ENABLED={on:?} did not opt the deployment in"
            );
        }
    }

    // FAILS IF: a config dump prints the salt. Presence survives, the value does not.
    #[test]
    fn the_config_debug_redacts_the_salt() {
        let salt = "Zb4qY0m8Vt1kP6sR2wX9nL3cH7jD5fGa";
        let pairs = with_secrets(&[("SENSITIVITY_SWEEP_SALT", salt.to_string())]);
        let config = ApiConfig::from_lookup(lookup_of(&pairs)).expect("boots");
        let dump = format!("{config:?}");
        // Neither message prints the dump: on failure it would carry the very value tested for.
        assert!(!dump.contains(salt), "the salt is in the config dump");
        assert!(
            dump.contains(r#"sensitivity_sweep_salt: Some("redacted")"#),
            "the config dump does not report the salt as present and redacted"
        );
    }

    // FAILS IF: the GitHub webhook secret is not read, or a config dump prints it.
    #[test]
    fn the_github_webhook_secret_is_read_and_redacted() {
        let secret = "the-github-apps-webhook-secret-for-this-test";
        let pairs = with_secrets(&[("GITHUB_WEBHOOK_SECRET", secret.to_string())]);
        let config = ApiConfig::from_lookup(lookup_of(&pairs)).expect("boots");
        assert_eq!(config.github_webhook_secret.as_deref(), Some(secret));
        let dump = format!("{config:?}");
        assert!(!dump.contains(secret), "the secret is in the config dump");
        assert!(
            dump.contains(r#"github_webhook_secret: Some("redacted")"#),
            "the config dump does not report the secret as present and redacted"
        );

        let unset = ApiConfig::from_lookup(lookup_of(&with_secrets(&[]))).expect("boots");
        assert_eq!(unset.github_webhook_secret, None);
    }

    // FAILS IF: a short GitHub webhook secret boots, or the refusal quotes it. Unset, it boots
    // (the test above): the floor applies only to a value that is set.
    #[test]
    fn a_short_github_webhook_secret_refuses_to_boot_without_quoting_it() {
        let pairs = with_secrets(&[("GITHUB_WEBHOOK_SECRET", "changeme".to_string())]);
        let err = check_shared_secret_strength(&lookup_of(&pairs)).unwrap_err();
        assert_eq!(
            err,
            ConfigError::Auth(crate::auth_config::AuthConfigError::WeakSharedSecret(
                "GITHUB_WEBHOOK_SECRET"
            ))
        );
        assert!(
            !err.to_string().contains("changeme"),
            "must NEVER print a secret: {err}"
        );
    }

    // FAILS IF: the pin's host is read with surrounding whitespace, in mixed case, or with a port
    // the request side strips, or a blank value counts as configured.
    #[test]
    fn the_cron_host_is_the_deployment_url_vercel_exposes() {
        assert_eq!(
            parse_cron_host(env(&[(
                "VERCEL_URL",
                " Temper-Cloud-a1b2c3d4e-team.vercel.app "
            )])),
            Some("temper-cloud-a1b2c3d4e-team.vercel.app".to_string())
        );
        assert_eq!(
            parse_cron_host(env(&[("VERCEL_URL", "localhost:3000")])),
            Some("localhost".to_string())
        );
        assert_eq!(parse_cron_host(env(&[("VERCEL_URL", "  ")])), None);
        assert_eq!(parse_cron_host(env(&[])), None);
    }

    // FAILS IF: from_lookup stops reading VERCEL_URL into the pin. The parser has its own test;
    // this one is the wiring, without which every door test stays green and no deployment is pinned.
    #[test]
    fn the_boot_config_carries_the_cron_host() {
        let pairs = with_secrets(&[(
            "VERCEL_URL",
            "temper-cloud-a1b2c3d4e-team.vercel.app".to_string(),
        )]);
        let config = ApiConfig::from_lookup(lookup_of(&pairs)).expect("boots");
        assert_eq!(
            config.cron_host.as_deref(),
            Some("temper-cloud-a1b2c3d4e-team.vercel.app")
        );
    }

    // FAILS IF: the salt can equal the cron bearer (Q44). Named, rather than left to the exhaustive
    // pair test, because that test iterates SHARED_SECRET_VARS and stays green when the salt is
    // removed from it.
    #[test]
    fn a_salt_equal_to_the_dispatch_secret_refuses_to_boot() {
        let shared = "Zb4qY0m8Vt1kP6sR2wX9nL3cH7jD5fGa".to_string();
        let pairs = with_secrets(&[
            ("EMBED_DISPATCH_SECRET", shared.clone()),
            ("SENSITIVITY_SWEEP_SALT", shared),
        ]);
        assert!(matches!(
            check_secret_distinctness(lookup_of(&pairs)),
            Err(ConfigError::SecretCollision(_, "SENSITIVITY_SWEEP_SALT"))
        ));
    }
    //
    // The sibling assertion on the auth-identity errors
    // (`temper_auth::config::tests::errors_name_the_variable_and_never_print_values`) carries the same
    // obligation for a URL. Here the leaked value would be an actual credential, and the boot
    // failure is loud by design — panicked straight to the deployment log by all four entrypoints
    // (`api/axum.rs`, `api/mcp.rs`, `api/internal.rs`, `temper-api/src/main.rs`, each
    // `unwrap_or_else(|e| panic!("refusing to start: {e}"))`), which is precisely a log sink the
    // ApiConfig `Debug` impl above goes to some length to keep secrets out of.
    //
    // The collided pair is deliberately the two vars the message's *prose* never mentions, so this
    // asserts the `{0}`/`{1}` interpolation and cannot be satisfied by the fixed explanatory text.
    #[test]
    fn a_collision_error_names_both_variables_and_never_the_value() {
        let leaked = "s3cret-shared-by-copy-paste";
        let err = check_secret_distinctness(env(&[
            ("INTERNAL_RECONCILE_SECRET", leaked),
            ("EMBED_DISPATCH_SECRET", leaked),
        ]))
        .unwrap_err();
        let msg = err.to_string();

        assert!(
            msg.contains("INTERNAL_RECONCILE_SECRET"),
            "must name the offending var: {msg}"
        );
        assert!(
            msg.contains("EMBED_DISPATCH_SECRET"),
            "must name the relation's other side: {msg}"
        );
        assert!(!msg.contains(leaked), "must NEVER print a secret: {msg}");
    }

    // --- and that it is actually WIRED into the boot path ---
    //
    // The three above test a pure function; these two prove `from_lookup` calls it. A correct
    // predicate nothing invokes is the failure mode that motivated this task in the first place.

    // FAILS IF: `from_lookup` builds a config for a deployment whose privilege split has collapsed.
    #[test]
    fn from_lookup_refuses_a_deployment_with_colliding_secrets() {
        let mut secrets = distinct_secrets();
        for entry in secrets.iter_mut() {
            if entry.0 == "SLACK_MINT_SECRET" {
                entry.1 = "shared-by-copy-paste".to_string();
            }
            if entry.0 == "SLACK_LINK_SECRET" {
                entry.1 = "shared-by-copy-paste".to_string();
            }
        }
        let pairs = with_secrets(&secrets);

        assert_eq!(
            ApiConfig::from_lookup(lookup_of(&pairs)).map(|_| ()),
            Err(ConfigError::SecretCollision(
                "SLACK_LINK_SECRET",
                "SLACK_MINT_SECRET"
            )),
        );
    }

    // FAILS IF: the check turned a correctly-configured deployment into a boot failure.
    #[test]
    fn from_lookup_accepts_a_deployment_with_distinct_secrets() {
        let pairs = with_secrets(&distinct_secrets());
        assert!(ApiConfig::from_lookup(lookup_of(&pairs)).is_ok());
    }

    // ------------------------------------------------------------------
    // Blob config (spec: binary blobs — D7/D9; the handoff RULE said the cap
    // and allowlist come from plan numbers, never assumed).
    // ------------------------------------------------------------------

    fn blob_pairs(extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut pairs = with_secrets(&distinct_secrets());
        for (k, v) in extra {
            pairs.push(((*k).to_string(), (*v).to_string()));
        }
        pairs
    }

    /// The grounded token shape: the SDK reads the store id as `token.split('_')[3]`,
    /// so segment 4 is the store id, verbatim.
    fn fake_rw_token() -> String {
        "vercel_blob_rw_store-id-abc_RANDOMSEGMENT_SIGNATURE".to_string()
    }

    // FAILS IF: blob endpoints appear (or half-appear) on a deployment that has no
    // provider credential — absent must mean absent, not broken.
    #[test]
    fn blob_config_is_none_without_any_credential() {
        let cfg = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[]))).unwrap();
        assert!(cfg.blob.is_none());
    }

    // FAILS IF: OIDC-first resolution is not OIDC-first, or the `store_` prefix
    // the provider API must NOT see leaks into the bare store id.
    #[test]
    fn blob_store_id_selects_oidc_and_strips_the_store_prefix() {
        let cfg = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[
            ("BLOB_STORE_ID", "store_abc123"),
            ("BLOB_READ_WRITE_TOKEN", &fake_rw_token()),
        ])))
        .unwrap()
        .blob
        .unwrap();
        assert_eq!(cfg.credential_mode, BlobCredentialMode::Oidc);
        assert_eq!(cfg.store_id, "abc123");
        assert!(cfg.read_write_token.is_none());
    }

    // FAILS IF: the token fallback does not carry the store id the read host and
    // the store-id header both need.
    #[test]
    fn blob_rw_token_falls_back_and_parses_the_store_id() {
        let cfg = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[(
            "BLOB_READ_WRITE_TOKEN",
            &fake_rw_token(),
        )])))
        .unwrap()
        .blob
        .unwrap();
        assert_eq!(cfg.credential_mode, BlobCredentialMode::Token);
        assert_eq!(cfg.store_id, "store-id-abc");
    }

    // FAILS IF: an unparseable token half-configures the flow instead of
    // disabling it loudly (the parse_slack_link precedent).
    #[test]
    fn blob_unparseable_rw_token_disables_the_flow() {
        let cfg = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[(
            "BLOB_READ_WRITE_TOKEN",
            "no-store-id-inside",
        )])))
        .unwrap();
        assert!(cfg.blob.is_none());
    }

    // FAILS IF: a store id with characters the read hostname cannot mean
    // half-configures the flow — the id interpolates into the read host, so a stray
    // character silently redirects reads to a host that was never the operator's
    // store (B-S3, final-pass review). Fail closed, loudly — and never as policy:
    // the knob did not close this door.
    #[test]
    fn blob_store_id_with_bad_characters_disables_the_flow() {
        let by_store_id = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[(
            "BLOB_STORE_ID",
            "store_abc.123/x",
        )])))
        .unwrap();
        assert!(by_store_id.blob.is_none());
        assert!(!by_store_id.blob_disabled_by_policy);

        // The same bad id arriving embedded in the token is refused the same way.
        let by_token = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[(
            "BLOB_READ_WRITE_TOKEN",
            "vercel_blob_rw_bad~id_nestedtail",
        )])))
        .unwrap();
        assert!(by_token.blob.is_none());
        assert!(!by_token.blob_disabled_by_policy);
    }

    // FAILS IF: the explicit opt-out does not close the flow — credentials in the
    // environment are not a veto over an operator's decision to keep the doors shut
    // (2026-09-03 posture ruling). The closed state must carry the policy flag so the
    // refusal names BLOB_ENABLED, never the credential vocabulary.
    #[test]
    fn blob_enabled_false_closes_the_flow_despite_credentials() {
        let cfg = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[
            ("BLOB_STORE_ID", "store_abc123"),
            ("BLOB_ENABLED", "false"),
        ])))
        .unwrap();
        assert!(cfg.blob.is_none());
        assert!(cfg.blob_disabled_by_policy);
    }

    // FAILS IF: an unrecognized BLOB_ENABLED value half-exists — fail closed, loudly,
    // and still as policy: the knob is what stands in the door.
    #[test]
    fn blob_enabled_unrecognized_value_fails_closed_as_policy() {
        let cfg = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[
            ("BLOB_STORE_ID", "store_abc123"),
            ("BLOB_ENABLED", "maybe"),
        ])))
        .unwrap();
        assert!(cfg.blob.is_none());
        assert!(cfg.blob_disabled_by_policy);
    }

    // FAILS IF: the policy flag leaks beyond the knob — absent credentials are
    // unconfigured, not policy; misconfigured credentials (the unparseable token) are
    // likewise never policy; an explicit true is consent, not a posture of its own.
    #[test]
    fn blob_policy_flag_is_off_unless_the_knob_closed_it() {
        let absent = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[]))).unwrap();
        assert!(absent.blob.is_none());
        assert!(!absent.blob_disabled_by_policy);

        let misconfigured = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[(
            "BLOB_READ_WRITE_TOKEN",
            "no-store-id-inside",
        )])))
        .unwrap();
        assert!(!misconfigured.blob_disabled_by_policy);

        let explicit_on = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[
            ("BLOB_STORE_ID", "store_abc123"),
            ("BLOB_ENABLED", "true"),
        ])))
        .unwrap();
        assert!(explicit_on.blob.is_some());
        assert!(!explicit_on.blob_disabled_by_policy);
    }

    // FAILS IF: the D9 vocabulary drifts from the ruled values — cap 64 MB (the memory
    // posture ruled 2026-09-24: ~1.2× per concurrent finalize against the 3009 MB
    // function), the spec's six content types, and a single-request threshold under the
    // platform's hard 4.5 MB request-body cap.
    #[test]
    fn blob_defaults_are_the_plan_pulled_values() {
        let cfg =
            ApiConfig::from_lookup(lookup_of(&blob_pairs(&[("BLOB_STORE_ID", "store_abc123")])))
                .unwrap()
                .blob
                .unwrap();
        assert_eq!(cfg.max_bytes, 64 * 1024 * 1024);
        assert_eq!(
            cfg.allowlist,
            vec![
                "image/png".to_string(),
                "image/jpeg".to_string(),
                "image/webp".to_string(),
                "image/svg+xml".to_string(),
                "image/gif".to_string(),
                "application/pdf".to_string(),
            ]
        );
        assert!(cfg.single_request_max_bytes <= VERCEL_REQUEST_BODY_CAP_BYTES);
    }

    // FAILS IF: the vocabulary is not configuration — D7 says the cap and the
    // segmentation threshold are config, not code.
    #[test]
    fn blob_custom_cap_allowlist_and_threshold_parse() {
        let cfg = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[
            ("BLOB_STORE_ID", "store_abc123"),
            ("BLOB_MAX_BYTES", "1048576"),
            ("BLOB_CONTENT_TYPE_ALLOWLIST", "image/png, application/pdf"),
            ("BLOB_SINGLE_REQUEST_MAX_BYTES", "524288"),
        ])))
        .unwrap()
        .blob
        .unwrap();
        assert_eq!(cfg.max_bytes, 1_048_576);
        assert_eq!(
            cfg.allowlist,
            vec!["image/png".to_string(), "application/pdf".to_string()]
        );
        assert_eq!(cfg.single_request_max_bytes, 524_288);
    }

    // FAILS IF: a malformed cap half-exists — the D9 refusal must teach from a
    // vocabulary that is either whole or absent.
    #[test]
    fn blob_malformed_cap_disables_the_flow() {
        let cfg = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[
            ("BLOB_STORE_ID", "store_abc123"),
            ("BLOB_MAX_BYTES", "huge"),
        ])))
        .unwrap();
        assert!(cfg.blob.is_none());
    }

    // FAILS IF: the OIDC token is captured at boot — the provider's token rotates,
    // and a cached one outlives itself; the source must be consulted per call.
    #[test]
    fn bearer_token_reads_the_oidc_source_per_call() {
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = counter.clone();
        let cfg = BlobConfig {
            store_id: "abc123".into(),
            read_write_token: None,
            credential_mode: BlobCredentialMode::Oidc,
            oidc_token_source: std::sync::Arc::new(move || {
                let n = c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(format!("token-{n}"))
            }),
            max_bytes: 1,
            allowlist: vec!["image/png".into()],
            single_request_max_bytes: 1,
        };
        assert_eq!(cfg.bearer_token().unwrap(), "token-0");
        assert_eq!(cfg.bearer_token().unwrap(), "token-1");
    }

    // FAILS IF: a blank OIDC token (the rotation window) silently falls through —
    // the caller must see a refusal that names what is misconfigured.
    #[test]
    fn bearer_token_refuses_clearly_when_oidc_is_absent() {
        let cfg = BlobConfig {
            store_id: "abc123".into(),
            read_write_token: None,
            credential_mode: BlobCredentialMode::Oidc,
            oidc_token_source: std::sync::Arc::new(|| Some("  ".into())),
            max_bytes: 1,
            allowlist: vec!["image/png".into()],
            single_request_max_bytes: 1,
        };
        let err = cfg.bearer_token().unwrap_err().to_string();
        assert!(err.contains("VERCEL_OIDC_TOKEN"), "{err}");
    }

    // FAILS IF: token-mode auth loses the static token it was configured with.
    #[test]
    fn bearer_token_serves_the_static_token_under_token_mode() {
        let cfg = BlobConfig {
            store_id: "abc123".into(),
            read_write_token: Some("static-token".into()),
            credential_mode: BlobCredentialMode::Token,
            oidc_token_source: std::sync::Arc::new(|| None),
            max_bytes: 1,
            allowlist: vec!["image/png".into()],
            single_request_max_bytes: 1,
        };
        assert_eq!(cfg.bearer_token().unwrap(), "static-token");
    }

    // FAILS IF: the redacting Debug regressed to a derive — a provider credential
    // would print verbatim wherever ApiConfig is formatted.
    #[test]
    fn blob_config_debug_redacts_the_token_and_preserves_presence() {
        let cfg = ApiConfig::from_lookup(lookup_of(&blob_pairs(&[(
            "BLOB_READ_WRITE_TOKEN",
            &fake_rw_token(),
        )])))
        .unwrap();
        let printed = format!("{cfg:?}");
        assert!(!printed.contains("vercel_blob_rw"), "{printed}");
        assert!(printed.contains("redacted"), "{printed}");
    }
}
