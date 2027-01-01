use std::time::Duration;

use temper_core::error::CliAccessDetails;
use temper_core::types::query::validate::PlanRefusal;

/// Render every refusal, one per line, for [`ClientError::PlanRefused`]'s `Display`.
///
/// **The list is rendered here rather than only by the command**, because a caller that does not
/// branch on this variant still reaches `Display` — `temper-cli`'s `client_err_to_temper` maps any
/// unmatched `ClientError` to `TemperError::Api(e.to_string())`. Putting the refusals only in the
/// command's renderer would mean every other path silently reports "the plan was refused" and
/// drops the reasons, which is the exact loss this variant exists to prevent.
fn render_refusals(refusals: &[PlanRefusal]) -> String {
    refusals
        .iter()
        .map(|r| match &r.stage {
            Some(stage) => format!("\n  {}: {}", stage.as_str(), r.detail),
            None => format!("\n  {}", r.detail),
        })
        .collect()
}

/// `#[non_exhaustive]`: this is published surface (`temperkb-client`), and a new variant must be an
/// additive release. A downstream `match` needs a wildcard arm; inside this workspace nothing
/// changes for `temper-client` itself, and the other crates already fall through to `Display`.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    #[error("not authenticated — run `temper auth login`")]
    NotAuthenticated,

    /// A `401` whose body carried the API's error envelope, preserved verbatim.
    ///
    /// The stock `NotAuthenticated` discards the body — the right shape for the CLI,
    /// whose only remedy is re-login, and the shape that destroyed the information the
    /// MCP relay's tool layer needs to speak the right refusal sentence post-edge
    /// (deactivated vs machine-credential refusal vs expired-in-flight all arrive as
    /// 401s with distinct bodies; see the network-door design §3). The variant is an
    /// EXTEND, not a re-voice: its `Display` is **byte-identical** to
    /// [`Self::NotAuthenticated`], so every caller that does not pattern-match — the
    /// CLI above all — renders exactly what it rendered before. The relay matches on
    /// the variant to read `.message`; nobody else needs to know it exists.
    ///
    /// A 401 without a parseable envelope body (the MCP edge's own plain-text
    /// refusal, a platform 401) stays [`Self::NotAuthenticated`] — the preserved-body
    /// channel exists only where the API actually spoke.
    #[error("not authenticated — run `temper auth login`")]
    UnauthorizedDetails { message: String },

    /// A `401` to a client whose credential is held outside the process (`TEMPER_AUTH=ambient`).
    ///
    /// Distinct from [`Self::NotAuthenticated`] because the remedy is: logging in writes a disk
    /// grant this mode never reads, so "run `temper auth login`" would send the caller the wrong
    /// way. The fix lives in whatever attaches the credential in transit. `message` is the API's
    /// envelope message when it sent one.
    ///
    /// A credential from a retired issuer is told to be replaced, and
    /// the API's sentence is left out: it is written for every kind of client.
    #[error("{}", ambient_refused_text(.message.as_deref()))]
    AmbientRefused { message: Option<String> },

    #[error("token expired")]
    TokenExpired,

    /// The stored credential came from a sign-in server this instance no longer uses, so its
    /// refresh token is not sent anywhere. Holds in either direction of a change of sign-in
    /// server; the remedy is the same.
    #[error("the sign-in server for this instance has changed — run `temper auth login` to sign in again")]
    SignInServerChanged,

    /// The instance's description of its sign-in server could not be read or did not pass the
    /// checks it must. Nothing was sent and the stored credential is untouched; trying again
    /// later may succeed.
    #[error(
        "could not read this instance's sign-in server from {url}: {reason}; try again shortly"
    )]
    SignInServerUnreadable { url: String, reason: String },

    /// The token endpoint in `TEMPER_M2M_TOKEN_URL` refused the machine credential with a `4xx`.
    /// `code` is the RFC 6749 `error` it named, when it named one; nothing else of its answer is
    /// kept.
    #[error(
        "the machine credential in TEMPER_M2M_* was refused by its token endpoint ({status}{}) — \
         check TEMPER_M2M_CLIENT_ID, TEMPER_M2M_CLIENT_SECRET and TEMPER_M2M_AUDIENCE",
        .code.as_deref().map(|c| format!(": {c}")).unwrap_or_default()
    )]
    MachineCredentialRefused { status: u16, code: Option<String> },

    /// A `401` from the API to a token minted from the machine credential in `TEMPER_M2M_*`. The
    /// client mints once more and sends the request again first, unless the refusal names the
    /// machine credential itself or the body cannot be sent again. Distinct from
    /// [`Self::NotAuthenticated`] because logging in writes a disk grant this mode never reads.
    /// `message` is the API's envelope message when it sent one.
    ///
    /// A credential from a retired issuer is told to be replaced, and
    /// the API's sentence is left out: it is written for every kind of client.
    #[error("{}", machine_token_refused_text(.message.as_deref()))]
    MachineTokenRefused { message: Option<String> },

    /// The token endpoint in `TEMPER_M2M_TOKEN_URL` answered with something that is not a usable
    /// token: a redirect, a `5xx`, or a `2xx` without a Bearer token and a usable `expires_in`.
    #[error("the token endpoint in TEMPER_M2M_TOKEN_URL answered {status} without a usable token: {detail}")]
    MachineCredentialUnusable { status: u16, detail: String },

    #[error("forbidden")]
    Forbidden,

    /// A `403` whose message is load-bearing — the server named the capability it refused, which it
    /// does only for a caller who already reads the subject (see
    /// [`temper_core::error::TemperError::ForbiddenDetail`]).
    ///
    /// Discriminated by the wire `code` being [`temper_core::error::FORBIDDEN_DETAIL_CODE`], exactly
    /// as the `422` arm discriminates `CONTENT_INTEGRITY` — never by sniffing whether the message
    /// happens to differ from the constant `"Forbidden"`.
    ///
    /// Renders bare, like [`Self::NotFound`]: the server's sentence is the whole message, so
    /// `client_err_to_temper` carries it through to the CLI without a label stacked on a label.
    #[error("{message}")]
    ForbiddenDetail { message: String },

    #[error("system access required")]
    SystemAccessRequired(Box<CliAccessDetails>),

    /// Carries the server's own message verbatim and renders it bare.
    ///
    /// This was `{ resource: String }`, parsed from an `error.resource` field the server has
    /// never emitted — `openapi.json` publishes `code`, `message`, `details` and nothing else —
    /// so every real 404 fell through to the `"unknown"` default and rendered `unknown not
    /// found`. It now reads `error.message`, exactly as the 409, 422 and 5xx arms beside it
    /// always have.
    #[error("{message}")]
    NotFound { message: String },

    /// 410 Gone — the addressed thing PERSISTS but is gone for this operation: a folded
    /// content block under write addressing (the defined-dangling-state design). Distinct
    /// from [`Self::NotFound`] so the folded state is named, never collapsed into "never
    /// existed"; carries the server's sentence verbatim and renders it bare, like NotFound.
    #[error("{message}")]
    Gone { message: String },

    /// 410 under [`temper_core::error::RESOURCE_ERASED_CODE`] — the addressed resource was
    /// ERASED and the caller holds standing on the husk. Distinct from [`Self::Gone`] (a folded
    /// block, whose row survives and can still be addressed) and from [`Self::NotFound`] (which
    /// may be a soft delete, a move, or an unreadable resource): this is the one answer that
    /// licenses a client to drop its local copy.
    ///
    /// Discriminated by the wire `code`, exactly as the 403 arm discriminates
    /// `FORBIDDEN_DETAIL` — never by the message. **Carries the id, not the message**: the
    /// envelope carries no `details` by design (the server's own test asserts it), so the id
    /// rides only in the fixed sentence `resource <id> was erased`, and every consumer that acts
    /// on the variant needs the id as a typed value — the CLI to lift it to
    /// [`temper_core::error::TemperError::ResourceErased`], whose wire code a JSON caller
    /// branches on. Parsing it once, here, against core's own `Display`, is what keeps that
    /// parse in one place; a sentence that does not parse is a contract disagreement, reported
    /// as such (see `map_status_to_error`), never guessed at. Renders exactly as core's variant.
    #[error("resource {id} was erased")]
    ResourceErased {
        id: temper_core::types::ids::ResourceId,
    },

    #[error("conflict: {message}")]
    Conflict { message: String },

    /// An ordinary caller-fixable refusal (HTTP 400, code
    /// [`temper_core::error::BAD_REQUEST_CODE`]): the input named in `message` is the caller's to
    /// correct. `message` is the server's sentence as sent, `Bad request: ` prefix included.
    ///
    /// Distinct from [`Self::Server`] because the body was read: the server named the refusal's
    /// kind. A 400 whose body this client could not read, or that carries another code, stays
    /// `Server { status: 400 }`, so a contract disagreement is never reported as the caller's
    /// fault. Never retried: the same request is refused the same way.
    #[error("{message}")]
    BadRequest { message: String },

    /// An append or finalize on an ingest that has ended (HTTP 409, code
    /// [`temper_core::error::INGEST_ENDED_CODE`]): the resource's ingest is `cancelled` or
    /// `abandoned`. Distinct from [`Self::Conflict`] because it is **not** resumable: a resuming
    /// caller drops its resume record and starts a new upload. Discriminated by the wire `code`,
    /// as the `422` arm discriminates `CONTENT_INTEGRITY` — never by sniffing the message.
    #[error("{message}")]
    IngestEnded { message: String },

    /// A `400` from `POST /api/query`: the composition will not run, and **every** static reason
    /// came back at once.
    ///
    /// A **caller** error, deliberately not routed through [`Self::Server`]. Before this variant a
    /// 400 fell to the status catch-all and arrived as `Server { status: 400 }` — the refusal list
    /// discarded and a caller fault reported to the user as a server fault.
    ///
    /// Keeping it a `Vec` rather than a joined string is the whole point. `validate` returns every
    /// refusal rather than the first *"because a caller repairing a plan should see all of it in
    /// one round trip"*; that property is real for raw HTTP and absent for the CLI unless the
    /// client carries the list through structured.
    ///
    /// Discriminated by the wire `code` being [`temper_core::error::PLAN_REFUSED_CODE`], exactly as
    /// the `403` and `422` arms discriminate theirs — never by sniffing for a `details` object,
    /// which would reclassify the moment another error learned to carry one.
    #[error("the plan was refused:{}", render_refusals(.refusals))]
    PlanRefused { refusals: Vec<PlanRefusal> },

    /// The server could not read the body — a composition (`/api/query`) or an artifact ask
    /// (`/api/data-artifacts/ask`): malformed JSON, a value of the wrong type, a name outside a
    /// closed vocabulary, or an ask's position the store cannot hold — so there is nothing to
    /// answer and no refusal list. A **caller** error, like [`Self::PlanRefused`], and the message
    /// is the server's own account of what failed (bounded by the server). The `Display` text says
    /// "plan" for both bodies, as [`Self::PlanRefused`]'s does, because the wire code is shared.
    ///
    /// Discriminated by the wire `code` being [`temper_core::error::UNREADABLE_PLAN_CODE`], at any
    /// status the reader chose. A caller that sends bodies it never parsed — the MCP edge relays
    /// plans and asks unread — depends on this to report the server's sentence rather than a
    /// server fault.
    #[error("the plan could not be read: {message}")]
    UnreadablePlan { message: String },

    /// A finalize raw-bytes integrity check failed (HTTP 422, `CONTENT_INTEGRITY`) — the stored bytes
    /// do not match the caller's declared hash (W2 PR 5). Distinct from `Conflict` because it is **not**
    /// resumable: the caller must discard the poisoned resource and re-upload, not retry.
    #[error("content integrity check failed: {message}")]
    ContentIntegrity { message: String },

    /// A data-artifact write the system declined for reasons the caller can act on — the
    /// SQL wrapper's refusal vocabulary (a missing namespace, an unrecognized enforcement
    /// term) or the enforcing-shape verdict's per-violation detail. A `400` from the
    /// data-artifact write routes, deliberately **not** routed through [`Self::Server`]:
    /// before this variant the refusal surfaced as `Server { status: 500 }` with the
    /// generic internal body — a caller fault reported as a server fault, and the refusal
    /// teaching nothing. Discriminated by the wire `code` being
    /// [`temper_core::error::DATA_ARTIFACT_REFUSAL_CODE`], exactly as the 403 and 422 arms
    /// discriminate theirs — never by sniffing the message. Renders bare: the refusal's
    /// own words are the whole message.
    #[error("{message}")]
    DataArtifactRefusal { message: String },

    /// A conditional write whose expectations did not all hold (HTTP 412, code
    /// [`temper_core::error::PRECONDITION_FAILED_CODE`]): nothing was applied. `failure` lists every
    /// failed expectation with the value there now, which the server sends only to a caller who
    /// can read the resource.
    ///
    /// **`Display` names the failed keys and never a value**, exactly as core's
    /// [`TemperError::PreconditionFailed`](temper_core::error::TemperError::PreconditionFailed)
    /// does: the sentence reaches logs (the retry loop's warning, `client_err_to_temper`'s
    /// fallback), so values travel only in `failure`.
    ///
    /// Not retried: the server judged the guard and it failed, so the same request would fail
    /// the same way. A `current` equal to the value this caller was writing means an earlier
    /// attempt of its own landed (a lost answer, then a replay).
    #[error("{}", .failure.message())]
    PreconditionFailed {
        failure: temper_core::types::precondition::PreconditionFailure,
    },

    /// The request was refused for rate (HTTP 429). This client never re-sends a `429` itself;
    /// when to try again is the caller's call.
    #[error("rate limited — retry after {retry_after:?}")]
    RateLimited {
        /// The wait the answer's `Retry-After` header named, or a short fallback when it named
        /// none (`retry_after_named` is then false).
        retry_after: Duration,
        /// Whether `retry_after` is the answer's own `Retry-After`, not the fallback.
        retry_after_named: bool,
        /// Whether the body is temper's own budget refusal (`error.code`
        /// [`temper_core::error::TOO_MANY_REQUESTS_CODE`]). A `429` without it came from
        /// something in front of the API, such as an edge rule or a proxy.
        budget_refusal: bool,
    },

    /// A write that waited on a row lock past the server's bound and was rolled back having
    /// applied nothing (HTTP 503, code [`temper_core::error::RESOURCE_BUSY_CODE`]). Distinct from
    /// [`Self::Server`] because it carries a promise a `500` does not: sending the same request
    /// again cannot double-apply. So `HttpClient` retries it for every method, unkeyed writes
    /// included, which it never does for a `Server` error, waiting `retry_after`: the wait the
    /// answer's `Retry-After` header named, or a short fallback when the header was missing.
    ///
    /// The promise covers the whole call. A write that ends busy after an earlier send of it got no
    /// clear answer is a [`Self::Server`] with status 503 instead, whose message says that the
    /// earlier send may have been applied.
    #[error("{message}")]
    ResourceBusy {
        message: String,
        retry_after: Duration,
    },

    #[error("server error ({status}): {message}")]
    Server { status: u16, message: String },

    /// A required cloud-configuration field (API URL, OAuth callback URL) is
    /// empty, or an endpoint is configured with a scheme this client refuses —
    /// plaintext `http` off the loopback interface, which would put a
    /// credential on the wire in the clear (see [`crate::endpoint`]). Surfaced
    /// before any network attempt so the user gets an actionable "run
    /// `temper init`" or "use https" message instead of a cryptic reqwest
    /// "builder error" (empty base URL) or an Auth0 "Oops" page (empty
    /// `redirect_uri`). See the regression from baked-in defaults being
    /// removed in favor of per-instance config.
    #[error("{0}")]
    NotConfigured(String),

    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Other(String),
}

