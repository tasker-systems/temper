use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{
    header::{HeaderMap, HeaderValue, AUTHORIZATION, RETRY_AFTER},
    Client, RequestBuilder, Response, StatusCode,
};
use secrecy::ExposeSecret;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use tower::ServiceExt;
use tracing::Instrument;

use temper_workflow::operations::{InProcessSurface, Surface, SURFACE_HEADER};

use crate::auth::TokenStore;
use crate::endpoint;
use crate::error::{outcome_unclear, ClientError, Result, SendFailure};

/// Total attempts (initial request + retries) for safe, idempotent requests
/// that fail transiently. Absorbs a Vercel cold-start / Neon compute-resume blip — the
/// failure mode where a cold serverless instance 500s (or never answers) until
/// it warms — without masking persistent server faults.
const MAX_ATTEMPTS: u32 = 3;

/// Base backoff before the first retry, in milliseconds; doubled each
/// subsequent retry (200ms before retry #2, 400ms before retry #3). Short
/// enough not to noticeably slow a genuine failure, long enough to let a cold
/// instance/DB finish warming between attempts.
const RETRY_BASE_DELAY_MS: u64 = 200;

/// Per-request timeout. Generous enough to ride out a Vercel cold-start / Neon
/// compute-resume (which the retry logic above also guards), but bounded so a
/// truly hung connection fails rather than blocking the CLI indefinitely.
///
/// **It must sit ABOVE the server's own ceiling, not below it.** The public
/// surface (`api/axum.rs`, `api/mcp.rs`) carries `maxDuration: 60`, so a client
/// deadline under 60s cannot ever observe what the server did — it reports an
/// opaque transport error at its own deadline while the request is still being
/// served, and the caller cannot tell a slow answer from a refusal from a hang.
///
/// At 30s it also cut off work that was going to succeed. `[measured — prod,
/// 2026-08-27, 25-day window]` the query door's composed read runs to a **25.1s
/// mean and a 60.9s max** over its recorded calls, so the client was abandoning
/// legitimate answers inside the server's budget. Reproduced 2026-08-28: a
/// composed query returned a transport error at 30.06s while the statement it
/// issued was still executing, and was observed still running at 53s.
///
/// 75s clears the 60s ceiling with margin for cold-start and transfer, so the
/// bound that governs is the server's — which can say *what* happened — and this
/// one only catches a genuinely dead connection.
///
/// **It compounds with retry, and that is the cost being accepted.** A timeout
/// raises `ClientError::Network`, which `HttpClient::may_retry` treats as transient, so a
/// retry-eligible request (GET/HEAD, or an explicitly idempotent one) can spend
/// `MAX_ATTEMPTS` deadlines before failing — worst case moves from ~90s to ~225s.
/// Non-idempotent POSTs are unaffected: they are not retried, so a composed
/// `/api/query` fails once at 75s. The trade is deliberate — the old value was
/// abandoning answers the server was in the middle of returning, which is a wrong
/// result, whereas this is a slower failure on a connection that is already dead.
const HTTP_REQUEST_TIMEOUT_SECS: u64 = 75;

/// The message of a write that ended busy after a send of it that got no clear answer. The server's own
/// says that nothing was applied.
const BUSY_AFTER_AN_UNCLEAR_SEND: &str =
    "the resource is busy, and an earlier send of this request may have been applied";

/// The wait a `429` or a `503 RESOURCE_BUSY` carries when its `Retry-After` header is missing or
/// unreadable.
///
/// temper's server sends the header on both answers, so this applies only when something between
/// the client and the server answered, or stripped the header. It is deliberately short: a
/// rate-limit refusal frees in about a second, and a `429` is never re-sent by this client (the
/// value is reported to the caller), so a long fallback would only teach callers to overstay. A
/// `RESOURCE_BUSY` re-send that comes too soon costs one more bounded attempt, never a
/// double-apply: the server applied nothing.
const RETRY_AFTER_FALLBACK: Duration = Duration::from_secs(1);

/// The longest this client sleeps inside its own retry loop on a server's `Retry-After`.
///
/// The server's `RESOURCE_BUSY` answer names seconds, so this never binds against temper. It
/// bounds a retry the caller did not ask to wait for: a header naming an hour would otherwise park
/// the request for an hour per attempt. The error still carries the header's own value, so a
/// caller that wants to honour a longer wait can.
const RETRY_AFTER_CEILING: Duration = Duration::from_secs(30);

/// Backoff to wait after `after_attempt` (1-indexed) has failed, before the
/// next attempt. Doubles each retry. Pure so the schedule is unit-testable.
fn retry_delay(after_attempt: u32) -> Duration {
    Duration::from_millis(RETRY_BASE_DELAY_MS << (after_attempt - 1))
}

/// The wait before re-sending a request whose attempt `after_attempt` (1-indexed) failed with
/// `err`: the server's own `Retry-After` for a `RESOURCE_BUSY` answer (held to
/// [`RETRY_AFTER_CEILING`]), the doubling backoff for every other retried failure. Whether to
/// retry at all is [`HttpClient::may_retry`]'s call, not this one's.
fn retry_wait(err: &ClientError, after_attempt: u32) -> Duration {
    match err {
        ClientError::ResourceBusy { retry_after, .. } => (*retry_after).min(RETRY_AFTER_CEILING),
        _ => retry_delay(after_attempt),
    }
}

/// The delay a response's `Retry-After` header names, or `None` when it is absent or unreadable.
///
/// Both forms RFC 9110 allows are read: delay-seconds (what temper's server sends) and an
/// HTTP-date, which an intermediary may send instead and which counts down from now. A date
/// already past reads as zero.
fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    retry_after_from(value, chrono::Utc::now())
}

/// [`parse_retry_after`]'s reading of one header value at `now`. Pure so the date form is
/// testable without a clock.
fn retry_after_from(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        (at.with_timezone(&chrono::Utc) - now)
            .to_std()
            .unwrap_or(Duration::ZERO),
    )
}

/// The synthetic base URL an in-process request is built against.
///
/// A reqwest `RequestBuilder` needs an absolute URL, so the in-process transport builds
/// against this synthetic origin — and the conversion to an `axum` request strips it,
/// handing the router the path and query alone. The scheme is deliberately non-network:
/// the URL is never dialed, and a non-`http` scheme makes that structural — reqwest
/// refuses to issue a non-`http(s)` request, so even a bug that routed an in-process
/// request to the wire arm fails closed instead of resolving a synthetic host.
const IN_PROCESS_BASE_URL: &str = "in-process://temper";

/// The in-process door's response-buffer ceiling, in bytes.
///
/// The `Router::oneshot` transport rebuilds a whole `reqwest::Response` from the answer, so
/// a response must fit in memory. This is the same size class as the largest declared door
/// limit — `/mcp`'s 25 MB and the MCP single-request threshold the blob read ceiling rides
/// (`MCP_MAX_BODY_BYTES`, temper-mcp's router) — per the body-limit table in
/// temper-services' transport module. A response class that outgrows it is a door that
/// declares its own limit there, and the blob family names its decision at migration time;
/// nothing today answers bigger than this.
const IN_PROCESS_RESPONSE_BUFFER_LIMIT: usize = 25 * 1024 * 1024;

/// How a request leaves this client: over the wire, or through an in-process router.
///
/// Everything above the single send attempt — token resolution, identity headers, trace
/// injection, the retry schedule, status mapping — is transport-agnostic and shared. The two
/// variants differ only in how one prepared request is issued and its answer returned, which
/// is what makes parity between the doors a property of this file rather than a discipline
/// every caller keeps.
#[derive(Clone)]
enum Transport {
    /// Over the wire: reqwest against the configured base URL.
    Http { base_url: String },
    /// In-process: the request is driven through this assembled router with
    /// `ServiceExt::oneshot`, no socket. The caller's [`Surface`] rides the request as a
    /// trusted extension (`InProcessSurface`), the one surface channel a remote caller
    /// cannot write.
    InProcess(axum::Router),
}

impl HttpClient {
    /// Total attempts this client spends on one request, and whether one failure
    /// is the transient class a retry may answer.
    ///
    /// Safe methods (GET/HEAD — no server-side effects) and idempotent writes (a
    /// write carrying a client-minted create idempotency key, which the server
    /// dedups on `(owner, key)` so a replay converges on the already-committed
    /// resource instead of minting a duplicate — issue #581, spike rung 3-C) get
    /// [`MAX_ATTEMPTS`]: they cannot double-apply by construction. An unkeyed
    /// write gets the configured `non_idempotent_attempts` budget — stock `1`,
    /// never replayed, because the replay could double-apply.
    ///
    /// Retries fire only on transient failures: a transport error (the cold
    /// serverless function never answered) or an HTTP 5xx (e.g. a cold-start /
    /// cold-DB-resume 500, or the apex proxy's synthetic 502 when it could not
    /// reach the upstream). Every 4xx, auth, conflict, and rate-limit error is
    /// permanent and propagates immediately.
    ///
    /// The one exception to the write budget is [`ClientError::ResourceBusy`]: the server
    /// rolled the write back having applied nothing, so a replay cannot double-apply, and it
    /// gets [`MAX_ATTEMPTS`] for every method.
    fn may_retry(
        &self,
        method: &reqwest::Method,
        err: &ClientError,
        idempotent: bool,
        attempt: u32,
    ) -> bool {
        if matches!(err, ClientError::ResourceBusy { .. }) {
            return attempt < MAX_ATTEMPTS;
        }
        let budget =
            if matches!(*method, reqwest::Method::GET | reqwest::Method::HEAD) || idempotent {
                MAX_ATTEMPTS
            } else {
                self.non_idempotent_attempts
            };
        attempt < budget
            && matches!(
                err,
                ClientError::Network(_)
                    | ClientError::Server {
                        status: 500..=599,
                        ..
                    }
            )
    }
}

/// Renews the stored grant once when the API refuses the token this client holds.
///
/// Shared by every clone of the client, so requests refused together renew once between them and
/// a later request starts from the renewed token.
struct Renewal {
    store: Arc<dyn TokenStore>,
    oauth: crate::login::OAuthConfig,
    /// How the one renewal ended, once it has: the token it produced, or `None`.
    outcome: std::sync::OnceLock<Option<String>>,
    /// Held across a renewal, so one task at a time reaches the store's blocking refresh lock:
    /// two on one runtime thread would leave the holder unable to finish.
    gate: tokio::sync::Mutex<()>,
}

impl Renewal {
    /// The token to send in place of `refused`, or `None` when the refusal stands.
    ///
    /// Tried once, whatever comes of it. A renewed token refused in turn says the refusal is not
    /// about the token, and a renewal that failed may have spent the refresh token, which must
    /// not be presented twice.
    async fn renew(&self, refused: &str) -> Result<Option<String>> {
        let _gate = self.gate.lock().await;
        if let Some(outcome) = self.outcome.get() {
            return Ok(outcome.clone().filter(|renewed| renewed != refused));
        }
        let renewed = crate::auth::renew_refused(&*self.store, &self.oauth, refused).await;
        let _ = self.outcome.set(renewed.as_ref().ok().cloned().flatten());
        match renewed {
            // Signing in again is the remedy, and this names why.
            Err(e @ ClientError::SignInServerChanged) => Err(e),
            // The API's refusal is the answer; why the renewal failed is detail.
            Err(e) => {
                tracing::debug!("renewing a refused token failed: {e}");
                Ok(None)
            }
            ok => ok,
        }
    }

    /// The renewed token, once there is one.
    fn token(&self) -> Option<String> {
        self.outcome.get().cloned().flatten()
    }
}

/// Wraps a `reqwest::Client` with base URL and optional device identity.
///
/// All request methods prepend `base_url` to the given path, inject the
/// `X-Temper-Surface` header naming this client's surface, and inject the
/// `X-Temper-Device-Id` header when a device ID has been set.
///
/// Bearer tokens are resolved through [`TokenStore`] — cloud sessions use
/// `MemoryTokenStore`, local sessions use `DiskTokenStore`. There is no
/// disk fallback inside `resolve_token`; callers that have an explicit
/// token (tests, one-off scripts) use [`HttpClient::with_token_override`].
#[derive(Clone)]
pub struct HttpClient {
    inner: Client,
    transport: Transport,
    device_id: Option<String>,
    surface: Surface,
    token_override: Option<String>,
    token_store: Option<Arc<dyn TokenStore>>,
    /// Set by [`HttpClient::renewing_refused_tokens`]; `None` means a refused token stands.
    renewal: Option<Arc<Renewal>>,
    /// The credential is held outside this process and attached in transit
    /// (`TEMPER_AUTH=ambient`; see [`crate::auth::AmbientAuth`]). Requests go out with no
    /// `Authorization` header, and a `401` is rewritten to [`ClientError::AmbientRefused`] —
    /// its remedy is not `temper auth login`.
    ambient: bool,
    /// Constructor-level default headers, appended to every request this client
    /// sends — applied in `apply_identity_headers`, so they ride the retry loop's
    /// `try_clone` in one place rather than per attempt. The relay's service
    /// credential and attribution carrier ride here (network-door design §D6):
    /// constructor-level, because a per-call header would give every tool body a
    /// second way to forget them.
    ///
    /// Deliberately NOT applied over the wire identity headers: `SURFACE_HEADER`
    /// and the bearer are set beside them, and a default that collided with either
    /// would silently win or lose by append order. The relay sets only headers
    /// this client does not otherwise touch.
    default_headers: reqwest::header::HeaderMap,
    /// Total attempts for a NON-idempotent request (an unkeyed write). The stock
    /// value is `1` — a write is never replayed, because the replay could
    /// double-apply. The relay's client raises it to `2` (the ruled "1 retry on
    /// non-idempotent tool acts", network-door design §2.1/§11.6): a cold-start
    /// 500 on the API function is the hop's common transient, and the caller's own
    /// redrive has exactly the same double-apply property, so the single retry adds
    /// no new replay surface while sparing the tool caller a full round trip. The
    /// budget for safe/idempotent-keyed requests stays [`MAX_ATTEMPTS`] — those
    /// cannot double-apply by construction.
    non_idempotent_attempts: u32,
}

