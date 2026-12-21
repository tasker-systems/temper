# Integrating TypeScript with temper-ts

**For integrators.** How to call Temper from TypeScript or JavaScript on Node: install,
credentials, a first call, and what comes back when it fails. The
[package README](https://github.com/tasker-systems/temper/blob/main/clients/temper-ts/README.md) carries the detail this guide links to rather
than repeats: the `/schema` export, the test mocks, and the composition bounds.

## Install

```bash
npm install @tasker-systems/temper-ts
```

An ES module, for Node 22 or later. Its one runtime dependency is `openapi-fetch`. Three entry
points: the package root (credentials and the client), `@tasker-systems/temper-ts/schema` (the
generated `paths`, `components` and `operations` types), and `@tasker-systems/temper-ts/testing`
(an in-process mock API and mock OAuth issuer for your own tests).

## Authenticate

You construct the credential and pass it to `createTemperClient`. The client and the credential
classes never read the environment; `credentialsFromEnv` (below) reads it only when you call it.

| Credential | Use it when | On a 401 |
|---|---|---|
| `new BearerToken(token)` | you already hold a token, such as a signed-in user's | the 401 comes back in `response` after one request |
| `new ClientCredentials({ tokenUrl, clientId, clientSecret, audience? })` | the process is a machine principal | the client mints a new token and replays the request, once |
| `new Ambient()` | an egress proxy attaches the credential in transit | the 401 comes back in `response` after one request |

```typescript
import { ClientCredentials, createTemperClient } from "@tasker-systems/temper-ts";

const credentials = new ClientCredentials({
  tokenUrl: process.env.TEMPER_M2M_TOKEN_URL!,
  clientId: process.env.TEMPER_M2M_CLIENT_ID!,
  clientSecret: process.env.TEMPER_M2M_CLIENT_SECRET!,
  audience: process.env.TEMPER_M2M_AUDIENCE || undefined, // Auth0 only; empty is refused, so pass undefined
});

const client = createTemperClient({ baseUrl: "https://temperkb.io", credentials });
```

`ClientCredentials` posts a form-encoded `client_credentials` grant, caches the token until 60
seconds before its expiry, and coalesces concurrent mints into one. It never follows a redirect,
which would re-send the secret elsewhere. When many requests share one token and it dies, the
first 401 re-mints and the others ride the new token rather than each buying their own. Omit
`audience` for a temper-issued credential; an empty string is refused. The two mint paths are
tabled in [the Ruby guide](./temper-rb.md#the-two-mint-paths); the request is the same from every
SDK.

`baseUrl` and `tokenUrl` must be `https`, except on the loopback interface; pass
`allowInsecureHttp: true` where TLS terminates elsewhere. Every request carries
`X-Temper-Surface: sdk`. Under `Ambient` no request carries an `Authorization` header,
including one you pass. It is the equivalent of the CLI's `TEMPER_AUTH=ambient`.

### From the environment

From 0.6.7, `credentialsFromEnv(env = process.env)` chooses the credential by Temper's
headless credential contract, and returns `{ credentials, deviceId }`:

```typescript
import { createTemperClient, credentialsFromEnv } from "@tasker-systems/temper-ts";

const { credentials } = credentialsFromEnv();
const client = createTemperClient({ baseUrl: "https://temperkb.io", credentials });
```

| Variables set | Result |
|---|---|
| `TEMPER_AUTH=ambient` | `Ambient` |
| `TEMPER_M2M_CLIENT_ID`, `TEMPER_M2M_CLIENT_SECRET`, `TEMPER_M2M_TOKEN_URL`, optionally `TEMPER_M2M_AUDIENCE` | `ClientCredentials` |
| `TEMPER_TOKEN` | `BearerToken` |
| none of them | thrown |

`deviceId` is `TEMPER_DEVICE_ID`, or `undefined` when it is unset; the helper never mints one. An
empty variable counts as unset. Set `TEMPER_M2M_AUDIENCE` against an Auth0-fronted instance, to
its API audience; temper's own authorization server ignores it.

It throws a `TypeError` naming variables, never a secret or token value, when:

- `TEMPER_AUTH` holds anything but `ambient`. The value is echoed only when it looks like a mode
  name (up to 32 characters of `a-z`, `0-9`, `-`, `_`).
- `TEMPER_AUTH=ambient` is set beside `TEMPER_TOKEN` or any `TEMPER_M2M_*` variable, or the
  `TEMPER_M2M_*` set beside `TEMPER_TOKEN`: two credentials claim the process.
- Any `TEMPER_M2M_*` variable is set but the client id, secret or token URL is missing. Every
  missing one is named.
- `TEMPER_M2M_TOKEN_URL` is not an `https` URL (plaintext `http` is accepted only to a loopback
  host; the helper has no insecure-http opt-out, so construct `ClientCredentials` yourself for
  that), or carries userinfo, a query or a fragment. The refusal names the variable, never the URL.
- A value is not well-formed text.

Pass a mapping of your own as `env` to read from somewhere other than the process environment. A
process running more than one machine principal gives each its own prefix, such as
`TEMPER_AUDITOR_M2M_*`, and builds those credentials itself: the helper reads the names above only.

## A first call

`createTemperClient` returns `openapi-fetch`'s client over every path in the contract, typed
from the generated schema. There are no hand-written per-endpoint methods.

```typescript
try {
  const { data, error, response } = await client.GET("/api/resources", {
    params: { query: { limit: 50 } },
  });
  if (error) {
    console.error(response.status, error); // an HTTP error: a value, typed per status
  } else {
    console.log(data.total, data.rows.length);
  }
} catch (cause) {
  // a failed mint (TokenMintError) or an unreachable host (TypeError): thrown, not returned
}
```

`createAuthedFetch({ credentials })` gives you the authentication layer alone, as a
`(Request) => Promise<Response>`, for your own `fetch`-based code.

A valid token is not access. An unregistered machine client gets a 401 naming its client id. A
registered one is created `denied`: every gated call answers 403 with `code`
`SYSTEM_ACCESS_REQUIRED`, whatever reach it holds, until an administrator runs
`temper admin access approve <profile_id>`. `GET /api/profile` is not gated, so it answers 200
either way; to check at boot, make one gated read. Registering, approving and granting reach are
[Standing up a machine credential](../playbooks/standing-up-a-machine-credential.md).

## Errors

The error model has two halves.

- **An HTTP status is a value.** Every 4xx and 5xx comes back as `{ error, response }`, with
  `error` typed per status from the contract: the server's `{ error: { code, message, details } }`
  envelope where the status declares one. There is no exception hierarchy; branch on
  `response.status` and `error.error.code`.
- **The client's own plumbing throws.** `TokenMintError` (with the issuer's `status`) when the
  issuer refuses the mint or answers without a usable token; a `TypeError` when the API host or the
  issuer is unreachable, when the issuer answers with a redirect (never followed), when a credential strategy
  resolves to anything but a non-empty string, or when a path parameter would make a `.` or `..`
  segment. An `if (error)` with no `try` around it does not see these.

A 429 from temper's own per-principal budget carries `error.error.code` `"TOO_MANY_REQUESTS"`. One
from an edge limit or a proxy may carry an empty or non-JSON body, so `error` may be a string:
branch on `response.status`. From 0.6.7, `retryAfter(response)` returns the wait the answer's
`Retry-After` named, in whole seconds: delay-seconds as sent, or an HTTP-date (IMF-fixdate, RFC 850
or asctime) counted down from now (a part-second rounds up, a date already past is `0`). It returns
`undefined` on any other status, or when the answer named no wait: no header, a value that is
neither form, or delay-seconds over `Number.MAX_SAFE_INTEGER`. The value is the server's or an
intermediary's: if you wait on it, hold it to a ceiling of your own. In 0.6.6, read
`response.headers.get("Retry-After")` yourself.

## Retries

This package retries nothing but a 401. A `ClientCredentials` 401 is repaired by one re-mint and
one replay of the same request, body included, which re-authenticates rather than re-submits. A
5xx, a transport failure and a 429 come back after one request, for reads and writes alike.

To retry reads on a 5xx, wrap your own fetch and pass it as `fetch`. It runs beneath the
authentication layer, so each attempt is authenticated:

```typescript
const client = createTemperClient({ baseUrl, credentials, fetch: myRetryingFetch });
```

Retry only requests that are safe to send twice. A write the server may have applied is not.

## Pagination

List operations page by `limit` and `offset` in `params.query`. A resource list answers with
`total` (every row the filters admit), `returned` and `truncated` (`true` while rows remain past
this page): advance `offset` by `returned` until `truncated` is `false`.

## Versions and the generated schema

The package version is the npm version. `src/generated/schema.ts` is emitted from the
repository's `openapi.json`, itself emitted from the API's router, by an exactly pinned
`openapi-typescript`. It is never hand-edited, and CI regenerates it on every change and fails if
the committed copy differs. Everything else (the credentials, `createAuthedFetch`,
`createTemperClient`, and from 0.6.7 `retryAfter`) is hand-written. The schema carries the query contract's
ceilings as types only, so an over-cap composition is sent and refused by the server with a typed
reason.
