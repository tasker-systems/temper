# The temperkb Rust crates

**For integrators.** Temper's Rust code that a program outside this repository can depend on is
published to crates.io under the `temperkb-` prefix. Each library keeps its `temper_` name, so
the package `temperkb-client` is `use temper_client::…` in code.

| Crate | Library | What it is | Depend on it directly? |
|---|---|---|---|
| [`temperkb-client`](https://crates.io/crates/temperkb-client) | `temper_client` | Async HTTP client for the API, with a typed method for every published operation | yes, to call the API from Rust |
| [`temperkb-mcp`](https://crates.io/crates/temperkb-mcp) | `temper_mcp` | Temper's MCP tools, served by a host over its own transport and identity | yes, to host the tools; see its [README](https://github.com/tasker-systems/temper/blob/main/crates/temper-mcp/README.md) |
| [`temperkb-workflow`](https://crates.io/crates/temperkb-workflow) | `temper_workflow` | Doc-type-aware vocabulary and request shaping, including `Surface` | yes, for `Surface` and the request types the client's methods take |
| [`temperkb-core`](https://crates.io/crates/temperkb-core) | `temper_core` | The request and response types the client sends and returns | when you name those types |
| [`temperkb-auth`](https://crates.io/crates/temperkb-auth) | `temper_auth` | OAuth2 PKCE mechanics and instance auth-config parsing | no: a dependency of the client |
| [`temperkb-principal`](https://crates.io/crates/temperkb-principal) | `temper_principal` | The pure principal-admission and standing-transition machines | no: a dependency of the core |
| [`temperkb-telemetry`](https://crates.io/crates/temperkb-telemetry) | `temper_telemetry` | Logging init and trace-context propagation | no: behind the client's default `telemetry` feature |

## Compatibility: the wire is the contract, not the Rust API

All seven crates release together at Temper's version. **A crate's Rust API carries no
compatibility promise while Temper is in 0.x.** What Temper versions is the JSON on the wire. To
Cargo, `0.M.P` to `0.M.P+1` is a compatible upgrade, so a dependency on `temperkb-client = "0.M"`
takes each patch release at its next `cargo update`, and a patch release can break your build:

- a new field on a public struct breaks a struct literal or an exhaustive pattern that names it;
- a new variant breaks an exhaustive `match` over an enum that is not `#[non_exhaustive]`;
- a removed or re-signatured public item breaks its callers.

Enums that are open vocabularies, `ClientError` among them, are `#[non_exhaustive]`, so a new
variant is additive in Rust as it is on the wire. Each release's notes list its Rust-API breaks per
crate, as `cargo semver-checks` reports them. Pin the exact version you tested
(`temperkb-client = "=0.M.P"`) to take releases deliberately. From 1.0 the crates take on Cargo semver.

## Install

```bash
cargo add temperkb-client temperkb-workflow
cargo add tokio --features rt-multi-thread,macros
```

The client is async and runs on Tokio, over `reqwest` with rustls; the samples below run inside a
Tokio runtime (`#[tokio::main]`). The default `telemetry` feature propagates W3C trace context on each request; with
`default-features = false` the client has no OpenTelemetry dependency and sends no
`traceparent`.

## Authenticate

`temperkb-client` is the client the `temper` CLI is built on, and its credential handling is the
CLI's: a token you hand it, a token store, a machine credential it mints from, or none.

- **A bearer token you hold.** `TemperClient::with_token` sends it on every request. The client
  does not mint or refresh it: a 401 is returned as `ClientError::NotAuthenticated` (or
  `UnauthorizedDetails`, carrying the server's message), and the caller builds a new client with
  a new token.
- **No token in the process.** `TemperClient::ambient(base_url, Surface::Sdk,
  &AmbientAuth::new(device_id))` (`AmbientAuth` is in `temper_client::auth`) sends no `Authorization` header, for a host whose egress proxy
  attaches the credential. A 401 is `ClientError::AmbientRefused`.
- **A machine principal's client credentials.** `MachineCredentials::from_env()` (in
  `temper_client::m2m`) reads the `TEMPER_M2M_*` set by the
  [headless contract](../concepts/trust-boundary.md#machine-principals-and-headless-sessions),
  with its refusals, and `MachineCredentials::new` takes the same values directly.
  `TemperClient::new(base_url, None, Surface::Sdk, Arc::new(MachineTokenStore::new(credentials,
  None)))` mints a token with a form-encoded `client_credentials` grant, the request every SDK
  sends and the
  [contract](https://github.com/tasker-systems/temper/blob/main/tests/contracts/m2m-token-request.json)
  pins, and holds it in memory. The client reads the store for every request and retry, minting
  again when the token is within a minute of expiry. On a 401 it mints once more and sends the
  request again, unless the refusal names the machine principal itself, or says the
  credential's issuer is retired, or the request's body cannot be sent twice. A mint the token endpoint refuses is `ClientError::MachineCredentialRefused`,
  and a refusal of a minted token that stands is `ClientError::MachineTokenRefused`. A mint blocks
  the calling thread (the store's `load` is synchronous), so serve a test token endpoint from a
  runtime other than the caller's. The two mint paths are tabled in
  [the Ruby guide](./temper-rb.md#the-two-mint-paths).

`Surface` names the kind of caller in `X-Temper-Surface`, which picks the author your writes
land under. Pass `Surface::Sdk` from your own program, so writes land as `<handle>@sdk`.

## A first call

```rust
use std::sync::Arc;

use temper_client::{auth::MemoryTokenStore, TemperClient};
use temper_workflow::operations::Surface;

let client = TemperClient::with_token(
    "https://temperkb.io",            // the instance origin
    None,                             // X-Temper-Device-Id
    Surface::Sdk,
    token,                            // a String you minted or were given
    Arc::new(MemoryTokenStore::empty()),
)?;

let me = client.profile().get().await?;
```

Construction refuses a plaintext `http` URL off the loopback interface, since every request puts
the token on it. The typed sub-clients hang off `TemperClient`: `resources()`, `search()`,
`profile()` and the rest, one method per operation.

## Errors

Every method returns `Result<_, ClientError>`, except the `_reporting` ones (see *Retries*). The variants a caller most often branches on:

| Variant | From | Carries |
|---|---|---|
| `NotAuthenticated`, `UnauthorizedDetails` | 401 | the server's message, when it sent the envelope |
| `AmbientRefused` | 401 to an ambient client | the server's message |
| `Forbidden`, `ForbiddenDetail`, `SystemAccessRequired` | 403 | the server's sentence, or the typed access details |
| `NotFound`, `Gone`, `ResourceErased` | 404, 410 | the message, or the erased resource's id |
| `Conflict`, `IngestEnded` | 409 | the message |
| `BadRequest`, `PlanRefused`, `UnreadablePlan` | 400 | the message, or every refusal of a composed query |
| `PreconditionFailed` | 412 | each failed expectation, with the value there now |
| `RateLimited` | 429 | `retry_after`, `retry_after_named`, `budget_refusal` |
| `ResourceBusy` | 503 with code `RESOURCE_BUSY`, when no earlier attempt of a write lost its answer | the message and `retry_after` |
| `Server` | any other 4xx or 5xx | the status and message |
| `Network` | no HTTP answer | the `reqwest` error |

`RateLimited.retry_after` is the wait the answer's `Retry-After` named (delay-seconds, or an
HTTP-date in IMF-fixdate form, counted down from now; the RFC 850 and asctime forms are not read); when the answer named none, it is a one-second fallback and
`retry_after_named` is `false`. `budget_refusal` is `true` when the 429 is temper's own
per-principal budget rather than an edge limit or a proxy.

## Retries

| Request | Retried on | Attempts |
|---|---|---|
| `GET`, `HEAD`, or an ingest create, a segmented begin or a resource update carrying an `idempotency_key` | `Network`, any 5xx | 3, with 200 ms then 400 ms between |
| any other write | nothing | 1 |
| any request, on `ResourceBusy` | re-sent after `retry_after`, held to 30 s | 3 |
| any request, on a 429 | nothing: `RateLimited` is returned after the one request | 1 |

A `RESOURCE_BUSY` answer means the server rolled the write back having applied nothing, so
re-sending it cannot apply it twice. `ClientError::ResourceBusy` makes that promise for the whole
call: a write that ends busy after an earlier attempt got no clear answer is a `Server` error with
status 503, whose message says that the earlier attempt may have been applied. Each attempt has a
75-second timeout.

The error a call returns is the last attempt's, and any other refusal does not speak for an earlier
one: a keyed create can lose the answer to its first attempt and then be refused with a 429. Where that
matters, call the method's `_reporting` form: `resources().update_reporting`, `ingest().create_reporting`,
`ingest().begin_segmented_reporting` or `data_artifacts().commit_reporting`. Its `SendFailure` carries
the same `error`, and `may_have_applied`, which is `true` when any attempt ended without a clear answer.

## Pagination

List methods take the operation's parameters: `resources().list(&params)` takes
`temper_workflow::types::resource::ResourceListParams` with `limit` and `offset`, and answers with `total`, `returned` and
`truncated` (`true` while rows remain past this page).

## Where the code comes from

Nothing in these crates is generated from `openapi.json`. The client is hand-written over the
server's own Rust types in `temperkb-core`, and every request it sends names an operation in one
registry, which a test checks against `openapi.json`: an operation the spec publishes with no
method, or a verb or path that disagrees, fails CI.