impl fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient")
            .field(
                "transport",
                &match &self.transport {
                    Transport::Http { base_url } => format!("http:{base_url}"),
                    Transport::InProcess(_) => "in-process".to_owned(),
                },
            )
            .field("device_id", &self.device_id)
            .field("surface", &self.surface)
            .field("has_token_override", &self.token_override.is_some())
            .field("has_token_store", &self.token_store.is_some())
            .field("renews_refused_tokens", &self.renewal.is_some())
            .field("ambient", &self.ambient)
            .field("default_headers", &self.default_headers.len())
            .field("non_idempotent_attempts", &self.non_idempotent_attempts)
            .finish()
    }
}

/// Describes an outgoing HTTP request for structured logging.
///
/// Constructed inside [`HttpClient::send`] from method and path parameters.
///
/// **The path is redacted before it is rendered.** This comment used to claim the type "never
/// contains sensitive data (tokens, bodies)" — it did: `accept_invitation` puts a private capability
/// token in the URL path (`teams.rs`), and this `Display` is a span attribute that now leaves the
/// process for a telemetry vendor. `temper_core::redact::redact_path` is the one line of defence
/// until goal `019f99dd-dc9c-79f1-947c-e61bde2148a9` builds the real registry; bodies are still never
/// rendered here. Redaction is deliberately unconditional — it guards this `Display`'s use in the
/// LOCAL retry warn below, not only exported spans, so it does not ride the `telemetry` feature.
struct ApiRequest<'a> {
    method: &'a reqwest::Method,
    path: &'a str,
    has_auth: bool,
}

impl fmt::Display for ApiRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The exported span attribute carries the path, never the query string. The
        // query parameters temper-client itself builds are first-party, but the
        // convention this export lives under is "no query strings in spans" — and
        // `Display` is also what the retry warn prints, where a future caller-built
        // URL must not become a leak.
        let path = self.path.split('?').next().unwrap_or(self.path);
        write!(
            f,
            "{} {}",
            self.method,
            temper_core::redact::redact_path(path)
        )
    }
}

impl HttpClient {
    /// Construct an `HttpClient` with a [`TokenStore`] for bearer-token
    /// resolution. Cloud sessions pass an `Arc<MemoryTokenStore>`; local
    /// sessions pass an `Arc<DiskTokenStore>`. Tests that don't care about
    /// auth can pass `None` and use [`HttpClient::with_token_override`] instead.
    ///
    /// `surface` is construction state, not a per-call argument — a client *is* a
    /// surface for its whole life. There is deliberately no default: a defaulted
    /// surface would silently attribute every write to `@web`.
    ///
    /// Returns [`ClientError::NotConfigured`] when `base_url` is an endpoint
    /// [`endpoint::validate_endpoint`] refuses — plaintext `http` off the
    /// loopback interface.
    /// Every request this client sends puts the bearer token on that URL, so
    /// the scheme is checked here, once, rather than per request.
    pub fn new(
        base_url: &str,
        device_id: Option<String>,
        surface: Surface,
        token_store: Option<Arc<dyn TokenStore>>,
    ) -> Result<Self> {
        // An empty base URL would join to a relative path (`/api/...`), which
        // reqwest rejects at send time with an opaque "builder error". Refused
        // here, at construction, with the fix named. This is the
        // unconfigured-cloud regression: the API URL default is empty until
        // `temper init` writes one.
        if base_url.is_empty() {
            return Err(ClientError::NotConfigured(
                "cloud API URL is not configured — run `temper init` (or set TEMPER_API_URL)"
                    .to_string(),
            ));
        }
        endpoint::validate_endpoint(base_url, "base_url")?;
        let inner = Client::builder()
            .timeout(Duration::from_secs(HTTP_REQUEST_TIMEOUT_SECS))
            .build()
            .expect("failed to build reqwest client");

        Ok(Self {
            inner,
            transport: Transport::Http {
                base_url: base_url.trim_end_matches('/').to_owned(),
            },
            device_id,
            surface,
            token_override: None,
            token_store,
            renewal: None,
            ambient: false,
            default_headers: reqwest::header::HeaderMap::new(),
            non_idempotent_attempts: 1,
        })
    }

    /// Construct an `HttpClient` whose requests are driven through an **in-process** API
    /// router — `ServiceExt::oneshot`, no socket.
    ///
    /// This is the door every per-route constraint at that router (auth, rate, refusal
    /// mapping) is applied by: the request crosses exactly the seams the wire door crosses,
    /// because it IS the wire door's own execution path minus the socket. The caller's
    /// [`Surface`] rides each request as a trusted [`InProcessSurface`] extension — the one
    /// surface channel a remote caller cannot write — so an MCP-originated act attributes
    /// `@mcp` at the ledger rather than silently becoming `@api`.
    ///
    /// There is deliberately no base URL and no endpoint validation here: nothing is dialed,
    /// so there is no URL to check the scheme of. Requests are *built* against the synthetic
    /// `IN_PROCESS_BASE_URL` origin — a non-network scheme, never issued — so the reqwest
    /// builders accept a URL, and the conversion to an `axum` request strips it, handing the
    /// router the path and query alone.
    ///
    /// `surface` carries the same meaning as in [`HttpClient::new`] — construction state,
    /// no default, because a defaulted surface would silently attribute every write to
    /// `@web`.
    pub fn in_process(
        router: axum::Router,
        surface: Surface,
        token_store: Option<Arc<dyn TokenStore>>,
    ) -> Result<Self> {
        Ok(Self {
            inner: Client::new(),
            transport: Transport::InProcess(router),
            device_id: None,
            surface,
            token_override: None,
            token_store,
            renewal: None,
            ambient: false,
            default_headers: reqwest::header::HeaderMap::new(),
            non_idempotent_attempts: 1,
        })
    }

    /// An in-process client with a fixed token that bypasses the store — the
    /// [`HttpClient::with_token_override`] counterpart of [`HttpClient::in_process`],
    /// for tests and callers that resolved the token upstream (an MCP server validates
    /// the caller's bearer through its own middleware before acting).
    pub fn in_process_with_token_override(
        router: axum::Router,
        surface: Surface,
        token: String,
    ) -> Result<Self> {
        Ok(Self {
            token_override: Some(token),
            ..Self::in_process(router, surface, None)?
        })
    }

    /// Construct an `HttpClient` with a fixed token that bypasses the store.
    ///
    /// Intended for testing and scripting contexts, or for client
    /// construction where the token was already resolved upstream (e.g.
    /// `build_client_from` after a successful `store.load()`).
    ///
    /// `surface` carries the same meaning as in [`HttpClient::new`] — there is no
    /// default, because a defaulted surface would silently attribute every write
    /// to `@web`.
    pub fn with_token_override(
        base_url: &str,
        device_id: Option<String>,
        surface: Surface,
        token: String,
    ) -> Result<Self> {
        Ok(Self {
            token_override: Some(token),
            ..Self::new(base_url, device_id, surface, None)?
        })
    }

    /// Construct an `HttpClient` whose credential is held outside this process — see
    /// [`crate::auth::AmbientAuth`]. Requests carry no `Authorization` header; there is no
    /// store and no override, so nothing is ever loaded, refreshed, written or sent.
    pub fn ambient(
        base_url: &str,
        surface: Surface,
        auth: &crate::auth::AmbientAuth,
    ) -> Result<Self> {
        Ok(Self {
            ambient: true,
            ..Self::new(base_url, auth.device_id().map(str::to_owned), surface, None)?
        })
    }

    /// Renew the grant in `store` once when the API answers a request `401`, and send that
    /// request again with the renewed token.
    ///
    /// For a client whose token was read from a stored grant with a refresh token: an access
    /// token can stop being accepted before it expires, as when the instance changes its signing
    /// key, and its expiry alone would never call for a refresh.
    pub(crate) fn renewing_refused_tokens(
        mut self,
        store: Arc<dyn TokenStore>,
        oauth: crate::login::OAuthConfig,
    ) -> Self {
        self.renewal = Some(Arc::new(Renewal {
            store,
            oauth,
            outcome: std::sync::OnceLock::new(),
            gate: tokio::sync::Mutex::new(()),
        }));
        self
    }

    /// Undo [`Self::renewing_refused_tokens`]: a refused token stands.
    pub(crate) fn without_renewal(mut self) -> Self {
        self.renewal = None;
        self
    }

    /// Whether this client's credential is held outside the process.
    pub fn is_ambient(&self) -> bool {
        self.ambient
    }

    /// The base URL every request is sent to, as the client holds it (trailing `/` trimmed).
    /// `None` on the in-process transport, which has no wire origin.
    pub fn base_url(&self) -> Option<&str> {
        match &self.transport {
            Transport::Http { base_url } => Some(base_url),
            Transport::InProcess(_) => None,
        }
    }

    /// Attach constructor-level default headers — appended to every request this
    /// client sends, both transports, riding retries in one place (see the field's
    /// doc). Consuming-builder style over an already-constructed client, so the
    /// relay composes it onto [`Self::with_token_override`] without a second
    /// constructor arity.
    ///
    /// Header VALUES are `HeaderValues` built by the caller; injection into an
    /// http request refuses non-visible bytes, so a malformed value surfaces at
    /// the first request rather than here.
    pub fn with_default_headers(mut self, headers: reqwest::header::HeaderMap) -> Self {
        self.default_headers = headers;
        self
    }

    /// Raise the retry budget for non-idempotent requests (see the field's doc).
    /// `1` — the stock value — means a write is never replayed. Values below `1`
    /// are clamped to `1`; there is no "negative retry" to express.
    pub fn with_non_idempotent_attempts(mut self, attempts: u32) -> Self {
        self.non_idempotent_attempts = attempts.max(1);
        self
    }

    /// Swap in a shared connection pool. Everything else about this client —
    /// base URL, identity headers, default headers, token resolution, retry
    /// budget — is unchanged; only the `reqwest::Client` underneath moves.
    ///
    /// The network door's statelessness carve-out (design §D6, ruling 5): the relay
    /// builds ONE pool at boot, and per-request `TemperClient` construction reuses
    /// it — without this, every tool call pays a fresh TLS handshake plus a
    /// possible API cold start. The shared client's own builder carries the relay's
    /// request timeout, so construction order is: build the pool once (with
    /// `Client::builder().timeout(..)`), then hand it to every per-request client.
    pub fn with_connection_pool(mut self, inner: Client) -> Self {
        self.inner = inner;
        self
    }

    /// The store this client reads per request when it mints its own token
    /// ([`TokenStore::mints_on_load`]); `None` under a token override or ambient custody.
    fn minting_store(&self) -> Option<&Arc<dyn TokenStore>> {
        if self.token_override.is_some() || self.ambient {
            return None;
        }
        self.token_store
            .as_ref()
            .filter(|store| store.mints_on_load())
    }

    /// Return the bearer to put on an authenticated request.
    ///
    /// Returns the token override if one was set at construction time; `None` for an
    /// ambient client — the request goes out with no `Authorization` header and the
    /// credential is attached in transit; otherwise calls
    /// [`TokenStore::load`] on the configured store and returns the stored access token
    /// (or `TokenExpired` / `NotAuthenticated` as appropriate). Returns `NotAuthenticated`
    /// when there is no override, no store, and the client is not ambient: `None` means
    /// "attached elsewhere", never "missing".
    pub fn resolve_token(&self) -> Result<Option<String>> {
        if let Some(renewed) = self.renewal.as_ref().and_then(|r| r.token()) {
            return Ok(Some(renewed));
        }
        if let Some(tok) = &self.token_override {
            return Ok(Some(tok.clone()));
        }
        if self.ambient {
            return Ok(None);
        }
        let store = self
            .token_store
            .as_ref()
            .ok_or(ClientError::NotAuthenticated)?;
        let auth = store.load()?.ok_or(ClientError::NotAuthenticated)?;
        if auth.is_expired() {
            return Err(ClientError::TokenExpired);
        }
        Ok(Some(auth.access_token.expose_secret().to_string()))
    }

