# temper-ts

TypeScript client for the Temper knowledge base API. Sibling of `temper-rb` and `temper-py` — all
three are pinned to the same OpenAPI contract. Workspace-isolated: this package
is **not** a bun workspace member and **not** a cargo member, so it never collides with
`temper-cloud`'s TS 5.8 or the root pre-commit. Run npm commands from inside this directory
(`cd clients/temper-ts && npm install`) — a root `npm install` inherits the root's bun `overrides`
and fails.

It has three parts:

- **`credentials.ts`** — `Credentials`, `BearerToken`, `ClientCredentials`: bearer tokens and
  `client_credentials` M2M minting, with refresh-on-401 and coalesced concurrent mints; and
  `Ambient` / `isAmbient`, for a host whose egress proxy attaches the credential.
- **`generated/schema.ts`** — the wire contract: `paths`, `components`, `operations`, emitted by
  `openapi-typescript` from the repo-root `openapi.json`.
- **`auth-fetch.ts` / `client.ts`** — `createAuthedFetch` and `createTemperClient`: the minimal
  hand-written layer the contract cannot generate (auth, attribution, one re-mint on 401).

## `schema.ts` is generated — never hand-edit it

`clients/temper-ts/src/generated/schema.ts` is a committed product of `openapi.json`, itself a
product of the Axum router. A new or renamed field on a response DTO leaves it stale until it is
regenerated.

Regenerate from the repo root:

```bash
cargo make openapi       # regenerates openapi.json + the temper-rb gem + temper-py + this schema, together
# or, narrower:
cargo make openapi-ts    # regenerates only this schema
```

or from inside this package:

```bash
npm run generate
```

`cargo make check` (and CI, via the `test-agents-ts` job) runs `openapi-ts-drift`, which
regenerates the schema and diffs it against what's committed — **it never skips** (unlike the
gem's Docker-dependent drift gate, `openapi-typescript` needs only Node). If it fails right after
you correctly regenerated, the file is probably just unstaged — `git add` it and re-run.

`openapi-typescript` is pinned **exactly** (no caret) in `devDependencies` and locked in
`package-lock.json`: a moving generator would make the drift gate fail on days nothing in this
repo changed.

## Usage

```typescript
import { ClientCredentials, createTemperClient } from "@tasker-systems/temper-ts";

const credentials = new ClientCredentials({
  tokenUrl: process.env.TEMPER_M2M_TOKEN_URL!,
  clientId: process.env.TEMPER_M2M_CLIENT_ID!,
  clientSecret: process.env.TEMPER_M2M_CLIENT_SECRET!,
  audience: process.env.TEMPER_M2M_AUDIENCE || undefined, // optional; see below
});

const client = createTemperClient({
  baseUrl: "https://your-instance.example.com",
  credentials,
});

try {
  // Every path in openapi.json is callable, typed end to end — params and per-status
  // responses come straight off the generated schema.
  const { data, error, response } = await client.GET("/api/resources", {
    params: { query: { limit: 20 } },
  });

  if (error) {
    // An HTTP STATUS error is a value, not an exception: `error` is typed from the spec's
    // own error responses, per status. A 404 or a 422 lands here.
    console.error(response.status, error);
  } else {
    console.log(data);
  }
} catch (cause) {
  // AUTH and TRANSPORT failures THROW — they are the client's own plumbing failing, and the
  // contract never described them. A bad `clientSecret` throws `TokenMintError` before a
  // request is ever sent; an unreachable host throws a network `TypeError`. `createTemperClient`
  // injects the authed fetch, and openapi-fetch rethrows whatever its fetch throws.
  //
  // An `if (error)` with no `try` around it is therefore not enough: the commonest M2M
  // misconfiguration there is — a wrong secret — would surface as an unhandled rejection.
  console.error("temper call failed before it got an answer", cause);
}
```

`createTemperClient` returns `openapi-fetch`'s `Client<paths>` directly — there are no
hand-written per-endpoint methods (no `resources.create()`). TypeScript infers everything the
schema knows; a hand-written wrapper over that would just be a second, worse spelling of the same
thing, and a place for the two to drift.

