//! The rate-limit seam: budgets per door, Postgres-backed, **default off**.
//!
//! Design authority: `temper-artifacts/specs/2026-08-31-tmpr22-rate-limit-seam-design.md`
//! (keying, counters, the refusal shape), and `temper-artifacts/plans/2026-11-30-per-principal-budgets.md`
//! (the per-principal doors, GCRA, observe mode). The load-bearing invariants are quoted in the doc
//! comments beside the code that enforces them.
//!
//! # The two invariants this seam exists to hold
//!
//! **The edge is a non-authority.** Every control the instance's security posture relies
//! on is present in what the repository deploys. Something fronting the instance may add
//! defence; it may never be the thing being relied upon. That is why every counter here
//! lives in Postgres — the substrate every horizontally-scaled instance already shares —
//! and why keying below refuses every edge-supplied input: an IP or a forwarded-for
//! header would make the edge load-bearing, and the register's negative face refuses
//! that before design begins.
//!
//! **A limit's number is chosen, never inherited.** Nothing in this module carries a
//! default limit, a default window, a default mode, or any fallback number: with the
//! environment unset the seam is *absent*, not silent. The operator chooses values in the
//! deployment environment; the instance reports what it parsed in one boot span event
//! ([`emit_boot_event`]).
//!
//! # Observe and enforce
//!
//! Every configured door counts exactly the same way in both modes ([`RateLimitMode`]). In
//! `enforce` a call past the budget is refused `429` with a `Retry-After`; in `observe` it
//! is admitted, and the request's span carries a `rate_limit.would_refuse` event naming the
//! door, the budget and the principal. Because a refusal never changes a door's state, the calls
//! observe traces are exactly the calls enforce would refuse under the same traffic. The mode is
//! required as soon as any budget is set: a budget with no stated mode refuses to boot.
//!
//! A counter statement that fails is answered by the mode too (`counter_failed`): `observe`
//! admits the call and records a `rate_limit.counter_error` event, since a mode that refuses
//! nothing cannot refuse on a broken counter either; `enforce` answers with the error, so an
//! enforced budget never admits a call it could not count.
//!
//! # Where the counters live (spec A2)
//!
//! *Count the canonical artifact where one exists; mint counter state only where no
//! artifact exists.* The opt-in doors therefore do not share one mechanism — their keys
//! differ by spec A1, and their counters by whether an artifact exists:
//!
//! | Door | Keyed on | Counted from | Mechanism | Per-instance consequence of the keying |
//! |---|---|---|---|---|
//! | reconcile pair (`internal_routes`) | the route itself | `kb_rate_counters`, a fixed window (no per-call artifact exists — the handlers trace only) | [`require_route_rate_limit`] middleware | one budget per route for the whole deployment: every signed caller shares it, so a flood from the one secret-bearer spends it for all |
//! | `POST /api/access/requests` | the verified JWT principal | the `kb_join_requests` rows themselves (the audit trail), a sliding window | the `create_join_request` guard | one budget per principal; other principals are untouched |
//! | the per-principal doors ([`PrincipalDoor`]; each variant names its routes) | the verified principal (person or machine), one budget per door shared across that door's routes | `kb_principal_rate_counters`, one GCRA row per principal and door, a foreign key to the profile (a refused or failed attempt leaves no artifact to count) | `require_principal_rate_limit` middleware (temper-api) over [`check_principal`] | one budget per principal and door across every instance; a principal past it is refused on that door's routes, other principals and other doors are untouched. It bounds a principal's call rate, not how many of its calls run at once, and many principals together are not bounded by it |
//!
//! **The per-principal doors are the expensive ones.** Each budgeted call costs one upsert on
//! the shared pool before the door's own work, so the cheap high-volume doors stay unbudgeted:
//! `GET /api/events/{ctx}/changes`, the single-resource reads, `POST /api/resources` and
//! `DELETE /api/resources/{id}`. A budget there would double the statements of the calls it
//! guards.
//!
//! **Why these five blob doors, and not the others.** Each of the five can hold a pool
//! connection across provider I/O or move request bytes into the database: commit and
//! finalize hold the content-hash lock across the provider existence check and a possible
//! restore-put, delete holds it across the byte release, append writes staged bytes, and
//! begin opens the staging that the other two fill. The blob read doors (`GET /api/blobs`,
//! `GET /api/blobs/{id}`, `GET /api/blobs/uploads/{id}`, `GET /api/blobs/{id}/relations`)
//! and `POST /api/blobs/{id}/relations` (one edge write, no provider I/O, no hash lock)
//! are not bounded by this door.
//!
//! One note on placement: the spec's chosen approach sketched the layer "in
//! `temper-services::transport`"; it lives in this module instead (its own home,
//! beside the counters and the guard it shares state with). That is the latitude the
//! spec's step-4 parenthetical grants — the load-bearing half it requires, one place
//! where a limit's number and window are stated, is what this module is.
//!
//! An in-process counter is rejected as *the* control: on a horizontally-scaled
//! serverless deployment it bounds one instance and reads as coverage it cannot have —
//! the `acquire_timeout` mis-framing (`api/axum.rs`, the deployment-grounding comment).
//!
//! # The MCP door is not bounded here
//!
//! `/mcp` is `nest_service` over a raw tower service, so no axum per-route layer reaches
//! it. Its tools relay to the API with the caller's own bearer, so each relayed call spends the
//! caller's budget on the API door it reaches; the `/mcp` door's own work (the JSON-RPC parse,
//! a base64 decode, the relay) happens before the API counts anything, and nothing here bounds
//! it. A layer there keys on the verified principal and calls [`check_principal`] with its own
//! [`PrincipalDoor`] variant, exactly as the API's middleware does.

use std::fmt;

use axum::extract::Request;
use axum::extract::State;
use axum::middleware::Next;
use axum::response::Response;
use sqlx::PgPool;

use crate::auth_config::ConfigError;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use temper_core::types::ids::ProfileId;

/// What a configured door does with a call past its budget, chosen by the operator in
/// `RATE_LIMIT_MODE`. There is no default: a budget set with the mode unset refuses to boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitMode {
    /// Count every call, admit every call, and trace each call enforce would have refused.
    Observe,
    /// Count every call and refuse the ones past the budget `429` with a `Retry-After`.
    Enforce,
}

impl RateLimitMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Enforce => "enforce",
        }
    }
}

impl fmt::Display for RateLimitMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A windowed limit: at most [`Self::max`] events per [`Self::window_secs`], as chosen by the
/// operator. The reconcile pair counts it as a fixed window, the join-request door as a sliding
/// one over its own rows.
///
/// `max = 0` is coherent and allowed: it declines *every* request on that door, which is
/// a legitimate operator statement ("this door stays shut until I raise it"). A negative
/// max or a non-positive window is refused at boot — see [`parse_rate_limit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowLimit {
    pub max: i64,
    pub window_secs: i32,
}