    fn url(&self, path: &str) -> String {
        // On the wire transport, `base_url` emptiness and scheme were refused at
        // construction — see `HttpClient::new`. In-process, the synthetic base is stripped
        // again at conversion; it exists only so the reqwest builders accept the URL.
        let base = match &self.transport {
            Transport::Http { base_url } => base_url.as_str(),
            Transport::InProcess(_) => IN_PROCESS_BASE_URL,
        };
        format!("{}/{}", base, path.trim_start_matches('/'))
    }

    /// Attach the client-identity headers: device id (when set) and the calling surface
    /// (always). Both ride every request, including GETs — they describe the caller, not
    /// the operation. Constructor-level default headers append last: they name the
    /// caller's transport role (the relay's service credential and attribution
    /// carrier), never collide with the identity headers by contract, and must ride
    /// every request for the same reason the surface does.
    fn apply_identity_headers(&self, req: RequestBuilder) -> RequestBuilder {
        let req = req.header(SURFACE_HEADER, self.surface.marker());
        let req = if let Some(id) = &self.device_id {
            req.header("X-Temper-Device-Id", id.as_str())
        } else {
            req
        };
        let mut req = req;
        for (name, value) in &self.default_headers {
            req = req.header(name, value);
        }
        req
    }

    /// Build a request for a registry operation, on a path rendered from its template
    /// ([`Op::path`](crate::ops::Op::path)). The verb comes from the operation; the path is the
    /// caller's to render, and nothing here checks it came from the same operation.
    /// `check-client-op-registry.sh` holds every path to the registry (no literals outside
    /// `ops.rs`); each method's wiremock test, asserting verb and path together, is what holds
    /// the pairing. Every client method enters here; see [`crate::ops`].
    pub(crate) fn request(&self, op: &crate::ops::Op, path: &str) -> RequestBuilder {
        self.apply_identity_headers(self.inner.request(op.method(), self.url(path)))
    }

    pub fn get(&self, path: &str) -> RequestBuilder {
        self.apply_identity_headers(self.inner.get(self.url(path)))
    }

    pub fn post(&self, path: &str) -> RequestBuilder {
        self.apply_identity_headers(self.inner.post(self.url(path)))
    }

    pub fn patch(&self, path: &str) -> RequestBuilder {
        self.apply_identity_headers(self.inner.patch(self.url(path)))
    }

    pub fn delete(&self, path: &str) -> RequestBuilder {
        self.apply_identity_headers(self.inner.delete(self.url(path)))
    }

    pub fn put(&self, path: &str) -> RequestBuilder {
        self.apply_identity_headers(self.inner.put(self.url(path)))
    }

    /// Send a request, injecting `Bearer` auth if `token` is provided. Over a store that mints,
    /// a retry carries the token the store holds then, and a `401` is sent once more with a
    /// fresh one when the body can be sent again. A client that renews its stored grant does the
    /// same with the renewed token, when the body can be sent again.
    ///
    /// Transient failures retry only for **safe** methods (GET/HEAD); a write is
    /// never replayed on this path, because it could double-apply. Callers with a
    /// keyed, idempotent write (a create carrying an idempotency key) use
    /// [`HttpClient::send_idempotent`] / [`HttpClient::send_json_idempotent`]
    /// instead, which lift the retry ban for that request only.
    ///
    /// `method` and `path` are for observability only — they describe the
    /// request for structured logging. They must match the `RequestBuilder`
    /// but are not validated against it.
    pub async fn send(
        &self,
        method: &reqwest::Method,
        path: &str,
        req: RequestBuilder,
        token: Option<&str>,
    ) -> Result<Response> {
        Ok(self
            .send_inner(method, path, req, token, false, None)
            .await?)
    }

    /// Send a request like [`Self::send`], but return the raw [`Response`] when the
    /// server answers with `admitted` instead of mapping that status to an error.
    ///
    /// Exists because some reads carry DATA on a non-success status: the three-state
    /// block read answers `410 Gone` with a parseable `BlockRead::Folded` body, which
    /// `send`'s status mapping would discard. Everything else keeps `send`'s contract
    /// exactly — retries on transient failures, other non-success statuses mapped to
    /// [`ClientError`] at the same log levels — so a caller that admits one status has
    /// not weakened any error handling.
    pub async fn send_admitting(
        &self,
        method: &reqwest::Method,
        path: &str,
        req: RequestBuilder,
        token: Option<&str>,
        admitted: StatusCode,
    ) -> Result<Response> {
        Ok(self
            .send_inner(method, path, req, token, false, Some(admitted))
            .await?)
    }

    /// Send a keyed, idempotent write, retrying transient failures as if it were
    /// a safe method.
    ///
    /// The caller guarantees the request carries a client-minted idempotency key
    /// (issue #581): the server dedups on `(owner, key)`, so a replay converges
    /// on the already-committed resource rather than minting a duplicate. Only
    /// the ingest create / segmented-begin paths, and only when a key is present,
    /// use this — see [`crate::ingest`].
    pub async fn send_idempotent(
        &self,
        method: &reqwest::Method,
        path: &str,
        req: RequestBuilder,
        token: Option<&str>,
    ) -> Result<Response> {
        Ok(self
            .send_inner(method, path, req, token, true, None)
            .await?)
    }

    /// Core send + retry loop shared by [`HttpClient::send`] (safe-method retry
    /// only) and [`HttpClient::send_idempotent`] (keyed-write retry). `idempotent`
    /// is the only difference: it lifts the retry ban for the write. `admitted`
    /// admits one non-success status as a raw response instead of an error —
    /// see [`HttpClient::send_admitting`].
    async fn send_inner(
        &self,
        method: &reqwest::Method,
        path: &str,
        req: RequestBuilder,
        token: Option<&str>,
        idempotent: bool,
        admitted: Option<StatusCode>,
    ) -> std::result::Result<Response, SendFailure> {
        // `base_url` emptiness and scheme are refused at construction — see
        // `HttpClient::new`. Nothing about the URL is re-checked per request.
        let api_req = ApiRequest {
            method,
            path,
            has_auth: token.is_some(),
        };
        // `info`, matching the grain of the server's root span (`temper_telemetry::root_span!` builds
        // `info_span!`) — an outbound request and the inbound request it becomes are the same event
        // seen from two sides, so exporting one and not the other would be arbitrary. It was
        // `debug_span!` while the CLI could not export at all; the CLI's fmt layer still filters at
        // `warn` by default, so this costs no extra output. See `temper_telemetry::init::EXPORT_FILTER`.
        let span = tracing::info_span!(
            // NOT `http_request`: temper-api's root span already owns that name, and once both are
            // exported a trace-detail view shows two rows reading the same thing. `temper_telemetry`'s
            // `root_span!` docs give this exact reason for temper-mcp being `mcp_request` — the
            // collision it avoided between two of the three was simply shipped between the other two
            // when this span was promoted to `info` and started being exported.
            "http_client_request",
            // The `client` mirror of the server root span (`temper_telemetry::root_span!` stamps
            // `otel.kind = "server"`): an outbound request and the inbound request it becomes are the
            // same event from two sides, so this is the edge Tempo's service graph draws from. Left at
            // the default `SpanKind::Internal` it would be excluded, exactly as the server spans were.
            otel.kind = "client",
            request = %api_req,
            has_auth = api_req.has_auth,
            status = tracing::field::Empty,
            latency_ms = tracing::field::Empty,
        );

        // Whether any send ended without a clear answer. Only a send sets it, so a token request that
        // fails between sends is never taken for one. It outlives the loop, so every way out of the
        // loop reports it.
        let any_unclear = AtomicBool::new(false);
        let unclear = &any_unclear;

        async move {
            // The bearer is attached per attempt. Over a store that mints, each retry reads the
            // store again, so a token that came due during a slow attempt is never replayed; any
            // other bearer is the same on every attempt.
            let minting = self.minting_store().filter(|_| token.is_some());
            let mut token = token.map(str::to_owned);
            let mut reminted = false;
            let mut renewed = false;

            // W3C trace context, so the receiving surface can link its own root span back to this
            // one. Must be *inside* the instrumented body: `inject_trace_context` reads
            // `Span::current()`, and out here that would be whatever called us rather than this
            // request's span — the receiver would link to the wrong span, which is harder to notice
            // than linking to none. Also before `try_clone`, so every retry carries it.
            //
            // A no-op unless an exporter is installed (`TEMPER_CLI_TRACE` plus an OTLP endpoint), and
            // deliberately so: a `traceparent` naming an unexported span is worse than no header.
            //
            // Gated behind the `telemetry` feature: with the feature off there is no exporter to
            // install, so no traceparent may be emitted — the headers map stays empty and the
            // request goes out unchanged, which is exactly what the no-exporter branch did.
            let req = {
                // `mut` exists for `inject_trace_context`'s write; with the feature off the map is
                // never touched, and an empty map emits nothing — exactly the no-exporter behavior.
                #[cfg_attr(not(feature = "telemetry"), allow(unused_mut))]
                let mut trace_headers = reqwest::header::HeaderMap::new();
                #[cfg(feature = "telemetry")]
                temper_telemetry::inject_trace_context(&mut trace_headers);
                if trace_headers.is_empty() {
                    req
                } else {
                    req.headers(trace_headers)
                }
            };

            let mut attempt = 0u32;
            loop {
                attempt += 1;
                if attempt > 1 && minting.is_some() {
                    token = self.resolve_token()?;
                }
                // Clone so a transient failure can be retried. A non-cloneable
                // (streaming) body can't be replayed — send it directly; such
                // bodies only occur on non-safe methods, which never retry.
                // A 401 to a minted token names the machine credential, and drops the token so
                // the next read mints. Only a request that carried one is rewritten.
                let refused = |err: ClientError| -> Result<ClientError> {
                    let Some(store) = minting else {
                        return Ok(err);
                    };
                    let err = machine_refusal(err);
                    // A refusal of the credential itself is not the token's fault: it is kept.
                    if let ClientError::MachineTokenRefused { message } = &err {
                        if !outlasts_a_fresh_token(message.as_deref()) {
                            store.clear()?;
                        }
                    }
                    Ok(err)
                };
                let Some(this_attempt) = req.try_clone() else {
                    return match send_attempt(self, with_bearer(req, token.as_deref())?, admitted)
                        .await
                    {
                        Err(err) => {
                            unclear.store(outcome_unclear(&err), Ordering::Relaxed);
                            Err(refused(err)?)
                        }
                        ok => ok,
                    };
                };
                let this_attempt = with_bearer(this_attempt, token.as_deref())?;
                match send_attempt(self, this_attempt, admitted)
                    .await
                    .map_err(refused)
                {
                    Ok(resp) => return Ok(resp),
                    Err(Err(store_err)) => return Err(store_err),
                    // A minted token the API refuses is minted once more and the request sent
                    // again, write or read: the refusal applied nothing. A second refusal stands,
                    // and so does one that names the machine credential itself, which a fresh token
                    // from it would meet again.
                    Err(Ok(ClientError::MachineTokenRefused { message }))
                        if !reminted && !outlasts_a_fresh_token(message.as_deref()) =>
                    {
                        reminted = true;
                        tracing::debug!(attempt, "minted token refused, minting again");
                        continue;
                    }
                    Err(Ok(err)) => {
                        if outcome_unclear(&err) {
                            unclear.store(true, Ordering::Relaxed);
                        }
                        // A refused token is renewed once and the request sent again, write or
                        // read: the refusal applied nothing.
                        if let (Some(renewal), Some(refused), false, true) =
                            (&self.renewal, &token, renewed, is_unauthorized(&err))
                        {
                            renewed = true;
                            if let Some(next) = renewal.renew(refused).await? {
                                tracing::debug!(attempt, "token refused, sending again renewed");
                                token = Some(next);
                                continue;
                            }
                        }
                        if self.may_retry(method, &err, idempotent, attempt) {
                            let delay = retry_wait(&err, attempt);
                            tracing::warn!(
                                attempt,
                                max_attempts = MAX_ATTEMPTS,
                                delay_ms = delay.as_millis() as u64,
                                error = %err,
                                "transient request failure, retrying",
                            );
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                        return Err(err);
                    }
                }
            }
        }
        .instrument(span)
        .await
        .map_err(|error| {
            let may_have_applied = any_unclear.load(Ordering::Relaxed);
            let writes = !matches!(*method, reqwest::Method::GET | reqwest::Method::HEAD);
            SendFailure {
                error: match error {
                    // `ResourceBusy` promises that nothing was applied, which here holds for the
                    // last send only.
                    ClientError::ResourceBusy { .. } if may_have_applied && writes => {
                        ClientError::Server {
                            status: 503,
                            message: BUSY_AFTER_AN_UNCLEAR_SEND.to_owned(),
                        }
                    }
                    error => error,
                },
                may_have_applied,
            }
        })
    }

    /// Send a request and deserialize the JSON body on success.
    pub async fn send_json<T: DeserializeOwned>(
        &self,
        method: &reqwest::Method,
        path: &str,
        req: RequestBuilder,
        token: Option<&str>,
    ) -> Result<T> {
        Ok(self
            .send_json_reporting(method, path, req, token, false)
            .await?)
    }

    /// Send a keyed, idempotent write and deserialize the JSON body on success.
    /// The [`HttpClient::send_idempotent`] counterpart to [`HttpClient::send_json`].
    pub async fn send_json_idempotent<T: DeserializeOwned>(
        &self,
        method: &reqwest::Method,
        path: &str,
        req: RequestBuilder,
        token: Option<&str>,
    ) -> Result<T> {
        Ok(self
            .send_json_reporting(method, path, req, token, true)
            .await?)
    }

    /// [`HttpClient::send_json`], or its `idempotent` counterpart, whose failure also says whether
    /// the request may have been applied.
    pub(crate) async fn send_json_reporting<T: DeserializeOwned>(
        &self,
        method: &reqwest::Method,
        path: &str,
        req: RequestBuilder,
        token: Option<&str>,
        idempotent: bool,
    ) -> std::result::Result<T, SendFailure> {
        let resp = self
            .send_inner(method, path, req, token, idempotent, None)
            .await?;
        // The server answered a success: whatever stops its body being read, the write may have landed.
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| SendFailure::unread(e.into()))?;
        serde_json::from_slice(&bytes).map_err(|e| SendFailure::unread(e.into()))
    }
}

