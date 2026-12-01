//! Internal cron-invoked endpoints — NOT `require_auth`. Called by Vercel crons on a schedule, and
//! gated as a group by the `CronSecret` tier (`middleware::cron_secret`), a layer that runs before
//! routing detail (the method router, every extractor). That gate first pins the request to the
//! deployment's own host on Vercel (`ApiConfig::cron_host`), then checks the EMBED_DISPATCH_SECRET
//! bearer (fail-closed when unset); every refusal is the uniform pre-identity refusal. Excluded
//! from the OpenAPI contract entirely.
//!
//! - `/api/embed/dispatch` — the async-embed drain (issue #299).
//! - `/api/embed/warm` — cold-start warmup for server-side query embedding (issue #427).
//! - `/api/slack/intents/reap` — hourly retention sweep for expired/consumed link intents (T4).
//! - `/api/as/reap` — daily retention sweep for the three Authorization Server tables
//!   (TMPR-56), and — since 2026-09-05 — for abandoned staged blob uploads, which ride
//!   the same cron by ruling (task 01a0715d).
//! - `/api/sensitivity/sweep` — the sensitivity sweep's five-minute tick (sensitivity-sweep spec D8).
//! - `/api/shape/reconcile` — the shape-reconcile drain's five-minute tick (task 01a15663).
//!
//! NOTE: `embed::dispatch`'s `#[utoipa::path]` declares `get` only, but the route
//! mounts BOTH GET and POST on the same handler. This plain `.route()` (rather than
//! `routes!()`) is precisely why it can keep both methods AND stay out of the spec.
//! `slack_disconnect::reap_intents` carries no `#[utoipa::path]` at all, for the same reason.

use axum::routing::get;
use axum::Router;

use crate::handlers;
use temper_services::state::AppState;

