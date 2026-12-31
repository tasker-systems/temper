# Send traces to an OTLP backend

**For operators** — anyone running a Temper deployment who wants distributed traces to arrive
in an OTLP/HTTP-compatible backend (Grafana Cloud, Honeycomb, Dash0, Axiom, …).

## Outcome

By the end of this playbook your Temper deployment will export OpenTelemetry traces to a
backend of your choice, and you will have verified that spans appear there after a request. You
will know which environment variables to set, which to avoid, and how to turn export off without
a redeploy.

## Prerequisites

- **A running Temper deployment.** If you do not have one, see
  [self-hosting Temper](./self-host-temper.md).
- **An OTLP/HTTP-compatible backend** with an ingest URL and auth credentials ready. Any
  backend that accepts OTLP/HTTP on the public internet works.
- **The telemetry concept.** Read [telemetry](../concepts/telemetry.md) to understand the
  export model (direct POST, no collector) and the trace structure before configuring the
  destination.

## Configure the OTLP exporter

Configuration is entirely spec-standard OpenTelemetry environment variables. No
Temper-specific variable, and no vendor name, appears in the code.

| Variable | Purpose |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Where spans go — **the base**, to which the SDK appends `/v1/traces`. Use this one. Must be `https`: plaintext `http` is accepted only for `localhost`, `127.0.0.0/8` and `[::1]`, because the headers below carry your vendor credential. Any other `http` endpoint, or one that does not parse, turns export off with a warning naming the variable; the process keeps serving. |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | The trace endpoint **verbatim** — nothing is appended. Copying a vendor's base URL into this variable POSTs to `/` and 404s. Avoid unless you need the verbatim form. |
| `OTEL_EXPORTER_OTLP_HEADERS` | `key=value,key=value`. **This is where vendor auth lives** — which is what makes the setup vendor-agnostic. |
| `OTEL_SERVICE_NAME` | Which deployable this is — for the **Node** hops. Rust functions name themselves in code (`temper-api` / `temper-mcp` / `temper-internal`), which the SDK ranks above this variable. It replaces the name each Node hop gives itself (`temper-sign-in` for the sign-in routes, `temper-ui` for the web UI). Leave it unset unless you want another name. |
| `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | Sampling, for the **Rust** functions. The Node hops export every span whatever these say: the sign-in routes, where anyone's request adds spans, and the web UI. |
| `OTEL_SDK_DISABLED` | Turn the exporter off without a deploy. Only the literal value `true` (case-insensitive) disables export; `1` and `yes` deliberately do not. On the steward and mention agents, Vercel Agent Runs stays on, without model content. |

Compression is supported via `OTEL_EXPORTER_OTLP_COMPRESSION=gzip`.

### Vendor examples

**Grafana Cloud**

```bash
OTEL_EXPORTER_OTLP_ENDPOINT="https://otlp-gateway-<region>.grafana.net/otlp"
OTEL_EXPORTER_OTLP_HEADERS="Authorization=Basic <base64 of instanceID:token>"
```

**Honeycomb**

```bash
OTEL_EXPORTER_OTLP_ENDPOINT="https://api.honeycomb.io"
OTEL_EXPORTER_OTLP_HEADERS="x-honeycomb-team=<ingest key>"
```

## Set the variables on Vercel

Each running site is an independent Vercel project, and each Rust surface is a separate
function within it. Environment variables are per project, so all functions in one project
share them.

```bash
vercel env add OTEL_EXPORTER_OTLP_ENDPOINT production
vercel env add OTEL_EXPORTER_OTLP_HEADERS production   # secret — the ingest key lives here
```

Redeploy after adding the variables.

> **`service.name` for the Rust functions is set in code, not by `OTEL_SERVICE_NAME`.** A
> project that runs both Rust functions and Node functions cannot name both halves distinctly
> from one env var. Each Rust binary claims its own name in code, and the OTel SDK ranks that
> code-set value above `OTEL_SERVICE_NAME`.
>
> **The Node functions name themselves too, and there `OTEL_SERVICE_NAME` wins.** The API
> project's Node functions are the sign-in routes, which call themselves `temper-sign-in`. If
> `OTEL_SERVICE_NAME` is set on that project to a name meant for something else, such as
> `temper-ui`, remove it, or the sign-in spans arrive under that name.

### Tracing the CLI

The `temper` binary can export too, but it needs a second switch:

| Variable | Purpose |
|---|---|
| `TEMPER_CLI_TRACE` | `true` (case-insensitive; nothing else counts) lets the CLI export. Off by default. |

Both this **and** an OTLP endpoint are required. The extra switch exists because
`OTEL_EXPORTER_OTLP_ENDPOINT` is often already exported in a developer's shell for an unrelated
project, and the CLI should not start shipping vault activity to a collector configured for
something else.

## Verify

After the deployment finishes, confirm traces arrive.

### Send a request

Hit any endpoint:

```sh
curl https://<instance>/api/health
```

Or run a CLI command that talks to your instance (with `TEMPER_CLI_TRACE=true` and an OTLP
endpoint set):

```sh
temper resource list
```

### Check the backend

Open your vendor's trace explorer and filter by `service.name` — `temper-api`, `temper-mcp`, or
`temper-internal` for the Rust surfaces, `temper-sign-in` for the sign-in routes. A root span
should appear within seconds.

If nothing arrives:

- **Confirm the endpoint is the base, not the verbatim traces URL.**
  `OTEL_EXPORTER_OTLP_ENDPOINT` gets `/v1/traces` appended; `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`
  does not. A 404 in the vendor's ingest logs usually means the wrong variable was set.
- **Look for an *"OTLP endpoint refused"* warning.** The endpoint is plaintext `http` to a
  host other than this machine (or does not parse), so export was turned off rather than send
  the vendor credential in the clear. Switch it to `https`.
- **Confirm `OTEL_SDK_DISABLED` is not `true`.** It is off by default; `1` and `yes` do not
  disable export.
- **Check deployment logs for export and flush lines.** A `warn` reading *"span export
  failed"* carries the error chain, with `timeout` and `connect` flags. Where a flush runs depends
  on the host. On Vercel it runs after the response: a slow endpoint shows as *"span export was
  slow"* (`info`), and a flush the SDK gave up on as *"span flush timed out or failed; its spans
  may still be exported by a later flush"*. Neither means a span was lost until the backend is
  missing it. On a long-lived server the flush runs inline, and *"span flush exceeded its budget;
  spans may be lost"* means the endpoint is reachable but slow: the response stopped waiting at
  500 ms. [Telemetry](../concepts/telemetry.md) describes both paths.
- **Remember `RUST_LOG=off` is not a kill switch.** It silences logs but still exports spans.
  If you intended to stop export, use `OTEL_SDK_DISABLED=true` or unset the endpoint.

### Watch sign-ins

Every request to a sign-in route is one server span with an `outcome`. The routes are
`/.well-known/oauth-authorization-server`, `/oauth/authorize`, `/oauth/clients`, `/oauth/jwks`,
`/oauth/logout`, `/oauth/token`, `/oauth/saml/*`, `/oauth/oidc/*` and `/api/auth/*`.

| `outcome` | Meaning | Span status |
|---|---|---|
| `ok` | The route did its part. | unset |
| `refused` | The request, the person or the provider's answer was turned down: an expired code, an unregistered client, a sign-in cancelled at the provider. Or the request needs a kind of connection, SAML or OpenID Connect, that is not active here. | unset |
| `failed` | Temper or something it depends on could not do its part: the database, the identity provider, this deployment's configuration. A connection that is active and cannot be used is one of these. | error |

Anything but `ok` also carries an `error_code` from a fixed list. Read `outcome`, not the HTTP
status: a failed sign-in is often answered with a redirect that carries the error back to the app.

**Are sign-ins failing?** Alert on this TraceQL metrics query. Anyone can call these routes, so alert
on a rate that lasts several minutes, not on one failure, and look at the failed calls below it before
you act:

```
{ kind = server && span.outcome = "failed" } | rate() by (span.http.route, span.error_code)
```

**Is everyone being turned down?** Some faults look from here like answers that are not acceptable:
`refused`, not `failed`. A SAML identity provider that has changed its signing certificate is one. A
provider that sends people back with an error of its own is another, because anyone can open the
callback address with an error in it. So is a connection that is no longer active:
`/oauth/authorize` then sends people to a sign-in this deployment does not have, and that is
`no_active_connection`, as it is for anyone who asks an unused route for a sign-in. So alert as well
when `assertion_rejected`, `provider_answer_rejected`, `invalid_client`,
`unverified_provider_failure` or `no_active_connection` keeps arriving while no sign-in completes.
The first two queries below show both sides.

```
# Sign-ins completed
{ span.http.route = "/oauth/token" && span.grant_type = "authorization_code" && span.outcome = "ok" } | rate()

# Refusals that can mean everyone is being turned down
{ kind = server && span.error_code =~ "assertion_rejected|provider_answer_rejected|invalid_client|unverified_provider_failure|no_active_connection" } | rate() by (span.http.route, span.error_code)

# All refusals, by reason
{ kind = server && span.outcome = "refused" } | rate() by (span.http.route, span.error_code)

# Failed calls to the database, the identity provider and temper-api. Some do not fail the request:
# profile and group updates at sign-in, and ending the provider's session at sign-out, are best effort
{ kind = client && resource.service.name = "temper-sign-in" && status = error } | rate() by (name, span.error_code)
```

One unsuccessful sign-in can count on two routes: `/oauth/oidc/callback` sends the error to the CLI
through `/api/auth/cli-callback`, which counts it as `refused`. A provider failure that is only named
in an address, on either route or on `/api/auth/mcp-callback`, is `unverified_provider_failure`. One
this server met in its own call to the provider is `provider_failed`.

**A call that never answers** shows as a failed one, because every call these routes make has a time
limit. The request then ends as `failed`, except where the call is best effort. A database statement
has 7 s and the token call to an external provider in front of Temper has 15 s. Discovery, keys and the
code exchange with an OpenID Connect provider have 4 s each, and a call to temper-api has 5 s. The
limits are per call, so a request that meets several slow ones takes longer. `latency_ms` close to one
of these numbers points at the call that ran out of time.

**What these queries cannot see.** Spans are sent when the request ends, so some faults leave the first
alert silent:

- **A function that never starts.** It sends no span. Use an outside check that also reads the
  database. `/.well-known/oauth-authorization-server` does not read it. With SAML, check that
  `/oauth/saml/metadata` answers 200. With an OpenID Connect provider, check that
  `/oauth/oidc/login?rs=check` answers 400: it looks for a sign-in that does not exist, and calls no
  provider. It answers 503 when the database fails or no connector is active.
- **The provider's own sign-in page being down.** The browser never comes back, so there is no failed
  request. A fall in completed sign-ins, against what is usual for the hour, is the sign of it.

### Confirm export is off when unset

With no `OTEL_*` variables set, Temper logs to stdout and exports nothing. This is the default
for local development, CI, and any unconfigured process — "unset" means "off," not "export to
localhost."

## Further reading

- **The export model and trace structure:**
  [telemetry](../concepts/telemetry.md).
- **Standing up a deployment:**
  [self-hosting Temper](./self-host-temper.md).
- **The observability and audit concept:**
  [temperkb.io/operating/observability-and-audit](https://temperkb.io/operating/observability-and-audit).
- **What the architecture fixes vs. what a deployment chooses:**
  [temperkb.io/operating/deployment](https://temperkb.io/operating/deployment).