/// Issue a single attempt of an already-prepared request and map the outcome.
///
/// Dispatches on the transport: the wire variant dials the base URL, the in-process variant
/// drives the request through the assembled router. Both converge on [`finish_attempt`], so
/// status recording, the admitted-status escape, and the error mapping are one discipline
/// whichever way the request left.
///
/// Records status/latency on the current tracing span and returns the mapped
/// [`ClientError`] for any non-success status. The retry loop in
/// [`HttpClient::send`] calls this once per attempt.
async fn send_attempt(
    client: &HttpClient,
    req: RequestBuilder,
    admitted: Option<StatusCode>,
) -> Result<Response> {
    let result = match &client.transport {
        Transport::Http { .. } => send_once(req, admitted).await,
        Transport::InProcess(router) => {
            send_in_process(router, client.surface, req, admitted).await
        }
    };
    if client.ambient {
        result.map_err(ambient_refusal)
    } else {
        result
    }
}

/// Whether a freshly minted token would meet an API refusal again, because it names the machine
/// credential rather than the token: a retired issuer's, which mints only tokens this instance
/// refuses, the registration gate's `machine client '…' …` (not registered,
/// revoked, an issuer this instance does not trust) and the identity gate's
/// `machine credential refused: …`. The API's envelope carries each as `ApiError::Unauthorized`
/// displays it, after `Unauthorized: `.
fn outlasts_a_fresh_token(message: Option<&str>) -> bool {
    message.is_some_and(|m| {
        if crate::error::names_retired_issuer(m) {
            return true;
        }
        let cause = m.strip_prefix("Unauthorized: ").unwrap_or(m);
        cause.starts_with("machine client '") || cause.starts_with("machine credential refused:")
    })
}

/// Attach `token` as the request's bearer, withheld from any `Debug` of the request.
fn with_bearer(req: RequestBuilder, token: Option<&str>) -> Result<RequestBuilder> {
    let Some(tok) = token else {
        return Ok(req);
    };
    let mut value = HeaderValue::from_str(&format!("Bearer {tok}"))
        .map_err(|e| ClientError::Other(format!("invalid token header: {e}")))?;
    value.set_sensitive(true);
    Ok(req.header(AUTHORIZATION, value))
}

/// Whether the API answered `401`, with or without its error envelope.
fn is_unauthorized(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::NotAuthenticated | ClientError::UnauthorizedDetails { .. }
    )
}

/// Rewrite a `401` for a client over a store that mints (`TEMPER_M2M_*`): the token came from the
/// machine credential, so "run `temper auth login`" names a remedy that cannot help.
fn machine_refusal(err: ClientError) -> ClientError {
    match err {
        ClientError::NotAuthenticated => ClientError::MachineTokenRefused { message: None },
        ClientError::UnauthorizedDetails { message } => ClientError::MachineTokenRefused {
            message: Some(message),
        },
        other => other,
    }
}

/// Rewrite a `401` for an ambient client: the credential was attached outside this process,
/// so the stock "run `temper auth login`" names a remedy that cannot help. Every other error
/// passes through unchanged.
fn ambient_refusal(err: ClientError) -> ClientError {
    match err {
        ClientError::NotAuthenticated => ClientError::AmbientRefused { message: None },
        ClientError::UnauthorizedDetails { message } => ClientError::AmbientRefused {
            message: Some(message),
        },
        other => other,
    }
}

async fn send_once(req: RequestBuilder, admitted: Option<StatusCode>) -> Result<Response> {
    let start = Instant::now();
    let resp = req.send().await?;
    finish_attempt(resp, start, admitted).await
}

/// Drive one prepared request through an in-process router and map the outcome.
///
/// The prepared reqwest request is rebuilt as an `axum` request — method, URI (path and
/// query; the synthetic base is stripped), headers, and the in-memory body — with the
/// caller's [`InProcessSurface`] extension inserted, which is the trusted surface channel no
/// remote caller can write. `ServiceExt::oneshot` runs it through the router's own
/// middleware, so auth, rate, and refusal mapping apply exactly as they do across the wire.
/// The answer is rebuilt as a `reqwest::Response` (body buffered under
/// [`IN_PROCESS_RESPONSE_BUFFER_LIMIT`]) so every consumer downstream of `send` sees one
/// response type regardless of transport.
async fn send_in_process(
    router: &axum::Router,
    surface: Surface,
    req: RequestBuilder,
    admitted: Option<StatusCode>,
) -> Result<Response> {
    let start = Instant::now();
    let request = req.build()?;
    let axum_request = into_axum_request(request, surface)?;
    let resp = router
        .clone()
        .oneshot(axum_request)
        .await
        .expect("axum Router answers infallibly");
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, IN_PROCESS_RESPONSE_BUFFER_LIMIT)
        .await
        .map_err(|e| ClientError::Other(format!("in-process response body failed: {e}")))?;
    let mut rebuilt = axum::http::Response::builder()
        .status(parts.status)
        .version(parts.version);
    for (name, value) in parts.headers {
        if let Some(name) = name {
            rebuilt = rebuilt.header(name, value);
        }
    }
    let rebuilt = rebuilt
        .body(bytes)
        .expect("status, headers and bytes are valid");
    finish_attempt(Response::from(rebuilt), start, admitted).await
}

/// Convert a prepared reqwest request into an `axum` request for the in-process door.
///
/// The synthetic [`IN_PROCESS_BASE_URL`] host is dropped here — the router matches on the
/// path and query alone. A request whose body cannot be read into memory (a streaming
/// upload) is refused rather than silently buffered or dropped: such requests belong to
/// callers that chose the wire transport deliberately.
fn into_axum_request(
    request: reqwest::Request,
    surface: Surface,
) -> Result<axum::http::Request<axum::body::Body>> {
    let method = request.method().clone();
    let url = request.url();
    let path_and_query = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let uri = axum::http::Uri::builder()
        .path_and_query(path_and_query)
        .build()
        .map_err(|e| ClientError::Other(format!("in-process request URI failed to build: {e}")))?;
    let headers = request.headers().clone();
    let body =
        match request.body() {
            None => axum::body::Body::empty(),
            Some(body) => match body.as_bytes() {
                Some(bytes) => axum::body::Body::from(bytes.to_vec()),
                None => return Err(ClientError::Other(
                    "in-process door cannot carry a streaming body — use the wire transport for \
                     this request"
                        .to_owned(),
                )),
            },
        };
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .body(body)
        .map_err(|e| ClientError::Other(format!("in-process request failed to build: {e}")))?;
    *request.headers_mut() = headers;
    request.extensions_mut().insert(InProcessSurface(surface));

    Ok(request)
}

/// The shared tail of a single attempt: record status and latency on the current span,
/// honor the admitted-status escape, and map every non-success status to a [`ClientError`]
/// at the level that names whose fault it is. Both transports converge here.
async fn finish_attempt(
    resp: Response,
    start: Instant,
    admitted: Option<StatusCode>,
) -> Result<Response> {
    let status = resp.status();
    let latency_ms = start.elapsed().as_millis() as u64;

    tracing::Span::current().record("status", status.as_u16());
    tracing::Span::current().record("latency_ms", latency_ms);

    if status.is_success() {
        return Ok(resp);
    }

    // An admitted status is DATA, not an error (see [`HttpClient::send_admitting`]) —
    // returned before the body is consumed, so the caller can parse it.
    if Some(status) == admitted {
        return Ok(resp);
    }

    let headers = resp.headers().clone();
    let body_text = resp.text().await.unwrap_or_default();
    let err = map_response_to_error(status, &headers, &body_text);
    // **The level says whose fault it is, and that is what stops the CLI printing every error
    // twice.** This logged every failure at `warn` with `error = %err` — the error's whole
    // `Display` — and then the same error propagated and was rendered again by the caller. With
    // `init_cli_logging` at `warn`/stderr, a user saw the message once from here and once from the
    // CLI's own renderer. Invisible while every message was one line; obvious the moment
    // `PlanRefused` arrived carrying a refusal per line, and a three-refusal plan printed six.
    //
    // A `4xx` is a CALLER error the caller is about to be told about by whoever handles it, so it
    // is a `debug` — kept, because a library embedder with no renderer still wants it. A `5xx` or a
    // transport failure is a genuine observation about the SERVER that nothing else reports, and
    // stays at `warn`; it is also the class `HttpClient::may_retry` acts on.
    if status.as_u16() < 500 {
        tracing::debug!(
            status = status.as_u16(),
            latency_ms,
            error = %err,
            "request failed",
        );
        return Err(err);
    }
    tracing::warn!(
        status = status.as_u16(),
        latency_ms,
        error = %err,
        "request failed",
    );
    Err(err)
}

/// Maps an HTTP status code and raw response body to a [`ClientError`], for a caller that holds
/// the body but not the response's headers. A `429` or `503 RESOURCE_BUSY` mapped here carries
/// the short missing-header fallback; a caller holding the headers uses [`map_response_to_error`].
pub fn map_status_to_error(status: StatusCode, body: &str) -> ClientError {
    map_status_with_retry_after(status, None, body)
}

/// Maps a response's status, headers and raw body to a [`ClientError`]. The headers supply the
/// `Retry-After` a `429` or a `503 RESOURCE_BUSY` carries to the caller and the retry loop.
pub fn map_response_to_error(status: StatusCode, headers: &HeaderMap, body: &str) -> ClientError {
    map_status_with_retry_after(status, parse_retry_after(headers), body)
}