/// A per-principal door's budget, counted by GCRA: a sustained rate of [`Self::max`] calls per
/// [`Self::window_secs`], and up to [`Self::burst`] calls at once from idle.
///
/// From idle the door admits `burst + max × t / window_secs` calls over `t` seconds. `burst`
/// defaults to `max` when its variable is unset, which is the capacity a fixed window of the
/// same pair would hold at once, so a deployment that states only the pair keeps that capacity.
/// `max = 0` shuts the door, as for [`WindowLimit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub max: i64,
    pub window_secs: i32,
    pub burst: i64,
}

impl Budget {
    /// Seconds between calls at the sustained rate (GCRA's emission interval). Only meaningful
    /// for `max > 0`.
    fn emission_interval_secs(self) -> f64 {
        f64::from(self.window_secs) / self.max as f64
    }
}

/// The seam's configuration: the mode, and one optional limit per opt-in door.
///
/// `None` on a door ⇒ unlimited, and that is the *default* — the numbers below exist only when
/// an operator sets them. The whole struct exists only when at least one door is set
/// ([`parse_rate_limit`] returns `None` otherwise), and then [`Self::mode`] was stated too.
///
/// # The variables
///
/// Each per-principal door reads `RATE_LIMIT_<DOOR>_MAX` and `RATE_LIMIT_<DOOR>_WINDOW_SECS`,
/// both or neither, and an optional `RATE_LIMIT_<DOOR>_BURST` (the names are in
/// [`PrincipalDoor::variables`]). The two older doors read their pairs, with no burst:
///
/// | Variables | Door |
/// |---|---|
/// | `RATE_LIMIT_MODE` | every door: `observe` or `enforce`, required once any budget is set |
/// | `RATE_LIMIT_RECONCILE_MAX` / `RATE_LIMIT_RECONCILE_WINDOW_SECS` | the reconcile pair (`/internal/saml/reconcile`, `/internal/principal/resolve`) |
/// | `RATE_LIMIT_CREATE_REQUEST_MAX` / `RATE_LIMIT_CREATE_REQUEST_WINDOW_SECS` | `POST /api/access/requests` |
/// | `RATE_LIMIT_<DOOR>_MAX` / `_WINDOW_SECS` / `_BURST` | one [`PrincipalDoor`] each |
///
/// No value is recorded here or anywhere in this repository: the deployment's environment holds
/// them, and the boot span event reports what an instance parsed.
///
/// A segmented blob upload spends one blob-write call on begin, one per segment and one on
/// finalize, so a blob-write budget must cover the largest legal upload (`BLOB_MAX_BYTES` over
/// the segment size, plus two) for every upload a principal may start at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitConfig {
    pub mode: RateLimitMode,
    /// `RATE_LIMIT_MODE` was unset, which boots only when no per-principal budget is set: the
    /// reconcile pair and the join-request door then enforce, as they did before the mode existed,
    /// and the boot event says so. Always `false` when [`Self::mode`] was stated.
    pub mode_unset_legacy_enforce: bool,
    /// The reconcile channel's limit, applied per route (each route counts separately —
    /// the key is the route, so the two endpoints never spend one budget) to every route
    /// on `internal_routes`, which is exactly the reconcile pair today.
    pub reconcile: Option<WindowLimit>,
    /// The self-service join-request door's limit, keyed on the verified principal.
    pub create_request: Option<WindowLimit>,
    /// [`PrincipalDoor::BlobWrite`].
    pub blob_write: Option<Budget>,
    /// [`PrincipalDoor::Search`].
    pub search: Option<Budget>,
    /// [`PrincipalDoor::Query`].
    pub query: Option<Budget>,
    /// [`PrincipalDoor::Ingest`].
    pub ingest: Option<Budget>,
    /// [`PrincipalDoor::Graph`].
    pub graph: Option<Budget>,
    /// [`PrincipalDoor::List`].
    pub list: Option<Budget>,
    /// [`PrincipalDoor::ResourceWrite`].
    pub resource_write: Option<Budget>,
}

impl RateLimitConfig {
    /// A config in `mode` with no door set: the base a caller fills one door on. Never the result
    /// of a parse, which returns `None` when no door is set.
    pub fn with_mode(mode: RateLimitMode) -> Self {
        Self {
            mode,
            mode_unset_legacy_enforce: false,
            reconcile: None,
            create_request: None,
            blob_write: None,
            search: None,
            query: None,
            ingest: None,
            graph: None,
            list: None,
            resource_write: None,
        }
    }

    /// The join-request door's limit and the mode it runs in, if the door is set.
    pub fn join_request(&self) -> Option<(WindowLimit, RateLimitMode)> {
        self.create_request.map(|limit| (limit, self.mode))
    }

    fn budget_mut(&mut self, door: PrincipalDoor) -> &mut Option<Budget> {
        match door {
            PrincipalDoor::BlobWrite => &mut self.blob_write,
            PrincipalDoor::Search => &mut self.search,
            PrincipalDoor::Query => &mut self.query,
            PrincipalDoor::Ingest => &mut self.ingest,
            PrincipalDoor::Graph => &mut self.graph,
            PrincipalDoor::List => &mut self.list,
            PrincipalDoor::ResourceWrite => &mut self.resource_write,
        }
    }
}