impl ClientError {
    /// True if this error indicates the server could not be reached
    /// (DNS failure, connection refused, TCP timeout, TLS handshake, etc.).
    /// False for responses from the server itself (4xx/5xx, auth, conflicts).
    pub fn is_network(&self) -> bool {
        matches!(self, ClientError::Network(_))
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// A failed request, and whether it may have been applied all the same.
///
/// The client re-sends some failed requests itself and reports only the last answer. When an earlier
/// send got no clear answer, that last answer does not speak for it: a refusal such as
/// [`ClientError::RateLimited`] says that *its* send applied nothing, and the earlier one may have
/// landed.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
#[non_exhaustive]
pub struct SendFailure {
    /// The error the request ended on: the last send's, or that of a token request between sends.
    pub error: ClientError,
    /// Whether any send of the request ended without a clear answer: a transport error, a 5xx other
    /// than `RESOURCE_BUSY` (a gateway can send one after the server committed), or a success whose
    /// body could not be read.
    pub may_have_applied: bool,
}

impl SendFailure {
    /// A failure before anything was sent.
    pub(crate) fn unsent(error: ClientError) -> Self {
        Self {
            error,
            may_have_applied: false,
        }
    }

    /// A success whose body could not be read.
    pub(crate) fn unread(error: ClientError) -> Self {
        Self {
            error,
            may_have_applied: true,
        }
    }
}

impl From<SendFailure> for ClientError {
    fn from(failure: SendFailure) -> Self {
        failure.error
    }
}

/// Whether the send that was answered `error` may have been applied: see
/// [`SendFailure::may_have_applied`]. Ask it only of a send's own error, never of a token request's.
pub(crate) fn outcome_unclear(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Network(_) | ClientError::Server { status: 500.., .. }
    )
}

/// Whether the API's `401` says the credential came from an issuer the instance has retired. The
/// envelope carries it as `ApiError::Unauthorized` displays it, after `Unauthorized: `.
pub(crate) fn names_retired_issuer(message: &str) -> bool {
    message
        .strip_prefix("Unauthorized: ")
        .unwrap_or(message)
        .starts_with(temper_core::error::RETIRED_ISSUER_CAUSE)
}

fn ambient_refused_text(message: Option<&str>) -> String {
    if message.is_some_and(names_retired_issuer) {
        return "the credential attached outside this process (TEMPER_AUTH=ambient) was issued by \
                a sign-in service this instance no longer uses — replace the secret this \
                environment attaches for the temper API host"
            .to_owned();
    }
    let cause = message.map(|m| format!(": {m}")).unwrap_or_default();
    format!(
        "the credential attached outside this process was refused (TEMPER_AUTH=ambient) — check \
         the secret this environment attaches for the temper API host{cause}"
    )
}

fn machine_token_refused_text(message: Option<&str>) -> String {
    if message.is_some_and(names_retired_issuer) {
        return "the machine credential in TEMPER_M2M_* belongs to a sign-in service this \
                instance no longer uses — get a new credential from the instance's operator, and \
                set TEMPER_M2M_CLIENT_ID, TEMPER_M2M_CLIENT_SECRET and TEMPER_M2M_TOKEN_URL from \
                it, with TEMPER_M2M_AUDIENCE if it names one"
            .to_owned();
    }
    let cause = message.map(|m| format!(": {m}")).unwrap_or_default();
    format!(
        "the API refused the token minted from the machine credential in TEMPER_M2M_*{cause} — \
         check that the machine principal is registered with this instance and that \
         TEMPER_M2M_AUDIENCE is the audience the instance expects"
    )
}
