# Integrating Python with temperkb-py

**For integrators.** How to call Temper from Python: install, credentials, a first call, what
fails and what is retried. The [package README](https://github.com/tasker-systems/temper/blob/main/clients/temper-py/README.md) carries the
detail this guide links to rather than repeats: the `configure()` allowlist, TLS options, and the
composition bounds the generated models enforce.

## Install

```bash
pip install temperkb-py
```

The distribution is `temperkb-py`; the import package is `temper`. Python 3.11 or later. Its
runtime dependencies are `urllib3` 2.x, `pydantic` 2, `python-dateutil` and
`typing-extensions`.

## Configure the connection

```python
import temper

temper.configure(base_url="https://temperkb.io")  # your instance's origin
```

`configure()` installs one process-global connection: one `ApiClient`, one urllib3 pool. The
token is not on it. Each call binds its `Client`'s credential for that call only, so one
connection serves concurrent callers with different identities. `device_id=` sets
`X-Temper-Device-Id`. `base_url` must be `https`, except on the loopback interface; pass
`allow_insecure_http=True` where TLS terminates elsewhere.

A forking server drops the inherited sockets in each child:

```python
import os

os.register_at_fork(after_in_child=temper.reset_connection)
```

## Authenticate

You construct the credential and hand it to `temper.Client`; `Client` and the credential types
never read the environment. The opt-in `temper.credentials_from_env()` below reads it when you call
it.

| Credential | Use it when | On a 401 |
|---|---|---|
| `temper.BearerToken(token)` | you already hold a token, such as a signed-in user's | the server's `Unauthorized` is raised after one request |
| `temper.ClientCredentials(token_url=, client_id=, client_secret=, audience=None)` | the process is a machine principal | the client mints a new token and replays the call, once |
| `temper.Ambient()` | an egress proxy attaches the credential in transit | the server's `Unauthorized` is raised after one request |

```python
import os
import temper

credentials = temper.ClientCredentials(
    token_url=os.environ["TEMPER_M2M_TOKEN_URL"],
    client_id=os.environ["TEMPER_M2M_CLIENT_ID"],
    client_secret=os.environ["TEMPER_M2M_CLIENT_SECRET"],
    # Auth0 only; omit for a temper-issued tmpr_ id
    audience=os.environ.get("TEMPER_M2M_AUDIENCE") or None,
)
client = temper.Client(credentials)
```

`ClientCredentials` posts a form-encoded `client_credentials` grant, caches the token until 60
seconds before its expiry, and mints under a lock so concurrent threads mint once. It does not
follow redirects, reads at most 64 KiB of response, and times out (5 s connect, 10 s read).
Construction refuses a value with surrounding whitespace and a `client_secret` that begins
`tmpr_` (a client id in the secret's slot). Omit `audience` for a temper-issued credential:
temper's authorization server ignores it, and an empty string is refused. The two mint paths and
what each needs are tabled in [the Ruby guide](./temper-rb.md#the-two-mint-paths); the request is
the same from every SDK.

Under `Ambient()` every request leaves with no `Authorization` header, including one you pass
in `_headers`. It is the equivalent of the CLI's `TEMPER_AUTH=ambient`.

### From the environment

A headless process can let the environment choose, by asking:

```python
import temper

found = temper.credentials_from_env()  # os.environ by default; pass any mapping to read another
temper.configure(base_url="https://temperkb.io", device_id=found.device_id)
client = temper.Client(found.credentials)
```

It returns a frozen `temper.EnvCredentials` with `credentials` and `device_id` (`TEMPER_DEVICE_ID`,
or `None`; it never mints one). An empty variable counts as unset. The rules, in order:

| Set | Gives | Refused when |
|---|---|---|
| `TEMPER_AUTH` | `Ambient()` | the value is not `ambient`, or `TEMPER_TOKEN` or any `TEMPER_M2M_*` is also set |
| any `TEMPER_M2M_*` | `ClientCredentials` | `TEMPER_M2M_CLIENT_ID`, `TEMPER_M2M_CLIENT_SECRET` or `TEMPER_M2M_TOKEN_URL` is missing, or `TEMPER_TOKEN` is also set |
| `TEMPER_TOKEN` | `BearerToken` | |
| nothing | | always: "no Temper credential in the environment" |

`TEMPER_M2M_AUDIENCE` is optional: an Auth0-fronted deployment needs it (it must equal the API's
audience), and temper's own authorization server ignores it. Every refusal is a `ValueError` that
names variables and never echoes a token or secret; a `TEMPER_AUTH` value is echoed only when it is
shaped like a mode name. `TEMPER_M2M_TOKEN_URL` must be https, or plain http to a loopback host;
where TLS ends elsewhere on a private network, construct
`ClientCredentials(..., allow_insecure_http=True)` yourself. A value that is not valid UTF-8 is
refused, not read as unset. A process running more than one machine principal gives each its own
prefix (`TEMPER_AUDITOR_M2M_*`) and constructs those `ClientCredentials` itself: the helper reads
only the names above.

## A first call

There are no hand-written per-endpoint methods. The generated core under `temper.generated` has
a typed method for every operation, and `Client.call()` runs one with the client's credential,
retry policy and error mapping:

```python
from temper.generated.api.resources_api import ResourcesApi

me = client.whoami()  # a read: fails fast (401) if the client id is unregistered
page = client.call(lambda api: ResourcesApi(api).list_resources(limit=50), idempotent=True)
```

Pass `idempotent=True` for a read. Leave it off for a write. `client.search(query, **opts)` is
the other convenience on `Client`. `temper.Act` builds a write's act fields and refuses
`reasoning`, `rationale`, `persona` or `model` without `confidence`, which the server would
refuse with a 400.

A valid token is not access. An unregistered machine client gets a 401 naming its client id. A
registered one is created `denied`: every gated call answers 403 `SystemAccessRequired`, whatever
reach it holds, until an administrator runs `temper admin access approve <profile_id>`. `whoami()`
does not catch that, because the profile read is not gated; at boot, make one gated read as well.
Registering, approving and granting reach are
[Standing up a machine credential](../playbooks/standing-up-a-machine-credential.md).

## Errors

`Client.call()` raises from one tree. Every error carries `status`, `code` and `details`
from the server's `{"error": {code, message, details}}` envelope; a body that is not the
envelope (an HTML 502 from a proxy) lands on `details` as-is.

| Class | Raised on | Carries |
|---|---|---|
| `TransientError` → `ServerError` | 5xx | |
| `TransientError` → `TransportError` | no HTTP answer: DNS, connect, TLS, timeout | |
| `TransientError` → `RateLimited` | 429 | `retry_after` |
| `PermanentError` → `Unauthorized` | 401 | |
| `PermanentError` → `Forbidden` | 403 | |
| `Forbidden` → `SystemAccessRequired` | 403 with `code` `SYSTEM_ACCESS_REQUIRED` | `refusal`, `refusal_kind` |
| `PermanentError` → `NotFound` | 404 | |
| `PermanentError` → `Conflict` | 409 | |
| `PermanentError` → `PreconditionFailed` | 412 | `failed`, `precondition` |
| `PermanentError` → `BadRequest` | 400, 422 | |
| `TemperError` | any other status | |

Let a `TransientError` escape a job so its queue retries it; catch a `PermanentError` and
dead-letter it. `SystemAccessRequired.refusal` is the server's typed reason (`Denied`,
`Revoked`, ...), so a worker can tell "never granted" from "revoked". `PreconditionFailed.failed`
lists each expectation of a guarded write that did not hold, with the value there now; nothing was
written. The transport class is `TransportError`, not `ConnectionError`, so it does not shadow
Python's builtin.

`RateLimited.retry_after` is the wait the answer's `Retry-After` named, in whole seconds. From
0.6.7 that is delay-seconds as sent, or an HTTP-date (IMF-fixdate, RFC 850 or asctime) counted down
from now (a part-second rounds up, a date already past is `0`). It is `None` when the answer named
no wait: no header, which a 429 from an edge limit or a proxy may send, a value that is neither
form, or delay-seconds over 2**53 - 1. 0.6.6 reads delay-seconds only, a negative value as `0`, and
an HTTP-date as `None`. `code` is `"TOO_MANY_REQUESTS"` when the refusal is temper's own
per-principal budget. The value is the server's or an intermediary's: if you sleep on it, hold it
to a ceiling of your own.

## Retries

| Call | Retried on | Attempts |
|---|---|---|
| `call(fn, idempotent=True)` | `ServerError`, `TransportError` (and, in 0.6.6, `RateLimited`) | 3, with 200 ms then 400 ms between |
| `call(fn)` (a write) | nothing | 1 |
| any call, on a 429, from 0.6.7 | nothing: `RateLimited` is raised after the one request | 1 |
| any call, on a 401, with `ClientCredentials` | re-mint, then replay | 2 |

A write is never re-sent, because the SDK cannot prove the first attempt failed. From 0.6.7 a 429
is never re-sent, read or write: sent again inside the server's `Retry-After`, it meets the same
refusal. In 0.6.6 a read's 429 is made up to three times on the same backoff, without reading
`Retry-After`. The wait is injectable: `temper.Client(credentials, backoff=...)`
takes a function that does the waiting itself, given the attempt number; the default sleeps.

## Pagination

List operations page by `limit` and `offset`. `ResourceListResponse` reports `total` (every row
the filters admit), `returned` and `truncated` (`True` while rows remain past this page):

```python
offset = 0
while True:
    page = client.call(
        lambda api: ResourcesApi(api).list_resources(limit=100, offset=offset), idempotent=True
    )
    handle(page.rows)
    if not page.truncated:
        break
    offset += page.returned
```

## Versions and the generated core

`temper.__version__` is the package's own version; `temper.CONTRACT_VERSION` is the
`openapi.json` version the core was generated against.

`temper/generated/` is emitted from the repository's `openapi.json`, itself emitted from the
API's router, by a pinned `openapi-generator`. It is never hand-edited, and CI regenerates it on
every change and fails if the committed copy differs. Everything outside it (`Client`, the
credentials, the error tree, `Act`, `parse_ref`) is hand-written. The generated models enforce
the query contract's published ceilings at construction, so an over-cap composition raises a
pydantic `ValidationError` before any request; the README lists them.