/// Parse the seam out of the environment: all-or-nothing per door, values validated, and the
/// mode required once any door is set.
///
/// A *partial* pair is a boot error, not a silently-unconfigured door. The precedent
/// (`parse_vercel_connect`, `parse_slack_link`) treats partial as unconfigured because a
/// half-configured *flow* fails loudly at request time. A half-configured **limit** is
/// the opposite failure: it passes every request while the operator believes a bound is
/// live — the inherited-value trap this seam exists to close. So: set one of the pair
/// without the other and boot refuses, naming the missing variable. A burst without its pair
/// refuses the same way.
///
/// A malformed or degenerate value (`max < 0`, `window_secs <= 0`, `burst < 1`, or a burst whose
/// tolerance passes [`MAX_TOLERANCE_SECS`]) is likewise a boot error: a limit that silently does nothing is worse than no limit, because no limit
/// announces itself.
///
/// `RATE_LIMIT_MODE` unset while any per-principal budget is set refuses to boot: whether a budget
/// refuses or only observes is the operator's statement, never this module's default. The one
/// exception keeps a deployment that predates the mode booting unchanged: with the mode unset and
/// only the reconcile pair or the join-request door set, those doors enforce, as they always did,
/// and the boot event says the mode was unset. A mode with no door set boots, as no seam.
pub fn parse_rate_limit(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<RateLimitConfig>, ConfigError> {
    let mode = parse_mode(&lookup)?;
    let reconcile = parse_window(
        &lookup,
        "RATE_LIMIT_RECONCILE_MAX",
        "RATE_LIMIT_RECONCILE_WINDOW_SECS",
    )?;
    let create_request = parse_window(
        &lookup,
        "RATE_LIMIT_CREATE_REQUEST_MAX",
        "RATE_LIMIT_CREATE_REQUEST_WINDOW_SECS",
    )?;
    let mut budgets = Vec::new();
    for door in PrincipalDoor::ALL {
        if let Some(budget) = parse_budget(&lookup, door)? {
            budgets.push((door, budget));
        }
    }

    if reconcile.is_none() && create_request.is_none() && budgets.is_empty() {
        return Ok(None);
    }
    let mut config = match mode {
        Some(mode) => RateLimitConfig::with_mode(mode),
        None if budgets.is_empty() => RateLimitConfig {
            mode_unset_legacy_enforce: true,
            ..RateLimitConfig::with_mode(RateLimitMode::Enforce)
        },
        None => return Err(ConfigError::RateLimitModeUnset),
    };
    config.reconcile = reconcile;
    config.create_request = create_request;
    for (door, budget) in budgets {
        *config.budget_mut(door) = Some(budget);
    }
    Ok(Some(config))
}

/// `RATE_LIMIT_MODE`: `observe` or `enforce`, trimmed, any case. Unset or empty is `None`; any
/// other value refuses to boot (and is never echoed).
fn parse_mode(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<RateLimitMode>, ConfigError> {
    let Some(raw) = lookup("RATE_LIMIT_MODE").filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "observe" => Ok(Some(RateLimitMode::Observe)),
        "enforce" => Ok(Some(RateLimitMode::Enforce)),
        _ => Err(ConfigError::RateLimitModeInvalid),
    }
}

/// Parse one door's pair with the all-or-nothing + validated rules documented on
/// [`parse_rate_limit`].
fn parse_window(
    lookup: &impl Fn(&str) -> Option<String>,
    max_var: &'static str,
    window_var: &'static str,
) -> Result<Option<WindowLimit>, ConfigError> {
    let raw_max = lookup(max_var).filter(|s| !s.is_empty());
    let raw_window = lookup(window_var).filter(|s| !s.is_empty());

    match (raw_max, raw_window) {
        (None, None) => Ok(None),
        (Some(_), None) => Err(ConfigError::Missing(window_var)),
        (None, Some(_)) => Err(ConfigError::Missing(max_var)),
        (Some(max), Some(window)) => {
            let max = max
                .trim()
                .parse::<i64>()
                .map_err(|_| ConfigError::NotAnInteger(max_var, "a whole number of requests"))?;
            let window_secs = window
                .trim()
                .parse::<i32>()
                .map_err(|_| ConfigError::NotAnInteger(window_var, "a whole number of seconds"))?;
            if max < 0 {
                return Err(ConfigError::RateLimitOutOfRange(
                    max_var,
                    "a non-negative request count (0 declines every request on the door)",
                ));
            }
            if window_secs <= 0 {
                return Err(ConfigError::RateLimitOutOfRange(
                    window_var,
                    "a positive window in seconds (a non-positive window never counts anything)",
                ));
            }
            Ok(Some(WindowLimit { max, window_secs }))
        }
    }
}

/// Parse one per-principal door: its pair by [`parse_window`]'s rules, and its optional burst.
fn parse_budget(
    lookup: &impl Fn(&str) -> Option<String>,
    door: PrincipalDoor,
) -> Result<Option<Budget>, ConfigError> {
    let (max_var, window_var, burst_var) = door.variables();
    let raw_burst = lookup(burst_var).filter(|s| !s.is_empty());
    let Some(WindowLimit { max, window_secs }) = parse_window(lookup, max_var, window_var)? else {
        return match raw_burst {
            Some(_) => Err(ConfigError::Missing(max_var)),
            None => Ok(None),
        };
    };
    let burst = match raw_burst {
        None => max,
        Some(raw) => {
            let burst = raw
                .trim()
                .parse::<i64>()
                .map_err(|_| ConfigError::NotAnInteger(burst_var, "a whole number of requests"))?;
            if burst < 1 {
                return Err(ConfigError::RateLimitOutOfRange(
                    burst_var,
                    "at least 1 (a burst of 0 admits nothing; set the door's MAX to 0 to shut it)",
                ));
            }
            burst
        }
    };
    let budget = Budget {
        max,
        window_secs,
        burst,
    };
    if max > 0 && gcra_intervals(budget).1 > MAX_TOLERANCE_SECS {
        return Err(ConfigError::RateLimitBurstTooLarge(burst_var));
    }
    Ok(Some(budget))
}

/// Report the parsed seam once, at boot: one `rate_limit_config` span carrying one
/// `rate_limit.configured` event with the mode and every set door's numbers, and nothing else.
/// `mode` is `off` when no door is set, and `mode_unset` is `true` when the legacy doors enforce
/// because the mode was unset ([`RateLimitConfig::mode_unset_legacy_enforce`]). This event is how a running instance's budgets are read
/// back, so a deployment's environment never has to be.
pub fn emit_boot_event(config: Option<&RateLimitConfig>) {
    let span = tracing::info_span!("rate_limit_config");
    let _entered = span.enter();
    let mode = config.map_or("off", |c| c.mode.as_str());
    let budget = |door: PrincipalDoor| door.limit(config);
    let (blob, search, query, ingest, graph, list, write) = (
        budget(PrincipalDoor::BlobWrite),
        budget(PrincipalDoor::Search),
        budget(PrincipalDoor::Query),
        budget(PrincipalDoor::Ingest),
        budget(PrincipalDoor::Graph),
        budget(PrincipalDoor::List),
        budget(PrincipalDoor::ResourceWrite),
    );
    let reconcile = config.and_then(|c| c.reconcile);
    let create_request = config.and_then(|c| c.create_request);
    let mode_unset = config.is_some_and(|c| c.mode_unset_legacy_enforce);
    tracing::info!(
        mode,
        mode_unset,
        reconcile.max = reconcile.map(|l| l.max),
        reconcile.window_secs = reconcile.map(|l| l.window_secs),
        create_request.max = create_request.map(|l| l.max),
        create_request.window_secs = create_request.map(|l| l.window_secs),
        blob_write.max = blob.map(|b| b.max),
        blob_write.window_secs = blob.map(|b| b.window_secs),
        blob_write.burst = blob.map(|b| b.burst),
        search.max = search.map(|b| b.max),
        search.window_secs = search.map(|b| b.window_secs),
        search.burst = search.map(|b| b.burst),
        query.max = query.map(|b| b.max),
        query.window_secs = query.map(|b| b.window_secs),
        query.burst = query.map(|b| b.burst),
        ingest.max = ingest.map(|b| b.max),
        ingest.window_secs = ingest.map(|b| b.window_secs),
        ingest.burst = ingest.map(|b| b.burst),
        graph.max = graph.map(|b| b.max),
        graph.window_secs = graph.map(|b| b.window_secs),
        graph.burst = graph.map(|b| b.burst),
        list.max = list.map(|b| b.max),
        list.window_secs = list.map(|b| b.window_secs),
        list.burst = list.map(|b| b.burst),
        resource_write.max = write.map(|b| b.max),
        resource_write.window_secs = write.map(|b| b.window_secs),
        resource_write.burst = write.map(|b| b.burst),
        "rate_limit.configured"
    );
}

/// The reconcile channel's counter: one row per route, bumped by a **single statement**
/// so the increment-and-rollover is atomic per caller — safe under PgBouncer transaction
/// mode, where session-level state is not reliable (`api/axum.rs`, the deployment
/// grounding). The window rollover is decided inside the same statement that counts, so
/// two concurrent calls can never resurrect a window that just expired.
///
/// Returns `(allowed, retry_after_secs)`. `allowed` is `call_count <= max`; a window
/// that expired rolls to `1` for the caller that tripped it. The retry value is
/// computed **inside the statement** — `window_started_at` and `now()` are both the
/// database's clock, so a `Retry-After: 0` cannot be manufactured by app/DB clock skew;
/// the value is the honest number of seconds until a retry re-enters as the window's
/// first call.
///
/// The approximation to *state* in the door's reasoning, not to fix: the counter bounds
/// pressure, it is not a ledger. The row-level atomicity makes the count exact per
/// statement; what stays approximate is the operator's intent — a window boundary can
/// admit `max` more calls one instant after refusing the `max + 1`-th, which is what a
/// window is.
pub async fn bump_route(
    pool: &PgPool,
    route: &str,
    limit: WindowLimit,
) -> Result<(bool, i64), sqlx::Error> {
    let row = sqlx::query!(
        r#"
        INSERT INTO kb_rate_counters AS c (route, window_started_at, call_count)
        VALUES ($1, now(), 1)
        ON CONFLICT (route) DO UPDATE SET
            call_count = CASE
                WHEN c.window_started_at < now() - make_interval(secs => $2)
                    THEN 1
                    ELSE c.call_count + 1
            END,
            window_started_at = CASE
                WHEN c.window_started_at < now() - make_interval(secs => $2)
                    THEN now()
                    ELSE c.window_started_at
            END
        RETURNING call_count,
                  GREATEST(0, extract(epoch FROM
                      (window_started_at + make_interval(secs => $2)) - now()))::bigint
                      AS "retry_after_secs!"
        "#,
        route,
        // `make_interval`'s `secs` parameter is double precision, so the bind is an f64;
        // whole seconds are exact in it.
        f64::from(limit.window_secs),
    )
    .fetch_one(pool)
    .await?;

    let allowed = row.call_count <= limit.max;
    Ok((allowed, row.retry_after_secs))
}

/// A door budgeted per principal: the caller's verified identity is the key, so one
/// principal's pressure never spends another's budget.
///
/// One variant per budget, not per route: a variant names the routes that share it and the
/// config field that sets it. A new budgeted door adds a variant, its variables and a config
/// field, and its routes mount through a route-table row that names the variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrincipalDoor {
    /// The five blob write doors: commit, begin, append, finalize and delete.
    BlobWrite,
    /// `POST /api/search`.
    Search,
    /// `POST /api/query`.
    Query,
    /// `POST /api/ingest` and `PUT /api/ingest/{id}`.
    Ingest,
    /// Every graph read: every `/api/graph/*` route, the element event trail among them, and
    /// `POST /api/cogmaps/{id}/graph/slice`. One budget across the family, so a client cannot shift
    /// load between entry, traverse, the slice and the panoramas.
    Graph,
    /// `GET /api/resources`.
    List,
    /// The conditional-write doors: `PUT /api/resources/{id}/meta` and
    /// `PATCH /api/resources/{id}`. The call is counted before the door evaluates any
    /// precondition, so a `412` or a `503` spends the budget like a landed write: a refused
    /// guarded write still pays its visibility checks and its row lock.
    ResourceWrite,
}

