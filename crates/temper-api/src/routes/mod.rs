//! The route table.
//!
//! Every route group temper-api serves is one row below: a group key (the postures
//! `.github/scripts/audit-route-auth.sh` names), the tier whose middleware stack wraps it, an
//! optional body limit, and the builders that mount it. The per-group route declarations live in
//! this module's sibling files; the layer policy for a tier is applied in exactly one place
//! (`apply_tier`); both app builders consume the same table, so the wiring cannot drift between
//! the single-process deploy and the Vercel internal function.
//!
//! Ordering is load-bearing and stated at the rows: axum applies `Router::layer` so the
//! LAST-added layer is the OUTERMOST (runs first on the request) — verified against the vendored
//! axum 0.8.9 source (`Endpoint::layer`/`PathRouter::layer` wrap the existing route). The
//! group doc comments carry the per-group lore.

mod admin;
mod auth_only;
mod blob_doors;
mod budgeted;
mod embed_internal;
mod fallback;
mod gated;
mod internal;
mod public;
mod query;
mod slack_link_public;
mod webhook_intake;

pub use budgeted::ELEMENT_POSITIONS_MAX_BODY_BYTES;
pub use gated::SHAPE_DECLARE_MAX_BODY_BYTES;
pub use query::QUERY_MAX_BODY_BYTES;

use axum::extract::DefaultBodyLimit;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::Router;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_swagger_ui::SwaggerUi;

use crate::middleware::{
    auth, broker_attested, cron_secret, internal_auth, preconditions, principal_rate_limit,
    relay_trust, system_access,
};
use crate::openapi::ApiDoc;
use admin::admin_routes;
use auth_only::{auth_only_routes, auth_only_status_routes};
use blob_doors::{
    blob_commit_body_limit, blob_commit_routes, blob_segment_routes, blob_write_routes,
};
use budgeted::{graph_routes, ingest_routes, list_routes, resource_write_routes, search_routes};
use embed_internal::embed_internal_routes;
use gated::{gated_routes, shape_declare_routes};
use internal::{internal_routes, slack_link_internal_routes, slack_mint_internal_routes};
use public::public_routes;
use query::query_routes;
use slack_link_public::slack_link_public_routes;
use temper_services::rate_limit::PrincipalDoor;
use temper_services::state::AppState;
use webhook_intake::webhook_intake_routes;

/// Which middleware stack a group's router is wrapped in. The stack itself is applied in
/// exactly one place — [`apply_tier`]'s match arm for the tier — so a tier's policy exists
/// once, and a group's tier is data a script can assert.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tier {
    /// No middleware: by-design public (`/health`).
    Public,
    /// `require_auth` — authenticated, not system-access-gated. Admits a machine.
    AuthOnly,
    /// [`Tier::AuthOnly`] that refuses a machine: `require_auth`, then `refuse_machine`.
    HumanAuthOnly,
    /// The gated chain: system access, auth, the relay-trust carrier, and the inherited
    /// body ceiling. See [`GATED_MAX_BODY_BYTES`] and the row comments for the order. Admits a
    /// machine; the refused acts in it refuse one at the handler and the service.
    Gated,
    /// [`Tier::Gated`] that refuses a machine: `refuse_machine` runs after `require_auth` and
    /// before `require_system_access`, so an unapproved machine meets the machine refusal.
    HumanGated,
    /// Rate limit inside a shared-secret HMAC signature gate; the kind names WHICH
    /// signature — three groups, three secrets, one scheme.
    InternalHmac(SignatureKind),
    /// No middleware: the gate is inside the handler. Only the Slack link callback, a PKCE redirect
    /// target whose authentication is the code exchange plus the burned state nonce, and which is a
    /// designated public route (`tests::self_gated_is_only_the_slack_callback`).
    SelfGated,
    /// The Vercel cron doors' gate as a layer: the host pin, then `EMBED_DISPATCH_SECRET`
    /// (`middleware::cron_secret`). A layer, so it runs before the method router's fallback and
    /// every extractor on the doors.
    CronSecret,
    /// The webhook intake's gate as a layer: the broker attestation, verified from headers alone,
    /// and the connection it names (`middleware::broker_attested`). A layer, so it runs before the
    /// body is read.
    BrokerAttested,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SignatureKind {
    /// `require_internal_signature` (`INTERNAL_RECONCILE_SECRET`) — the SAML AS pair.
    Reconcile,
    /// `require_slack_link_signature` (`SLACK_LINK_SECRET`) — link-state.
    SlackLink,
    /// `require_slack_mint_signature` (`SLACK_MINT_SECRET`) — act-as-the-human mint.
    SlackMint,
}

/// Whether a group's writes are refused for carrying a precondition header the route does not
/// evaluate (`If-Match`, `If-None-Match`, `If-Unmodified-Since`), and where that refusal runs. A
/// required field of every row, so a group cannot fall out of the policy, or into an exemption, by
/// omission: the choice is made at the row, in review, and `tests::preconditions_*` hold it.
///
/// The refusal runs after authentication on every group that has one, so a caller the tier refuses
/// gets exactly the answer it gets without the header. See `middleware::preconditions`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Preconditions {
    /// The refusal layer is inside every gate of the group's tier stack, so it runs after all of
    /// them (only a group's own `DefaultBodyLimit`, which gates nothing, and its per-principal
    /// budget sit inside it, so a call this layer refuses spends no budget). Legal only on a tier
    /// that has a layer gate: every tier but [`Tier::Public`] and [`Tier::SelfGated`].
    Refused,
    /// Not policed. The reason is the review record; the audit script asserts it textually.
    Exempt(&'static str),
}

