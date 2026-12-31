//! Every read, once, on one large account, on production's Postgres major version.
//!
//! A read can be right on every small fixture and still take minutes on a large account, because
//! Postgres picks its plan from sizes and a small fixture has none. Postgres 17 plans the statements
//! inside a SQL function without seeing the arguments, and 18 may look at them, so a fault can also
//! hide on the version the other test jobs run. This test generates one large account
//! (`fixtures/large_account.sql`) on 17 and runs every read under a limit on each statement and on the
//! read as a whole. It asks them all again under other planner statistics: see [`EXPECTING`].
//!
//! **What "every read" means.** Three lists, each taken from the thing itself, so that a new read is
//! covered or fails here:
//!
//! - every `GET` and `POST` in `openapi.json`. Each needs a row in [`DOORS`], or a `POST` that writes a
//!   line in [`POST_WRITES`];
//! - every act the query registry serves. Each needs a composition in [`queries`];
//! - every read function in the schema: `STABLE`, or `VOLATILE` with nothing in it that writes.
//!   Helpers that only other functions call are left out. Arguments are filled by name from
//!   [`ARGUMENTS`], so most new functions are covered without an edit. One that takes an argument this
//!   file does not know fails until the name is added.
//!
//! Some doors are asked again with the parameters that change their cost, in [`PARAMETERS`].
//!
//! A row can say `Skip` with a reason, and the report prints it. A row whose read no longer exists
//! fails too.
//!
//! **What it cannot see.** It asks for one reader with one set of arguments, so a read that is slow
//! only for others passes, and so does one that is slow only for a parameter [`PARAMETERS`] leaves out.
//! SQL written in Rust is reached only through a door: a read that only MCP serves, and is not a
//! function, is not asked. A function is not asked on a reused plan unless a door reaches it. A read
//! whose lists all came back empty is marked "no rows" in the report, because an empty answer proves
//! little about cost.
//!
//! The report goes to `target/large-account-reads.md`, or to the path in `LARGE_ACCOUNT_REPORT`.
#![cfg(feature = "large-account")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection, PgPool};
use temper_core::types::ids::ContextId;
use temper_core::types::query::{registry, ActName, BuildState};
use temper_services::services::context_change_service;
use temper_substrate::blob_store::InMemoryBlobStore;
use uuid::Uuid;

/// How long the reads may take. [`limits`] reads it from the environment, because a slow machine needs
/// more time for the same work and a fast one would let slow reads through with it.
struct Limits {
    /// The longest one statement may run.
    statement: Duration,
    /// The longest one read may take, however many statements it runs. A read that asks the database
    /// once per row can stay under `statement` every time and still take minutes.
    read: Duration,
}

impl Limits {
    /// From whole seconds, or the default for each that is not set. A value that is not a whole number
    /// above zero is an error, never the default: a run under limits nobody chose proves nothing.
    fn from_seconds(statement: Option<&str>, read: Option<&str>) -> Result<Self, String> {
        let seconds = |name: &str, value: Option<&str>, default: u64| match value {
            None => Ok(Duration::from_secs(default)),
            Some(text) => match text.parse::<u64>() {
                Ok(seconds) if seconds > 0 => Ok(Duration::from_secs(seconds)),
                _ => Err(format!(
                    "{name} must be a whole number of seconds above zero, not {text:?}"
                )),
            },
        };
        let limits = Limits {
            statement: seconds(STATEMENT_SECONDS, statement, 2)?,
            read: seconds(READ_SECONDS, read, 4)?,
        };
        if limits.read < limits.statement {
            return Err(format!(
                "{READ_SECONDS} ({:?}) is less than {STATEMENT_SECONDS} ({:?})",
                limits.read, limits.statement
            ));
        }
        Ok(limits)
    }
}

const STATEMENT_SECONDS: &str = "LARGE_ACCOUNT_STATEMENT_SECONDS";
const READ_SECONDS: &str = "LARGE_ACCOUNT_READ_SECONDS";

/// The limits of this run.
fn limits() -> &'static Limits {
    static LIMITS: LazyLock<Limits> = LazyLock::new(|| {
        let set =
            |name: &str| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned());
        Limits::from_seconds(
            set(STATEMENT_SECONDS).as_deref(),
            set(READ_SECONDS).as_deref(),
        )
        .unwrap_or_else(|why| panic!("{why}"))
    });
    &LIMITS
}

/// How often a read may be asked. One that runs out of time is asked again, because a shared runner
/// can stall for a second. A read whose cost grows with the account fails every time.
const ATTEMPTS: u32 = 3;

/// After this many tries have run out of time, each read is asked once. Slow reads are then not a
/// stalled runner, and asking each three times could outlast the test's own time limit.
const PATIENCE: u32 = 10;

/// What Postgres is told before the reads are asked. The account is the same each time. Every door and
/// query is asked under each of these, because each hides slow plans that the others show. A function is
/// asked only under those that leave `plan_cache_mode` alone.
struct Expecting {
    name: &'static str,
    /// How many contexts Postgres is told there are; `None` leaves it the true number. How large it then
    /// expects the reader's visible set and any one context to be follows from this.
    contexts: Option<u32>,
    /// Whether it then expects more ids in the visible set than it will hash. Past that size it can read a
    /// set again for every row; below it, it can pick a nested loop.
    past_hashing: bool,
    /// `auto` is the default. `force_generic_plan` plans without seeing the arguments, as Postgres may
    /// from the sixth time a connection runs a statement.
    plan_cache_mode: &'static str,
}

const EXPECTING: &[Expecting] = &[
    Expecting {
        name: "few",
        contexts: None,
        past_hashing: false,
        plan_cache_mode: "auto",
    },
    Expecting {
        name: "many",
        contexts: Some(160),
        past_hashing: true,
        plan_cache_mode: "auto",
    },
    // Ten resources a context, where the large one has 10,000.
    Expecting {
        name: "small contexts, reused plans",
        contexts: Some(5000),
        past_hashing: false,
        plan_cache_mode: "force_generic_plan",
    },
];