pub(super) fn embed_internal_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/embed/dispatch",
            get(handlers::embed::dispatch).post(handlers::embed::dispatch),
        )
        // Cold-start warmup (issue #427): loads/exercises the ONNX embedder so a subsequent
        // server-side query embed on this instance is a cheap cached inference rather than a cold
        // model load that blows the query-embed budget. Same `CronSecret` tier as `dispatch`.
        // Unlike the other doors here, `vercel.json` leaves it on the catch-all, so the cron lands
        // on `api/axum`, the function that serves search; warming `api/internal` warms nothing a
        // search request loads.
        .route("/api/embed/warm", get(handlers::embed::warm))
        // Hourly retention sweep for Slack link intents (T4/Task 8). Same `CronSecret` tier as
        // `dispatch`/`warm` (reusing EMBED_DISPATCH_SECRET) and the same
        // GET+POST-on-one-handler shape.
        .route(
            "/api/slack/intents/reap",
            get(handlers::slack_disconnect::reap_intents)
                .post(handlers::slack_disconnect::reap_intents),
        )
        // Daily retention sweep for the AS tables (TMPR-56) — kb_saml_replay, kb_oauth_flow and
        // kb_oauth_refresh_tokens, none of which anything had ever deleted from — plus the
        // abandoned-staged-blob-upload TTL reaper (task 01a0715d), which rides this scheduler
        // entry by ruling rather than minting a second cron. Same `CronSecret` tier
        // and GET+POST-on-one-handler shape as `dispatch`/`warm`. It belongs in this group
        // rather than on the public function for the reason the group exists: the FIRST run drains
        // a backlog accumulated since 20260701000006, and a capped pass over months of rows is not
        // work to put behind the 60s public ceiling.
        .route(
            "/api/as/reap",
            get(handlers::as_reap::reap_as_tables).post(handlers::as_reap::reap_as_tables),
        )
        // Reconcile-channel health check (goal 01a035eb, clause
        // a-de-provisioning-that-did-not-happen-is-visible-to-an-operator). Reads the fact
        // temper-cloud records when a fail-open internal call does not reach us and turns it into a
        // signal. It belongs in this group for the group's posture rather than its duration — the
        // check is one indexed read — and specifically because the `CronSecret` tier is already
        // set on every deployment that runs the other crons, so this one cannot go dark for want of
        // a variable nobody knew to set. Same GET+POST-on-one-handler shape as `dispatch`/`warm`.
        .route(
            "/api/internal-calls/health",
            get(handlers::internal_call_health::check_internal_calls)
                .post(handlers::internal_call_health::check_internal_calls),
        )
        // Region-clock drain (goal 019fc46c): runs T6's two clocks off the request path. Same
        // `CronSecret` tier and GET+POST-on-one-handler shape as `dispatch`/`warm`. It belongs in
        // this group specifically because a settling can run 55–94s, which exceeds the public
        // function's 60s ceiling — the very reason `api/internal` exists.
        .route(
            "/api/region/dispatch",
            get(handlers::region::dispatch).post(handlers::region::dispatch),
        )
        // The erasure byte-delete fence's tick (task 01a0577c Beat 4): derives pending deletes
        // from the `principal_erased` payloads, reaps expired leases, and drains due deletes
        // through one batched `BlobStore::delete`. Same `CronSecret` tier and GET+POST shape
        // as `dispatch`/`warm`; it belongs in this group because the substrate contract's fence
        // ("retry plus age alerting") is only as real as the cron that drives it — vercel.json
        // runs it every minute, the same cadence the retry ladder's backoff curve assumes.
        .route(
            "/api/erasure/drain",
            get(handlers::erasure::drain).post(handlers::erasure::drain),
        )
        // The sensitivity sweep's tick (sensitivity-sweep spec D8, build order 3a PR D): claims one
        // surface's work order and scans it inside its time budget. Same `CronSecret` tier and
        // GET+POST shape as `dispatch`/`warm`. It belongs in this group for the 300s ceiling, and
        // because the `CronSecret` tier is already set wherever the other crons run.
        .route(
            "/api/sensitivity/sweep",
            get(handlers::sensitivity_sweep::sweep).post(handlers::sensitivity_sweep::sweep),
        )
        // The shape-reconcile drain (task 01a15663): verdicts the artifacts a declare or a rehome
        // left `declared_not_yet_checked`, in bounded batches under a deadline. Same `CronSecret`
        // tier and GET+POST shape as `dispatch`/`warm`. It belongs in this group for the 300s
        // ceiling: its first passes drain the backlog that accumulated while nothing ran the job.
        .route(
            "/api/shape/reconcile",
            get(handlers::shape_reconcile::dispatch).post(handlers::shape_reconcile::dispatch),
        )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    /// The paths this file mounts, read from its own source above the test module. Comment lines
    /// are skipped, so the module doc's path list is not mistaken for a route.
    fn mounted_paths() -> BTreeSet<String> {
        let source = include_str!("embed_internal.rs");
        let routes = source
            .split("#[cfg(test)]")
            .next()
            .expect("source precedes tests");
        routes
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with("//"))
            .flat_map(|line| line.split('"').skip(1).step_by(2))
            .filter(|literal| literal.starts_with("/api/"))
            .map(str::to_string)
            .collect()
    }

    /// One token of a `vercel.json` `src` pattern, as far as this file's matcher reads one.
    enum Token {
        Char(char),
        AnyChar,
        AnyRun,
    }

    /// A `vercel.json` `src` pattern as tokens. Vercel matches `src` as a regular expression
    /// anchored at both ends. This reads only the forms the file uses: literal characters, `.`,
    /// and a group, named or not, whose body is `.*`. Anything else panics, so a new pattern fails
    /// this test loudly rather than being misread.
    fn tokens(src: &str) -> Vec<Token> {
        let mut out = Vec::new();
        let mut rest = src;
        while let Some(c) = rest.chars().next() {
            if c == '(' {
                let close = rest
                    .find(')')
                    .unwrap_or_else(|| panic!("vercel.json src {src}: unclosed group"));
                let body = &rest[1..close];
                let body = body
                    .strip_prefix("?<")
                    .and_then(|named| named.split_once('>'))
                    .map_or(body, |(_, inner)| inner);
                assert_eq!(
                    body, ".*",
                    "vercel.json src {src}: only `(.*)` groups are understood here"
                );
                out.push(Token::AnyRun);
                rest = &rest[close + 1..];
            } else {
                assert!(
                    !"\\[]{}*+?^$|)".contains(c),
                    "vercel.json src {src}: `{c}` is not understood here"
                );
                out.push(if c == '.' {
                    Token::AnyChar
                } else {
                    Token::Char(c)
                });
                rest = &rest[c.len_utf8()..];
            }
        }
        out
    }

    fn matches(pattern: &[Token], path: &[char]) -> bool {
        match pattern.split_first() {
            None => path.is_empty(),
            Some((Token::AnyRun, rest)) => (0..=path.len()).any(|i| matches(rest, &path[i..])),
            Some((Token::AnyChar, rest)) => !path.is_empty() && matches(rest, &path[1..]),
            Some((Token::Char(c), rest)) => path.first() == Some(c) && matches(rest, &path[1..]),
        }
    }

    /// The Vercel function `vercel.json`'s `routes` hand `path` to: the `dest` of the first
    /// route whose `src` matches the whole path, its query string dropped. The `handle` entries
    /// carry no `src` and are skipped; no static file shadows an `/api/` path.
    fn served_by(vercel: &serde_json::Value, path: &str) -> String {
        let path: Vec<char> = path.chars().collect();
        vercel["routes"]
            .as_array()
            .expect("vercel.json declares routes")
            .iter()
            .filter_map(|route| Some((route["src"].as_str()?, route["dest"].as_str()?)))
            .find(|(src, _)| matches(&tokens(src), &path))
            .map(|(_, dest)| dest.split('?').next().unwrap_or(dest).to_string())
            .unwrap_or_else(|| panic!("no vercel.json route serves {}", String::from_iter(path)))
    }

    // FAILS IF: `vercel.json` hands the warm cron to a different Vercel function from the one
    // that serves search, or the function serving both does not build the router that mounts both.
    // Vercel keeps warm instances per function, so a warm-up that lands on another function loads
    // a model no search request reads (goal 01a1be3b, clause `a-warm-cron-warms-what-serves`).
    #[test]
    fn the_warm_cron_reaches_the_function_that_serves_search() {
        let vercel: serde_json::Value =
            serde_json::from_str(include_str!("../../../../vercel.json")).expect("vercel.json");
        let warm = served_by(&vercel, "/api/embed/warm");
        // `/api/query` embeds a composition's intentions in the request, as search embeds its query.
        for search in ["/api/search", "/api/query"] {
            assert_eq!(
                served_by(&vercel, search),
                warm,
                "the warm cron and {search} are served by different functions"
            );
        }
        // `create_app` mounts every group, search's and this one. `create_internal_app` mounts
        // only this one, and the MCP function's router mounts neither.
        let entry = match warm.as_str() {
            "/api/axum" => include_str!("../../../../api/axum.rs"),
            "/api/internal" => include_str!("../../../../api/internal.rs"),
            "/api/mcp" => include_str!("../../../../api/mcp.rs"),
            other => panic!("{other} is not one of the Rust functions"),
        };
        assert!(
            entry.contains("temper_api::create_app(state)"),
            "{warm} does not build `create_app`, the router that mounts search and the warm door"
        );
    }

    // FAILS IF: a cron door is mounted here with no Vercel cron calling it, or `vercel.json` gains a
    // cron whose door is not in this group. Every door here is pinned to the deployment host by
    // the `CronSecret` tier, and `tests/cron_host_pin_test.rs` derives its door list from this
    // same file, so this pair is what keeps "the crons" and "the pinned doors" one set.
    #[test]
    fn every_mounted_door_is_a_vercel_cron_and_every_cron_is_mounted_here() {
        let vercel: serde_json::Value =
            serde_json::from_str(include_str!("../../../../vercel.json")).expect("vercel.json");
        let crons: BTreeSet<String> = vercel["crons"]
            .as_array()
            .expect("vercel.json declares crons")
            .iter()
            .map(|c| {
                let path = c["path"].as_str().expect("cron path");
                path.split('?').next().unwrap_or(path).to_string()
            })
            .collect();
        let mounted = mounted_paths();
        assert!(
            !mounted.is_empty(),
            "no routes parsed from embed_internal.rs"
        );
        assert_eq!(
            mounted, crons,
            "embed_internal.rs routes vs vercel.json crons"
        );
    }

    // FAILS IF: a route joins (or leaves) this group without review. The group is `Exempt` from
    // the precondition refusal in the route table, and that exemption was granted for exactly
    // these nine cron doors; adding a door here would extend it silently.
    #[test]
    fn the_precondition_exemption_covers_exactly_the_nine_crons() {
        let nine: BTreeSet<String> = [
            "/api/embed/dispatch",
            "/api/embed/warm",
            "/api/region/dispatch",
            "/api/erasure/drain",
            "/api/sensitivity/sweep",
            "/api/shape/reconcile",
            "/api/slack/intents/reap",
            "/api/as/reap",
            "/api/internal-calls/health",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(mounted_paths(), nine);
    }
}
