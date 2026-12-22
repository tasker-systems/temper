# Client SDKs

Every client Temper publishes, where to get it, and what it is for. Each one talks to the same
HTTP API, whose reference is generated from the router and published at
[docs.temperkb.io](https://docs.temperkb.io/). Read
[The Trust Boundary](../concepts/trust-boundary.md) before your first call: it sets out the error
contract and how a caller authenticates, which every SDK below inherits.

| Package | Registry | Install | What it is for | Guide | README |
|---|---|---|---|---|---|
| `temperkb-py` (imports as `temper`) | [PyPI](https://pypi.org/project/temperkb-py/) | `pip install temperkb-py` | Python client for the API: credentials, retry policy, and a generated typed core | [Python](./temperkb-py.md) | [README](https://github.com/tasker-systems/temper/blob/main/clients/temper-py/README.md) |
| `@tasker-systems/temper-ts` | [npm](https://www.npmjs.com/package/@tasker-systems/temper-ts) | `npm install @tasker-systems/temper-ts` | TypeScript client for the API: credentials and a typed `fetch` client over every path | [TypeScript](./temper-ts.md) | [README](https://github.com/tasker-systems/temper/blob/main/clients/temper-ts/README.md) |
| `@tasker-systems/temper-telemetry-ts` | [npm](https://www.npmjs.com/package/@tasker-systems/temper-telemetry-ts) | `npm install @tasker-systems/temper-telemetry-ts` | OpenTelemetry span export and W3C trace-context helpers for a Node process that calls Temper; not an API client | [Telemetry](./temper-telemetry-ts.md) | [README](https://github.com/tasker-systems/temper/blob/main/clients/temper-telemetry-ts/README.md) |
| `temper-rb` | [RubyGems](https://rubygems.org/gems/temper-rb) | `gem 'temper-rb'` | Ruby client for the API, with hand-written wrappers for resources, contexts, cognitive maps and the graph | [Ruby](./temper-rb.md) | [README](https://github.com/tasker-systems/temper/blob/main/clients/temper-rb/README.md) |
| `temperkb-client` | [crates.io](https://crates.io/crates/temperkb-client) | `cargo add temperkb-client` | Rust client for the API; the one the `temper` CLI and the MCP tool layer use | [Rust](./temperkb-crates.md) | [crate docs](https://docs.rs/temperkb-client) |
| `temperkb-mcp` | [crates.io](https://crates.io/crates/temperkb-mcp) | `cargo add temperkb-mcp` | Temper's MCP tools, for a host that serves them over its own transport | [Rust](./temperkb-crates.md) | [README](https://github.com/tasker-systems/temper/blob/main/crates/temper-mcp/README.md) |
| `temperkb-workflow` | [crates.io](https://crates.io/crates/temperkb-workflow) | `cargo add temperkb-workflow` | `Surface` and the request types the client's methods take; a direct dependency of any program using the two above | [Rust](./temperkb-crates.md) | [crate docs](https://docs.rs/temperkb-workflow) |
| `temperkb-core`, `temperkb-auth`, `temperkb-principal`, `temperkb-telemetry` | [crates.io](https://crates.io/search?q=temperkb) | pulled in by the crates above | The types and shared machinery `temperkb-client` and `temperkb-mcp` are built from | [Rust](./temperkb-crates.md) | — |

## What the SDKs share

- **One contract.** The Python, TypeScript and Ruby packages are generated from the same
  `openapi.json`, which is emitted from the API's router. A CI drift gate regenerates each one
  and fails when the committed copy disagrees with the contract.
- **The caller chooses the credential.** Every SDK takes a bearer token you already hold, mints
  machine tokens from client credentials (Python, TypeScript, Ruby and Rust), or sends no token at all
  for a host whose egress proxy attaches one. The SDKs read no environment variable unless the
  caller calls the opt-in helper, which from 0.6.7 is `temper.credentials_from_env()`,
  `credentialsFromEnv()` or `Temper::Credentials.from_env`; no constructor these guides use reads
  one. The `TEMPER_M2M_*` names those helpers read are Temper's headless machine-credential
  contract, set out with its precedence and refusals in
  [The Trust Boundary](../concepts/trust-boundary.md#machine-principals-and-headless-sessions).
  (`temperkb-client` also offers opt-in `from_env` helpers, which the `temper` CLI uses; they read
  `TEMPER_AUTH`, `TEMPER_M2M_*`, `TEMPER_TOKEN`, `TEMPER_PROVIDER` and `TEMPER_DEVICE_ID` with the
  same refusals, and the CLI applies the same precedence.)
- **What is re-sent for you.** The Python and Ruby clients retry a read on a 5xx or a transport
  failure; TypeScript retries nothing but a 401. None of the three re-sends a write. From 0.6.7 none
  re-sends a 429 either: Python and Ruby raise it as `RateLimited`, carrying the wait its
  `Retry-After` named, and TypeScript's `retryAfter(response)` reads that wait. In 0.6.6 Python and
  Ruby retry a read's 429 like a 5xx. With client
  credentials, all three repair a 401 by minting a new token and replaying the call once, which
  re-authenticates rather than re-submits. `temperkb-client` retries reads the same way, re-sends
  a write only when the server says it applied nothing (`503 RESOURCE_BUSY`) or the write carries
  an idempotency key, and leaves a 401 to the caller.
- **Attribution.** Every SDK sends `X-Temper-Surface: sdk` (the Rust client sends the surface its
  caller names), so a write lands under the caller's `<handle>@sdk` author.
- **Versions.** Temper is in 0.x and makes no hard semver promise. Within one `0.M` line, every
  release is additive on the wire: a client built against any `0.M` release keeps working against
  every later `0.M.*` server, and the reverse. A change of `M` is the deliberate boundary where
  retired shapes are removed, with the migration named in that release's changelog. The
  `temperkb-*` crates always carry the server's version. A client package keeps its own version,
  never below the server's `0.M`, and may ship a patch on its own; every server release also
  releases every client package. The Python and Ruby packages expose `CONTRACT_VERSION`, the
  `openapi.json` version they were generated against.

The machine-credential side, from minting to registration, approval and reach, is in
[Standing up a machine credential](../playbooks/standing-up-a-machine-credential.md).