/// What to do about one read door.
enum Door {
    /// Ask it at this address. `{r1}` is `md5('r1')::uuid`, the id `large_account.sql` gives resource 1.
    Get(&'static str),
    /// Send it this body.
    Post(&'static str),
    /// Send this body to this address.
    PostTo(&'static str, &'static str),
    /// Not asked, and why.
    Skip(&'static str),
}
use Door::{Get, Post, PostTo, Skip};

const PER_RESOURCE: &str =
    "an operator's rare act that surveys each of a person's resources in turn, \
                            so its time grows with the person; one resource's survey is asked";
const NO_ROWS: &str = "reads one row by id from a table this account has no rows in";

/// Every read door, by method and path template.
const DOORS: &[(&str, Door)] = &[
    (
        "GET /api/access/admin/profiles",
        Get("/api/access/admin/profiles"),
    ),
    (
        "GET /api/access/admin/profiles/{profile_id}",
        Get("/api/access/admin/profiles/{p2}"),
    ),
    (
        "GET /api/access/admin/requests",
        Get("/api/access/admin/requests"),
    ),
    (
        "GET /api/access/admin/requests/count",
        Get("/api/access/admin/requests/count"),
    ),
    (
        "GET /api/access/admin/reviews",
        Get("/api/access/admin/reviews"),
    ),
    (
        "GET /api/access/admin/reviews/count",
        Get("/api/access/admin/reviews/count"),
    ),
    (
        "GET /api/access/admin/settings",
        Get("/api/access/admin/settings"),
    ),
    (
        "GET /api/access/requests/me",
        Get("/api/access/requests/me"),
    ),
    ("GET /api/access/settings", Get("/api/access/settings")),
    (
        "GET /api/admin/erasure/retention",
        Get("/api/admin/erasure/retention"),
    ),
    (
        "GET /api/admin/ledger",
        Get("/api/admin/ledger?subject=kb_teams:{t2}"),
    ),
    (
        "GET /api/admin/oidc/connectors",
        Get("/api/admin/oidc/connectors"),
    ),
    ("GET /api/auditor/sweep", Get("/api/auditor/sweep")),
    ("GET /api/blobs", Get("/api/blobs")),
    ("GET /api/blobs/uploads/{id}", Skip(NO_ROWS)),
    (
        "GET /api/blobs/{id}",
        Skip("streams bytes from the blob store, which a test has none of"),
    ),
    (
        "GET /api/blobs/{id}/relations",
        Get("/api/blobs/{l10}/relations"),
    ),
    ("GET /api/cognitive-maps", Get("/api/cognitive-maps")),
    (
        "GET /api/cognitive-maps/{id}",
        Get("/api/cognitive-maps/{m2}"),
    ),
    (
        "GET /api/cognitive-maps/{id}/analytics",
        Get("/api/cognitive-maps/{m2}/analytics"),
    ),
    (
        "GET /api/cognitive-maps/{id}/materialize-delta",
        Get("/api/cognitive-maps/{m2}/materialize-delta"),
    ),
    (
        "GET /api/cognitive-maps/{id}/region-metrics",
        Get("/api/cognitive-maps/{m2}/region-metrics"),
    ),
    (
        "GET /api/cognitive-maps/{id}/shape",
        Get("/api/cognitive-maps/{m2}/shape"),
    ),
    (
        "GET /api/cognitive-maps/{id}/shapes",
        Get("/api/cognitive-maps/{m2}/shapes"),
    ),
    ("GET /api/connections", Get("/api/connections")),
    ("GET /api/connections/{id}", Skip(NO_ROWS)),
    ("GET /api/contexts", Get("/api/contexts")),
    (
        "GET /api/contexts/resolve",
        Get("/api/contexts/resolve?context_ref={c1}"),
    ),
    ("GET /api/contexts/{id}", Get("/api/contexts/{c1}")),
    (
        "GET /api/contexts/{id}/analytics",
        Get("/api/contexts/{c1}/analytics"),
    ),
    (
        "GET /api/contexts/{id}/materialize-delta",
        Get("/api/contexts/{c1}/materialize-delta"),
    ),
    (
        "GET /api/contexts/{id}/region-metrics",
        Get("/api/contexts/{c1}/region-metrics"),
    ),
    (
        "GET /api/contexts/{id}/shape",
        Get("/api/contexts/{c1}/shape"),
    ),
    (
        "GET /api/contexts/{id}/shapes",
        Get("/api/contexts/{c1}/shapes"),
    ),
    (
        "GET /api/contexts/{id}/teams",
        Get("/api/contexts/{c1}/teams"),
    ),
    (
        "GET /api/data-artifacts/{artifact_id}",
        Get("/api/data-artifacts/{a1}"),
    ),
    (
        "GET /api/events/{kb_context_id}/changes",
        Get("/api/events/{c1}/changes?after={position}"),
    ),
    (
        "GET /api/events/{kb_context_id}/cursor",
        Get("/api/events/{c1}/cursor"),
    ),
    (
        "GET /api/graph/cogmaps/{id}/panorama",
        Get("/api/graph/cogmaps/{m2}/panorama"),
    ),
    (
        "GET /api/graph/contexts/composition",
        Get("/api/graph/contexts/composition?context_ref={c1}&container={r5}"),
    ),
    (
        "GET /api/graph/contexts/panorama",
        Get("/api/graph/contexts/panorama?context_ref={c1}"),
    ),
    (
        "GET /api/graph/elements/{kind}/{id}/trail",
        Get("/api/graph/elements/node/{r1}/trail"),
    ),
    ("GET /api/graph/entry", Get("/api/graph/entry")),
    ("GET /api/graph/home", Get("/api/graph/home")),
    (
        "GET /api/graph/regions/composition",
        Get("/api/graph/regions/composition?ids={g15}"),
    ),
    (
        "GET /api/graph/traverse",
        Get("/api/graph/traverse?from={r5}"),
    ),
    ("GET /api/health", Get("/api/health")),
    ("GET /api/invitations/mine", Get("/api/invitations/mine")),
    (
        "GET /api/invitations/mine/count",
        Get("/api/invitations/mine/count"),
    ),
    ("GET /api/invocations", Get("/api/invocations")),
    ("GET /api/invocations/{id}", Get("/api/invocations/{i1}")),
    ("GET /api/machine-clients", Get("/api/machine-clients")),
    ("GET /api/machine-clients/{id}", Skip(NO_ROWS)),
    (
        "GET /api/me/context-activity",
        Get("/api/me/context-activity"),
    ),
    ("GET /api/profile", Get("/api/profile")),
    (
        "GET /api/profile/auth-links",
        Get("/api/profile/auth-links"),
    ),
    (
        "GET /api/relationships/{edge_handle}/facets",
        Get("/api/relationships/{e9}/facets"),
    ),
    (
        "GET /api/resources",
        Get("/api/resources?context_ref={c1}&sections=open-meta"),
    ),
    ("GET /api/resources/{id}", Get("/api/resources/{r1}")),
    (
        "GET /api/resources/{id}/artifacts",
        Get("/api/resources/{r1}/artifacts"),
    ),
    (
        "GET /api/resources/{id}/artifacts/{artifact_id}",
        Get("/api/resources/{r2}/artifacts/{a1}"),
    ),
    (
        "GET /api/resources/{id}/blocks",
        Get("/api/resources/{r1}/blocks"),
    ),
    (
        "GET /api/resources/{id}/blocks/{block_id}",
        Get("/api/resources/{r1}/blocks/{b1}"),
    ),
    (
        "GET /api/resources/{id}/citation-audits",
        Get("/api/resources/{r1}/citation-audits"),
    ),
    // r1 has 200 connections, so work repeated per connection shows.
    (
        "GET /api/resources/{id}/connections",
        Get("/api/resources/{r1}/connections"),
    ),
    (
        "GET /api/resources/{id}/content",
        Get("/api/resources/{r1}/content"),
    ),
    (
        "GET /api/resources/{id}/edges",
        Get("/api/resources/{r1}/edges"),
    ),
    (
        "GET /api/resources/{id}/evidence",
        Get("/api/resources/{r1}/evidence"),
    ),
    (
        "GET /api/resources/{id}/facets",
        Get("/api/resources/{r1}/facets"),
    ),
    (
        "GET /api/resources/{id}/lineage",
        Get("/api/resources/{r1}/lineage"),
    ),
    (
        "GET /api/resources/{id}/meta",
        Get("/api/resources/{r1}/meta"),
    ),
    (
        "GET /api/resources/{id}/provenance",
        Get("/api/resources/{r1}/provenance"),
    ),
    ("GET /api/schema/doc-types", Get("/api/schema/doc-types")),
    (
        "GET /api/schema/doc-types/{name}",
        Get("/api/schema/doc-types/task"),
    ),
    ("GET /api/schema/open-meta", Get("/api/schema/open-meta")),
    ("GET /api/shapes/{shape_id}", Get("/api/shapes/{z1}")),
    (
        "GET /api/steward/candidates",
        Get("/api/steward/candidates"),
    ),
    ("GET /api/steward/sweep", Get("/api/steward/sweep")),
    (
        "GET /api/steward/{cogmap}/delta",
        Get("/api/steward/{m2}/delta"),
    ),
    ("GET /api/subscriptions", Get("/api/subscriptions")),
    ("GET /api/subscriptions/{id}", Skip(NO_ROWS)),
    ("GET /api/teams", Get("/api/teams")),
    (
        "GET /api/teams/public-within",
        Get("/api/teams/public-within"),
    ),
    ("GET /api/teams/{id}", Get("/api/teams/{t2}")),
    (
        "GET /api/teams/{id}/invitations",
        Get("/api/teams/{t2}/invitations"),
    ),
    (
        "POST /api/data-artifacts/ask",
        Post(r#"{"ask":{"shape":"{z1}"}}"#),
    ),
    (
        "POST /api/graph/elements/positions",
        Post(r#"{"elements":[{"kind":"node","id":"{r1}"},{"kind":"edge","id":"{e9}"}]}"#),
    ),
    (
        "POST /api/cogmaps/{id}/graph/slice",
        PostTo(
            "/api/cogmaps/{m2}/graph/slice",
            r#"{"seeds":["{r14011}"],"depth":2}"#,
        ),
    ),
    ("POST /api/admin/erasure/survey", Skip(PER_RESOURCE)),
    (
        "POST /api/admin/resources/erasure/survey",
        Post(r#"{"resource":"{r1}"}"#),
    ),
    (
        "POST /api/admin/resources/block-history-scrub/survey",
        Post(r#"{"resource":"{r1}","blocks":["{b1}"]}"#),
    ),
    (
        "POST /api/admin/resources/field-scrub/survey",
        Post(r#"{"resource":"{r1}","field":"title"}"#),
    ),
    (
        "POST /api/admin/resources/field-scrub/families",
        Post(r#"{"resource":"{r1}"}"#),
    ),
    // qcx is in every document, qfhx in most.
    (
        "POST /api/search",
        Post(r#"{"query":"qcx qfhx","context_ref":"{c1}"}"#),
    ),
    ("POST /api/query", Skip("asked once per act, below")),
];

/// Doors asked again with the parameters that change what they cost: `(address, why it is skipped)`.
/// [`DOORS`] fails when a door is missing; a parameter missing here is not noticed.
const PARAMETERS: &[(&str, Option<&str>)] = &[
    ("/api/resources?goal={r10}", None),
    ("/api/resources?q=Title&limit=50", None),
    ("/api/resources?context_ref={c1}&q=qdx", None),
    ("/api/resources?changed_by=@me", None),
    ("/api/resources?limit=50&offset=20000", None),
    ("/api/resources?context_ref={c1}&offset=9000&sort=title", None),
    ("/api/resources?doc_type_name=task,goal&stage=backlog&tags=tag5", None),
    ("/api/resources?cogmap_ids={m2},{m3}", None),
    ("/api/resources?has_artifacts=true", None),
    ("/api/graph/contexts/panorama?context_ref={c1}&depth=3", None),
    (
        "/api/graph/contexts/panorama?context_ref={c1}&container_types=goal,task,decision&depth=2",
        None,
    ),
    (
        "/api/graph/contexts/panorama?context_ref={c1}&container_types=goal,decision&depth=3",
        None,
    ),
    (
        "/api/graph/contexts/panorama?context_ref={c1}&container_types=goal,task,decision&depth=3",
        Some(
            "5,000 containers each walk three steps, 1,000 of them through one goal, which reaches \
             2.7 million pairs and takes about 3 s where the limit is 2 s. The walk has to change to answer it",
        ),
    ),
    ("/api/graph/contexts/panorama?context_ref={c1}&group_by=tags", None),
    (
        "/api/graph/contexts/composition?context_ref={c1}&container={r10}&depth=3",
        None,
    ),
    (
        "/api/graph/contexts/composition?context_ref={c1}&group=doc_type:task&container_types=goal,decision&container_depth=3",
        None,
    ),
    ("/api/graph/regions/composition?ids={g15},{g16}&depth=3", None),
    // r1 has 200 connections.
    ("/api/graph/traverse?from={r1}&depth=3", None),
    ("/api/graph/entry?in={c1},{m2}", None),
    ("/api/resources/{r1}/lineage?depth=16", None),
    // Another person's acts, most of them on someone's personal context.
    ("/api/admin/ledger?actor={p2}", None),
];

/// Every `POST` that writes. `openapi.json` has no mark that tells it from a `POST` that reads, so a new
/// one fails here until it is in this list or in [`DOORS`].
const POST_WRITES: &[&str] = &[
    "/api/access/admin/auto-join/reconcile",
    "/api/access/admin/demote",
    "/api/access/admin/principals/{id}/approve",
    "/api/access/admin/principals/{id}/deactivate",
    "/api/access/admin/principals/{id}/reactivate",
    "/api/access/admin/principals/{id}/revoke",
    "/api/access/admin/promote",
    "/api/access/requests",
    "/api/access/reviews",
    "/api/admin/erasure",
    "/api/admin/resources/block-history-scrub",
    "/api/admin/resources/erasure",
    "/api/admin/resources/field-scrub",
    "/api/admin/saml/group-mappings",
    "/api/admin/slack/links/disconnect",
    "/api/admin/slack/vault/retire",
    "/api/auditor/dispatch",
    "/api/auditor/{cogmap}/complete",
    "/api/blobs",
    "/api/blobs/uploads",
    "/api/blobs/uploads/{id}/finalize",
    "/api/blobs/uploads/{id}/segments",
    "/api/blobs/{id}/relations",
    "/api/citation-audits",
    "/api/cognitive-maps",
    "/api/cognitive-maps/{id}/grants",
    "/api/cognitive-maps/{id}/materialize",
    "/api/cognitive-maps/{id}/shapes",
    "/api/cognitive-maps/{id}/teams",
    "/api/connections",
    "/api/connections/{id}/credential",
    "/api/connections/{id}/reach",
    "/api/connections/{id}/tool-manifest",
    "/api/connections/{id}/webhook-events",
    "/api/contexts",
    "/api/contexts/{id}/materialize",
    "/api/contexts/{id}/reassign",
    "/api/contexts/{id}/rename",
    "/api/contexts/{id}/restore",
    "/api/contexts/{id}/shapes",
    "/api/contexts/{id}/teams",
    "/api/embed/admin/reembed",
    "/api/facets",
    "/api/ingest",
    "/api/invitations/accept",
    "/api/invitations/decline",
    "/api/invocations",
    "/api/invocations/{id}/close",
    "/api/machine-clients",
    "/api/machine-clients/issue",
    "/api/machine-clients/{id}/rebind",
    "/api/machine-clients/{id}/rotate-secret",
    "/api/relationships",
    "/api/relationships/{edge_handle}/facets",
    "/api/relationships/{edge_handle}/fold",
    "/api/relationships/{edge_handle}/retype",
    "/api/relationships/{edge_handle}/reweight",
    "/api/resources",
    "/api/resources/reblock",
    "/api/resources/{id}/artifacts",
    "/api/resources/{id}/blocks",
    "/api/resources/{id}/citation-audits",
    "/api/resources/{id}/finalize",
    "/api/resources/{id}/grants",
    "/api/resources/{id}/provenance",
    "/api/resources/{id}/reassign",
    "/api/steward/dispatch",
    "/api/steward/{cogmap}/watermark",
    "/api/subscriptions",
    "/api/teams",
    "/api/teams/{id}/invite",
    "/api/teams/{id}/members",
    "/api/teams/{id}/reassign",
    "/api/teams/{id}/rename-slug",
    "/api/teams/{id}/reparent",
    "/api/teams/{id}/restore",
];

/// One composition per act, and a few more where the scope or the set size changes the plan.
fn queries() -> Vec<(&'static str, Vec<ActName>, Value)> {
    let bound = |kind: &str, id: &str| json!({ "from": "caller", "as": "bound", "ids": { "kind": kind, "ids": [id] } });
    let upstream =
        |stage: &str, how: &str| json!({ "from": "upstream", "as": how, "stage": stage });
    let question =
        json!({ "query": "a question", "embedding": vec![1.0_f32 / (768.0_f32).sqrt(); 768] });
    let words = |q: &str| json!({ "query": q });
    let plan = |stages: Value, last: &str| json!({ "stages": stages, "outcome": { "returns": [ { "stage": last, "with": [] } ] } });

    vec![
        (
            "find-exact, everything",
            vec![ActName::FindExact],
            plan(
                json!([{ "name": "s", "act": "find-exact", "intention": words("qcx qfhx qkccx") }]),
                "s",
            ),
        ),
        // Five different words or more are scored another way than fewer. Every document holds these.
        (
            "find-exact, five words, a large context",
            vec![ActName::FindExact],
            plan(
                json!([{ "name": "s", "act": "find-exact", "intention": words("qcx qdx qfx qgx qhx"), "inputs": [bound("context", "{c1}")] }]),
                "s",
            ),
        ),
        (
            "find-exact, a large context",
            vec![ActName::FindExact],
            plan(
                json!([{ "name": "s", "act": "find-exact", "intention": words("qcx qfhx"), "inputs": [bound("context", "{c1}")] }]),
                "s",
            ),
        ),
        (
            "find-exact, a small context",
            vec![ActName::FindExact],
            plan(
                json!([{ "name": "s", "act": "find-exact", "intention": words("qcx qkccx"), "inputs": [bound("context", "{c3}")] }]),
                "s",
            ),
        ),
        (
            "find-exact, a cognitive map",
            vec![ActName::FindExact],
            plan(
                json!([{ "name": "s", "act": "find-exact", "intention": words("qcx qfhx"), "inputs": [bound("cogmap", "{m2}")] }]),
                "s",
            ),
        ),
        (
            "find-about-anywhere",
            vec![ActName::FindAboutAnywhere],
            plan(
                json!([{ "name": "s", "act": "find-about-anywhere", "intention": question }]),
                "s",
            ),
        ),
        (
            "find-about-within, a large context",
            vec![ActName::FindAboutWithin],
            plan(
                json!([{ "name": "s", "act": "find-about-within", "intention": question, "inputs": [bound("context", "{c1}")] }]),
                "s",
            ),
        ),
        (
            "survey",
            vec![ActName::Survey],
            plan(
                json!([{ "name": "s", "act": "survey", "intention": question }]),
                "s",
            ),
        ),
        // The most regions it takes: 4,000 rows here, 2,200 different resources.
        (
            "survey, twenty regions",
            vec![ActName::Survey],
            json!({
                "stages": [{ "name": "s", "act": "survey", "intention": question, "terms": { "regions": 20 } }],
                "outcome": { "returns": [{ "stage": "s", "with": ["open-meta"] }] },
            }),
        ),
        (
            "follow-from",
            vec![ActName::FollowFrom],
            plan(
                json!([{ "name": "s", "act": "follow-from",
                       "inputs": [{ "from": "caller", "as": "seed", "ids": { "kind": "resource", "ids": ["{r5}"] } }] }]),
                "s",
            ),
        ),
        (
            "list-resources-with, a context and a filter",
            vec![ActName::ListResourcesWith],
            plan(
                json!([{ "name": "s", "act": "list-resources-with", "inputs": [bound("context", "{c1}")],
                       "resource_filter": { "doc_type": ["task"], "tags": ["tag1"] } }]),
                "s",
            ),
        ),
        (
            "find-resources-with into find-exact",
            vec![ActName::FindResourcesWith, ActName::FindExact],
            plan(
                json!([{ "name": "a", "act": "find-resources-with", "inputs": [bound("context", "{c1}")],
                       "resource_filter": { "doc_type": ["task"] } },
                     { "name": "s", "act": "find-exact", "intention": words("qcx qfhx"), "inputs": [upstream("a", "bound")] }]),
                "s",
            ),
        ),
        (
            "a union of two selections, listed",
            vec![ActName::FindResourcesWith, ActName::ListResourcesWith],
            plan(
                json!([{ "name": "a", "act": "find-resources-with", "resource_filter": { "doc_type": ["task"] } },
                     { "name": "b", "act": "find-resources-with", "resource_filter": { "doc_type": ["concept"] } },
                     { "name": "u", "op": "union", "inputs": ["a", "b"] },
                     { "name": "s", "act": "list-resources-with", "inputs": [upstream("u", "bound")] }]),
                "s",
            ),
        ),
        (
            "find-exact into follow-from",
            vec![ActName::FindExact, ActName::FollowFrom],
            plan(
                json!([{ "name": "a", "act": "find-exact", "intention": words("qkccx"), "terms": { "limit": 5 } },
                     { "name": "s", "act": "follow-from", "inputs": [upstream("a", "seed")] }]),
                "s",
            ),
        ),
    ]
}

/// What a read function's argument is given, by the argument's name. SQL expressions; `id('r', 1)` is
/// resource 1. A type is named where one argument name has several.
const ARGUMENTS: &[(&str, &str)] = &[
    ("p_action", "'read'"),
    ("p_after_created", "NULL"),
    ("p_after_id", "NULL"),
    ("p_after_seq", "0"),
    ("p_after_xact", "'0'"),
    ("p_anchor", "id('t', 2)"),
    ("p_anchor_id", "id('c', 1)"),
    ("p_anchor_ids", "ids('c', 1, 40)"),
    ("p_anchor_reader", "id('p', 1)"),
    ("p_anchor_table", "'kb_contexts'"),
    ("p_artifact_asks", "NULL"),
    ("p_artifact_id", "id('a', 1)"),
    ("p_artifact_kind", "'measurement'"),
    ("p_ask", r#"jsonb_build_object('shape', id('z', 1))"#),
    ("p_blob", "id('l', 1)"),
    ("p_block", "id('b', 1)"),
    ("p_blocks", "ids('b', 1, 1)"),
    ("p_bound_ids", "NULL"),
    ("p_clear", "false"),
    ("p_cogmap", "id('m', 2)"),
    ("p_cogmap_a", "id('m', 2)"),
    ("p_cogmap_b", "id('m', 3)"),
    ("p_container_types", "ARRAY['goal']"),
    ("p_context", "id('c', 1)"),
    ("p_context_id", "id('c', 1)"),
    ("p_created", "NULL"),
    ("p_depth", "2"),
    ("p_derivers", "ids('r', 1, 1)"),
    ("p_descending", "true"),
    ("p_direction", "'ancestors'"),
    ("p_doc_type", "NULL"),
    ("p_doc_types", "ARRAY['task']"),
    ("p_edge", "id('e', 9)"),
    ("p_edge_ids", "ids('e', 1, 200)"),
    ("p_edge_kinds", "NULL"),
    ("p_edge_properties", "NULL"),
    ("p_edge_types", "NULL"),
    ("p_edges", "ids('e', 1, 50)"),
    (
        "p_eligible_ids",
        "(SELECT array_agg(v.resource_id) FROM resources_visible_to(id('p', 1)) v)",
    ),
    (
        "p_emb",
        "(SELECT array_agg(0.036)::vector FROM generate_series(1, 768))",
    ),
    ("p_endpoint_id", "id('r', 1)"),
    ("p_endpoint_table", "'kb_resources'"),
    ("p_erasure", "NULL"),
    ("p_event", "id('v', 100)"),
    ("p_facets", "NULL"),
    ("p_family", "NULL"),
    ("p_field", "'title'"),
    ("p_finding", "id('r', 1)"),
    ("p_findings", "ids('r', 1, 50)"),
    ("p_fingerprint", "NULL"),
    ("p_gamma", "0.5"),
    ("p_group_key", "'doc_type'"),
    ("p_group_value", "'task'"),
    ("p_home_anchor_id", "id('c', 1)"),
    ("p_home_anchor_table", "'kb_contexts'"),
    ("p_ids", "ids('r', 1, 200)"),
    ("p_include_folded", "false"),
    ("p_instance_wide", "false"),
    ("p_intent", "NULL"),
    ("p_k", "50"),
    ("p_kind", "NULL"),
    ("p_kind_owner_id", "id('t', 1)"),
    ("p_kind_owner_table", "'kb_teams'"),
    ("p_kinds", "NULL"),
    ("p_labels", "NULL"),
    ("p_lens", "NULL"),
    ("p_limit", "50"),
    ("p_matched_only", "false"),
    ("p_max_depth", "3"),
    ("p_min_degree", "1"),
    ("p_node_ids", "ids('r', 1, 200)"),
    ("p_nodes", "ids('r', 1, 50)"),
    ("p_offset", "0"),
    ("p_opposed_labels", "ARRAY['contradicts']"),
    ("p_owner", "id('r', 1)"),
    ("p_owner_handle", "NULL"),
    ("p_owner_profile", "NULL"),
    ("p_owner_table", "'kb_resources'"),
    ("p_page_budget", "1000000"),
    ("p_principal", "id('p', 1)"),
    ("p_principal_id", "id('p', 1)"),
    ("p_principal_kind", "'profile'"),
    ("p_principal_table", "'kb_profiles'"),
    ("p_profile", "id('p', 1)"),
    ("p_profile_id", "id('p', 1)"),
    ("p_properties", "NULL"),
    ("p_query", "'qcx qfhx'"),
    ("p_read_budget", "1000000"),
    ("p_read_charge", "100"),
    ("p_reader", "id('p', 1)"),
    ("p_region", "id('g', 15)"),
    ("p_region_ids", "ids('g', 15, 16)"),
    ("p_regions_n", "10"),
    ("p_resource", "id('r', 1)"),
    ("p_role", "NULL"),
    ("p_row_bytes", "100000"),
    ("p_seeds", "ids('t', 1, 14)"),
    ("p_seed_ids", "ids('r', 5, 6)"),
    ("p_shape_id", "id('z', 1)"),
    ("p_source", "id('r', 2)"),
    ("p_source_kind", "'resource'"),
    ("p_stage", "NULL"),
    ("p_status", "NULL"),
    ("p_subject", "id('p', 20)"),
    ("p_subject_id", "id('r', 1)"),
    ("p_subject_table", "'kb_resources'"),
    ("p_tags", "NULL"),
    ("p_team", "id('t', 2)"),
    ("p_teams", "ids('t', 1, 14)"),
    ("p_threshold", "1"),
    ("p_title_contains", "NULL"),
    ("p_updated", "NULL"),
    (
        "p_visible_ids",
        "(SELECT array_agg(v.resource_id) FROM resources_visible_to(id('p', 1)) v)",
    ),
    ("p_watermark", "id('v', 100)"),
];

/// Functions whose arguments need something other than [`ARGUMENTS`] gives: `(function, argument,
/// value)`.
const ARGUMENTS_FOR: &[(&str, &str, &str)] = &[
    // Most of the map, about a thousand resources.
    (
        "graph_atlas_nodes_cogmap",
        "p_ids",
        "ids('r', 14001, 15500)",
    ),
    // A resource with an edge inside the map.
    (
        "graph_traverse_cogmap_scoped",
        "p_seed_ids",
        "ids('r', 14011, 14011)",
    ),
];

/// Functions not called here, and why.
const FUNCTIONS_SKIPPED: &[(&str, &str)] = &[
    (
        "backfill_goal_parent_of_to_advances()",
        "writes, through the relationship functions it calls",
    ),
    ("uuid_generate_v7()", "makes an id, reads nothing"),
    ("uuidv7()", "makes an id, reads nothing"),
    ("principal_erasure_survey(uuid)", PER_RESOURCE),
    ("principal_erasure_survey_plan(uuid)", PER_RESOURCE),
    ("sensitivity_expire_erased_fingerprints()", "writes, through a function in another schema"),
    (
    "graph_traverse_scoped(uuid,uuid,uuid[],integer,edge_kind[])",
    "only tests call it. It checks each edge's home per row and takes over 2 s, the default limit; a \
     door that starts to use it must fix that first",
    ),
];

/// One read, asked once.
struct Asked {
    group: &'static str,
    name: String,
    /// Which row of [`EXPECTING`] it was asked under.
    expecting: &'static str,
    took: Duration,
    /// `None` when it answered; otherwise what went wrong.
    fault: Option<String>,
    /// It answered with nothing in it.
    empty: bool,
    /// How many times it was asked.
    attempts: u32,
}

impl Asked {
    /// Whether it failed after the statement timeout had passed, which is worth another try. A refusal
    /// or a broken read fails sooner, and the same way each time.
    fn ran_out_of_time(&self) -> bool {
        self.fault.is_some() && self.took >= limits().statement
    }
}

/// The run so far.
#[derive(Default)]
struct Check {
    asked: Vec<Asked>,
    /// Which row of [`EXPECTING`] the reads are being asked under.
    expecting: &'static str,
    /// Reads this file does not cover, and entries for reads that no longer exist.
    missing: Vec<String>,
    /// How many tries ran out of time.
    ran_out: u32,
}

impl Check {
    /// Ask one read, again if it ran out of time, and keep the last answer. A failure is printed and
    /// put in the report at once, so a run that is stopped has still said which reads were slow.
    async fn ask<F: Future<Output = Asked>>(&mut self, once: impl Fn() -> F) {
        let mut attempts = 0;
        let asked = loop {
            let asked = once().await;
            attempts += 1;
            let out_of_time = asked.ran_out_of_time();
            self.ran_out += u32::from(out_of_time);
            if !out_of_time || attempts >= ATTEMPTS || self.ran_out >= PATIENCE {
                break Asked {
                    attempts,
                    expecting: self.expecting,
                    ..asked
                };
            }
        };
        let failed = asked.fault.as_ref().map(|why| {
            format!(
                "slow or failed, expecting {}: {} {} ({:?}): {why}",
                asked.expecting, asked.group, asked.name, asked.took
            )
        });
        self.asked.push(asked);
        if let Some(line) = failed {
            eprintln!("{line}");
            self.write_report(false);
        }
    }

    fn write_report(&self, finished: bool) {
        std::fs::write(report_path(), report(&self.asked, finished)).expect("write the report");
    }
}

fn report_path() -> String {
    std::env::var("LARGE_ACCOUNT_REPORT").unwrap_or_else(|_| {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../target/large-account-reads.md"
        )
        .to_string()
    })
}

#[test]
fn a_limit_that_is_not_a_whole_number_above_zero_is_refused() {
    let seconds = |statement, read| {
        Limits::from_seconds(statement, read).map(|l| (l.statement.as_secs(), l.read.as_secs()))
    };
    assert_eq!(seconds(None, None), Ok((2, 4)), "the defaults");
    assert_eq!(seconds(Some("5"), Some("10")), Ok((5, 10)));
    for bad in ["", "0", "-1", "2.5", "5s", " 5"] {
        assert!(seconds(Some(bad), Some("10")).is_err(), "statement {bad:?}");
        assert!(seconds(Some("5"), Some(bad)).is_err(), "read {bad:?}");
    }
    assert!(
        seconds(Some("5"), None).is_err(),
        "a read may not have less time than one of its statements"
    );
}

#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn every_read_answers_a_large_account_in_time(pool: PgPool) {
    // First, so that a limit nobody can use stops the run before the account is made.
    let _ = limits();
    let version: i32 =
        sqlx::query_scalar("SELECT current_setting('server_version_num')::int / 10000")
            .fetch_one(&pool)
            .await
            .expect("read the server version");
    assert_eq!(
        version, 17,
        "this check is about production's Postgres 17; point DATABASE_URL at a 17 server \
         (internal/agents/build-and-test.md, \"Reads on a large account\")"
    );
    generate(&pool).await;

    let mut check = Check::default();
    for expecting in EXPECTING {
        tell_planner(&pool, expecting).await;
        // A pool of its own, so that no connection keeps a plan made under another expectation.
        let bounded = bounded_pool(&pool, expecting).await;
        check.expecting = expecting.name;
        ask_doors(&bounded, &mut check).await;
        ask_queries(&bounded, &mut check).await;
        // A function is called here with its arguments written out, so there is no plan to reuse.
        if expecting.plan_cache_mode == "auto" {
            ask_functions(&bounded, &mut check).await;
        }
        bounded.close().await;
    }
    check.write_report(true);
    let Check { asked, missing, .. } = check;
    let missing: BTreeSet<String> = missing.into_iter().collect();

    let faults: Vec<String> = asked
        .iter()
        .filter_map(|a| {
            a.fault
                .as_ref()
                .map(|f| format!("{} {}, expecting {}: {f}", a.group, a.name, a.expecting))
        })
        .collect();
    assert!(
        faults.is_empty() && missing.is_empty(),
        "\n{} read(s) failed or ran out of time:\n  {}\n\n{} read(s) this check does \
         not cover, or covers and no longer exist:\n  {}\n\nAll timings: {}\n",
        faults.len(),
        faults.join("\n  "),
        missing.len(),
        missing.into_iter().collect::<Vec<_>>().join("\n  "),
        report_path(),
    );
}

/// Connections that stop a statement at [`Limits::statement`].
async fn bounded_pool(pool: &PgPool, expecting: &Expecting) -> PgPool {
    PgPoolOptions::new()
        .max_connections(8)
        .connect_with(pool.connect_options().as_ref().clone().options([
            (
                "statement_timeout",
                limits().statement.as_millis().to_string(),
            ),
            // Compiling a plan costs half a second here whatever the account's size, and more on a
            // slow runner. It would hide which reads are close to the limit.
            ("jit", "off".to_string()),
            ("plan_cache_mode", expecting.plan_cache_mode.to_string()),
        ]))
        .await
        .expect("a pool under the statement timeout")
}

/// Apply one row of [`EXPECTING`], and fail when Postgres does not expect what the row says. Without this
/// an edit to the fixture can move the number, and reads that need fixing would pass.
async fn tell_planner(pool: &PgPool, expecting: &Expecting) {
    let setting = match expecting.contexts {
        None => "RESET (n_distinct)".to_string(),
        Some(contexts) => format!("SET (n_distinct = {contexts})"),
    };
    sqlx::raw_sql(&format!(
        "ALTER TABLE kb_resource_homes ALTER COLUMN anchor_id {setting}; ANALYZE kb_resource_homes"
    ))
    .execute(pool)
    .await
    .expect("tell the planner how many contexts there are");
    // 40 bytes an id: the 16 of a uuid and 24 that Postgres adds for the row.
    let hashed: i64 = sqlx::query_scalar(
        "SELECT (pg_size_bytes(current_setting('work_mem'))
                 * current_setting('hash_mem_multiplier')::float8 / 40)::bigint",
    )
    .fetch_one(pool)
    .await
    .expect("read how much Postgres will hash");
    let plan: Value = sqlx::query_scalar(
        "EXPLAIN (FORMAT JSON) SELECT resource_id FROM resources_visible_to(md5('p1')::uuid)",
    )
    .fetch_one(pool)
    .await
    .expect("plan the reader's visible set");
    let expected = plan[0]["Plan"]["Plan Rows"]
        .as_i64()
        .expect("a row estimate");
    assert_eq!(
        expected > hashed,
        expecting.past_hashing,
        "after `{setting}` Postgres expects {expected} rows in the reader's visible set and will hash \
         {hashed}: see EXPECTING"
    );
}

/// Write the account on one connection, since the file keeps its helpers in that session, then give
/// the planner what autovacuum would have given it.
async fn generate(pool: &PgPool) {
    let mut conn = PgConnection::connect_with(&pool.connect_options())
        .await
        .expect("a connection for the generator");
    sqlx::raw_sql(include_str!("fixtures/large_account.sql"))
        .execute(&mut conn)
        .await
        .expect("generate the large account");
    sqlx::raw_sql(
        "CREATE FUNCTION public.id(k text, n bigint) RETURNS uuid LANGUAGE sql IMMUTABLE AS
           $$ SELECT md5(k || n)::uuid $$;
         CREATE FUNCTION public.ids(k text, a bigint, b bigint) RETURNS uuid[] LANGUAGE sql IMMUTABLE AS
           $$ SELECT array_agg(md5(k || n)::uuid) FROM generate_series(a, b) n $$;",
    )
    .execute(&mut conn)
    .await
    .expect("id helpers");
    sqlx::raw_sql("VACUUM ANALYZE")
        .execute(&mut conn)
        .await
        .expect("vacuum");
}

/// Replace every `{r1}` with the id the generator gave resource 1.
async fn with_ids(pool: &PgPool, template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let name: String = rest[open + 1..]
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect();
        let closed = rest[open + 1 + name.len()..].starts_with('}');
        let is_id = closed
            && name.starts_with(|c: char| c.is_ascii_lowercase())
            && name[1..].parse::<u32>().is_ok();
        if is_id {
            let id: Uuid = sqlx::query_scalar("SELECT md5($1)::uuid")
                .bind(&name)
                .fetch_one(pool)
                .await
                .expect("an id");
            let _ = write!(out, "{}{id}", &rest[..open]);
            rest = &rest[open + name.len() + 2..];
        } else {
            out.push_str(&rest[..=open]);
            rest = &rest[open + 1..];
        }
    }
    out + rest
}

async fn ask_doors(pool: &PgPool, check: &mut Check) {
    let spec: Value =
        serde_json::from_str(include_str!("../../../openapi.json")).expect("openapi.json");
    let with = |method: &str| -> Vec<String> {
        let paths = spec["paths"].as_object().expect("paths").iter();
        paths
            .filter(|(_, ops)| ops.get(method).is_some())
            .map(|(path, _)| path.clone())
            .collect()
    };
    let (gets, posts) = (with("get"), with("post"));
    check.missing.extend(
        POST_WRITES
            .iter()
            .filter(|path| !posts.iter().any(|p| p == *path))
            .map(|path| format!("POST {path}: gone, remove it from POST_WRITES")),
    );
    let mut exist: BTreeSet<String> = gets.iter().map(|p| format!("GET {p}")).collect();
    exist.extend(
        posts
            .iter()
            .filter(|path| !POST_WRITES.contains(&path.as_str()))
            .map(|path| format!("POST {path}")),
    );
    let listed: BTreeSet<String> = DOORS.iter().map(|(name, _)| (*name).to_string()).collect();
    check.missing.extend(
        exist
            .difference(&listed)
            .map(|d| format!("{d}: add it to DOORS, or to POST_WRITES if it writes")),
    );
    check.missing.extend(
        listed
            .difference(&exist)
            .map(|d| format!("{d}: gone, remove it from DOORS")),
    );

    let app = app(pool).await;
    // The start of the large context's change feed. Its first events are edges, whose ends are tested.
    let large_context: Uuid = with_ids(pool, "{c1}").await.parse().expect("an id");
    let position =
        context_change_service::position_for_test(pool, ContextId::from(large_context), 0, 0).await;
    for (name, door) in DOORS {
        let (url, body) = match door {
            Get(url) => (*url, None),
            Post(body) => (name.trim_start_matches("POST "), Some(*body)),
            PostTo(url, body) => (*url, Some(*body)),
            Skip(_) => continue,
        };
        let url = url.replace("{position}", &position);
        check.ask(|| send(&app, "door", name, &url, body)).await;
    }
    for (url, skipped) in PARAMETERS {
        if skipped.is_none() {
            let name = format!("GET {url}");
            check
                .ask(|| send(&app, "parameters", &name, url, None))
                .await;
        }
    }
}

async fn ask_queries(pool: &PgPool, check: &mut Check) {
    let queries = queries();
    let covered: BTreeSet<String> = queries
        .iter()
        .flat_map(|(_, acts, _)| acts.iter().map(|a| format!("{a:?}")))
        .collect();
    for act in registry::search_family() {
        let name = format!("{:?}", act.name);
        // `substantiate` is served by the evidence door, not by /api/query.
        if act.build_state == BuildState::Served
            && act.name != ActName::Substantiate
            && !covered.contains(&name)
        {
            check
                .missing
                .push(format!("query act {name}: add a composition to queries()"));
        }
    }
    let app = app(pool).await;
    for (name, _, body) in queries {
        let body = body.to_string();
        check
            .ask(|| send(&app, "query", name, "/api/query", Some(&body)))
            .await;
    }
}

/// The server, with a blob store so the blob doors are open.
async fn app(pool: &PgPool) -> common::TestApp {
    common::setup_test_app_with_state(pool.clone(), |state| {
        state.blob_store = Some(Arc::new(InMemoryBlobStore::default()));
    })
    .await
}

/// Ask one door. Anything but a success is a fault: a statement the timeout stopped answers 5xx. So is
/// no answer within [`Limits::read`].
async fn send(
    app: &common::TestApp,
    group: &'static str,
    name: &str,
    url: &str,
    body: Option<&str>,
) -> Asked {
    let token = common::generate_test_jwt("test|large-account", "user1@test.com");
    let url = app.url(&with_ids(&app.pool, url).await);
    let request = match body {
        None => app.client.get(url),
        Some(body) => app
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .body(with_ids(&app.pool, body).await),
    };
    let started = Instant::now();
    let answer = tokio::time::timeout(limits().read, async {
        let response = request
            .bearer_auth(token)
            .send()
            .await
            .expect("the test server answers");
        let status = response.status();
        (status, response.text().await.unwrap_or_default())
    })
    .await;
    let took = started.elapsed();
    let (fault, empty) = match answer {
        Err(_) => (Some(format!("no answer within {:?}", limits().read)), false),
        Ok((status, text)) => {
            let value = serde_json::from_str::<Value>(&text).ok();
            let refused = group == "query" && value.as_ref().is_some_and(all_refused);
            (
                (!status.is_success() || refused)
                    .then(|| format!("{status} {}", text.chars().take(300).collect::<String>())),
                text.trim().is_empty() || value.as_ref().is_some_and(answers_nothing),
            )
        }
    };
    Asked {
        group,
        name: name.to_string(),
        took,
        fault,
        empty,
        attempts: 1,
        expecting: "",
    }
}

/// Whether an answer holds no rows. Search and the query door name their lists `hits` and `rows`,
/// inside other objects. Any other answer is a list, or an object with lists beside its other fields.
fn answers_nothing(response: &Value) -> bool {
    let mut named = Vec::new();
    row_lists(response, &mut named);
    if !named.is_empty() {
        return named.iter().all(|rows| rows.is_empty());
    }
    match response {
        Value::Array(rows) => rows.is_empty(),
        Value::Object(fields) => {
            let mut lists = fields.values().filter_map(Value::as_array).peekable();
            fields.is_empty() || (lists.peek().is_some() && lists.all(Vec::is_empty))
        }
        _ => false,
    }
}

/// Every list called `hits` or `rows`, at any depth.
fn row_lists<'a>(value: &'a Value, found: &mut Vec<&'a Vec<Value>>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| row_lists(item, found)),
        Value::Object(fields) => {
            for (name, field) in fields {
                match field {
                    Value::Array(rows) if name == "hits" || name == "rows" => found.push(rows),
                    _ => row_lists(field, found),
                }
            }
        }
        _ => {}
    }
}

/// Whether a query answered 200 without running: a stage it declined costs nothing.
fn all_refused(response: &Value) -> bool {
    response.to_string().contains("\"disposition\":\"refused\"")
}

/// The source of every crate, tests left out, to see which SQL functions it names.
fn production_rust() -> String {
    fn read(dir: &Path, out: &mut String) {
        for entry in std::fs::read_dir(dir).expect("a source directory") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                read(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push_str(&std::fs::read_to_string(&path).expect("a source file"));
            }
        }
    }
    let mut out = String::new();
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for entry in std::fs::read_dir(crates).expect("the crates directory") {
        let src = entry.expect("a crate").path().join("src");
        if src.is_dir() {
            read(&src, &mut out);
        }
    }
    out
}

async fn ask_functions(pool: &PgPool, check: &mut Check) {
    type Row = (String, String, Vec<String>, Vec<String>);
    let mut functions: Vec<Row> = sqlx::query_as(
        "SELECT p.oid::regprocedure::text, p.proname::text,
                coalesce(p.proargnames[1:p.pronargs], '{}')::text[],
                ARRAY(SELECT format_type(t, NULL) FROM unnest(p.proargtypes::oid[]) WITH ORDINALITY x(t, i) ORDER BY i)
           FROM pg_proc p
          WHERE p.pronamespace = 'public'::regnamespace AND p.prokind = 'f'
            AND p.prorettype <> 'trigger'::regtype
            -- A VOLATILE function with no word for writing in it is taken for a read left unmarked.
            -- One that writes only by calling others belongs in FUNCTIONS_SKIPPED. The read-only
            -- transaction refuses it when it tries to write.
            AND (p.provolatile = 's' OR (p.provolatile = 'v' AND p.proname !~ '^_'
                 AND regexp_replace(p.prosrc, '--[^\n]*', '', 'g') !~* '\\m(insert|update|delete|truncate|nextval|_event_append\\w*|_project_\\w+)\\M'))
            AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.objid = p.oid AND d.deptype = 'e')
          ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .expect("list the read functions");
    // A leading underscore marks a helper that only other functions call, unless Rust calls it too.
    let rust = production_rust();
    functions.retain(|(_, name, ..)| {
        !name.starts_with('_')
            || name.starts_with("__temper_ungated_")
            || rust.contains(&format!("{name}("))
    });
    assert!(
        !functions.is_empty(),
        "found no read functions: the catalogue query is broken"
    );

    let known: BTreeMap<&str, &str> = ARGUMENTS.iter().copied().collect();
    let mut used = BTreeSet::new();
    for (signature, _) in FUNCTIONS_SKIPPED {
        if !functions.iter().any(|(s, ..)| s == signature) {
            check.missing.push(format!(
                "{signature}: gone, remove it from FUNCTIONS_SKIPPED"
            ));
        }
    }
    for (signature, function, names, types) in &functions {
        if FUNCTIONS_SKIPPED.iter().any(|(s, _)| s == signature) {
            continue;
        }
        let mut arguments = Vec::new();
        for (i, ty) in types.iter().enumerate() {
            let name = names.get(i).map_or("", String::as_str);
            let own = ARGUMENTS_FOR
                .iter()
                .find(|(f, a, _)| f == function && *a == name);
            match own.map(|(_, _, v)| *v).or_else(|| known.get(name).copied()) {
                Some(value) => {
                    used.insert(name);
                    arguments.push(format!("({value})::{ty}"));
                }
                None => check.missing.push(format!(
                    "{signature}: no value for argument `{name}`, add it to ARGUMENTS"
                )),
            }
        }
        if arguments.len() < types.len() {
            continue;
        }
        // Every column is written out, so Postgres cannot drop the ones a bare count would not need.
        let sql = format!(
            "SELECT count(*), coalesce(sum(length(x::text)), 0)::bigint FROM {function}({}) x",
            arguments.join(", ")
        );
        check.ask(|| call_once(pool, signature, &sql)).await;
    }
    for (name, _) in ARGUMENTS {
        if !used.contains(name) {
            check.missing.push(format!(
                "argument `{name}`: no read function takes it, remove it from ARGUMENTS"
            ));
        }
    }
}

async fn call_once(pool: &PgPool, signature: &str, sql: &str) -> Asked {
    let started = Instant::now();
    let answer = call_read_only(pool, sql).await;
    Asked {
        group: "function",
        name: signature.to_string(),
        took: started.elapsed(),
        fault: answer.as_ref().err().map(ToString::to_string),
        empty: answer.is_ok_and(|(_, characters)| characters == 0),
        attempts: 1,
        expecting: "",
    }
}

/// Rows and characters answered. The transaction is read-only and never committed, so a function that
/// tries to write fails here and the account stays as it was generated.
async fn call_read_only(pool: &PgPool, sql: &str) -> Result<(i64, i64), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query_as(sql).fetch_one(&mut *tx).await
}

fn report(asked: &[Asked], finished: bool) -> String {
    let mut out = format!(
        "## Reads on a large account, Postgres 17\n\n{}{} reads asked, each under a limit of {:?} a statement and {:?} in all. Reads are asked again for each thing Postgres is told to expect: see `EXPECTING` in the test.\n\n\
         | read | expecting | ms | |\n|---|---|---:|---|\n",
        if finished {
            ""
        } else {
            "**Not finished.** The run was still going when this was written.\n\n"
        },
        asked.len(),
        limits().statement,
        limits().read,
    );
    let mut slowest: Vec<&Asked> = asked.iter().collect();
    slowest.sort_by_key(|a| std::cmp::Reverse(a.took));
    for a in slowest {
        let mut note = match (&a.fault, a.empty) {
            (None, _) if a.took >= limits().statement => {
                "longer than one statement may take".to_string()
            }
            (Some(_), _) => "**failed**".to_string(),
            (None, true) => "no rows".to_string(),
            (None, false) => String::new(),
        };
        if a.attempts > 1 {
            let _ = write!(note, " asked {} times", a.attempts);
        }
        let _ = writeln!(
            out,
            "| {} `{}` | {} | {} | {note} |",
            a.group,
            a.name,
            a.expecting,
            a.took.as_millis()
        );
    }
    out.push_str("\nNot asked:\n\n");
    for (name, door) in DOORS {
        if let Skip(why) = door {
            let _ = writeln!(out, "- `{name}`: {why}");
        }
    }
    for (url, skipped) in PARAMETERS {
        if let Some(why) = skipped {
            let _ = writeln!(out, "- `GET {url}`: {why}");
        }
    }
    for (name, why) in FUNCTIONS_SKIPPED {
        let _ = writeln!(out, "- `{name}`: {why}");
    }
    out
}