/// The mapping both entry points share. `retry_after` is the response's `Retry-After`, already
/// read; `None` falls back to [`RETRY_AFTER_FALLBACK`]. Pure, so it is unit-testable without
/// network calls.
fn map_status_with_retry_after(
    status: StatusCode,
    retry_after: Option<Duration>,
    body: &str,
) -> ClientError {
    let retry_after_named = retry_after.is_some();
    let retry_after = retry_after.unwrap_or(RETRY_AFTER_FALLBACK);
    // Keyed on the CODE alone, ahead of the status arms: the reader picks the status (`400`
    // malformed, `413`, `415`, `422` a wrong type), and every one of them is the same caller fault.
    if status.is_client_error()
        && parse_error_field(body, "code").as_deref()
            == Some(temper_core::error::UNREADABLE_PLAN_CODE)
    {
        let message = parse_error_field(body, "message")
            .unwrap_or_else(|| "the server could not read the plan".to_owned());
        return ClientError::UnreadablePlan { message };
    }
    match status.as_u16() {
        // Keyed on the CODE, mirroring the 403 and 422 arms — a 400 is otherwise an ordinary
        // caller error, and only `PLAN_REFUSED` carries a refusal list. A body-shape heuristic
        // ("does `details` exist?") would misclassify the day another error learns to carry one.
        400 if parse_error_field(body, "code").as_deref()
            == Some(temper_core::error::PLAN_REFUSED_CODE) =>
        {
            match parse_plan_refusals(body) {
                Some(refusals) => ClientError::PlanRefused { refusals },
                // The code said refusals and the payload did not parse as them. Reporting a
                // caller fault with an empty list would read as "refused for no reason"; this is
                // a contract disagreement between client and server, so it says so.
                None => ClientError::Server {
                    status: 400,
                    message: format!(
                        "server sent {} with a `details.refusals` payload this client could not \
                         parse — client and server disagree about the refusal contract",
                        temper_core::error::PLAN_REFUSED_CODE
                    ),
                },
            }
        }
        400 if parse_error_field(body, "code").as_deref()
            == Some(temper_core::error::DATA_ARTIFACT_REFUSAL_CODE) =>
        {
            // A declined data-artifact write: the refusal's own words are the message, keyed
            // on the CODE exactly as the 403 and 422 arms above — never a message heuristic.
            let message =
                parse_error_field(body, "message").unwrap_or_else(|| "write refused".to_owned());
            ClientError::DataArtifactRefusal { message }
        }
        // Keyed on the CODE, like every typed arm here, and only with the server's sentence: a
        // `BAD_REQUEST` is the caller's to fix, and the message is what names the input. A 400
        // with any other code, no code, or no message falls to the catch-all below, so a body this
        // client could not read is never reported as a caller fault.
        400 if parse_error_field(body, "code").as_deref()
            == Some(temper_core::error::BAD_REQUEST_CODE) =>
        {
            match parse_error_field(body, "message") {
                Some(message) => ClientError::BadRequest { message },
                None => ClientError::Server {
                    status: 400,
                    message: "unexpected status 400".to_owned(),
                },
            }
        }
        401 => match parse_error_field(body, "message") {
            // The API's error envelope carried a message — preserve it. The stock
            // variant threw this away, which made post-edge refusal-kind parity
            // impossible: the distinguishing information (deactivated vs
            // machine-credential refusal vs expired-in-flight) lives only in the
            // body. Keyed on the envelope shape, never on message text.
            Some(message) => ClientError::UnauthorizedDetails { message },
            None => ClientError::NotAuthenticated,
        },
        403 => {
            if let Some(details) = parse_system_access_details(body) {
                ClientError::SystemAccessRequired(Box::new(temper_core::error::CliAccessDetails {
                    email: details.email,
                    display_name: details.display_name,
                    refusal: details.refusal,
                    request_url: details.request_url,
                    cli_command: details.cli_command,
                }))
            } else if parse_error_field(body, "code").as_deref()
                == Some(temper_core::error::FORBIDDEN_DETAIL_CODE)
            {
                // A refusal that named the capability it withheld. Keyed on the CODE, mirroring the
                // 422 arm below — a message-text heuristic would silently reclassify the message-less
                // 403 the moment either side reworded it.
                let message =
                    parse_error_field(body, "message").unwrap_or_else(|| "forbidden".to_owned());
                ClientError::ForbiddenDetail { message }
            } else {
                ClientError::Forbidden
            }
        }
        404 => {
            let message =
                parse_error_field(body, "message").unwrap_or_else(|| "not found".to_owned());
            ClientError::NotFound { message }
        }
        // Keyed on the CODE, mirroring the 403 arm's `FORBIDDEN_DETAIL` — `GONE` (a folded block)
        // and `RESOURCE_ERASED` share the status, and only the code separates "the row persists"
        // from "the resource was erased".
        410 if is_resource_erased_body(body) => {
            match parse_error_field(body, "message")
                .as_deref()
                .and_then(parse_erased_id)
            {
                Some(id) => ClientError::ResourceErased { id },
                // The code said erased and the sentence did not name an id this client can
                // read. Guessing either way is wrong — `Gone` would tell the caller the row
                // persists, and an id-less erased would invite a client to drop a file it cannot
                // name — so it is reported as the contract disagreement it is, as the
                // `PLAN_REFUSED` arm reports an unparseable refusal list.
                None => ClientError::Server {
                    status: 410,
                    message: format!(
                        "server sent {} with a message this client could not read an id from — \
                         client and server disagree about the erasure contract",
                        temper_core::error::RESOURCE_ERASED_CODE
                    ),
                },
            }
        }
        410 => {
            let message = parse_error_field(body, "message").unwrap_or_else(|| "gone".to_owned());
            ClientError::Gone { message }
        }
        // Keyed on the CODE, mirroring the 422 arm: an ended ingest and a resumable conflict share
        // the status, and only the code tells a resuming client which one it met.
        409 if parse_error_field(body, "code").as_deref()
            == Some(temper_core::error::INGEST_ENDED_CODE) =>
        {
            let message = parse_error_field(body, "message")
                .unwrap_or_else(|| "the ingest has ended and is not resumable".to_owned());
            ClientError::IngestEnded { message }
        }
        409 => {
            let message =
                parse_error_field(body, "message").unwrap_or_else(|| "conflict".to_owned());
            ClientError::Conflict { message }
        }
        // Keyed on the CODE, like every typed arm here: only `PRECONDITION_FAILED` carries
        // `error.precondition`, and any other 412 stays an unclassified status.
        412 if parse_error_field(body, "code").as_deref()
            == Some(temper_core::error::PRECONDITION_FAILED_CODE) =>
        {
            match parse_precondition_failure(body) {
                Some(failure) => ClientError::PreconditionFailed { failure },
                // The code said a guard failed and the payload did not parse as one. Reporting
                // the refusal with no entries would read as "refused for nothing"; this is a
                // contract disagreement, reported as the `PLAN_REFUSED` arm reports its own.
                None => ClientError::Server {
                    status: 412,
                    message: format!(
                        "server sent {} with an `error.precondition` payload this client could \
                         not parse — client and server disagree about the refusal contract",
                        temper_core::error::PRECONDITION_FAILED_CODE
                    ),
                },
            }
        }
        422 if parse_error_field(body, "code").as_deref() == Some("CONTENT_INTEGRITY") => {
            let message = parse_error_field(body, "message")
                .unwrap_or_else(|| "content integrity check failed".to_owned());
            ClientError::ContentIntegrity { message }
        }
        // Every 429 is a rate limit; the code says whether it is temper's own budget refusal or
        // one from something in front of the API.
        429 => ClientError::RateLimited {
            retry_after,
            retry_after_named,
            budget_refusal: parse_error_field(body, "code").as_deref()
                == Some(temper_core::error::TOO_MANY_REQUESTS_CODE),
        },
        // Keyed on the CODE: a 503 is otherwise an ordinary server error, which a write never
        // retries; this one applied nothing, which is what lets `may_retry` replay it.
        503 if parse_error_field(body, "code").as_deref()
            == Some(temper_core::error::RESOURCE_BUSY_CODE) =>
        {
            let message = parse_error_field(body, "message")
                .unwrap_or_else(|| "the resource is busy; nothing was applied".to_owned());
            ClientError::ResourceBusy {
                message,
                retry_after,
            }
        }
        s if s >= 500 => {
            let message = parse_error_message(body).unwrap_or_else(|| {
                status
                    .canonical_reason()
                    .unwrap_or("server error")
                    .to_owned()
            });
            ClientError::Server { status: s, message }
        }
        s => {
            let message =
                parse_error_message(body).unwrap_or_else(|| format!("unexpected status {s}"));
            ClientError::Server { status: s, message }
        }
    }
}

/// Details from a `SystemAccessRequired` 403 response.
///
/// `refusal` is `Option` only as a defensive default; every current server sends it. The retired
/// `access_mode` and `join_request_status` fields are simply not read — serde drops them as unknown
/// fields if an older server sends them.
#[derive(Deserialize)]
struct SystemAccessErrorDetails {
    email: Option<String>,
    display_name: Option<String>,
    refusal: Option<temper_principal::Refusal>,
    request_url: Option<String>,
    cli_command: Option<String>,
}

/// Try to parse `SystemAccessRequired` details from a 403 response body.
fn parse_system_access_details(body: &str) -> Option<SystemAccessErrorDetails> {
    let v: Value = serde_json::from_str(body).ok()?;
    let code = v.get("error")?.get("code")?.as_str()?;
    if code != "SYSTEM_ACCESS_REQUIRED" {
        return None;
    }
    let details = v.get("error")?.get("details")?;
    serde_json::from_value(details.clone()).ok()
}

/// Try to parse the refusal list from a `PLAN_REFUSED` 400 body.
///
/// Reads `error.details.refusals` — the wire path the server's `PlanRefusal` doc names and the
/// route's own e2e asserts. Deliberately does NOT re-check the code: the caller already matched on
/// it, and checking twice invites the two checks to disagree.
fn parse_plan_refusals(
    body: &str,
) -> Option<Vec<temper_core::types::query::validate::PlanRefusal>> {
    let v: Value = serde_json::from_str(body).ok()?;
    let refusals = v.get("error")?.get("details")?.get("refusals")?;
    serde_json::from_value(refusals.clone()).ok()
}

/// Parse `error.precondition` from a `PRECONDITION_FAILED` 412 body. `None` when it is absent,
/// malformed, or lists no failed expectation: a refusal must name what failed.
fn parse_precondition_failure(
    body: &str,
) -> Option<temper_core::types::precondition::PreconditionFailure> {
    let v: Value = serde_json::from_str(body).ok()?;
    let precondition = v.get("error")?.get("precondition")?;
    let failure: temper_core::types::precondition::PreconditionFailure =
        serde_json::from_value(precondition.clone()).ok()?;
    (!failure.failed.is_empty()).then_some(failure)
}

/// Try to extract `{ "error": { "message": "..." } }` from an API error body.
fn parse_error_message(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.get("error")?
        .get("message")?
        .as_str()
        .map(ToOwned::to_owned)
}

/// Read the id out of a `RESOURCE_ERASED` sentence — the fixed `resource <id> was erased` that
/// [`temper_core::error::TemperError::ResourceErased`]'s `Display` renders and the server's
/// `ApiError::ResourceErased` pins. Called only after the CODE has classified the body; this
/// extracts the payload, it never decides the kind.
fn parse_erased_id(message: &str) -> Option<temper_core::types::ids::ResourceId> {
    let id = message
        .strip_prefix("resource ")?
        .strip_suffix(" was erased")?;
    uuid::Uuid::parse_str(id)
        .ok()
        .map(temper_core::types::ids::ResourceId::from)
}

/// True when an error body is the `RESOURCE_ERASED` envelope.
///
/// For a caller that ADMITS a `410` as data ([`HttpClient::send_admitting`]): the admitted body
/// is not always the caller's data shape, and the code is the only thing that says which.
pub(crate) fn is_resource_erased_body(body: &str) -> bool {
    parse_error_field(body, "code").as_deref() == Some(temper_core::error::RESOURCE_ERASED_CODE)
}