**The error model has two halves, and only one of them is a value.** HTTP status errors come back
in `error`, typed per status from the contract — no exception, no hand-written error hierarchy
(that is what the gem's `errors.rb` exists for, because Faraday raises). Auth and transport
failures **throw**: `TokenMintError` (exported from this package; carries the issuer's `status`)
when a credential cannot mint, and a network `TypeError` when the host is unreachable. Wrap the
call in a `try`.

A machine principal's credential is four variables: `TEMPER_M2M_TOKEN_URL`,
`TEMPER_M2M_CLIENT_ID` and `TEMPER_M2M_CLIENT_SECRET` are required together, and
`TEMPER_M2M_AUDIENCE` is optional. An Auth0-fronted deployment needs the audience, set to its API
audience; Temper's own authorization server ignores it, so omit it for a temper-issued (`tmpr_`)
credential. An empty `audience` is refused, which is why the snippet passes `undefined` for an
empty variable. `ClientCredentials` also takes an injectable `now` for tests.

SDK code reads no environment variable unless the caller calls `credentialsFromEnv`. The snippet
above reads them itself; `credentialsFromEnv()` is the opt-in that reads the same variables, plus
`TEMPER_TOKEN` and `TEMPER_AUTH=ambient`, by Temper's headless credential contract. It returns
`{ credentials, deviceId }`, or throws a `TypeError` naming the variables at fault (an incomplete
`TEMPER_M2M_*` set, or two credentials set at once). See
[the integration guide](https://github.com/tasker-systems/temper/blob/main/docs/sdks/temper-ts.md#from-the-environment).

```typescript
import { createTemperClient, credentialsFromEnv } from "@tasker-systems/temper-ts";

const { credentials } = credentialsFromEnv(); // or credentialsFromEnv(myEnvMapping)
const client = createTemperClient({ baseUrl: "https://your-instance.example.com", credentials });
```

`BearerToken` is the other `Credentials` implementation, for a request already carrying a
token from a signed-in human; it cannot refresh, so a 401 comes back untouched rather than being
silently swallowed.

To attach only the auth/attribution layer to your own `fetch`-based code (without the typed
client), use `createAuthedFetch({ credentials })` directly — it returns a `(Request) => Promise<Response>`
that sets the bearer token and `X-Temper-Surface` header and re-mints once on a 401.

### A 429 is never re-sent

This package never re-sends a 429, read or write: sent again inside the server's `Retry-After`, a
request meets the same refusal. The 429 comes back in `error` and `response` like any other status,
after one request, and `retryAfter(response)` reads the wait its `Retry-After` named:

```typescript
import { retryAfter } from "@tasker-systems/temper-ts";

const { data, error, response } = await client.POST("/api/search", { body: { query: "retry" } });
if (response.status === 429) {
  const wait = retryAfter(response); // seconds, or undefined when the answer named no wait
  const budget = typeof error === "object" && error?.error?.code === "TOO_MANY_REQUESTS";
  // Send it again no sooner than `wait` seconds from now.
}
```

Branch on `response.status`, not on `error`. A 429 from in front of the API (an edge limit, a proxy)
may carry an empty body, which makes `error` the empty string, or a non-JSON one, which makes it the
body's text. `error.error.code` is `"TOO_MANY_REQUESTS"` only on temper's own per-principal budget
refusal, so read it through `typeof error === "object" && error?.error?.code`.

`retryAfter` returns whole seconds: delay-seconds as sent, or an HTTP-date in any of RFC 9110's
three forms (IMF-fixdate, RFC 850, asctime) counted down from now (a part-second rounds up, a date
already past is `0`). It returns `undefined` on any status but 429, and on a 429 that named no
wait: no header, which an edge or proxy 429 may send, a value that is neither form, or delay-seconds
over `Number.MAX_SAFE_INTEGER`. The value is the server's, or an intermediary's: if you wait on it,
hold it to a ceiling of your own. `setTimeout` fires at once for a delay past about 24.8 days.

### Behind an egress proxy

On a host whose egress proxy attaches the credential to requests bound for the API host, there is
no token in the process to hand over. Pass `Ambient` instead:

```typescript
import { Ambient, createTemperClient } from "@tasker-systems/temper-ts";

const client = createTemperClient({ baseUrl: "https://your-instance.example.com", credentials: new Ambient() });
const { data: me } = await client.GET("/api/profile"); // identity comes from the server
```

Every request then leaves with no `Authorization` header; one passed in `headers` is stripped. A
401 is the server's answer about what the proxy attached, so it comes back in `response` untouched,
with no refresh and no retry, and nothing reads or writes a credential store. `createAuthedFetch`
takes `Ambient` the same way. This is the CLI's `TEMPER_AUTH=ambient`. SDK code reads no environment
variable, that one included, unless the caller calls `credentialsFromEnv`, so selecting `Ambient` is
the caller's choice. `Ambient` is not a `Credentials`: only it can mean "no token". A strategy whose `token()`, or whose refreshed token, is anything but a
non-empty string is refused with a `TypeError` before the request it would have authenticated.

## The `@tasker-systems/temper-ts/schema` export, and the temper-ui exit

```typescript
import type { components, operations, paths } from "@tasker-systems/temper-ts/schema";
```

This is a public export from day one, not an internal detail. `temper-ui` types its API surface
today from types generated by `ts-rs` (`packages/temper-ui/src/lib/types/generated/`) — a
*second*, independent generator run over the same Rust structs. 103 of `temper-ui`'s 133 ts-rs
types also exist as OpenAPI schemas; the two renderings do not divide the world, they overlap it.
The exit is `temper-ui` importing its HTTP-contract types from `@tasker-systems/temper-ts/schema` instead and
retiring those 103 overlapping ts-rs types, leaving ts-rs to the ~30 non-HTTP wire types it alone
can express. That migration hasn't happened yet — it needs the `file:`-vs-published question
settled first (`temper-ui` is a bun workspace member; `temper-ts` deliberately is not) — but the
export exists now so that migration has something to reach for.

## Testing

```bash
npm test           # vitest
npm run typecheck  # tsc --noEmit, then tsc -p tsconfig.test.json — src AND tests, both strict
npm run build      # tsc, emits dist/ (including dist/generated/schema.js + .d.ts)
```

`src/testing/` exports `startMockApi` and `startMockIssuer` (as `@tasker-systems/temper-ts/testing`) — an
in-process HTTP mock API and a mock OAuth issuer (both a `temper-as`-flavored and an
Auth0-flavored mint), used by this package's own tests and importable by consumers (the steward
uses them for its own auth tests).

## Composition bounds are NOT enforced here `[2026-08-28]`

`/api/query`'s contract publishes ceilings on what one composition may declare — 64 stages,
4096 bytes per question, 256 ids per set, 256 values per narrowing list, 256 bytes per
narrowing string (4096 for `title_contains`), and per property-predicate value 16384 bytes and 256
nested elements, with 524288 bytes of them per composition, and 786432 bytes of caller text per
composition counted at the most expansive per-character encoding. `/api/search` holds its fields to
the same numbers. `schema.ts` carries
them as types only; there is no runtime validator in this package, so an over-cap plan is
sent and the server answers `400 PLAN_REFUSED` with the typed reason
(`too_many_stages`, `intention_too_long`, `too_many_ids`, `too_many_filter_values`,
`duplicate_set_member`, `malformed_embedding`, `intention_budget_exceeded`,
`property_value_too_large`, `property_value_budget_exceeded`, `filter_string_too_long`,
`text_budget_exceeded`, `list_too_long`). An
over-cap `/api/search` request is a `400 BAD_REQUEST` naming each field.

That is a deliberate difference from the Ruby gem and the Python package, whose generated
models raise locally. Handle the refusal; do not assume a client-side guard.
