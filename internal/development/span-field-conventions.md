# Span and Field Conventions

What temper's spans are named, what fields they carry, and which of those are enforced.

This document is **not** the authority on its own — the gate in `tests/e2e/tests/logging_test.rs` is,
and each field set has a single definition in code (`temper_services::backend::ACT_SPAN_FIELDS` for
the act grain, `temper_telemetry::ROOT_TRACE_FIELDS` for inbound trace context).
A convention that lives only in prose drifts from the code within a release; this one is written down
so the *reasoning* survives, while the *assertions* live where they can fail a build.

## The two clauses

**Clause 1 — every request produces a root span carrying the request-level fields.**
Unconditional. `method`, `path`, `version`, and `profile_id` once the request is authenticated. Four more are deferred and surface-specific: `relay_trust` (the API, on a relay-shaped request), `auth_failure` (the MCP edge, when it refuses a token or an unmatched path), and `request_id` / `inbound_request_id` (the API: the id its outer service minted and returned as `x-request-id`, and the caller's own `x-request-id`, bounded, never adopted).
Plus, **when the caller sent them**, the inbound trace-context fields (`ROOT_TRACE_FIELDS`).

That last qualifier is the one exception to clause 1's unconditional shape, and it is not a
weakening. `traceparent` is request-level and header-borne, so it belongs to clause 1's grain rather
than earning a clause of its own — but a request genuinely may arrive with no upstream trace, and
the honest record of that is an empty field. The tempting alternative, minting a trace id locally
when none arrives, would give **every hop its own trace** instead of one trace per user action:
each deployable would report a confident-looking id that no other deployable shares. Minting root
ids is the tracer provider's job, and the gate asserts the absence specifically so this cannot be
"fixed" into existence later.

**Clause 2 — when an act exists, its ids appear on a span of their own inside that request's tree.**
Conditional, and deliberately so.

The asymmetry is not an oversight. temper's C/U/D operations are **Acts** — they carry a
`correlation_id` (act grain) and optionally an `invocation_id` (run grain) into `kb_events`. A read
has no such mechanics: it is just a request. Asserting act ids on every request would encode a
fiction, so clause 2 fires only where an act genuinely exists.

## Why acts get their own span

`correlation_id` and `invocation_id` arrive in the **request body** (`ActInput` → `ActContext`), not
in headers or the URL. The root span is constructed before the body is parsed, so it
*cannot* carry them. It would also be the wrong owner: an act is a domain concept and the root span
is a transport one.

There is a tempting shortcut here, and it is a trap. With no other spans in the process,
`Span::current()` inside a handler resolves to the root span, so recording the ids there "works" —
until the first nested span appears, at which point the ids silently attach to whatever happens to
be current. The gate's clause-2 assertion is written specifically to reject that arrangement: it
requires the carrying span **not** to be the root, identified by the absence of `path`.

## Where the spans come from

| Span | Created by | Fields |
|---|---|---|
| `http_request` | `apply_transport_layers`, `crates/temper-api/src/routes/mod.rs` | `method`, `path`, `version`, `profile_id` (deferred), `relay_trust` (deferred, `relay_trust` middleware: `trusted` / `no_credential` / `invalid_credential` / `carrier_missing` / `carrier_refused`), `request_id` and `inbound_request_id` (deferred, `root_span`, from the outer service in `anonymous_surface`), `query.*` and `rows_returned` / `http.response.body.size` (deferred, below), plus `ROOT_TRACE_FIELDS` (deferred) |
| `mcp_request` | `build_router`, `crates/temper-mcp-server/src/router.rs` | same declared set (one macro); `profile_id`, `relay_trust`, `request_id` and `inbound_request_id` stay empty here (the edge resolves no profile, checks no relay credential and mints no request id); `auth_failure` (deferred, `require_mcp_auth`: `missing_bearer` / `unknown_kid` / `retired_issuer` / `expired` / `invalid_audience` / … / `malformed`; and the fallback `router::unmatched`: `unmatched_path`, `UnauthCause::as_str`) |
| act spans | `#[act_span]` (`temper-macros`) on each write command in `crates/temper-services/src/backend/db_backend.rs` | `ACT_SPAN_FIELDS` — `correlation_id`, `invocation_id` (both deferred) |

Act spans take the **method name** as the span name (`update_resource`, `set_facet`, …) rather than a
uniform `act`, because the command is the most useful thing to see in a trace UI. The gate keys on
fields, not names, so adding a write command needs no gate edit.

The sign-in routes are Node, so they have no `root_span!`. `packages/temper-cloud/src/tracing.ts` is
their one definition: it lists every attribute with the check its value must pass, and names spans
the way the exported Rust spans are named (`{METHOD} {route template}`). Its span status differs in
one respect from the rule below: `ERROR` means `outcome = failed`, which includes a failure answered
with a redirect or a 400, as OAuth and SAML require. Its gate is
`packages/temper-cloud/tests/integration/oauth/tracing.test.ts`.

### Span kind is a request boundary, not a field

Both root spans stamp `otel.kind = "server"` in `root_span!`; the outbound client span
(`http_client_request`, `crates/temper-client/src/http.rs`) stamps `otel.kind = "client"`. This is
**not** one of the fields above — `otel.kind` is a magic field `tracing-opentelemetry` consumes into
the OTel span's `SpanKind` and strips from the attribute set, so it never appears as a span field and
a `metadata().fields()` check cannot witness it; only an exported span can. Left unset,
`tracing-opentelemetry` defaults every span to `SpanKind::Internal`.

The kind is load-bearing downstream, not decoration. Tempo's span-metrics and service-graph
processors derive RED metrics (`traces_spanmetrics_*`) and graph edges only from `server` (inbound)
and `client` (outbound) spans. An `Internal` root span is received and stored fine yet silently
excluded from both — the failure mode that took `temper-api` and `temper-mcp` off the service graph
while surfaces whose entry spans already reported `server` stayed on it. Because no span *field*
witnesses the kind, the assertion lives in `root_span_exports_as_server_kind`
(`crates/temper-telemetry/src/lib.rs`), which exports a macro-built span and checks its
`SpanKind`.

### Span status is 5xx-only, and the route is a bounded dimension

Being *on* the service graph (above) is necessary but not sufficient to answer the two questions a
RED dashboard actually asks: **is it failing?** and **which route?** Both were blind on the three
Rust surfaces until this landed — every span `STATUS_CODE_UNSET`, and one span name per service —
so an *Error Rate by Service* panel read a flat 0% and per-route RED was underivable. Two more
`otel.*` magic fields, consumed by `tracing-opentelemetry` the same way `otel.kind` is, close that.

**`otel.status_code` — error is 5xx, and the exclusions are the design.** Set to `ERROR` iff the
response is a **server error** (5xx), or the handler **panicked** (a server failure with no HTTP
status — the one place the two axes must not be conflated: no `status` attribute, yet
`otel.status_code = ERROR`). Everything else stays `UNSET`. This is the OTel HTTP-server semantic
convention, and the line is at 5xx deliberately, not at `status >= 400`:

- A **4xx is a correct judgment** the service rendered about a request — bad input, an unauthorized
  caller, a resource that is not there — not a failure to function. Marking it `ERROR` makes the
  error rate track how often clients send bad requests and how often the **authz gates work**.
- temper sharpens this: several authorization denials are rendered as **`404` on purpose**, so a
  probe cannot become an existence oracle (`ScopedAuthority`, the `CONTEXT_REFUSAL` family). Those
  are the gate doing its job; counting them would invert the signal exactly where it matters most.
- Success is `UNSET`, **never `OK`** — the convention reserves `OK` for an explicit application
  affirmation, and a 2xx server response is not one. `UNSET` + `ERROR` is a complete basis for a RED
  error rate; a third bucket would add nothing and misuse the status.

Recorded in `traced_request` (`crates/temper-telemetry/src/request_span.rs`) before the span closes,
because `tracing-opentelemetry` applies the value from the record and a value set after close cannot
reach it. It mirrors the `is_server_error()` split the `response`/`panic` log level already makes —
one rule, two consumers.

**`otel.name` / `http.route` — the route dimension, bounded by construction.** A `tracing` span name
is compile-time metadata, so the root span's name is a constant (`http_request` / `mcp_request`).
That is right for the log stream and wrong for span metrics, where the *name* is the dimension Tempo
aggregates by. The raw `path` attribute is the opposite failure — it interpolates resource UUIDs, so
`temper-api`'s `span.path` carried **889 distinct values in 12h**: too fine to aggregate, and
unbounded by construction. `record_matched_route` records the matched **route template**
(`axum::extract::MatchedPath` — `/api/resources/{id}`, never `/api/resources/019f…`) into:

- `otel.name`, which overrides the *exported* OTel span name while leaving the `tracing` metadata
  name untouched — so `http_request` still identifies the span in logs and `GET /api/resources/{id}`
  identifies it in span metrics, no vendor-side generator config required; and
- `http.route`, the semantic-conventions attribute carrying the same template, for a generator
  configured to dimension on it directly.

It is **bounded by construction**: the value set is the router's finite list of routes, so adding a
resource cannot add a dimension value. An unmatched request (the 404 fallback, which has no
`MatchedPath`) buckets as `{method} <unmatched>` — still bounded, and deliberately not the raw path.
The high-cardinality `path` attribute stays, because on an individual trace you want the real path;
the fix is that *aggregation* now keys on the bounded template, not that the exact path is lost.

Unlike `otel.kind`, these two are recorded as ordinary field values before `tracing-opentelemetry`
consumes them, so a `tracing` layer **can** witness them — which is why the gate exists on two
surfaces. `crates/temper-telemetry/tests/root_span_status_and_route.rs` drives a real router through
`traced_request` and asserts on the **exported** span (name and status, through an in-memory
exporter); `tests/e2e/tests/logging_test.rs` asserts the same on the real temper-api router at the
tracing-field level, including that a `401` is not marked a server error.

### The query's shape, never its content

A list call is anonymous at `http.route`: `GET /api/resources` does not say whether it was a page
of a context, an id-set lookup or a tag filter. The raw query string cannot say it instead — it
carries search terms, tag values, context refs and ids, which are the caller's content, and
`url.query` stays empty on purpose. `temper_api::query_shape::record` writes only what is bounded by
construction, from the `http_request` root span's middleware:

| Field | Value |
|---|---|
| `query.keys` | Parameter names sent, sorted and deduplicated, **only** from `QUERY_KEYS` (a superset of every name `openapi.json` documents, gated by `every_documented_query_parameter_is_named`). A key is caller-chosen text too, so an undocumented one is never written. |
| `query.unknown_keys` | How many names fell outside `QUERY_KEYS`. |
| `query.limit` / `query.offset` | Integers, when they parse as one. |
| `query.sections` | Names from `ResourceSection::ALL` only. |
| `query.ids_count` | How many ids `ids` named — never the ids. |
| `rows_returned` | The `ResponseRows` response extension a handler planted (`GET /api/resources` today), recorded by `traced_request`. A response extension, not `Span::current()`, for the reason act ids get their own span. |
| `http.response.body.size` | The body's exact length when it knows it (every buffered JSON body); a stream records nothing. |

Every other value — `q`, `tags`, `context_ref`, `doc_type_name`, `stage`, `owner` — is visible only
as its key's presence. `crates/temper-api/tests/telemetry_query_shape_test.rs` sends distinctive
values through the real router and asserts none reaches any exported span's name, attributes or
events. The `query.*` fields stay empty on `mcp_request`, whose arguments ride a JSON-RPC body.

### Inbound trace context

`temper_telemetry::record_inbound_trace_context` reads the request's headers and records five
fields, all deferred, all conditional on the header being present and well-formed:

| Field | Source | Notes |
|---|---|---|
| `trace_id` | W3C `traceparent` | The grouping key. The same value on every hop of one user action. |
| `parent_span_id` | W3C `traceparent` | The upstream span ours would be a child of, once a provider exists. |
| `trace_sampled` | W3C `traceparent` flags, bit 0 | Upstream's sampling decision; re-deciding downstream produces broken traces. |
| `vercel_id` | `x-vercel-id` | The bridge into Vercel's own per-request view. Generalizes the hand-rolled logging at the steward hop. |
| `vercel_invocation_id` | `x-vercel-internal-invocation-id` | Vercel's **function-invocation** grain. |

The header is *parsed*, not copied: `TraceParent::parse` enforces the spec's shape (hex lengths, the
forbidden all-zero sentinels, version `ff`, version `00`'s exact field count) and normalizes hex to
lowercase, because two spellings of one trace id split one user action into two rows in any query
grouped by it. A malformed header logs at debug and records nothing — a `trace_id` holding
`"garbage"` is worse than an empty one, since it looks like a real key until someone groups by it.

**`vercel_invocation_id` is not `invocation_id`, and the name is load-bearing.** temper's
`invocation_id` is the agent-run envelope in `ACT_SPAN_FIELDS`; Vercel's is a serverless
function-invocation id. They are unrelated grains that would merge silently under one field name, so
the two field sets are asserted disjoint in `temper-telemetry`'s own tests.

### Deferred fields are the house pattern

Declare `tracing::field::Empty` at span creation, `record` the value at the point it becomes known.
Established by `profile_id` in `crates/temper-api/src/middleware/auth.rs`, and now used by every
field in the table above. It is what lets a span carry a value that does not exist yet when the span
opens — which is true of every identifier worth correlating on.

### Unsigned integers go through `otel_int`

`tracing-opentelemetry` implements `record_i64` but not `record_u64`, and `tracing` routes every
unsigned type (`u8`–`u64`, `usize`) through `record_u64`. So an unsigned field is exported as a
**string**: it matches `!= nil` in TraceQL, but `> 0` matches nothing and `sum_over_time` returns
no series. Record a count or size as `temper_telemetry::otel_int(n)`, which exports an `I64`
(saturating at `i64::MAX`). A signed or `bool` value needs nothing. The request span's sizes and
counts are held to this by `size_attributes_export_as_integers` (temper-telemetry) and
`query_shape_span_types_test` (temper-api), which assert the exported value's type.

### End-user identifiers: `profile_id`, never the raw OAuth `sub`

The identifier that correlates a human across our spans is `profile_id`. The raw OAuth `sub` is
**not** emitted onto spans or span events. Decided 2026-08-01 (task
`019fbea1-97b9-7170-8a19-59b8d95174ba` §5), for two reasons that outlived "PII is bad":

- **Cross-system linkability.** Auth0's `google-oauth2|…` `user_id` embeds the Google account id, so
  a raw `sub` in an exported trace joins us to the same person in unrelated systems. A `profile_id`
  is meaningless outside temper's boundary — that asymmetry is the whole argument.
- **The read surface widened.** "Who can read traces" now includes the vendor's UI *and* MCP clients
  and the models behind them; a `sub` has already been read by an LLM into a chat transcript during
  triage.

At the ordinary emission points a profile has already resolved, so `sub` is redundant there and is
simply dropped (`temper-mcp`'s `Profile resolved` / `MCP session initialized`). There is one window
where a *valid* token maps to no profile yet, so `profile_id` does not exist — the human sites in
`temper_services::auth` / `profile_service`. §5 left the choice there to the implementer between a
salted-hash `enduser.id` and emitting nothing; **nothing** is emitted (those events stay correlatable
to their request through the root span's trace context). If an end-user identifier is ever emitted on
such a path, name it **`enduser.id`** per OTel semconv — it is the attribute flagged sensitive and the
one downstream redaction processors look for. Machine principals are exempt: a `client_id@clients`
subject is our own identifier, not cross-linkable to a person, so machine-token rejections keep it.

### Naming: `http_request` is already overloaded

temper-api's root span is `http_request`; temper-mcp's is `mcp_request`, not a second one, for exactly
this reason. temper-client's outbound span **was** a third `http_request` — survivable while it was
`debug` and nothing exported, and not survivable once it became `info` and started reaching a vendor,
where a trace-detail view would show two rows reading the same word. It is now
**`http_client_request`**.

The rule: prefer a name that says which side of the wire you are on. The collision this design avoided
between two of the three had simply been shipped between the other two.

## Adding a write command

1. Put `#[act_span]` on the method. It expands to the `#[tracing::instrument]` with the field set —
   including `skip_all`, which is not optional, because commands carry bodies and secrets that must
   never reach a log.
2. Build the `EventContext` via `act_context(&cmd.act)`, which does the mapping *and* records the
   ids. Do not hand-roll the three-field struct; ten copies of it is what this helper replaced.
3. If the command fires under an invocation it opens itself rather than the caller's — as
   `reconcile_cognitive_map` does — build the `EventContext` explicitly and call `record_act_span`
   on **it**, so the span never reports an envelope the events do not carry.

Both of the first two steps used to be spelled out by hand at every site, and both drifted. The
attribute was copy-pasted eleven times minus one: `record_citation_audit` shipped with neither the
attribute nor the `act_context` call, hand-rolling the `EventContext` instead — so a citation
audit's ids reached no span at all, and no gate noticed, because the constant that named the field
set was asserted only against a copy of itself. The rule worth carrying: **a constant that exists
"so things cannot drift" prevents nothing unless something asserts its consumers against it.**
`act_span_declares_every_act_field` (in `db_backend.rs`'s own tests) is that assertion — it opens a
real `#[act_span]` span and checks it declares every name in `ACT_SPAN_FIELDS`.

## What this does not cover yet

- **The exporter has landed; `trace_id` did not become a parent.** Spans go to stdout as JSON and,
  when `OTEL_EXPORTER_OTLP_ENDPOINT` is configured, over OTLP to whatever vendor it names
  ([../../docs/playbooks/send-traces-to-an-otlp-backend.md](../../docs/playbooks/send-traces-to-an-otlp-backend.md)). Init is one seam —
  `temper_telemetry::init_server_logging()`, with `init_cli_logging()` as the CLI's deliberately
  different variant — built on `Registry` + layers precisely so the exporter attached as one more
  layer. The CLI exports too, behind its own `TEMPER_CLI_TRACE` switch, and drains on the way out of
  `main` on both the success and failure paths.

  **The exporter did not actually reach a real endpoint until later, and the test suite could not
  see it.** As shipped, `BatchSpanProcessor`'s dedicated export thread ran an *async* HTTP client and
  panicked with *"there is no reactor running"*, dropping every span. The flush test passed throughout
  because an `InMemorySpanExporter` needs neither HTTP nor a runtime. Two lessons worth keeping: a
  telemetry test whose exporter has no transport cannot observe a transport bug, and *"we are inside a
  Tokio runtime"* was true at the call site and irrelevant to the thread doing the work.
  `crates/temper-telemetry/tests/live_export_client.rs` now posts to a real socket, which is the
  version of the assertion that can fail.

  `trace_id` keeps exactly the meaning it had before export: a **field, not a parent**. Decision
  `019f95ff-e216-7dd1-b2aa-a49d20b1cd6c` settles that temper roots every trace locally on every
  surface and joins a *trusted* caller by span **link**, recorded after authentication
  (`temper_telemetry::link_trusted_caller`, called from each auth gate). "Trusted" means the request
  passed an authentication gate — a JWT verified against our JWKS, or an HMAC signature over the
  body keyed on a secret only our own services hold — not an allowlist of surfaces, which would be
  an enumeration that has to stay correct as routes move. An unauthenticated request keeps the inert
  fields and gains no link; `crates/temper-api/tests/telemetry_link_test.rs` drives both halves
  through the real router.
- **Propagation has landed on the Rust side, and it is what makes the link above worth having.**
  `temper_telemetry::propagate` injects `traceparent` onto outbound calls from the span representing
  that call (`temper-client`'s `http_client_request`), so a receiving surface's link names a span that
  was actually exported instead of one no exporter ever emitted.

  Injection is gated on the span being **sampled**. A span sampled *out* has a perfectly valid
  `SpanContext` and will never be exported, so injecting for it manufactures exactly the dangling link
  this exists to prevent — dormant under the default `AlwaysOn` sampler, live the moment anyone sets
  `OTEL_TRACES_SAMPLER`, which the setup guide offers as the cost-control knob.

  `tracestate` is omitted rather than sent empty (W3C makes it optional, and a valueless header on
  every request is noise). It is not *forwarded* today: nothing reads it inbound, and since temper never
  parents from inbound context, every `SpanContext` it builds carries an empty one.
  `tests/e2e/tests/client_injection_link_test.rs` drives the whole loop at the production caller:
  temper-client sends, the server links, and the two ids match.

  Still missing is the **TypeScript** side. The mention flow's hops are all TS → Rust, so a trace still
  stops at the first hop an *eve agent* originates (task
  `019f943b-b22f-7602-a417-6df251102aa0`).

## What production actually does (measured 2026-07-24)

Whether Vercel forwards a client's `traceparent` into a Rust function could not be settled from the
crate source or the docs, so it was settled by deploying these fields and reading the logs
(`dpl_4jneaF2DPYrX92zMo5L6KiGBbkHP`, `iad1`):

| Request | `trace_id` / `parent_span_id` / `trace_sampled` | `vercel_id` / `vercel_invocation_id` |
|---|---|---|
| with a client `traceparent` | populated, intact, on **both** `http_request` and `mcp_request` | populated |
| with none | absent | populated |

**Vercel forwards a caller's `traceparent` and does not synthesize one.** The negative row is
trustworthy rather than a silent no-op precisely because the Vercel fields are populated beside it:
the extractor provably ran and found nothing. That disambiguation is why those two fields belong in
this set rather than in a later increment.

This **contradicted** the prior the work carried in. The spike had reasoned from `@vercel/otel` that
Vercel "does not use a header" — its `VercelRuntimePropagator.extract()` reads `rootSpanContext` off
a JS request-context object, `inject()` is a no-op, `fields()` returns `[]` — and inferred that
nothing would arrive. The inference confused two different things: a *library's propagator
implementation* is not the *platform's edge behaviour*. Worth remembering the next time a Node
package's internals are used to predict what a Rust function receives.

The consequence for the goal is that one trace per user action is reachable end to end, and the
remaining work is ours: every hop of the mention flow is our own code, and the header survives the
platform between them.
- **Reads are unspanned below the root.** Deliberate for now — see clause 2. If temper ever grows
  command-action mechanics for reads, this convention should grow with it rather than be worked
  around.