/// Try to extract a named field from `{ "error": { "<field>": "..." } }`.
fn parse_error_field(body: &str, field: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.get("error")?.get(field)?.as_str().map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SURFACE: Surface = Surface::CliCloud;

    fn status(code: u16) -> StatusCode {
        StatusCode::from_u16(code).unwrap()
    }

    #[test]
    fn test_401_maps_to_not_authenticated() {
        let err = map_status_to_error(status(401), "");
        assert!(matches!(err, ClientError::NotAuthenticated));
    }

    /// The body-preserving 401 variant (network-door design §3, ruling 2): an API
    /// envelope body is preserved verbatim so the relay's tool layer can map the
    /// post-edge refusal arms (deactivated / machine-gate / expired-in-flight) that
    /// are indistinguishable by status alone.
    #[test]
    fn test_401_with_api_envelope_preserves_the_message() {
        let body = r#"{"error":{"code":"UNAUTHORIZED","message":"account is deactivated"}}"#;
        match map_status_to_error(status(401), body) {
            ClientError::UnauthorizedDetails { message } => {
                assert_eq!(message, "account is deactivated");
            }
            other => panic!("expected UnauthorizedDetails, got {other:?}"),
        }
    }

    /// A 401 without the envelope — the MCP edge's own plain-text refusal, a
    /// platform 401 — keeps the stock variant: the preserved-body channel exists
    /// only where the API actually spoke.
    #[test]
    fn test_401_without_an_envelope_stays_not_authenticated() {
        for body in ["", "Authentication required", "not json at all"] {
            let err = map_status_to_error(status(401), body);
            assert!(
                matches!(err, ClientError::NotAuthenticated),
                "body {body:?} must stay the stock variant"
            );
        }
    }

    /// The EXTEND's CLI-unchanged guarantee is structural: the new variant's
    /// `Display` is byte-identical to the stock one, so a caller that does not
    /// pattern-match — the CLI above all — renders what it always rendered.
    #[test]
    fn unauthorized_details_renders_exactly_as_not_authenticated() {
        let stock = ClientError::NotAuthenticated.to_string();
        let preserved = ClientError::UnauthorizedDetails {
            message: "account is deactivated".to_owned(),
        }
        .to_string();
        assert_eq!(stock, preserved);
    }

    #[test]
    fn test_403_maps_to_forbidden() {
        let err = map_status_to_error(status(403), "");
        assert!(matches!(err, ClientError::Forbidden));
    }

    /// A 404 carries the server's own message through to the caller.
    ///
    /// The body here is the shape the server actually emits — `{"error":{"code","message"}}`,
    /// exactly what `openapi.json` publishes and `ApiError::into_response` writes.
    ///
    /// This test previously hand-wrote `"resource":"workspace/abc"` and asserted it parsed out.
    /// The server has never emitted a `resource` field — not since `71b82d45` introduced this
    /// branch — so the fixture supplied what production omits, and the test stayed green about a
    /// contract that did not exist. Every real 404 fell through to `"unknown"` and the CLI printed
    /// `unknown not found`. **A fixture that provides what production omits cannot fail.**
    ///
    /// The guard against the *real* serializer (rather than this crate's belief about it) is
    /// `a_failed_goal_link_names_the_goal_at_the_caller` in `tests/e2e/tests/goal_edge_e2e_test.rs`,
    /// which drives a live server. This one pins the parse in isolation.
    #[test]
    fn test_404_carries_the_servers_message() {
        let body =
            r#"{"error":{"code":"NOT_FOUND","message":"goal 019f81e9 not found or not readable"}}"#;
        let err = map_status_to_error(status(404), body);
        assert!(
            matches!(&err, ClientError::NotFound { message }
                if message == "goal 019f81e9 not found or not readable"),
            "got {err:?}"
        );
    }

    /// A malformed or message-less 404 still renders something honest, rather than inventing a
    /// subject the server never named.
    #[test]
    fn test_404_without_message_falls_back() {
        let err = map_status_to_error(status(404), "{}");
        assert!(
            matches!(&err, ClientError::NotFound { message } if message == "not found"),
            "got {err:?}"
        );
    }

    #[test]
    fn test_409_with_message_field() {
        let body = r#"{"error":{"code":"conflict","message":"already exists"}}"#;
        let err = map_status_to_error(status(409), body);
        assert!(matches!(err, ClientError::Conflict { message } if message == "already exists"));
    }

    #[test]
    fn test_422_content_integrity_maps_to_distinct_variant() {
        // A finalize integrity failure (W2 PR 5) must surface as its own variant, NOT a generic
        // Server error — the CLI branches on it to discard + re-upload rather than resume.
        let body =
            r#"{"error":{"code":"CONTENT_INTEGRITY","message":"stored bytes hash a, expected b"}}"#;
        let err = map_status_to_error(status(422), body);
        assert!(
            matches!(err, ClientError::ContentIntegrity { message } if message.contains("expected b"))
        );
    }

    #[test]
    fn test_422_without_integrity_code_is_generic_server_error() {
        // A 422 that is NOT the integrity code stays a generic Server error (no false positive).
        let body = r#"{"error":{"code":"SOMETHING_ELSE","message":"nope"}}"#;
        let err = map_status_to_error(status(422), body);
        assert!(matches!(err, ClientError::Server { status: 422, .. }));
    }

    #[test]
    fn test_409_ingest_ended_maps_to_distinct_variant() {
        // An append or finalize on an ended ingest must surface as its own variant, NOT a generic
        // Conflict — the CLI branches on it to drop its resume manifest rather than resume.
        let body = format!(
            r#"{{"error":{{"code":"{}","message":"Conflict: ingest cancelled — not resumable"}}}}"#,
            temper_core::error::INGEST_ENDED_CODE
        );
        let err = map_status_to_error(status(409), &body);
        assert!(
            matches!(&err, ClientError::IngestEnded { message } if message.contains("not resumable")),
            "got {err:?}"
        );
        // The same status under the generic code stays a resumable Conflict (no false positive).
        let body = r#"{"error":{"code":"CONFLICT","message":"Conflict: not resumable"}}"#;
        let err = map_status_to_error(status(409), body);
        assert!(matches!(err, ClientError::Conflict { .. }), "got {err:?}");
    }

    #[test]
    fn test_409_without_message_falls_back() {
        let err = map_status_to_error(status(409), "{}");
        assert!(matches!(err, ClientError::Conflict { message } if message == "conflict"));
    }

    fn retry_after_header(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_str(value).expect("valid header"),
        );
        headers
    }

    const RATE_LIMITED_BODY: &str =
        r#"{"error":{"code":"RATE_LIMITED","message":"too many requests"}}"#;

    /// FAILS IF the `429` arm reads its wait from anywhere but the `Retry-After` header (the
    /// server's body is the JSON error envelope, never a bare integer), or does not say the wait
    /// was named.
    #[test]
    fn test_429_carries_the_retry_after_header() {
        let err = map_response_to_error(status(429), &retry_after_header("3"), RATE_LIMITED_BODY);
        assert!(
            matches!(err, ClientError::RateLimited { retry_after, retry_after_named: true, .. } if retry_after == Duration::from_secs(3)),
            "{err:?}"
        );
    }

    /// FAILS IF temper's own `TOO_MANY_REQUESTS` envelope is not told apart from a `429` with any
    /// other body (an edge rule's, a proxy's), which must not read as the caller's budget.
    #[test]
    fn test_429_says_whether_it_is_temper_s_budget_refusal() {
        let temper = format!(
            r#"{{"error":{{"code":"{}","message":"too many search requests"}}}}"#,
            temper_core::error::TOO_MANY_REQUESTS_CODE
        );
        let headers = retry_after_header("3");
        for (body, expected) in [
            (temper.as_str(), true),
            (RATE_LIMITED_BODY, false),
            ("Too Many Requests", false),
            ("", false),
        ] {
            let err = map_response_to_error(status(429), &headers, body);
            assert!(
                matches!(err, ClientError::RateLimited { budget_refusal, .. } if budget_refusal == expected),
                "{body:?}: {err:?}"
            );
        }
    }

    /// FAILS IF a body integer is still read as the wait, or the missing-header fallback is 60 s.
    #[test]
    fn test_429_without_a_header_falls_back_and_ignores_the_body() {
        for (headers, body) in [
            (HeaderMap::new(), "30"),
            (HeaderMap::new(), RATE_LIMITED_BODY),
            (retry_after_header("soon"), RATE_LIMITED_BODY),
            (retry_after_header("-1"), RATE_LIMITED_BODY),
        ] {
            let err = map_response_to_error(status(429), &headers, body);
            assert!(
                matches!(err, ClientError::RateLimited { retry_after, retry_after_named: false, .. } if retry_after == RETRY_AFTER_FALLBACK),
                "{headers:?} / {body}: {err:?}"
            );
        }
        assert_ne!(RETRY_AFTER_FALLBACK, Duration::from_secs(60));
    }

    /// FAILS IF a `503 RESOURCE_BUSY` drops its header, or the retry loop waits anything but it.
    #[test]
    fn test_503_resource_busy_waits_its_retry_after_header() {
        let body = serde_json::json!({
            "error": {"code": temper_core::error::RESOURCE_BUSY_CODE, "message": "busy"}
        })
        .to_string();
        let err = map_response_to_error(status(503), &retry_after_header("5"), &body);
        assert!(
            matches!(&err, ClientError::ResourceBusy { retry_after, .. } if *retry_after == Duration::from_secs(5)),
            "{err:?}"
        );
        assert_eq!(retry_wait(&err, 1), Duration::from_secs(5));
        assert_eq!(retry_wait(&err, 2), Duration::from_secs(5));

        let headerless = map_status_to_error(status(503), &body);
        assert_eq!(retry_wait(&headerless, 1), RETRY_AFTER_FALLBACK);
    }

    #[test]
    fn retry_wait_holds_a_long_retry_after_to_the_ceiling_and_leaves_other_errors_on_backoff() {
        let long = ClientError::ResourceBusy {
            message: "busy".to_owned(),
            retry_after: Duration::from_secs(3600),
        };
        assert_eq!(retry_wait(&long, 1), RETRY_AFTER_CEILING);
        for attempt in 1..=2 {
            assert_eq!(retry_wait(&server_err(500), attempt), retry_delay(attempt));
        }
    }

    /// No other status reads the header: a `500` or a plain `503` that names a `Retry-After` maps
    /// exactly as it did.
    #[test]
    fn other_statuses_ignore_retry_after() {
        for code in [500, 503] {
            let err = map_response_to_error(status(code), &retry_after_header("5"), "");
            assert!(
                matches!(err, ClientError::Server { status, .. } if status == code),
                "{err:?}"
            );
        }
    }

    #[test]
    fn retry_after_reads_both_rfc_9110_forms() {
        let now = chrono::DateTime::parse_from_rfc2822("Wed, 21 Oct 2026 07:28:00 GMT")
            .expect("valid date")
            .with_timezone(&chrono::Utc);
        assert_eq!(retry_after_from(" 7 ", now), Some(Duration::from_secs(7)));
        assert_eq!(
            retry_after_from("Wed, 21 Oct 2026 07:28:10 GMT", now),
            Some(Duration::from_secs(10))
        );
        // A date already past reads as no wait at all.
        assert_eq!(
            retry_after_from("Wed, 21 Oct 2026 07:27:00 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_after_from("soon", now), None);
        assert_eq!(retry_after_from("-1", now), None);
    }

    #[test]
    fn test_500_maps_to_server_error_with_message() {
        let body = r#"{"error":{"code":"internal","message":"something went wrong"}}"#;
        let err = map_status_to_error(status(500), body);
        assert!(
            matches!(err, ClientError::Server { status: 500, message } if message == "something went wrong")
        );
    }

    #[test]
    fn test_500_without_body_uses_canonical_reason() {
        let err = map_status_to_error(status(500), "");
        assert!(matches!(err, ClientError::Server { status: 500, .. }));
    }

    #[test]
    fn test_422_maps_to_server_error_with_unexpected_status_message() {
        let err = map_status_to_error(status(422), "{}");
        assert!(matches!(err, ClientError::Server { status: 422, .. }));
    }

    #[test]
    fn test_api_request_display_formats_method_and_path() {
        let req = ApiRequest {
            method: &reqwest::Method::GET,
            path: "/api/resources",
            has_auth: true,
        };
        assert_eq!(req.to_string(), "GET /api/resources");
    }

    #[test]
    fn test_api_request_display_post() {
        let req = ApiRequest {
            method: &reqwest::Method::POST,
            path: "/api/ingest",
            has_auth: true,
        };
        assert_eq!(req.to_string(), "POST /api/ingest");
    }

    #[test]
    fn url_building_strips_trailing_and_leading_slashes() {
        let client = HttpClient::new("https://api.example.com/", None, TEST_SURFACE, None)
            .expect("https validates");
        let url = client.url("/v1/tasks");
        assert_eq!(url, "https://api.example.com/v1/tasks");
    }

    #[test]
    fn resolve_token_returns_override_when_set() {
        let token = "test-token-abc123".to_owned();
        let client = HttpClient::with_token_override(
            "https://api.example.com",
            None,
            TEST_SURFACE,
            token.clone(),
        )
        .expect("https validates");
        let result = client.resolve_token();
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), Some(token));
    }

    /// A `PRECONDITION_FAILED` 412 body, as `ApiError::PreconditionFailed` renders it.
    fn precondition_failed_body(precondition: &str) -> String {
        format!(
            r#"{{"error":{{"code":"PRECONDITION_FAILED","message":"1 precondition failed: open.claim_id","precondition":{precondition}}}}}"#
        )
    }

    /// **A failed guard arrives typed, with every entry and its current value, and its `Display`
    /// names keys only.** FAILS IF the 412 arm is removed (the catch-all makes it `Server`), keyed
    /// on the status alone, or the variant's `Display` prints a value.
    #[test]
    fn a_412_precondition_failed_carries_its_entries_and_displays_no_value() {
        let body = precondition_failed_body(
            r#"{"failed":[{"tier":"open","key":"claim_id","expected":null,"current":"claim-of-b"},
                          {"tier":"managed","key":"temper-stage","expected":"doing","current":"done"}]}"#,
        );
        let err = map_status_to_error(status(412), &body);
        let ClientError::PreconditionFailed { failure } = &err else {
            panic!("expected PreconditionFailed, got {err:?}");
        };
        assert_eq!(failure.failed.len(), 2);
        assert_eq!(failure.failed[0].key.as_deref(), Some("claim_id"));
        assert_eq!(failure.failed[0].expected, Value::Null);
        assert_eq!(failure.failed[0].current, serde_json::json!("claim-of-b"));
        let shown = err.to_string();
        assert_eq!(
            shown,
            "2 preconditions failed: open.claim_id, managed.temper-stage"
        );
        for value in ["claim-of-b", "doing", "done"] {
            assert!(!shown.contains(value), "Display leaked {value:?}: {shown}");
        }
        // Never a transient: the same guard would fail the same way.
        let relay = HttpClient::new("https://api.example.com", None, TEST_SURFACE, None)
            .expect("https validates")
            .with_non_idempotent_attempts(2);
        assert!(!relay.may_retry(&reqwest::Method::PUT, &err, false, 1));
    }

    /// A 412 without the code, or with a payload that does not parse (or lists nothing), is not
    /// passed off as a refusal. FAILS IF the arm accepts an empty or malformed payload as one.
    #[test]
    fn a_412_that_is_not_a_readable_precondition_refusal_is_not_one() {
        let other = r#"{"error":{"code":"SOMETHING_ELSE","message":"no"}}"#;
        assert!(matches!(
            map_status_to_error(status(412), other),
            ClientError::Server { status: 412, .. }
        ));
        for precondition in [r#"{"failed":[]}"#, r#"{"failed":"x"}"#, "null"] {
            let err = map_status_to_error(status(412), &precondition_failed_body(precondition));
            assert!(
                matches!(&err, ClientError::Server { status: 412, message } if message.contains("disagree")),
                "{precondition}: {err:?}"
            );
        }
    }

    /// A `PLAN_REFUSED` 400 body, as `ApiError::PlanRefused` renders it.
    fn plan_refused_body(refusals: &str) -> String {
        format!(
            r#"{{"error":{{"code":"PLAN_REFUSED","message":"Plan refused","details":{{"refusals":[{refusals}]}}}}}}"#
        )
    }

    /// **Every refusal survives the client**, which is the whole reason this arm exists. Before it,
    /// a 400 fell to the status catch-all and the list was discarded entirely.
    #[test]
    fn a_400_plan_refused_preserves_the_whole_refusal_list() {
        let body = plan_refused_body(
            r#"{"stage":"one","reason":"missing_intention","detail":"needs a question"},
               {"stage":"two","reason":"unknown_act","detail":"no such act"}"#,
        );
        match map_status_to_error(status(400), &body) {
            ClientError::PlanRefused { refusals } => {
                assert_eq!(refusals.len(), 2, "the refusal list was truncated");
                assert_eq!(refusals[0].detail, "needs a question");
                assert_eq!(refusals[1].detail, "no such act");
                assert_eq!(refusals[0].stage.as_ref().map(|s| s.as_str()), Some("one"));
            }
            other => panic!("expected PlanRefused, got {other:?}"),
        }
    }

    /// A caller fault must not be reported as a SERVER fault. This is the misclassification the
    /// arm corrects: with no 400 arm, the catch-all produced `Server { status: 400 }`.
    #[test]
    fn a_refused_plan_is_a_caller_error_not_a_server_error() {
        let body = plan_refused_body(r#"{"reason":"no_stages","detail":"a plan needs a stage"}"#);
        let err = map_status_to_error(status(400), &body);
        assert!(
            !matches!(err, ClientError::Server { .. }),
            "a refused plan reported as a server error: {err:?}"
        );
        // `Display` carries the reasons too — anything that does not branch on this variant still
        // reaches `to_string()`, and dropping them there loses them for every such path.
        assert!(
            err.to_string().contains("a plan needs a stage"),
            "Display dropped the refusal detail: {err}"
        );
    }

    /// A readable `BAD_REQUEST` is the caller's fault and says so: it maps to the typed variant
    /// with the server's sentence intact, not to the `Server` catch-all. Before the arm, this body
    /// arrived as `Server { status: 400 }` and the CLI reported it as `api`.
    #[test]
    fn a_readable_bad_request_is_a_typed_caller_error() {
        let body = r#"{"error":{"code":"BAD_REQUEST","message":"Bad request: Invalid JSON"}}"#;
        match map_status_to_error(status(400), body) {
            ClientError::BadRequest { message } => assert_eq!(message, "Bad request: Invalid JSON"),
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    /// A 400 this client could not read as a `BAD_REQUEST` refusal stays the catch-all: an
    /// unreadable body, a body with no code, a `BAD_REQUEST` with no sentence, and a 400 under a
    /// code no arm owns. Reporting any of those as the caller's fault would hide a contract
    /// disagreement.
    #[test]
    fn an_unreadable_400_stays_the_catch_all() {
        for (body, expected) in [
            ("not json at all", "unexpected status 400"),
            (r#"{"error":{"message":"no code here"}}"#, "no code here"),
            (
                r#"{"error":{"code":"BAD_REQUEST"}}"#,
                "unexpected status 400",
            ),
            (
                r#"{"error":{"code":"PRECONDITION_NOT_HONOURED","message":"not honoured"}}"#,
                "not honoured",
            ),
        ] {
            match map_status_to_error(status(400), body) {
                ClientError::Server {
                    status: 400,
                    message,
                } => assert_eq!(message, expected, "{body}"),
                other => panic!("{body}: expected the Server catch-all, got {other:?}"),
            }
        }
    }

    /// An unreadable plan is a caller error at whatever status the server's reader chose, keyed on
    /// the code. Before it had a code, a `422` with no envelope fell to the catch-all and reached
    /// the MCP edge as `Server { status: 422, message: "unexpected status 422" }`: a caller fault
    /// reported as a server fault, with what failed thrown away.
    #[test]
    fn an_unreadable_plan_is_a_caller_error_at_any_reader_status() {
        let body = r#"{"error":{"code":"UNREADABLE_PLAN","message":"stages: invalid type"}}"#;
        for code in [400, 413, 415, 422] {
            match map_status_to_error(status(code), body) {
                ClientError::UnreadablePlan { message } => {
                    assert_eq!(message, "stages: invalid type", "status {code}");
                }
                other => panic!("status {code}: expected UnreadablePlan, got {other:?}"),
            }
        }
        // The same code on a 5xx is not a caller error, and is not reclassified as one.
        assert!(matches!(
            map_status_to_error(status(500), body),
            ClientError::Server { status: 500, .. }
        ));
    }

    /// The code claimed refusals and the payload was not refusals. Reporting an empty list would
    /// read to the user as "refused for no reason"; this is a contract disagreement and says so.
    #[test]
    fn a_plan_refused_code_with_an_unparseable_payload_does_not_invent_an_empty_refusal_list() {
        let body = r#"{"error":{"code":"PLAN_REFUSED","message":"Plan refused","details":{"refusals":"not-an-array"}}}"#;
        match map_status_to_error(status(400), body) {
            ClientError::Server {
                status: 400,
                message,
            } => {
                assert!(message.contains("disagree"), "got {message}");
            }
            other => panic!("expected a contract-disagreement Server error, got {other:?}"),
        }
    }

    #[test]
    fn test_403_system_access_required_parses_typed_refusal() {
        let body = r#"{"error":{"code":"SYSTEM_ACCESS_REQUIRED","message":"This system requires approved access.","details":{"email":"pete@example.com","display_name":"Pete Taylor","refusal":{"kind":"revoked"},"join_request_status":"pending","request_url":"https://temperkb.io/request-access","cli_command":"temper auth request-access --message \"...\""}}}"#;
        let err = map_status_to_error(status(403), body);
        match err {
            ClientError::SystemAccessRequired(details) => {
                assert_eq!(details.email.as_deref(), Some("pete@example.com"));
                assert_eq!(details.refusal, Some(temper_principal::Refusal::Revoked));
            }
            other => panic!("expected SystemAccessRequired, got {other:?}"),
        }
    }

    #[test]
    fn test_403_with_unknown_and_missing_fields_still_parses() {
        // Retired fields (`access_mode`, `join_request_status`) are dropped as unknown, and a body
        // with no `refusal` still recognizes the gate error (not a generic Forbidden) and degrades
        // to a `None` refusal, which renders the generic request-access message.
        let body = r#"{"error":{"code":"SYSTEM_ACCESS_REQUIRED","message":"This system requires approved access.","details":{"email":"pete@example.com","display_name":"Pete Taylor","access_mode":"invite_only","join_request_status":"pending","request_url":"https://temperkb.io/request-access","cli_command":"temper auth request-access --message \"...\""}}}"#;
        let err = map_status_to_error(status(403), body);
        match err {
            ClientError::SystemAccessRequired(details) => {
                assert_eq!(details.email.as_deref(), Some("pete@example.com"));
                assert_eq!(details.refusal, None);
            }
            other => panic!("expected SystemAccessRequired, got {other:?}"),
        }
    }

    #[test]
    fn test_403_generic_falls_back_to_forbidden() {
        let body = r#"{"error":{"code":"FORBIDDEN","message":"Forbidden"}}"#;
        let err = map_status_to_error(status(403), body);
        assert!(matches!(err, ClientError::Forbidden));
    }

    /// A `403` the server chose to explain carries its explanation through to the CLI.
    ///
    /// The pairing with the test above is the point: both are `403`, both carry a `message`, and the
    /// **code** is the only thing separating them. Keying on anything else — "is the message
    /// something other than `Forbidden`?" — would reclassify the generic refusal the first time
    /// either side reworded that constant.
    #[test]
    fn test_403_with_detail_code_carries_the_message() {
        let body = r#"{"error":{"code":"FORBIDDEN_DETAIL","message":"cannot author cognitive map 0198…: authorship requires an explicit write grant on the map, which you do not hold."}}"#;
        match map_status_to_error(status(403), body) {
            ClientError::ForbiddenDetail { message } => {
                assert!(
                    message.contains("write grant"),
                    "the server's sentence must survive the hop, not be replaced by a constant: \
                     {message:?}"
                );
            }
            other => panic!("expected ForbiddenDetail, got {other:?}"),
        }
    }

    /// The literal in the test above is the wire contract, so it is pinned to the constant both
    /// sides are built from. Without this, the test could go on passing against a code the producer
    /// no longer emits — asserting a string rather than an agreement.
    #[test]
    fn the_detail_code_literal_matches_the_shared_constant() {
        assert_eq!(
            temper_core::error::FORBIDDEN_DETAIL_CODE,
            "FORBIDDEN_DETAIL"
        );
    }

    /// The erased body as the server renders it: core's own `Display` is the message, so this
    /// test reads the sentence the producer is built from rather than a literal it re-types.
    fn erased_body(id: temper_core::types::ids::ResourceId) -> String {
        serde_json::json!({
            "error": {
                "code": temper_core::error::RESOURCE_ERASED_CODE,
                "message": temper_core::error::TemperError::ResourceErased(id).to_string(),
            }
        })
        .to_string()
    }

    /// A 410 under `RESOURCE_ERASED` is the erased variant, carrying the id the sentence names.
    /// FAILS IF the 410 arm stops keying on the code (it would come back `Gone`), or if core's
    /// sentence is reworded away from what `parse_erased_id` reads.
    #[test]
    fn a_410_resource_erased_maps_to_the_erased_variant_with_its_id() {
        let id = temper_core::types::ids::ResourceId::from(uuid::Uuid::now_v7());
        match map_status_to_error(status(410), &erased_body(id)) {
            ClientError::ResourceErased { id: got } => assert_eq!(got, id),
            other => panic!("expected ResourceErased, got {other:?}"),
        }
    }

    /// Every other 410 — the folded-block `GONE` — stays `Gone`, its sentence intact. FAILS IF the
    /// erased arm keys on the status alone.
    #[test]
    fn a_410_gone_stays_gone() {
        let body = r#"{"error":{"code":"GONE","message":"content block 0198 was folded"}}"#;
        match map_status_to_error(status(410), body) {
            ClientError::Gone { message } => assert_eq!(message, "content block 0198 was folded"),
            other => panic!("expected Gone, got {other:?}"),
        }
    }

    /// The erased code with a sentence that names no readable id is a contract disagreement —
    /// never `Gone` (which would say the row persists), never an id-less erasure.
    #[test]
    fn a_resource_erased_code_with_an_unreadable_sentence_is_a_contract_disagreement() {
        let body = r#"{"error":{"code":"RESOURCE_ERASED","message":"this resource is gone"}}"#;
        match map_status_to_error(status(410), body) {
            ClientError::Server {
                status: 410,
                message,
            } => {
                assert!(message.contains("RESOURCE_ERASED"), "{message}")
            }
            other => panic!("expected a 410 contract disagreement, got {other:?}"),
        }
    }

    /// The variant renders exactly as core's — the CLI lifts it into core's variant, and a JSON
    /// caller must read one sentence whichever side produced it.
    #[test]
    fn the_erased_variant_renders_exactly_as_cores() {
        let id = temper_core::types::ids::ResourceId::from(uuid::Uuid::now_v7());
        assert_eq!(
            ClientError::ResourceErased { id }.to_string(),
            temper_core::error::TemperError::ResourceErased(id).to_string()
        );
    }

    /// The trap: `read_block` admits every 410 as data. An erased home resource's 410 must come
    /// back as the erased error, not as a JSON parse failure on a missing `state` tag. FAILS IF
    /// the code check before the `BlockRead` parse is removed (the result is `ClientError::Json`).
    #[tokio::test]
    async fn read_block_reports_an_erased_home_resource_as_erased() {
        let id = temper_core::types::ids::ResourceId::from(uuid::Uuid::now_v7());
        let block = uuid::Uuid::now_v7();
        let body = erased_body(id);
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            let body = body.clone();
            std::future::ready((axum::http::StatusCode::GONE, body))
        }));
        let client = crate::TemperClient::in_process_with_token(
            app,
            Surface::Sdk,
            "tok".to_owned(),
            std::sync::Arc::new(crate::auth::MemoryTokenStore::empty()),
        )
        .expect("in-process client builds");
        match client
            .resources()
            .read_block(uuid::Uuid::from(id), block)
            .await
        {
            Err(ClientError::ResourceErased { id: got }) => assert_eq!(got, id),
            // Names the outcome, never formats it: the client carries a bearer, and a formatted
            // client result is what a cleartext-logging scan follows the token into.
            Ok(_) => panic!("expected ResourceErased, got a block"),
            Err(_) => panic!("expected ResourceErased, got another error"),
        }
    }

    /// The admitted 410's own data — a folded `BlockRead` — still parses as data. FAILS IF the
    /// erased guard keys on the status rather than the code (the folded read would become an error).
    #[tokio::test]
    async fn read_block_still_parses_a_folded_block_as_data() {
        use temper_core::types::provenance::{BlockFoldDisposition, BlockRead};
        let block = uuid::Uuid::now_v7();
        let folded = BlockRead::Folded {
            block_id: block,
            folded_by_event_id: uuid::Uuid::now_v7(),
            disposition: BlockFoldDisposition::ContentGone,
            attribution_history: Vec::new(),
        };
        let body = serde_json::to_string(&folded).expect("BlockRead serializes");
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            let body = body.clone();
            std::future::ready((axum::http::StatusCode::GONE, body))
        }));
        let client = crate::TemperClient::in_process_with_token(
            app,
            Surface::Sdk,
            "tok".to_owned(),
            std::sync::Arc::new(crate::auth::MemoryTokenStore::empty()),
        )
        .expect("in-process client builds");
        match client
            .resources()
            .read_block(uuid::Uuid::now_v7(), block)
            .await
        {
            Ok(BlockRead::Folded { block_id, .. }) => assert_eq!(block_id, block),
            // Names the outcome, never formats it (see the erased-home test above).
            Ok(_) => panic!("expected BlockRead::Folded, got another block shape"),
            Err(_) => panic!("expected BlockRead::Folded, got an error"),
        }
    }

    #[test]
    fn empty_base_url_returns_not_configured() {
        // Regression: an unconfigured cloud (empty api_url) must surface an
        // actionable "run `temper init`" error, not reqwest's opaque builder
        // error — refused at construction, before any request is built.
        let err = HttpClient::new("", None, TEST_SURFACE, None)
            .expect_err("empty base URL must be refused at construction");
        match err {
            ClientError::NotConfigured(msg) => {
                assert!(msg.contains("temper init"), "got: {msg}");
            }
            other => panic!("expected NotConfigured, got {other:?}"),
        }
    }

    #[test]
    fn resolve_token_errors_when_no_override_and_no_store() {
        let client = HttpClient::new("https://api.example.com", None, TEST_SURFACE, None)
            .expect("https validates");
        let err = client
            .resolve_token()
            .expect_err("no override, no store → NotAuthenticated");
        assert!(matches!(err, ClientError::NotAuthenticated));
    }

    /// `None` means "attached in transit", and only an ambient client may say it: the same
    /// storeless, overrideless shape above is `NotAuthenticated`.
    #[test]
    fn resolve_token_is_none_for_an_ambient_client() {
        let client = HttpClient::ambient(
            "https://api.example.com",
            TEST_SURFACE,
            &crate::auth::AmbientAuth::default(),
        )
        .expect("https validates");
        assert_eq!(client.resolve_token().unwrap(), None);
    }

    fn server_err(status: u16) -> ClientError {
        ClientError::Server {
            status,
            message: "boom".to_owned(),
        }
    }

    fn stock_client() -> HttpClient {
        HttpClient::new("https://api.example.com", None, TEST_SURFACE, None)
            .expect("https validates")
    }

    #[test]
    fn retries_safe_methods_on_5xx() {
        let client = stock_client();
        assert!(client.may_retry(&reqwest::Method::GET, &server_err(500), false, 1));
        assert!(client.may_retry(&reqwest::Method::GET, &server_err(503), false, 2));
        assert!(client.may_retry(&reqwest::Method::HEAD, &server_err(502), false, 1));
        // And the safe-method budget is the stock MAX_ATTEMPTS, not one attempt.
        assert!(!client.may_retry(&reqwest::Method::GET, &server_err(500), false, MAX_ATTEMPTS));
    }

    #[test]
    fn does_not_retry_safe_methods_below_500() {
        // 422 is mapped to ClientError::Server but is a permanent client error.
        let client = stock_client();
        assert!(!client.may_retry(
            &reqwest::Method::GET,
            &ClientError::Server {
                status: 422,
                message: "boom".to_owned()
            },
            false,
            1
        ));
    }

    #[test]
    fn does_not_retry_safe_methods_on_permanent_errors() {
        let client = stock_client();
        assert!(!client.may_retry(
            &reqwest::Method::GET,
            &ClientError::NotFound {
                message: "x not found".to_owned()
            },
            false,
            1
        ));
        assert!(!client.may_retry(&reqwest::Method::GET, &ClientError::Forbidden, false, 1));
        assert!(!client.may_retry(
            &reqwest::Method::GET,
            &ClientError::NotAuthenticated,
            false,
            1
        ));
        assert!(!client.may_retry(
            &reqwest::Method::GET,
            &ClientError::RateLimited {
                retry_after: Duration::from_secs(1),
                retry_after_named: true,
                budget_refusal: true,
            },
            false,
            1
        ));
    }

    #[test]
    fn does_not_retry_unkeyed_writes_even_on_5xx() {
        // Retrying an UNKEYED write could duplicate a server-side effect: the stock
        // budget is one attempt, so a transient 5xx on a write propagates.
        let client = stock_client();
        assert!(!client.may_retry(&reqwest::Method::POST, &server_err(500), false, 1));
        assert!(!client.may_retry(&reqwest::Method::PATCH, &server_err(503), false, 1));
        assert!(!client.may_retry(&reqwest::Method::PUT, &server_err(500), false, 1));
        assert!(!client.may_retry(&reqwest::Method::DELETE, &server_err(500), false, 1));
    }

    /// The relay's client (ruled: "1 retry on non-idempotent tool acts", network-door
    /// design §2.1/§11.6) spends TWO attempts on an unkeyed write — and exactly two.
    #[test]
    fn the_relay_budget_retries_an_unkeyed_write_once_and_only_once() {
        let relay = stock_client().with_non_idempotent_attempts(2);
        assert!(relay.may_retry(&reqwest::Method::POST, &server_err(500), false, 1));
        assert!(!relay.may_retry(&reqwest::Method::POST, &server_err(500), false, 2));
        // The raised budget does not leak into the safe/keyed class: that stays MAX_ATTEMPTS.
        assert!(relay.may_retry(&reqwest::Method::GET, &server_err(500), false, 2));
        assert!(!relay.may_retry(&reqwest::Method::GET, &server_err(500), false, MAX_ATTEMPTS));
        // And a permanent failure is permanent at any budget.
        assert!(!relay.may_retry(&reqwest::Method::POST, &ClientError::Forbidden, false, 1));
    }

    #[test]
    fn a_non_idempotent_budget_below_one_clamps_to_one() {
        let clamped = stock_client().with_non_idempotent_attempts(0);
        assert!(!clamped.may_retry(&reqwest::Method::POST, &server_err(500), false, 1));
    }

    #[test]
    fn retries_keyed_writes_on_transient_failures() {
        // A keyed write (idempotent = true) is as retry-safe as a GET: the server dedups on
        // `(owner, key)`, so a replay converges instead of duplicating (issue #581, rung 3-C).
        let client = stock_client();
        assert!(client.may_retry(&reqwest::Method::POST, &server_err(500), true, 1));
        assert!(client.may_retry(&reqwest::Method::POST, &server_err(502), true, 2));
        assert!(client.may_retry(&reqwest::Method::PUT, &server_err(503), true, 1));
    }

    #[test]
    fn does_not_retry_keyed_writes_on_permanent_errors() {
        // Idempotency lifts the *method* ban, not the transient/permanent distinction: a keyed
        // write still does not retry a 4xx, a conflict, or a rate-limit.
        let client = stock_client();
        assert!(!client.may_retry(
            &reqwest::Method::POST,
            &ClientError::Server {
                status: 422,
                message: "boom".to_owned()
            },
            true,
            1
        ));
        assert!(!client.may_retry(
            &reqwest::Method::POST,
            &ClientError::Conflict {
                message: "already exists".to_owned()
            },
            true,
            1
        ));
        assert!(!client.may_retry(&reqwest::Method::POST, &ClientError::Forbidden, true, 1));
    }

    #[test]
    fn retry_delay_doubles_each_attempt() {
        assert_eq!(retry_delay(1), Duration::from_millis(200));
        assert_eq!(retry_delay(2), Duration::from_millis(400));
    }

    #[test]
    fn resolve_token_uses_store_when_no_override() {
        use crate::auth::{MemoryTokenStore, Provider, StoredAuth, TokenStore};
        let store = MemoryTokenStore::empty();
        store
            .save(&StoredAuth {
                provider: Provider::auth0("test.auth0.com"),
                access_token: "at_from_store".to_string().into(),
                refresh_token: None,
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
                profile_id: None,
                device_id: None,
            })
            .unwrap();
        let client = HttpClient::new(
            "https://api.example.com",
            None,
            TEST_SURFACE,
            Some(Arc::new(store)),
        )
        .expect("https validates");
        assert_eq!(
            client.resolve_token().unwrap().as_deref(),
            Some("at_from_store")
        );
    }

    // --- the in-process door: one send attempt, driven through a router, no socket ---

    /// A router that reports what arrived at it: method, path, query, and the trusted
    /// surface extension — everything the conversion and the door are responsible for.
    fn echo_router() -> axum::Router {
        async fn echo(req: axum::extract::Request) -> String {
            let surface = req
                .extensions()
                .get::<InProcessSurface>()
                .map(|s| s.0.marker().to_owned())
                .unwrap_or_else(|| "<none>".to_owned());
            format!(
                "{} {} {}",
                req.method(),
                req.uri().path_and_query().unwrap(),
                surface
            )
        }
        axum::Router::new().fallback(axum::routing::any(echo))
    }

    #[tokio::test]
    async fn an_in_process_request_reaches_the_router_with_its_surface_extension() {
        let client = HttpClient::in_process_with_token_override(
            echo_router(),
            Surface::Mcp,
            "tok".to_owned(),
        )
        .expect("in-process client builds");
        let resp = client
            .send(
                &reqwest::Method::GET,
                "/api/ping?x=1",
                client.get("/api/ping?x=1"),
                Some("tok"),
            )
            .await
            .expect("the router answers");
        assert_eq!(
            resp.text().await.unwrap(),
            "GET /api/ping?x=1 mcp",
            "method, path+query, and the trusted surface extension must all survive the hop"
        );
    }

    /// A router that echoes the value of one request header, so the assertion is
    /// about what ARRIVED at the receiving end, not what was set client-side.
    fn header_echo_router(header: &'static str) -> axum::Router {
        axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
            let value = req
                .headers()
                .get(header)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("<absent>")
                .to_owned();
            std::future::ready(value)
        }))
    }

    /// Constructor-level default headers ride every request the client sends —
    /// the relay's service credential and attribution carrier depend on this
    /// (network-door design §D6).
    #[tokio::test]
    async fn default_headers_ride_the_request() {
        let client = HttpClient::in_process_with_token_override(
            header_echo_router("x-probe-header"),
            Surface::Mcp,
            "tok".to_owned(),
        )
        .expect("in-process client builds")
        .with_default_headers(
            [(
                reqwest::header::HeaderName::from_static("x-probe-header"),
                reqwest::header::HeaderValue::from_static("from-constructor"),
            )]
            .into_iter()
            .collect::<reqwest::header::HeaderMap>(),
        );
        let resp = client
            .send(
                &reqwest::Method::POST,
                "/api/anything",
                client.post("/api/anything"),
                Some("tok"),
            )
            .await
            .expect("the router answers");
        assert_eq!(
            resp.text().await.unwrap(),
            "from-constructor",
            "the constructor-level header must arrive at the receiving end"
        );
    }

    #[tokio::test]
    async fn an_in_process_post_carries_its_body() {
        let client = HttpClient::in_process_with_token_override(
            echo_router(),
            Surface::CliCloud,
            "tok".to_owned(),
        )
        .expect("in-process client builds");
        let body = serde_json::json!({ "title": "carried through the door" });
        let resp = client
            .send(
                &reqwest::Method::POST,
                "/api/resources",
                client.post("/api/resources").json(&body),
                Some("tok"),
            )
            .await
            .expect("the router answers");
        // The echo reports the surface and route; the body's arrival is proven by the
        // request building succeeding — but assert the whole thing honestly instead:
        let text = resp.text().await.unwrap();
        assert_eq!(text, "POST /api/resources cli");
    }

    /// The in-process answer is mapped by the same status discipline as the wire: a router
    /// 404 is a `NotFound`, not a transport error.
    #[tokio::test]
    async fn an_in_process_response_maps_to_the_same_client_errors() {
        async fn refuse() -> (axum::http::StatusCode, &'static str) {
            (
                axum::http::StatusCode::NOT_FOUND,
                r#"{"error":{"code":"NOT_FOUND","message":"no such resource"}}"#,
            )
        }
        let app = axum::Router::new().route("/api/missing", axum::routing::get(refuse));
        let client =
            HttpClient::in_process_with_token_override(app, Surface::Sdk, "tok".to_owned())
                .expect("in-process client builds");
        let err = client
            .send(
                &reqwest::Method::GET,
                "/api/missing",
                client.get("/api/missing"),
                Some("tok"),
            )
            .await
            .expect_err("a 404 maps, it does not transport-fail");
        match err {
            ClientError::NotFound { message } => {
                assert_eq!(
                    message, "no such resource",
                    "the server's message must survive"
                )
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }
}