/// What an unauthenticated caller may learn from a group. A required field of every row, declared
/// and never inferred from the tier, so a group cannot become public by omission: the choice is made
/// at the row, in review, and `tests::anonymous_*` hold it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Anonymous {
    /// Every answer to an unauthenticated caller is the uniform refusal, an unmounted method
    /// included.
    Refused,
    /// A designated public route: its own answers stand, 200 and 405 with `Allow` included. The
    /// reason is the review record; the audit script asserts it textually.
    Public(&'static str),
}

/// Swagger UI and its spec, mounted only when the operator sets `ENABLE_SWAGGER`, under this prefix
/// and nowhere else. Public when mounted. A constant beside the table rather than a row, so
/// [`route_table`] stays free of configuration.
const SWAGGER: (&str, Anonymous) = (
    "/api-docs/",
    Anonymous::Public("operator-enabled API reference"),
);

/// How an unmatched path answers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fallback {
    /// Verify the bearer and resolve the profile lookup-only; the uniform refusal without a validly
    /// signed bearer, and with one the answer a gated route gives that token when it is a refusal
    /// about the credential, otherwise the 404 (`fallback::lookup_then_not_found`).
    LookupThenNotFound,
    /// The uniform refusal, whoever asks (`fallback::refused_prefix`).
    Refused,
}

/// [`create_app`]'s fallback. Declared here, beside the table, never inferred.
const FALLBACK: Fallback = Fallback::LookupThenNotFound;

/// [`create_internal_app`]'s fallback. It serves no bearer route, so there is nothing a bearer could
/// reach.
const INTERNAL_FALLBACK: Fallback = Fallback::Refused;

/// Unmatched paths under these prefixes are refused unconditionally on [`create_app`] too. The point
/// is a uniform answer, not hidden names: the doors are public in `temper_core::internal_sig::DOORS`.
/// It is also defence in depth for a door added later, covered before its row is written.
/// `tests::anonymous_refused_prefixes_cover_the_doors_both_ways` keeps it and the doors one set.
const REFUSED_PREFIXES: &[&str] = &["/internal/"];

/// A group's route declarations. Documented groups ride `OpenApiRouter` and contribute
/// to the published contract; undocumented groups are plain axum routers and never
/// enter the spec.
enum GroupRoutes {
    Documented(fn() -> OpenApiRouter<AppState>),
    Undocumented(fn() -> Router<AppState>),
}

/// An optional per-group `DefaultBodyLimit`. `CommitDoor` is derived from the config
/// per app-build (the D7 threshold plus multipart overhead) rather than a constant.
enum BodyLimit {
    Fixed(usize),
    CommitDoor,
}

/// Which app builders mount the group.
enum Serves {
    /// `create_app` only — the single-process deploy (local dev, e2e, self-hosted).
    AppOnly,
    /// Both builders — the group is also served by `create_internal_app` (the separate
    /// Vercel function with the longer `maxDuration`).
    BothBuilders,
}

struct Group {
    /// The audit scripts' group key — unchanged from the pre-table sub-router names.
    /// Read textually by the scripts (they assert these rows), never by the compiler.
    #[allow(dead_code)]
    key: &'static str,
    tier: Tier,
    build: GroupRoutes,
    body_limit: Option<BodyLimit>,
    serves: Serves,
    preconditions: Preconditions,
    /// Read by the table tests and asserted textually by the audit script; the outer service and
    /// the gates enforce it, so nothing at runtime branches on it.
    #[allow(dead_code)]
    anonymous: Anonymous,
    /// The per-principal budget the group's routes spend, or `None`. A required field of every
    /// row, so a door joins or leaves a budget only at its row, in review. The layer is inert
    /// until the operator sets the door's limit (`temper_services::rate_limit`).
    rate_limit: Option<PrincipalDoor>,
}