impl PrincipalDoor {
    /// Every door, in the order the boot event and the tests read them.
    pub const ALL: [Self; 7] = [
        Self::BlobWrite,
        Self::Search,
        Self::Query,
        Self::Ingest,
        Self::Graph,
        Self::List,
        Self::ResourceWrite,
    ];

    /// The door's name: the `door` column of its counter rows, the trace events' `door`, and
    /// the refusal's wording.
    pub fn name(self) -> &'static str {
        match self {
            Self::BlobWrite => "blob_write",
            Self::Search => "search",
            Self::Query => "query",
            Self::Ingest => "ingest",
            Self::Graph => "graph",
            Self::List => "list",
            Self::ResourceWrite => "resource_write",
        }
    }

    /// The door's `(MAX, WINDOW_SECS, BURST)` environment variables.
    pub fn variables(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::BlobWrite => (
                "RATE_LIMIT_BLOB_WRITE_MAX",
                "RATE_LIMIT_BLOB_WRITE_WINDOW_SECS",
                "RATE_LIMIT_BLOB_WRITE_BURST",
            ),
            Self::Search => (
                "RATE_LIMIT_SEARCH_MAX",
                "RATE_LIMIT_SEARCH_WINDOW_SECS",
                "RATE_LIMIT_SEARCH_BURST",
            ),
            Self::Query => (
                "RATE_LIMIT_QUERY_MAX",
                "RATE_LIMIT_QUERY_WINDOW_SECS",
                "RATE_LIMIT_QUERY_BURST",
            ),
            Self::Ingest => (
                "RATE_LIMIT_INGEST_MAX",
                "RATE_LIMIT_INGEST_WINDOW_SECS",
                "RATE_LIMIT_INGEST_BURST",
            ),
            Self::Graph => (
                "RATE_LIMIT_GRAPH_MAX",
                "RATE_LIMIT_GRAPH_WINDOW_SECS",
                "RATE_LIMIT_GRAPH_BURST",
            ),
            Self::List => (
                "RATE_LIMIT_LIST_MAX",
                "RATE_LIMIT_LIST_WINDOW_SECS",
                "RATE_LIMIT_LIST_BURST",
            ),
            Self::ResourceWrite => (
                "RATE_LIMIT_RESOURCE_WRITE_MAX",
                "RATE_LIMIT_RESOURCE_WRITE_WINDOW_SECS",
                "RATE_LIMIT_RESOURCE_WRITE_BURST",
            ),
        }
    }

    /// The operator's budget for this door, if one is set. `None` is the shipped default.
    pub fn limit(self, config: Option<&RateLimitConfig>) -> Option<Budget> {
        let config = config?;
        match self {
            Self::BlobWrite => config.blob_write,
            Self::Search => config.search,
            Self::Query => config.query,
            Self::Ingest => config.ingest,
            Self::Graph => config.graph,
            Self::List => config.list,
            Self::ResourceWrite => config.resource_write,
        }
    }
}

/// The longest GCRA tolerance, `burst` emission intervals, a door may hold: 1,000 years. The
/// counter adds the tolerance to `now()` and subtracts it from a door's next admission, and both
/// must stay timestamps, which run from 4713 BC; a burst past this bound would make the counter
/// statement fail on every call, so boot refuses it ([`parse_rate_limit`]).
pub const MAX_TOLERANCE_SECS: f64 = 1_000.0 * 365.25 * 86_400.0;