/// The table. One row per group; the ordering below is the merge order in
/// [`create_app`] (rows here that only [`create_internal_app`] mounts carry
/// `Serves::BothBuilders` and are mounted in this order there too). The rationale a
/// reviewer needs is at the row; the per-group lore is in the sibling files' docs.
/// The skip is load-bearing: the audit scripts assert these rows TEXTUALLY
/// (`key: "<group>", tier: <spelling>` must stay one greppable line, its `preconditions:`
/// designation included), so rustfmt is not free to re-flow the table into multi-line struct
/// literals.
#[rustfmt::skip]
fn route_table() -> Vec<Group> {
    use GroupRoutes::*;
    vec![
        // By-design public: a health check discloses nothing and authenticates nobody.
        Group { key: "public_routes", tier: Tier::Public, build: Documented(public_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Exempt("by-design public: mounts no write method, so its own 405 is its answer"), anonymous: Anonymous::Public("liveness probe: published, unauthenticated by design"), rate_limit: None },
        // Self-service: authenticated, but no system-access gate — a caller managing
        // their own instance is a library caller, not an operator. A person's acts only: the
        // tier refuses a machine before any handler runs.
        Group { key: "auth_only_routes", tier: Tier::HumanAuthOnly, build: Documented(auth_only_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },
        // The one self-service read a machine keeps: its own profile and entitlements (how an
        // agent learns whether it is approved). Its own group so the machine-admitting AuthOnly
        // tier carries exactly this handler; `/api/profile`'s PATCH sits in `auth_only_routes`.
        Group { key: "auth_only_status_routes", tier: Tier::AuthOnly, build: Documented(auth_only_status_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },
        // Default-deny for all data routes. Addition order (INNER → OUTER, so execution
        // runs outermost-first): require_system_access, require_auth, relay_trust,
        // DefaultBodyLimit. Relay-trust runs BEFORE the auth layers — it rejects nothing
        // and only plants the `RelayedSurface` extension beside a valid service
        // credential; authorization stays with `require_auth` on the caller's own
        // bearer. (The pre-table comment called this position INNERMOST — a mis-statement
        // of axum's ordering, corrected here with the source cited in the module doc.)
        // The inherited 25 MB ceiling is the OUTER layer so the doors that chose their
        // own limits (the blob, query and shape-declare rows below) stay inner
        // and win on their routes — the network door's ruling 3, design §D4.
        Group { key: "gated_routes", tier: Tier::Gated, build: Documented(gated_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },
        // The system-admin surface: the gated stack with the machine refusal, its own row so
        // the operator surface is one auditable set. The tier admits any approved person; the
        // gate that makes these routes admin-only is the `&SystemAdmin` proof each service
        // requires, minted in the handler before dispatch (see `admin.rs` for the membership
        // rule). A machine is refused at the tier, before any lookup.
        Group { key: "admin_routes", tier: Tier::HumanGated, build: Documented(admin_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },
        // The two blob doors with large bodies, at the gated tier with their own body limits
        // INNER to the tier stack so the decisions they chose win on their routes, and the
        // per-principal blob-write budget shared by every blob write door. The commit door's
        // bound is the config's D7 threshold plus multipart overhead — the transport
        // never fires first over a body the handler would legally accept.
        Group { key: "blob_commit_routes", tier: Tier::Gated, build: Documented(blob_commit_routes), body_limit: Some(BodyLimit::CommitDoor), serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::BlobWrite) },
        // The segment door's bound is the platform ceiling the plan numbers pin
        // (4.5 MB), not the config — the staging ceiling is enforced with its own
        // vocabulary in the service.
        Group { key: "blob_segment_routes", tier: Tier::Gated, build: Documented(blob_segment_routes), body_limit: Some(BodyLimit::Fixed(blob_doors::BLOB_SEGMENT_MAX_BODY_BYTES)), serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::BlobWrite) },
        // The three blob write doors with trivial bodies (begin, finalize, delete): the gated tier
        // and its inherited ceiling, and the same blob-write budget as the two rows above. Their
        // paths are shared with blob reads in `gated_routes`; the routers merge by method.
        Group { key: "blob_write_routes", tier: Tier::Gated, build: Documented(blob_write_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::BlobWrite) },
        // The budgeted doors (`routes::budgeted`, `routes::query`): the gated tier, each group's
        // per-principal budget, and nothing else of their own but the query door's body limit, INNER
        // to the tier stack so its 25 MiB wins on its route. List, the resource PATCH and the meta
        // PUT share their paths with unbudgeted methods in `gated_routes`; the routers merge by
        // method, so those methods spend nothing.
        Group { key: "search_routes", tier: Tier::Gated, build: Documented(search_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::Search) },
        Group { key: "query_routes", tier: Tier::Gated, build: Documented(query_routes), body_limit: Some(BodyLimit::Fixed(QUERY_MAX_BODY_BYTES)), serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::Query) },
        Group { key: "ingest_routes", tier: Tier::Gated, build: Documented(ingest_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::Ingest) },
        // The graph row's body_limit is None because one route in it, the batch position read,
        // sets its own (`ELEMENT_POSITIONS_MAX_BODY_BYTES`) INSIDE the group fn: the other graph
        // reads keep the tier's ceiling, so the limit cannot sit on the row.
        Group { key: "graph_routes", tier: Tier::Gated, build: Documented(graph_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::Graph) },
        Group { key: "list_routes", tier: Tier::Gated, build: Documented(list_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::List) },
        Group { key: "resource_write_routes", tier: Tier::Gated, build: Documented(resource_write_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: Some(PrincipalDoor::ResourceWrite) },
        // The shape declare POSTs, at the gated tier with their own body limit INNER to the tier
        // stack, so a schema-sized 512 KiB wins over the inherited 25 MiB on these two routes.
        // They share their paths with the list GETs in `gated_routes`; the routers merge by method.
        Group { key: "shape_declare_routes", tier: Tier::Gated, build: Documented(shape_declare_routes), body_limit: Some(BodyLimit::Fixed(gated::SHAPE_DECLARE_MAX_BODY_BYTES)), serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },
        // The three internal HMAC groups — one scheme, three secrets, three routers.
        // Signature gates mount in BOTH builders; losing one mount is not a downgrade
        // to authenticated-but-broad, it is the group served ungated on that surface.
        // The rate-limit layer rides the RECONCILE pair only (the base wiring applied
        // it there and nowhere else) and sits INNER to the signature so an unsigned
        // caller gets the 401 and never spends the signed caller's budget.
        Group { key: "internal_routes", tier: Tier::InternalHmac(SignatureKind::Reconcile), build: Undocumented(internal_routes), body_limit: None, serves: Serves::BothBuilders, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },
        Group { key: "slack_link_internal_routes", tier: Tier::InternalHmac(SignatureKind::SlackLink), build: Undocumented(slack_link_internal_routes), body_limit: None, serves: Serves::BothBuilders, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },
        Group { key: "slack_mint_internal_routes", tier: Tier::InternalHmac(SignatureKind::SlackMint), build: Undocumented(slack_mint_internal_routes), body_limit: None, serves: Serves::BothBuilders, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },
        // The IdP's PKCE redirect target — carries no bearer and no signature by
        // design; its authentication is the code exchange plus the burned state nonce. The POST on
        // the same path answers the confirmation page it shows, authenticated by its Origin and the
        // sealed form that page carries.
        Group { key: "slack_link_public_routes", tier: Tier::SelfGated, build: Undocumented(slack_link_public_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Exempt("the IdP PKCE redirect target and its confirmation form: a browser navigation and a form post, neither a client write to a resource"), anonymous: Anonymous::Public("IdP redirect target: a browser arrives unauthenticated; the URL is registered with Slack"), rate_limit: None },
        // Vercel crons — the CronSecret tier pins the host and checks EMBED_DISPATCH_SECRET as a
        // layer over the group, fail-closed when unset. Served by both builders so the internal
        // function keeps its longer maxDuration for the same paths.
        Group { key: "embed_internal_routes", tier: Tier::CronSecret, build: Undocumented(embed_internal_routes), body_limit: None, serves: Serves::BothBuilders, preconditions: Preconditions::Exempt("Vercel crons: none is a client write to a resource, and the scheduler sends no precondition"), anonymous: Anonymous::Refused, rate_limit: None },
        // Vercel Connect's webhook intake — the BrokerAttested tier verifies the broker's RS256
        // attestation (a third party's signature against a remote JWKS, not a shared secret)
        // from its headers, as a layer, before the body is read. create_app only: Connect
        // forwards to the public host. The row's
        // body_limit is None because the door sets its own 25 MiB
        // (GITHUB_MAX_WEBHOOK_BYTES) INSIDE the group fn — the table column is not the
        // whole truth for this one door; the limit is not config-derivable at the table.
        Group { key: "webhook_intake_routes", tier: Tier::BrokerAttested, build: Undocumented(webhook_intake_routes), body_limit: None, serves: Serves::AppOnly, preconditions: Preconditions::Refused, anonymous: Anonymous::Refused, rate_limit: None },
    ]
}

/// Build one group's axum router and wrap it in its tier's stack. The tier match below
/// is the ONLY place a middleware stack is spelled for a tier; the rows above are the
/// only place a group is bound to one.
fn mount_group(group: &Group, state: &AppState) -> Router<AppState> {
    let router = match group.build {
        GroupRoutes::Documented(build) => build().split_for_parts().0,
        GroupRoutes::Undocumented(build) => build(),
    };
    // The group's own body limit first, so it is INNER to the tier stack and its
    // decision wins on the group's routes (the innermost `DefaultBodyLimit` is the one
    // the extractor sees).
    let router = match group.body_limit {
        Some(BodyLimit::Fixed(n)) => router.layer(DefaultBodyLimit::max(n)),
        Some(BodyLimit::CommitDoor) => {
            router.layer(DefaultBodyLimit::max(blob_commit_body_limit(state)))
        }
        None => router,
    };
    // The per-principal budget next, inner to the precondition refusal and to every gate of the
    // tier, so only a caller every gate admitted spends it. `route_layer` keeps the router-level
    // fallback (an unmatched path's 404) out of the budget, but in axum it still wraps each path's
    // method router whole, its 405 fallback included. Where a budgeted path is shared with a read
    // group, the merge keeps the later-merged router's fallback, and the budgeted rows come after
    // `gated_routes`, so an admitted caller's unmounted method on that path spends one call and
    // past the budget is answered 429. That costs only the caller's own budget.
    let router = match group.rate_limit {
        Some(door) => router.route_layer(from_fn_with_state(
            principal_rate_limit::PrincipalLimit {
                state: state.clone(),
                door,
            },
            principal_rate_limit::require_principal_rate_limit,
        )),
        None => router,
    };
    // The precondition refusal next, before the tier, so it is inside every gate of the tier stack: it runs
    // after `require_auth`, `refuse_machine`, `require_system_access` and the HMAC signature, and a
    // caller one of them refuses meets that refusal exactly as it would without the header.
    // `Router::layer`, so it wraps the method router's fallback (as `route_layer` would too) and
    // the router-level fallback besides: an admitted caller sending an unmounted write with a
    // policed header keeps the refusal, with the fallback's `Allow`.
    let router = match group.preconditions {
        Preconditions::Refused => {
            router.layer(from_fn(preconditions::refuse_unhonoured_preconditions))
        }
        Preconditions::Exempt(_) => router,
    };
    apply_tier(router, group.tier, state)
}

/// The per-tier middleware stacks — one arm per tier, applied nowhere else. Addition
/// order here is INNER first (axum's last-added layer is the outermost, per the module
/// doc), so read each arm bottom-up for the request's execution order.
fn apply_tier(router: Router<AppState>, tier: Tier, state: &AppState) -> Router<AppState> {
    match tier {
        Tier::Public | Tier::SelfGated => router,
        Tier::AuthOnly => router.layer(from_fn_with_state(state.clone(), auth::require_auth)),
        Tier::HumanAuthOnly => router
            .layer(from_fn(auth::refuse_machine))
            .layer(from_fn_with_state(state.clone(), auth::require_auth)),
        Tier::Gated => router
            .layer(from_fn_with_state(
                state.clone(),
                system_access::require_system_access,
            ))
            .layer(from_fn_with_state(state.clone(), auth::require_auth))
            // INNERMOST among the auth middlewares it rides with, OUTER to them in
            // fact: relay-trust rejects nothing, plants the `RelayedSurface` extension
            // beside a valid service credential (the network door's attribution
            // carrier — see `middleware::relay_trust`), and authorization stays with
            // `require_auth` on the caller's bearer.
            .layer(from_fn_with_state(
                state.clone(),
                relay_trust::require_relay_trust,
            ))
            // Ruling 3: the inherited default stops being an invisible second gate —
            // the doors that chose their own limits stay inner and win.
            .layer(DefaultBodyLimit::max(GATED_MAX_BODY_BYTES)),
        // Spelled out in full rather than composed from the Gated arm: composing would add
        // `refuse_machine` innermost, AFTER `require_system_access`, and an unapproved machine
        // would be told it lacks system access instead of that it is a machine.
        Tier::HumanGated => router
            .layer(from_fn_with_state(
                state.clone(),
                system_access::require_system_access,
            ))
            .layer(from_fn(auth::refuse_machine))
            .layer(from_fn_with_state(state.clone(), auth::require_auth))
            .layer(from_fn_with_state(
                state.clone(),
                relay_trust::require_relay_trust,
            ))
            .layer(DefaultBodyLimit::max(GATED_MAX_BODY_BYTES)),
        Tier::InternalHmac(kind) => {
            // The rate-limit layer rides ONLY the reconcile pair's router — the base wiring
            // applied it there and to nothing else (the slack groups carry signature only).
            // Extending it to the slack groups is a declared behavioral change, not a
            // refactor; do not fold it in here silently.
            let router = match kind {
                SignatureKind::Reconcile => router.layer(from_fn_with_state(
                    state.clone(),
                    temper_services::rate_limit::require_route_rate_limit,
                )),
                SignatureKind::SlackLink | SignatureKind::SlackMint => router,
            };
            match kind {
                SignatureKind::Reconcile => router.layer(from_fn_with_state(
                    state.clone(),
                    internal_auth::require_internal_signature,
                )),
                SignatureKind::SlackLink => router.layer(from_fn_with_state(
                    state.clone(),
                    internal_auth::require_slack_link_signature,
                )),
                SignatureKind::SlackMint => router.layer(from_fn_with_state(
                    state.clone(),
                    internal_auth::require_slack_mint_signature,
                )),
            }
        }
        // The cron doors' gate and the intake's gate, each one layer. Their refusals are the
        // uniform pre-identity refusal; see the middleware modules.
        Tier::CronSecret => router.layer(from_fn_with_state(
            state.clone(),
            cron_secret::require_cron_secret,
        )),
        Tier::BrokerAttested => router.layer(from_fn_with_state(
            state.clone(),
            broker_attested::require_broker_attestation,
        )),
    }
}

/// The body ceiling the gated router inherits (the network door's ruling 3, design §D4).
///
/// Axum's 2 MiB default was this router's operative limit on every route that never chose
/// one of its own — an invisible second gate the MCP relay's callers could not see: the MCP
/// edge accepts 25 MB (`MCP_MAX_BODY_BYTES`, temper-mcp's router), so through the network
/// door a legal create died 413 at the API — work the direct binding performed. Raised to
/// the edge's contract so the 25 MB ceiling stays the ONE user-visible limit on the tool
/// surface and the API's per-route defaults stop being a second, silent one. 25 MB matches
/// `GITHUB_MAX_WEBHOOK_BYTES`, the repo's existing generous transport bound, which puts the
/// number on an in-repo precedent rather than on a guess.
///
/// The doors that DID choose — `/api/query`'s composition backstop (`QUERY_MAX_BODY_BYTES`,
/// also 25 MB, declared separately because it is held against the largest legal composition),
/// the blob segment door's platform-derived 4.5 MB, the commit door's config-derived threshold —
/// merge with their own `DefaultBodyLimit` layers INNER to this one, so their decisions win on
/// their routes and this number changes nothing there.
const GATED_MAX_BODY_BYTES: usize = 25 * 1024 * 1024;

pub fn create_app(state: AppState) -> Router {
    // Mount every row in table order. The documented sub-routers only contribute axum
    // routes here; the OpenAPI half is reconstructed DB-free by `openapi_spec()`.
    let mut app = Router::new();
    for group in route_table() {
        app = app.merge(mount_group(&group, &state));
    }

    if state.config.enable_swagger {
        // Swagger's own bundle is scripts, styles and images from this origin, all of which the
        // app-wide `default-src 'none'` forbids — so the explorer would load as a blank page under
        // the baseline. Its policy is set here, on the only routes it covers, and is still
        // origin-locked: nothing third-party, no framing, no `<base>` rewrite. The `if_not_present`
        // baseline then leaves it alone.
        //
        // This is the *developer* explorer, reached only when `ENABLE_SWAGGER` is set. That is why
        // a looser policy is acceptable here and would not be as a shared default.
        const SWAGGER_CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'              'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:;              frame-ancestors 'none'; base-uri 'none'";

        // Both paths are built from the declared prefix, so the explorer cannot mount outside it.
        let swagger: Router<AppState> = SwaggerUi::new(format!("{}ui", SWAGGER.0))
            .url(format!("{}openapi.json", SWAGGER.0), openapi_spec())
            .into();
        app = app.merge(
            temper_services::transport::override_content_security_policy(
                swagger,
                SWAGGER_CONTENT_SECURITY_POLICY,
            ),
        );
    }

    apply_transport_layers(app, state, FALLBACK)
}

/// The internal/system-only app — the groups the table marks `Serves::BothBuilders`
/// (the signature-gated pairs and the `CronSecret` crons) with the same transport layers
/// as [`create_app`], but none of the public/auth/gated API and no Swagger.
///
/// This exists so Vercel can serve these paths from a **separate function**
/// (`api/internal.rs`) with its own `maxDuration`. The crons run drain passes
/// that can exceed the 60s public-API ceiling; isolating
/// them here lets that ceiling be raised for the crons without letting a public
/// request hang for the same window. `create_app` still mounts these routes too,
/// so a single-process deploy (local dev, e2e, self-hosted) keeps serving the full
/// surface from one binary — the split matters only for Vercel's per-function
/// timeout model.
pub fn create_internal_app(state: AppState) -> Router {
    // The same table, the same tier stacks — the internal function must carry the seam
    // identically to the public one, or the second serving path would be the unlimited
    // copy of the first.
    let mut app = Router::new();
    for group in route_table() {
        if matches!(group.serves, Serves::BothBuilders) {
            app = app.merge(mount_group(&group, &state));
        }
    }

    apply_transport_layers(app, state, INTERNAL_FALLBACK)
}

/// Apply the shared transport-layer stack (fallback, request decompression, HTTP
/// tracing), bind `state`, and wrap the result in the service outside routing (CORS, the
/// request id, the `Allow` rule: `anonymous_surface`). Shared by [`create_app`] and
/// [`create_internal_app`] so both surfaces observe, trace and answer requests identically.
fn apply_transport_layers(app: Router<AppState>, state: AppState, fallback: Fallback) -> Router {
    let cors = temper_services::cors::CorsPolicy::new(&state.config.cors_origins);

    // No precondition layer here: it runs inside each group's tier stack (`mount_group`), after
    // authentication. Applied here, it would answer an anonymous caller before its 401.
    //
    // No CORS layer here either: CORS, the request id and the `Allow` rule live in the service
    // OUTSIDE routing (`anonymous_surface`), because a `Router::layer` runs inside axum's `Allow`
    // stamp and a CORS layer here answers every `OPTIONS` 200 with the path's methods.
    let jwks = state.jwks_store.clone();
    let auth = std::sync::Arc::new(state.config.auth.clone());
    let app = match fallback {
        Fallback::LookupThenNotFound => {
            temper_services::transport::apply_base_layers(app, fallback::lookup_then_not_found)
        }
        Fallback::Refused => {
            temper_services::transport::apply_base_layers(app, fallback::refused_prefix)
        }
    };
    let inner = app
        .layer(axum::middleware::from_fn(root_span))
        .with_state(state);
    crate::anonymous_surface::wrap(inner, cors, jwks, auth)
}

/// The `http_request` root span, and the end of its life.
///
/// Replaced `tower_http`'s `TraceLayer` when the exporter landed: `TraceLayer` clones its span into
/// the response body, so the span outlives every middleware and no flush can ever see it. See
/// `temper_telemetry::request_span` for the measurement behind that. The span name, the field set,
/// and the `response` event are unchanged — this is a change of mechanism, not of the convention in
/// `internal/development/span-field-conventions.md`.
async fn root_span(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    temper_telemetry::traced_request(request, next, |request| {
        let span = temper_telemetry::root_span!("http_request", request);
        // Planted by the outer service, which runs before routing and so before this span exists.
        if let Some(id) = request
            .extensions()
            .get::<temper_services::transport::RequestId>()
        {
            span.record("request_id", id.as_str());
        }
        if let Some(inbound) = request
            .extensions()
            .get::<crate::anonymous_surface::InboundRequestId>()
        {
            span.record("inbound_request_id", inbound.0.as_str());
        }
        crate::query_shape::record(&span, request.uri().query());
        span
    })
    .await
}

/// The API contract, derived from the router. Pure: no `AppState`, no database,
/// no I/O. Seeded with `ApiDoc::openapi()` so info/tags/`SecurityAddon`/component
/// schemas survive, then merged with every DOCUMENTED group in the table. The
/// undocumented groups (`internal_routes`, `slack_link_internal_routes`,
/// `slack_mint_internal_routes`, `slack_link_public_routes`, `embed_internal_routes`,
/// `webhook_intake_routes`) are deliberately never merged, so they never enter the
/// spec.
pub fn openapi_spec() -> utoipa::openapi::OpenApi {
    use utoipa::Modify;

    let mut spec = OpenApiRouter::with_openapi(ApiDoc::openapi());
    for group in route_table() {
        if let GroupRoutes::Documented(build) = group.build {
            spec = spec.merge(build());
        }
    }
    let mut spec = spec.split_for_parts().1;

    // Applied here, not via `ApiDoc`'s `modifiers(...)`: those run against the seed spec, whose
    // `paths` map is empty until the merges above populate it.
    crate::openapi::SurfaceHeaderAddon.modify(&mut spec);
    // Same reason, for the component half: an open enum reached only through a route's
    // request/response body is not in `components` until the merges above collect it, so a modifier
    // registered on `ApiDoc` would run before the schema it repairs exists.
    crate::openapi::OpenStringEnumAddon.modify(&mut spec);
    crate::openapi::ApidogFolderAddon.modify(&mut spec);
    spec
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use axum::http::{HeaderName, Method};

    use super::*;
    use crate::middleware::preconditions::{Honoured, HONOURED};

    /// The tiers that apply a layer gate, after which a precondition layer can run.
    fn has_layer_gate(tier: Tier) -> bool {
        matches!(
            tier,
            Tier::AuthOnly
                | Tier::HumanAuthOnly
                | Tier::Gated
                | Tier::HumanGated
                | Tier::InternalHmac(_)
                | Tier::CronSecret
                | Tier::BrokerAttested
        )
    }

    /// The layer-gated groups that are nonetheless not policed, each for its row's reason.
    const LAYER_GATED_EXEMPT: [&str; 1] = ["embed_internal_routes"];

    fn keys_where(pick: impl Fn(Preconditions) -> bool) -> BTreeSet<&'static str> {
        route_table()
            .into_iter()
            .filter(|g| pick(g.preconditions))
            .map(|g| g.key)
            .collect()
    }

    // FAILS IF: a `Refused` row sits on a tier with no layer gate (a self-gated door or the public
    // route would answer an anonymous caller 400 instead of its own answer), or a layer-gated row
    // outside the reviewed exemptions is not `Refused` (its writes would drop a client's
    // precondition unrefused).
    #[test]
    fn preconditions_refused_exactly_on_the_layer_gated_tiers() {
        for group in route_table() {
            let expected = has_layer_gate(group.tier) && !LAYER_GATED_EXEMPT.contains(&group.key);
            assert_eq!(
                group.preconditions == Preconditions::Refused,
                expected,
                "{}: tier {:?} is designated {:?}",
                group.key,
                group.tier,
                group.preconditions
            );
        }
    }

    // FAILS IF: a group other than the Slack link callback is self-gated again. A self-gated gate
    // runs inside the handler, after the method router and the extractors have already answered an
    // unauthenticated caller (405 with `Allow`, a `Query` or `Bytes` 400), which is why the cron
    // doors and the intake are tier layers. The callback is a designated public route.
    #[test]
    fn self_gated_is_only_the_slack_callback() {
        let self_gated: BTreeSet<&str> = route_table()
            .into_iter()
            .filter(|g| g.tier == Tier::SelfGated)
            .map(|g| g.key)
            .collect();
        assert_eq!(self_gated, BTreeSet::from(["slack_link_public_routes"]));
        let tiered = |key: &str| {
            route_table()
                .into_iter()
                .find(|g| g.key == key)
                .unwrap()
                .tier
        };
        assert_eq!(tiered("embed_internal_routes"), Tier::CronSecret);
        assert_eq!(tiered("webhook_intake_routes"), Tier::BrokerAttested);
    }

    // FAILS IF: a group is exempted, or moved into the handler, without this list (the reviewed
    // set) changing with it, or an exemption loses its reason.
    #[test]
    fn preconditions_exemptions_are_the_reviewed_set() {
        assert_eq!(
            keys_where(|p| matches!(p, Preconditions::Exempt(_))),
            BTreeSet::from([
                "embed_internal_routes",
                "public_routes",
                "slack_link_public_routes"
            ]),
        );
        for group in route_table() {
            if let Preconditions::Exempt(reason) = group.preconditions {
                assert!(!reason.trim().is_empty(), "{}: no reason", group.key);
            }
        }
    }

    // FAILS IF: a documented group that is not `Refused` (today only `public_routes`) gains a
    // write: it would take a client's precondition and drop it unrefused.
    #[test]
    fn preconditions_no_unpoliced_documented_group_mounts_a_write() {
        for group in route_table() {
            let GroupRoutes::Documented(build) = group.build else {
                continue;
            };
            if group.preconditions == Preconditions::Refused {
                continue;
            }
            let spec = serde_json::to_value(build().split_for_parts().1).expect("spec");
            for (path, item) in spec["paths"].as_object().into_iter().flatten() {
                for method in item.as_object().into_iter().flatten().map(|(m, _)| m) {
                    assert!(
                        matches!(method.as_str(), "get" | "head" | "options" | "trace"),
                        "{}: {method} {path} is a write on an unpoliced group",
                        group.key
                    );
                }
            }
        }
    }

    /// The non-comment lines of a route file's source, above its test module.
    fn route_code(source: &str) -> String {
        source
            .split("#[cfg(test)]")
            .next()
            .expect("source")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The method-router constructors a route file's code calls.
    fn mounted_methods(code: &str) -> BTreeSet<&'static str> {
        ["get(", "post(", "put(", "patch(", "delete(", "any(", "on("]
            .into_iter()
            .filter(|m| code.contains(m))
            .collect()
    }

    // FAILS IF: the undocumented group that is not `Refused` and has no layer gate gains a method
    // or a route without review: the Slack callback's exemption is for one GET and the form post
    // that answers it, so a second route or another write would take a precondition unrefused.
    // (The cron group is pinned to its nine paths in `embed_internal`'s own tests.) The literals
    // name no full mount, so `check-openapi-routes.sh` does not read this test as one.
    #[test]
    fn preconditions_the_unpoliced_undocumented_doors_are_pinned() {
        let callback = route_code(include_str!("slack_link_public.rs"));
        assert_eq!(
            mounted_methods(&callback),
            BTreeSet::from(["get(", "post("])
        );
        assert_eq!(callback.matches("route(").count(), 1);
    }

    // FAILS IF: the webhook intake's group gains a route or a method without review. The audit's
    // baseline is keyed on group and handler, so a second path to the same handler would pass it;
    // the `BrokerAttested` layer would gate that path, but the intake is reviewed as one POST door.
    #[test]
    fn the_intake_is_one_post_route() {
        let intake = route_code(include_str!("webhook_intake.rs"));
        assert_eq!(mounted_methods(&intake), BTreeSet::from(["post("]));
        assert_eq!(intake.matches("route(").count(), 1);
    }

    /// Every `(METHOD, route template)` a `Refused`, documented group mounts, read from the group's
    /// own OpenAPI half (no state, no database).
    fn refused_documented_operations() -> BTreeSet<(String, String)> {
        let mut out = BTreeSet::new();
        for group in route_table() {
            let (Preconditions::Refused, GroupRoutes::Documented(build)) =
                (group.preconditions, &group.build)
            else {
                continue;
            };
            let spec = serde_json::to_value(build().split_for_parts().1).expect("spec");
            for (path, item) in spec["paths"].as_object().into_iter().flatten() {
                for method in item.as_object().into_iter().flatten().map(|(m, _)| m) {
                    out.insert((method.to_uppercase(), path.clone()));
                }
            }
        }
        out
    }

    /// The entries that do not name a documented route mounted, with that method, by a `Refused`
    /// group, or that name a header the layer does not police.
    fn honoured_violations(entries: &[Honoured]) -> Vec<String> {
        let refused = refused_documented_operations();
        entries
            .iter()
            .filter(|h| {
                !refused.contains(&(h.method.as_str().to_string(), h.route.to_string()))
                    || !crate::middleware::preconditions::POLICED.contains(&h.header)
            })
            .map(|h| format!("{} {} {}", h.method, h.route, h.header))
            .collect()
    }

    // FAILS IF: an entry in `HONOURED` names an exempt route (not policed, so the entry is a no-op
    // that reads as a promise), the webhook intake (undocumented, so no entry may name it), a misspelt
    // template, a method the route does not mount, or a header the layer does not police.
    #[test]
    fn every_honoured_entry_names_a_route_a_refused_group_mounts() {
        assert_eq!(honoured_violations(HONOURED), Vec::<String>::new());

        let if_match = axum::http::header::IF_MATCH;
        let entry = |method: Method, route: &'static str, header: HeaderName| Honoured {
            method,
            route,
            header,
        };
        let refused = refused_documented_operations();
        assert!(
            refused.contains(&("PATCH".to_string(), "/api/resources/{id}".to_string())),
            "the gated resource PATCH must be read from the table: {refused:?}"
        );
        // The check accepts the one shape of entry it is meant to, and bites on each wrong one.
        assert!(honoured_violations(&[entry(
            Method::PATCH,
            "/api/resources/{id}",
            if_match.clone()
        )])
        .is_empty());
        for wrong in [
            entry(Method::POST, "/api/health", if_match.clone()),
            entry(Method::POST, "/api/embed/dispatch", if_match.clone()),
            entry(Method::POST, "/api/intake/webhook", if_match.clone()),
            entry(
                Method::PATCH,
                "/api/resources/{resource_id}",
                if_match.clone(),
            ),
            entry(Method::PUT, "/api/resources/{id}", if_match.clone()),
            entry(
                Method::PATCH,
                "/api/resources/{id}",
                axum::http::header::IF_RANGE,
            ),
        ] {
            assert_eq!(
                honoured_violations(std::slice::from_ref(&wrong)).len(),
                1,
                "{} {} {} must be refused",
                wrong.method,
                wrong.route,
                wrong.header
            );
        }
    }

    // ---- Anonymous: what an unauthenticated caller may learn, declared per row ----------------

    fn public_keys() -> BTreeSet<&'static str> {
        route_table()
            .into_iter()
            .filter(|g| matches!(g.anonymous, Anonymous::Public(_)))
            .map(|g| g.key)
            .collect()
    }

    // FAILS IF: a group becomes public without this reviewed set changing with it, or a public
    // row's reason is empty. Swagger is the one public surface outside the table, by ruling.
    #[test]
    fn anonymous_public_is_the_reviewed_set() {
        assert_eq!(
            public_keys(),
            BTreeSet::from(["public_routes", "slack_link_public_routes"])
        );
        for group in route_table() {
            if let Anonymous::Public(reason) = group.anonymous {
                assert!(!reason.trim().is_empty(), "{}: no reason", group.key);
            }
        }
        let Anonymous::Public(reason) = SWAGGER.1 else {
            panic!("Swagger is public when mounted");
        };
        assert!(!reason.trim().is_empty());
        assert_eq!(SWAGGER.0, "/api-docs/");
    }

    // FAILS IF: a tier that gates nothing is declared refused (its answers would contradict the
    // row), or a public row carries a gate (a bearer, signature, cron-secret or attestation route
    // would be declared public while it refuses).
    #[test]
    fn anonymous_public_exactly_on_the_ungated_tiers() {
        for group in route_table() {
            let ungated = matches!(group.tier, Tier::Public | Tier::SelfGated);
            assert_eq!(
                matches!(group.anonymous, Anonymous::Public(_)),
                ungated,
                "{}: tier {:?} is declared {:?}",
                group.key,
                group.tier,
                group.anonymous
            );
        }
    }

    // FAILS IF: an `/internal/` route is mounted without being a signature door, or a door is not
    // under a refused prefix. The doors are mounted by string literal (`internal.rs`), so drift
    // between the literals and `DOORS` fails here, in both directions.
    #[test]
    fn anonymous_refused_prefixes_cover_the_doors_both_ways() {
        use temper_core::internal_sig::DOORS;
        for door in DOORS {
            assert!(
                fallback::under_refused_prefix(door),
                "{door} is not under a refused prefix"
            );
        }
        // Every route file in the directory, read at test time, so a new file cannot be left out.
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/routes");
        let sources: Vec<String> = std::fs::read_dir(dir)
            .expect("routes dir")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| {
                path.extension().is_some_and(|e| e == "rs")
                    && path.file_name().is_some_and(|n| n != "mod.rs")
            })
            .map(|path| std::fs::read_to_string(path).expect("route file"))
            .collect();
        assert!(sources.len() >= 10, "found {} route files", sources.len());
        let mounted: BTreeSet<String> = sources
            .iter()
            .flat_map(|source| {
                route_code(source.as_str())
                    .split('"')
                    .skip(1)
                    .step_by(2)
                    .filter(|literal| fallback::under_refused_prefix(literal))
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .collect();
        let doors: BTreeSet<String> = DOORS.iter().map(|d| d.to_string()).collect();
        assert_eq!(
            mounted, doors,
            "routes mounted under a refused prefix vs DOORS"
        );
    }

    // FAILS IF: either builder's fallback stops being declared, or `create_app` stops looking the
    // caller up first. The answers themselves are held by `tests/declared_fallback_test.rs`.
    #[test]
    fn anonymous_the_fallbacks_are_declared() {
        assert_eq!(FALLBACK, Fallback::LookupThenNotFound);
        assert_eq!(INTERNAL_FALLBACK, Fallback::Refused);
        assert_eq!(REFUSED_PREFIXES, &["/internal/"]);
    }
}