/// GCRA's state, in whole microseconds, so that `burst` calls from idle sum to exactly the
/// tolerance: an emission interval rounded by the database once per call could otherwise refuse
/// the burst's last call.
fn gcra_intervals(budget: Budget) -> (f64, f64) {
    let interval_micros = (budget.emission_interval_secs() * 1e6).round().max(1.0);
    (
        interval_micros / 1e6,
        interval_micros * budget.burst as f64 / 1e6,
    )
}

/// The per-principal counter: GCRA over one `kb_principal_rate_counters` row per (principal,
/// door), decided and advanced by **one statement**.
///
/// The row holds `tat`, the theoretical arrival time: when the door would be idle again at the
/// sustained rate. A call is admitted when `max(tat, now) + interval` is at most `now +
/// burst × interval`, and admitting it moves `tat` there; a refused call leaves the row as it
/// was, so a principal calling into a refusal is never held off past its own rate. The decision is
/// the `ON CONFLICT … DO UPDATE … WHERE`, judged on the row's latest version under its lock, so
/// concurrent calls cannot both take the last slot; no row returned from it is the refusal. The
/// first call inserts the row and is always admitted (`burst` is at least 1).
///
/// Returns `(admitted, retry_after_secs)`. The retry value is the moment the refused call would
/// be admitted, rounded up and never below one second, on the database's clock. It reads the
/// row's `tat` from the statement's snapshot, so a concurrent call admitted just before can make
/// it short by that call's interval; the decision itself is exact.
async fn bump_principal(
    pool: &PgPool,
    profile_id: ProfileId,
    door: PrincipalDoor,
    budget: Budget,
) -> Result<(bool, i64), sqlx::Error> {
    let (interval_secs, tolerance_secs) = gcra_intervals(budget);
    let row = sqlx::query!(
        r#"
        WITH prior AS (
            SELECT tat FROM kb_principal_rate_counters WHERE profile_id = $1 AND door = $2
        ), admitted AS (
            INSERT INTO kb_principal_rate_counters AS c (profile_id, door, tat)
            VALUES ($1, $2, now() + make_interval(secs => $3))
            ON CONFLICT (profile_id, door) DO UPDATE
                SET tat = GREATEST(c.tat, now()) + make_interval(secs => $3)
                WHERE GREATEST(c.tat, now()) + make_interval(secs => $3)
                      <= now() + make_interval(secs => $4)
            RETURNING tat
        )
        SELECT EXISTS (SELECT 1 FROM admitted) AS "admitted!",
               GREATEST(1, ceil(extract(epoch FROM
                   COALESCE((SELECT tat FROM prior), now())
                   + make_interval(secs => $3) - make_interval(secs => $4) - now())))::bigint
                   AS "retry_after_secs!"
        "#,
        profile_id.uuid(),
        door.name(),
        // `make_interval`'s `secs` parameter is double precision; whole microseconds are exact.
        interval_secs,
        tolerance_secs,
    )
    .fetch_one(pool)
    .await?;

    Ok((row.admitted, row.retry_after_secs))
}

/// A counter statement that failed, answered in `mode`. In `observe` the call is admitted and the
/// current span gets one `rate_limit.counter_error` event naming the door and the database's error
/// (bounded, as every database error event is): observe refuses nothing, so a broken counter does
/// not refuse either. In `enforce` the error is the answer, as for any failed statement: an enforced
/// budget never admits a call it could not count.
fn counter_failed(door: &str, mode: RateLimitMode, error: sqlx::Error) -> ApiResult<()> {
    match mode {
        RateLimitMode::Observe => {
            let text = error.to_string();
            tracing::warn!(
                door,
                mode = "observe",
                error = %crate::error::bounded(&text),
                "rate_limit.counter_error"
            );
            Ok(())
        }
        RateLimitMode::Enforce => Err(error.into()),
    }
}

/// A call past a door's limit: in `enforce`, the seam's one refusal shape (`429
/// TOO_MANY_REQUESTS` with a `Retry-After` from the database's clock); in `observe`, admitted.
/// Either way the current span gets one event naming the door, its numbers and the principal:
/// `rate_limit.refused` or `rate_limit.would_refuse`. Only numbers and ids; never a request's
/// content.
struct OverLimit<'a> {
    door: &'a str,
    max: i64,
    window_secs: i32,
    burst: Option<i64>,
    profile_id: Option<uuid::Uuid>,
    message: String,
    retry_after_secs: i64,
}

impl OverLimit<'_> {
    fn answer(self, mode: RateLimitMode) -> ApiResult<()> {
        let profile_id = self.profile_id.map(tracing::field::display);
        match mode {
            RateLimitMode::Observe => {
                tracing::info!(
                    door = self.door,
                    max = self.max,
                    window_secs = self.window_secs,
                    burst = self.burst,
                    profile_id,
                    mode = "observe",
                    "rate_limit.would_refuse"
                );
                Ok(())
            }
            RateLimitMode::Enforce => {
                tracing::info!(
                    door = self.door,
                    max = self.max,
                    window_secs = self.window_secs,
                    burst = self.burst,
                    profile_id,
                    mode = "enforce",
                    retry_after_secs = self.retry_after_secs,
                    "rate_limit.refused"
                );
                Err(ApiError::TooManyRequests {
                    message: self.message,
                    retry_after_secs: self.retry_after_secs,
                })
            }
        }
    }
}

/// Count one call by `profile_id` against `door`, and answer it past the operator's budget
/// in the configured mode.
///
/// No budget set ⇒ `Ok(())` with no database touch: default off means the seam is absent,
/// not a check that always passes. With a budget, the count is `bump_principal`; a budget of
/// `max = 0` refuses (or, observing, traces) every call without touching the database.
///
/// A call within the budget is counted before the door does any work, so one the door itself
/// then refuses (a `412` on a conditional write, a `503`) has spent the budget like one that
/// lands. A call past the budget is not counted (`bump_principal` leaves the row as it was):
/// `enforce` refuses it `429`, and `observe` lets it run and traces `rate_limit.would_refuse`.
/// The budget bounds how often a principal calls; it does not bound how many of its calls run at
/// once.
pub async fn check_principal(
    pool: &PgPool,
    config: Option<&RateLimitConfig>,
    door: PrincipalDoor,
    profile_id: ProfileId,
) -> ApiResult<()> {
    let (Some(config), Some(budget)) = (config, door.limit(config)) else {
        return Ok(());
    };

    let (admitted, retry_after_secs) = if budget.max == 0 {
        (false, i64::from(budget.window_secs))
    } else {
        match bump_principal(pool, profile_id, door, budget).await {
            Ok(counted) => counted,
            Err(error) => return counter_failed(door.name(), config.mode, error),
        }
    };
    if admitted {
        return Ok(());
    }
    OverLimit {
        door: door.name(),
        max: budget.max,
        window_secs: budget.window_secs,
        burst: Some(budget.burst),
        profile_id: Some(profile_id.uuid()),
        message: format!(
            "too many {} requests: this principal's budget is spent",
            door.name()
        ),
        retry_after_secs,
    }
    .answer(config.mode)
}

/// The self-service guard: **count the canonical artifact** (spec A2). "This principal
/// requested recently" is already stated by the `kb_join_requests` rows — the audit
/// trail — so the guard reads a windowed COUNT off those rows and mints no second
/// bookkeeping beside them.
///
/// `None` is the default-off path and passes immediately — not "checks with an infinite
/// limit", *passes*: an absent limit must not pay for a round trip it will never use.
///
/// Refusal carries a `Retry-After` computed **inside the statement** from the oldest
/// in-window request — both operands on the database's clock — which is the moment the
/// count next drops: the sliding-window honest answer. The COUNT is approximate under
/// races (two concurrent callers near the edge may both pass); that is
/// accepted by spec and must stay *stated* in the operator-facing reasoning: a limit is
/// pressure control, not a ledger. In `observe` the guard traces and admits, and a count that
/// fails admits too (`counter_failed`).
pub async fn guard_join_request(
    pool: &PgPool,
    profile_id: uuid::Uuid,
    limit: Option<(WindowLimit, RateLimitMode)>,
) -> ApiResult<()> {
    let Some((limit, mode)) = limit else {
        return Ok(());
    };
    let row = match sqlx::query!(
        r#"
        SELECT count(*) AS "count!",
               GREATEST(0, extract(epoch FROM
                   (COALESCE(min(created), now()) + make_interval(secs => $2)) - now()))::bigint
                   AS "retry_after_secs!"
          FROM kb_join_requests
         WHERE requesting_profile_id = $1
           AND created > now() - make_interval(secs => $2)
        "#,
        profile_id,
        // Same double-precision `secs` bind as `bump_route` above.
        f64::from(limit.window_secs),
    )
    .fetch_one(pool)
    .await
    {
        Ok(row) => row,
        Err(error) => return counter_failed("create_request", mode, error),
    };

    if row.count >= limit.max {
        return OverLimit {
            door: "create_request",
            max: limit.max,
            window_secs: limit.window_secs,
            burst: None,
            profile_id: Some(profile_id),
            message: "too many access requests in the current window".to_string(),
            retry_after_secs: row.retry_after_secs,
        }
        .answer(mode);
    }

    Ok(())
}

/// The reconcile channel's per-route limit middleware, mounted **at the merge sites** of
/// `internal_routes` (the discipline that keeps a route from ever being mounted ungated
/// — here the concern is the opposite face of the same coin: mounted *limited* or
/// mounted nowhere).
///
/// Keyed on the route path itself (spec A1: the reconcile caller is
/// anonymous-but-secret-bearing, so the route is the only controlled input). Config
/// `None` ⇒ pass-through with no database touch: default off means *absent*, not
/// "checks something and always says yes". In `observe` a call past the window is traced and
/// admitted, and so is a call whose count fails (`counter_failed`).
///
/// Mounted *inside* the signature gate at every site (the signature layer is applied
/// after this one, so it runs first on the request): an unsigned caller must never be
/// able to spend the signed caller's budget — garbage gets the 401, and the counter
/// never hears about it.
pub async fn require_route_rate_limit(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let Some((limit, mode)) = state
        .config
        .rate_limit
        .and_then(|r| r.reconcile.map(|limit| (limit, r.mode)))
    else {
        return Ok(next.run(request).await);
    };

    let route = request.uri().path().to_string();
    let (allowed, retry_after_secs) = match bump_route(&state.pool, &route, limit).await {
        Ok(counted) => counted,
        Err(error) => {
            counter_failed("reconcile", mode, error)?;
            return Ok(next.run(request).await);
        }
    };

    if !allowed {
        OverLimit {
            door: "reconcile",
            max: limit.max,
            window_secs: limit.window_secs,
            burst: None,
            profile_id: None,
            message: format!("too many requests to {route} in the current window"),
            retry_after_secs,
        }
        .answer(mode)?;
    }

    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    fn enforcing(f: impl FnOnce(&mut RateLimitConfig)) -> RateLimitConfig {
        let mut config = RateLimitConfig::with_mode(RateLimitMode::Enforce);
        f(&mut config);
        config
    }

    // --- default off: the posture the task ships ---

    // FAILS IF: the seam ever grows a default limit or a fallback number. Unset is
    // ABSENT — no parse error, and no Some carrying an inherited value.
    #[test]
    fn unset_environment_parses_to_no_seam() {
        assert_eq!(parse_rate_limit(env(&[])), Ok(None));
    }

    #[test]
    fn empty_strings_are_unset_not_zero() {
        assert_eq!(
            parse_rate_limit(env(&[
                ("RATE_LIMIT_RECONCILE_MAX", ""),
                ("RATE_LIMIT_RECONCILE_WINDOW_SECS", ""),
                ("RATE_LIMIT_SEARCH_BURST", ""),
                ("RATE_LIMIT_MODE", ""),
            ])),
            Ok(None)
        );
    }

    // FAILS IF: a mode alone turns anything on. It states how budgets behave, and there is none.
    #[test]
    fn a_mode_with_no_budget_is_no_seam() {
        assert_eq!(
            parse_rate_limit(env(&[("RATE_LIMIT_MODE", "enforce")])),
            Ok(None)
        );
    }

    // --- the mode is the operator's statement, never a default ---

    // FAILS IF: a per-principal budget boots without a stated mode, on any door, alone or beside
    // the legacy doors. Whether the budget refuses or only observes is never this module's choice.
    #[test]
    fn a_principal_budget_with_no_mode_refuses_to_boot() {
        for door in PrincipalDoor::ALL {
            let (max, window, _) = door.variables();
            assert_eq!(
                parse_rate_limit(env(&[(max, "10"), (window, "60")])),
                Err(ConfigError::RateLimitModeUnset),
                "{}",
                door.name()
            );
            assert_eq!(
                parse_rate_limit(env(&[
                    ("RATE_LIMIT_RECONCILE_MAX", "30"),
                    ("RATE_LIMIT_RECONCILE_WINDOW_SECS", "3600"),
                    (max, "10"),
                    (window, "60"),
                ])),
                Err(ConfigError::RateLimitModeUnset),
                "{} beside a legacy door",
                door.name()
            );
        }
    }

    // FAILS IF: a deployment that set only the pre-mode doors stops booting, or its doors stop
    // enforcing, or the fallback is not marked for the boot event to report.
    #[test]
    fn the_legacy_doors_alone_enforce_with_the_mode_unset() {
        let parsed = parse_rate_limit(env(&[
            ("RATE_LIMIT_RECONCILE_MAX", "30"),
            ("RATE_LIMIT_RECONCILE_WINDOW_SECS", "3600"),
            ("RATE_LIMIT_CREATE_REQUEST_MAX", "10"),
            ("RATE_LIMIT_CREATE_REQUEST_WINDOW_SECS", "3600"),
        ]))
        .expect("boots")
        .expect("configured");
        assert_eq!(parsed.mode, RateLimitMode::Enforce);
        assert!(parsed.mode_unset_legacy_enforce);

        let stated = parse_rate_limit(env(&[
            ("RATE_LIMIT_MODE", "observe"),
            ("RATE_LIMIT_RECONCILE_MAX", "30"),
            ("RATE_LIMIT_RECONCILE_WINDOW_SECS", "3600"),
        ]))
        .expect("boots")
        .expect("configured");
        assert_eq!(stated.mode, RateLimitMode::Observe);
        assert!(!stated.mode_unset_legacy_enforce);

        let line = boot_event(Some(&parsed));
        assert!(line.contains("mode_unset=true"), "{line}");
    }

    #[test]
    fn an_unknown_mode_refuses_to_boot() {
        for bad in ["log", "on", "true", "enforcing"] {
            assert_eq!(
                parse_rate_limit(env(&[
                    ("RATE_LIMIT_MODE", bad),
                    ("RATE_LIMIT_SEARCH_MAX", "10"),
                    ("RATE_LIMIT_SEARCH_WINDOW_SECS", "60"),
                ])),
                Err(ConfigError::RateLimitModeInvalid),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_mode_parses_trimmed_in_any_case() {
        for (raw, mode) in [
            ("observe", RateLimitMode::Observe),
            (" Enforce ", RateLimitMode::Enforce),
            ("OBSERVE", RateLimitMode::Observe),
        ] {
            let parsed = parse_rate_limit(env(&[
                ("RATE_LIMIT_MODE", raw),
                ("RATE_LIMIT_LIST_MAX", "10"),
                ("RATE_LIMIT_LIST_WINDOW_SECS", "60"),
            ]))
            .expect("boots")
            .expect("configured");
            assert_eq!(parsed.mode, mode);
        }
    }

    // --- a limit exists only when both of its numbers were chosen ---

    #[test]
    fn one_chosen_pair_parses() {
        assert_eq!(
            parse_rate_limit(env(&[
                ("RATE_LIMIT_MODE", "enforce"),
                ("RATE_LIMIT_RECONCILE_MAX", "30"),
                ("RATE_LIMIT_RECONCILE_WINDOW_SECS", "3600"),
            ])),
            Ok(Some(enforcing(|c| {
                c.reconcile = Some(WindowLimit {
                    max: 30,
                    window_secs: 3600,
                })
            })))
        );
    }

    // FAILS IF: a half-set door silently disables its limit. An operator who set the max
    // and mistyped the window variable name must not get an unlimited door that looks
    // configured — boot refuses, naming the missing variable.
    #[test]
    fn a_max_without_a_window_refuses_to_boot() {
        assert_eq!(
            parse_rate_limit(env(&[("RATE_LIMIT_CREATE_REQUEST_MAX", "5"),])),
            Err(ConfigError::Missing(
                "RATE_LIMIT_CREATE_REQUEST_WINDOW_SECS"
            ))
        );
    }

    #[test]
    fn a_window_without_a_max_refuses_to_boot() {
        assert_eq!(
            parse_rate_limit(env(&[("RATE_LIMIT_RECONCILE_WINDOW_SECS", "60"),])),
            Err(ConfigError::Missing("RATE_LIMIT_RECONCILE_MAX"))
        );
    }

    // FAILS IF: any per-principal door's half-set pair boots as an unlimited door that looks
    // configured.
    #[test]
    fn every_principal_door_is_all_or_nothing() {
        for door in PrincipalDoor::ALL {
            let (max, window, _) = door.variables();
            assert_eq!(
                parse_rate_limit(env(&[("RATE_LIMIT_MODE", "enforce"), (max, "10")])),
                Err(ConfigError::Missing(window))
            );
            assert_eq!(
                parse_rate_limit(env(&[("RATE_LIMIT_MODE", "enforce"), (window, "60")])),
                Err(ConfigError::Missing(max))
            );
        }
    }

    // --- degenerate values refuse rather than silently doing nothing ---

    #[test]
    fn a_non_numeric_max_refuses_to_boot() {
        assert!(matches!(
            parse_rate_limit(env(&[
                ("RATE_LIMIT_RECONCILE_MAX", "thirty"),
                ("RATE_LIMIT_RECONCILE_WINDOW_SECS", "60"),
            ])),
            Err(ConfigError::NotAnInteger("RATE_LIMIT_RECONCILE_MAX", _))
        ));
    }

    #[test]
    fn a_negative_max_refuses_to_boot() {
        assert_eq!(
            parse_rate_limit(env(&[
                ("RATE_LIMIT_RECONCILE_MAX", "-1"),
                ("RATE_LIMIT_RECONCILE_WINDOW_SECS", "60"),
            ])),
            Err(ConfigError::RateLimitOutOfRange(
                "RATE_LIMIT_RECONCILE_MAX",
                "a non-negative request count (0 declines every request on the door)"
            ))
        );
    }

    // FAILS IF: a zero or negative window parses. Such a window never counts anything —
    // every call re-rolls it — so it is an absent limit wearing a configured one's
    // clothes, exactly the shape boot must refuse.
    #[test]
    fn a_zero_window_refuses_to_boot() {
        assert_eq!(
            parse_rate_limit(env(&[
                ("RATE_LIMIT_CREATE_REQUEST_MAX", "5"),
                ("RATE_LIMIT_CREATE_REQUEST_WINDOW_SECS", "0"),
            ])),
            Err(ConfigError::RateLimitOutOfRange(
                "RATE_LIMIT_CREATE_REQUEST_WINDOW_SECS",
                "a positive window in seconds (a non-positive window never counts anything)"
            ))
        );
    }

    // --- max = 0 is a statement, not an error: "this door stays shut" ---

    #[test]
    fn a_zero_max_is_a_chosen_block_all() {
        assert_eq!(
            parse_rate_limit(env(&[
                ("RATE_LIMIT_MODE", "enforce"),
                ("RATE_LIMIT_RECONCILE_MAX", "0"),
                ("RATE_LIMIT_RECONCILE_WINDOW_SECS", "60"),
            ])),
            Ok(Some(enforcing(|c| {
                c.reconcile = Some(WindowLimit {
                    max: 0,
                    window_secs: 60,
                })
            })))
        );
    }

    // --- doors are independent: choosing one leaves the other absent ---

    #[test]
    fn choosing_one_door_leaves_the_other_unlimited() {
        let parsed = parse_rate_limit(env(&[
            ("RATE_LIMIT_CREATE_REQUEST_MAX", "10"),
            ("RATE_LIMIT_CREATE_REQUEST_WINDOW_SECS", "86400"),
            ("RATE_LIMIT_RECONCILE_WINDOW_SECS", "60"), // partial: no MAX
        ]));
        assert_eq!(
            parsed,
            Err(ConfigError::Missing("RATE_LIMIT_RECONCILE_MAX")),
            "the doors must be all-or-nothing independently — a partial pair on EITHER door boots \
             no instance"
        );
    }

    // --- the per-principal budgets: a pair and a burst ---

    // FAILS IF: an unset burst is anything but MAX — a number this module chose.
    #[test]
    fn an_unset_burst_is_the_max() {
        assert_eq!(
            parse_rate_limit(env(&[
                ("RATE_LIMIT_MODE", "observe"),
                ("RATE_LIMIT_BLOB_WRITE_MAX", "100"),
                ("RATE_LIMIT_BLOB_WRITE_WINDOW_SECS", "60"),
            ])),
            Ok(Some({
                let mut c = RateLimitConfig::with_mode(RateLimitMode::Observe);
                c.blob_write = Some(Budget {
                    max: 100,
                    window_secs: 60,
                    burst: 100,
                });
                c
            }))
        );
    }

    // FAILS IF: a door's variables set another door's budget, or a door's budget is not read
    // from its own three variables.
    #[test]
    fn each_door_reads_only_its_own_variables() {
        for door in PrincipalDoor::ALL {
            let (max, window, burst) = door.variables();
            let config = parse_rate_limit(env(&[
                ("RATE_LIMIT_MODE", "enforce"),
                (max, "7"),
                (window, "3600"),
                (burst, "3"),
            ]))
            .expect("boots")
            .expect("configured");
            for other in PrincipalDoor::ALL {
                let expected = (other == door).then_some(Budget {
                    max: 7,
                    window_secs: 3600,
                    burst: 3,
                });
                assert_eq!(
                    other.limit(Some(&config)),
                    expected,
                    "{} from {}",
                    other.name(),
                    door.name()
                );
            }
            assert_eq!(config.reconcile, None);
            assert_eq!(config.create_request, None);
        }
    }

    // FAILS IF: a burst with no pair boots as an unlimited door that looks configured.
    #[test]
    fn a_burst_without_its_pair_refuses_to_boot() {
        assert_eq!(
            parse_rate_limit(env(&[
                ("RATE_LIMIT_MODE", "enforce"),
                ("RATE_LIMIT_GRAPH_BURST", "40"),
            ])),
            Err(ConfigError::Missing("RATE_LIMIT_GRAPH_MAX"))
        );
    }

    #[test]
    fn a_burst_below_one_refuses_to_boot() {
        for bad in ["0", "-3"] {
            assert!(matches!(
                parse_rate_limit(env(&[
                    ("RATE_LIMIT_MODE", "enforce"),
                    ("RATE_LIMIT_GRAPH_MAX", "240"),
                    ("RATE_LIMIT_GRAPH_WINDOW_SECS", "3600"),
                    ("RATE_LIMIT_GRAPH_BURST", bad),
                ])),
                Err(ConfigError::RateLimitOutOfRange(
                    "RATE_LIMIT_GRAPH_BURST",
                    _
                ))
            ));
        }
    }

    // FAILS IF: a burst whose tolerance overflows the database's interval boots, and every call to
    // its door then fails in the counter statement.
    #[test]
    fn a_burst_past_the_tolerance_bound_refuses_to_boot() {
        assert_eq!(
            parse_rate_limit(env(&[
                ("RATE_LIMIT_MODE", "observe"),
                ("RATE_LIMIT_GRAPH_MAX", "1"),
                ("RATE_LIMIT_GRAPH_WINDOW_SECS", "3600"),
                ("RATE_LIMIT_GRAPH_BURST", "10000000000"),
            ])),
            Err(ConfigError::RateLimitBurstTooLarge(
                "RATE_LIMIT_GRAPH_BURST"
            ))
        );
        let at_the_bound = (MAX_TOLERANCE_SECS / 3600.0).floor() as i64;
        let parsed = parse_rate_limit(env(&[
            ("RATE_LIMIT_MODE", "observe"),
            ("RATE_LIMIT_GRAPH_MAX", "1"),
            ("RATE_LIMIT_GRAPH_WINDOW_SECS", "3600"),
            ("RATE_LIMIT_GRAPH_BURST", &at_the_bound.to_string()),
        ]))
        .expect("a burst at the bound boots");
        assert_eq!(
            parsed.expect("set").graph.map(|b| b.burst),
            Some(at_the_bound)
        );
        assert!(matches!(
            parse_rate_limit(env(&[
                ("RATE_LIMIT_MODE", "observe"),
                ("RATE_LIMIT_GRAPH_MAX", "1"),
                ("RATE_LIMIT_GRAPH_WINDOW_SECS", "3600"),
                ("RATE_LIMIT_GRAPH_BURST", &(at_the_bound + 1).to_string()),
            ])),
            Err(ConfigError::RateLimitBurstTooLarge(_))
        ));
    }

    #[test]
    fn no_door_reads_a_budget_from_no_config() {
        for door in PrincipalDoor::ALL {
            assert_eq!(door.limit(None), None);
        }
    }

    // FAILS IF: the burst's last call from idle is refused by rounding: the tolerance must be
    // exactly `burst` emission intervals as the database adds them up.
    #[test]
    fn the_tolerance_is_a_whole_number_of_rounded_intervals() {
        let budget = Budget {
            max: 3,
            window_secs: 2,
            burst: 3,
        };
        let (interval, tolerance) = gcra_intervals(budget);
        let micros = |secs: f64| (secs * 1e6).round() as i64;
        assert_eq!(micros(interval), 666_667);
        assert_eq!(micros(tolerance), 3 * micros(interval));
    }

    // --- the boot event reports the parse, numbers only ---

    #[derive(Clone, Default)]
    struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("capture").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn boot_event(config: Option<&RateLimitConfig>) -> String {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || emit_boot_event(config));
        let bytes = capture.0.lock().expect("capture").clone();
        String::from_utf8(bytes).expect("utf8")
    }

    // FAILS IF: the boot event stops carrying the mode or a set door's three numbers, or reports a
    // door that is not set.
    #[test]
    fn the_boot_event_carries_the_mode_and_each_set_doors_numbers() {
        let mut config = RateLimitConfig::with_mode(RateLimitMode::Observe);
        config.search = Some(Budget {
            max: 1200,
            window_secs: 3600,
            burst: 150,
        });
        config.reconcile = Some(WindowLimit {
            max: 30,
            window_secs: 3600,
        });
        let line = boot_event(Some(&config));
        assert!(line.contains("rate_limit.configured"), "{line}");
        assert!(line.contains("observe"), "{line}");
        for field in [
            "search.max=1200",
            "search.window_secs=3600",
            "search.burst=150",
            "reconcile.max=30",
        ] {
            assert!(line.contains(field), "{field} missing: {line}");
        }
        assert!(
            !line.contains("list.max"),
            "an unset door is reported: {line}"
        );
    }

    #[test]
    fn the_boot_event_says_off_when_nothing_is_set() {
        let line = boot_event(None);
        assert!(line.contains("rate_limit.configured"), "{line}");
        assert!(line.contains("off"), "{line}");
        assert!(!line.contains(".max="), "{line}");
    }
}
