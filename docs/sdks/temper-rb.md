# Integrating Ruby with temper-rb

**For integrators.** How to call Temper from a Rails application: which credential a Puma request uses, which one a
Sidekiq job uses, why the two write under different names, and what happens between minting a
machine credential and your first successful write.

**Audience:** a Ruby developer wiring `temper-rb` into a Rails app — a web tier serving signed-in
users and a background tier doing unattended work.

**Scope:** the SDK's own behaviour — credentials, the token lifecycle, attribution, the error
taxonomy — plus the onboarding cliff you hit the first time a machine principal calls the API. The
operator's side of a machine credential (who may mint one, reach containment, revocation) is
[standing-up-a-machine-credential](../playbooks/standing-up-a-machine-credential.md); this guide points at it rather than restating it.

Every pattern below is pinned by a spec in the gem's suite, and CI runs that suite (`rubocop`,
`rspec`, codegen-drift checks) on every change to the gem. Where a claim rests on server behaviour
rather than the gem's, this guide says so. The [gem's README](https://github.com/tasker-systems/temper/blob/main/clients/temper-rb/README.md)
is the quickstart, and carries the composition bounds the generated models enforce.

## Install and configure

```ruby
# Gemfile
gem 'temper-rb'
```

Ruby >= 3.1. There is no native extension — one source gem, no compiler on the install box. The
gem is published to [rubygems.org](https://rubygems.org/gems/temper-rb) as `temper-rb`, and its
runtime dependencies are Faraday 2 with its multipart, persistent-connection and gzip adapters,
`marcel` and `connection_pool`. The gem reads the environment only when you ask it to, through
[`Temper::Credentials.from_env`](#from-the-environment); the `ENV` reads below are your
application's.

```ruby
# config/initializers/temper.rb — process-wide settings, set once at boot
Temper.configure do |c|
  c.base_url  = ENV.fetch('TEMPER_API_URL')
  c.device_id = ENV['TEMPER_DEVICE_ID']   # optional; sets X-Temper-Device-Id
end
```

The **connection** is process-global and memoized: one `ApiClient`, one Faraday connection, one
`net-http-persistent` pool. The **token** is per call, resolved from fiber-local storage at request
time. That split is the whole design — a fresh client per request would mean a fresh TLS handshake
per request, and a shared client with a shared token would leak one user's token into another
user's call.

> **A token never escapes its call.** `Temper.with_token` restores the previous value on the way
> out — including when the block raises — and a **thread spawned inside a token scope sees no
> token at all**. Do not hand a `Temper::Client` to a thread and expect its credential to travel.
> `Temper.with_token` refuses anything but a non-empty String: nothing else is a token, and only
> [`Ambient`](#behind-an-egress-proxy--no-token-in-the-process) sends a request without one.

The generated API classes are reachable too, for an operation `Temper::Client` does not wrap. Make
the call inside `client.call { |api| Temper::Generated::SomeApi.new(api).some_operation }`, which
binds the client's credential and gives you its refresh, retry and error mapping, or inside
`Temper.with_token`. With nothing bound, a request on `Temper.api_client` raises `ArgumentError`
(`no token bound: use Temper::Client, or wrap the call in Temper.with_token`) before anything is
sent, unless it carries its own `Authorization` header or its operation needs no auth, which today
is only `HealthApi#health_check`. So on `Temper.api_client` the gem never sends an empty bearer, and
never sends a request without the header for anything but `Ambient` and that one operation. Pass
`Temper.api_client` explicitly: `Temper::Generated::SomeApi.new` with no argument uses the
generator's own `ApiClient.default`, which the gem never configures.

## The two callers

Which credential you construct is determined by **who is acting**, and it is your explicit choice —
the gem never sniffs the environment to decide unless you call
[`Temper::Credentials.from_env`](#from-the-environment).

| | Puma request | Sidekiq / ActiveJob worker |
|---|---|---|
| **Who is acting** | a signed-in human | the application itself |
| **Class** | `Temper::Credentials::BearerToken` | `Temper::Credentials::ClientCredentials` |
| **Where the token comes from** | the user's session — you already hold it | the SDK mints it, `client_credentials` grant |
| **I/O at construction** | none | none; the first mint is lazy, on first use |
| **Can it refresh?** | **no** — `can_refresh?` is false, so a 401 is the server's | yes — mints, caches, re-mints |
| **Writes land as** | the user's profile | the machine's agent profile |

### A Puma request — a token the caller already holds

```ruby
# In a controller, with the signed-in user's access token
client = Temper::Client.new(
  credentials: Temper::Credentials::BearerToken.new(session_token))

client.resources.create(
  title: 'Postmortem', context_ref: '@dana/incidents',
  doc_type_name: 'note', content: markdown,
  act: Temper::Act.new(confidence: :probable, reasoning: 'summarised the incident'))
```

A `BearerToken` does no I/O and **cannot refresh** — `can_refresh?` answers `false`, so the client
never asks it to mint. That is deliberate, not an omission: a user's token is not the application's
to re-mint. On a 401 the server's `Unauthorized` propagates on the first request, its message and
details intact, with no retry.

### A Sidekiq worker — a machine principal

```ruby
# config/initializers/temper.rb — one credential per process; it caches its own token
TEMPER_M2M = Temper::Credentials::ClientCredentials.new(
  token_url:     ENV.fetch('TEMPER_M2M_TOKEN_URL'),
  client_id:     ENV.fetch('TEMPER_M2M_CLIENT_ID'),
  client_secret: ENV.fetch('TEMPER_M2M_CLIENT_SECRET'),
  audience:      ENV['TEMPER_M2M_AUDIENCE'])   # Auth0 only — see below
```

Every field is required to be a non-empty String, and a missing one raises `ArgumentError` at
construction. The credential **throws rather than defaulting** — a machine that boots with a blank
secret and discovers it on its first write is strictly worse than one that refuses to boot.

`audience` is the one exception: it is optional, because it is Auth0's, not the protocol's. Absent
is a supported configuration; **present-and-empty is still a caller bug** and raises.

### Behind an egress proxy — no token in the process

On a host whose egress proxy attaches the credential to requests bound for the API host, there is
no token to hand over. Pass `Temper::Credentials::Ambient` where a credential would go:

```ruby
client = Temper::Client.new(credentials: Temper::Credentials::Ambient.new)
client.whoami   # identity comes from the server
```

Every request leaves with no `Authorization` header: none is bound, an enclosing
`Temper.with_token` does not leak in, and one passed in `header_params` is stripped, in any
spelling. A 401 is the server's answer about what the proxy attached, so it comes back as
`Temper::Unauthorized` untouched, after one request, and nothing reads or writes a credential
store. This is the CLI's `TEMPER_AUTH=ambient`; `Temper::Client` does not read that variable, and
`Temper::Credentials.from_env` reads it only when you call it.

`Ambient` is not a credential: it has no `#token` and no `#refresh!`. It is the only way to send a
request without a token. A strategy whose `#token` returns anything but a non-empty String raises
`ArgumentError`, and a `ClientCredentials` mint that answers without a usable `access_token` raises
`Temper::Unauthorized`, both before any request reaches the API.

### From the environment

A headless host — a container, a CI job, a worker whose platform injects its secrets as environment
variables — can ask the gem to resolve its credential from them. It is opt-in and the only code in
the gem that reads the environment: `Temper::Client` and the credential classes never do, and nothing
else in the gem calls it.

```ruby
# config/initializers/temper.rb
resolved = Temper::Credentials.from_env   # reads ENV; pass any Hash to read that instead
Temper.configure do |c|
  c.base_url  = ENV.fetch('TEMPER_API_URL')
  c.device_id = resolved.device_id        # TEMPER_DEVICE_ID, or nil; the helper never mints one
end
TEMPER_CREDENTIALS = resolved.credentials
```

The rules, in order:

1. **`TEMPER_AUTH`** set → it must be `ambient`, which resolves to `Ambient`. Any other value is
   refused, and is echoed in the message only if it is shaped like a mode name (at most 32 of
   `[a-z0-9_-]`) — a secret pasted into the wrong variable is withheld. `ambient` beside a
   `TEMPER_TOKEN` or any `TEMPER_M2M_*` is refused: two custody claims, and the gem will not pick one.
2. **Any `TEMPER_M2M_*`** set → the machine set. `TEMPER_M2M_CLIENT_ID`, `TEMPER_M2M_CLIENT_SECRET`
   and `TEMPER_M2M_TOKEN_URL` are required together, and a partial set is refused naming every
   missing variable. `TEMPER_M2M_AUDIENCE` is optional: set it to the API's `AUTH_AUDIENCE` for an
   Auth0-issued credential, and omit it for a temper-issued one. The machine set beside a
   `TEMPER_TOKEN` is refused. Otherwise it resolves to `ClientCredentials`.
3. **`TEMPER_TOKEN`** set → `BearerToken`.
4. **Nothing set** → refused: no Temper credential in the environment.

An empty variable counts as unset everywhere, so an empty `TEMPER_M2M_AUDIENCE` means no audience,
never an empty string. A value that is not valid text is refused, not treated as unset. Every refusal
is an `ArgumentError` whose message names variables, never a token or secret value: a bad
`TEMPER_M2M_TOKEN_URL` is refused as `TEMPER_M2M_TOKEN_URL`, not by the constructor's keyword. The
helper accepts an `https` token URL, or `http` to a loopback host; for plaintext `http` to anything
else, construct `ClientCredentials` yourself with `allow_insecure_http: true`. The result is a
frozen `Temper::Credentials::EnvCredentials` with `#credentials` and `#device_id`. Like every
credential object in the gem, it renders (`inspect`, `to_s`, `pp`) and serializes (`as_json`,
`to_json`, `to_yaml`) without a token or secret: a `BearerToken` shows its class name only, and a
`ClientCredentials` its `token_url`, `client_id` and `audience`.

The helper reads exactly these names and takes no prefix. A process that runs two machine
principals (a worker and its auditor, say) gives each its own disjoint variables,
`TEMPER_<ROLE>_M2M_*`, and builds the second `ClientCredentials` itself.

## The two mint paths

Temper can be fronted by **two different issuers**, and `ClientCredentials` works against both. The
only thing that changes is your config.

| | Auth0-issued (`temper admin machine provision`) | Temper-issued (`temper admin machine issue`) |
|---|---|---|
| **Who holds the secret** | your Auth0 tenant | Temper — it *is* the authorization server |
| **`client_id`** | the Auth0 M2M application's client id | minted by Temper, prefixed **`tmpr_`** |
| **`client_secret`** | from Auth0 | printed **once** at `issue`; stored only as a hash |
| **`token_url`** | your Auth0 tenant's `/oauth/token` | **your own instance's** `/oauth/token` |
| **`audience`** | **required** — must equal the API's `AUTH_AUDIENCE` | **omit it** |
| **Rotate the secret with** | Auth0 (no Temper action needed) | `temper admin machine rotate-secret` |

The request itself is identical on both paths, and that is the point: the SDK sends a
**form-encoded** body (`application/x-www-form-urlencoded`), which RFC 6749 §4 mandates at the token
endpoint. Auth0 also tolerates JSON; Temper's own authorization server reads the body with
`req.formData()` and does not. Form-encoding is the shape both accept.

> **Omit `audience` for a temper-issued credential — do not pass an empty string.** Temper's AS mints
> with its server-side `AS_AUDIENCE` and ignores a request-supplied audience entirely, so the SDK
> leaves the parameter **off the wire** rather than sending a lie. Passing `audience: ''` raises at
> construction.

```ruby
# Temper-issued: token_url is your own instance, and there is no audience
TEMPER_M2M = Temper::Credentials::ClientCredentials.new(
  token_url:     'https://temper.acme.internal/oauth/token',
  client_id:     ENV.fetch('TEMPER_M2M_CLIENT_ID'),      # tmpr_...
  client_secret: ENV.fetch('TEMPER_M2M_CLIENT_SECRET'))
```

The wire shape is pinned as a **cross-language contract** at
[`tests/contracts/m2m-token-request.json`](https://github.com/tasker-systems/temper/blob/main/tests/contracts/m2m-token-request.json), asserted
from both ends: the gem's spec proves it *emits* that shape, and the authorization server's
integration test proves it *accepts* it. Neither test alone would catch a mismatch.

## The token lifecycle you get for free

`ClientCredentials` is not a thin wrapper over a POST. Three behaviours come with it, each of them a
bug that a hand-rolled minter tends to ship.

| Behaviour | What it does | Why |
|---|---|---|
| **Absolute-expiry cache** | caches until 60s before the token's absolute expiry | a *duration* cannot survive being cached; only an absolute `expires_at` can |
| **Mutex-guarded mint** | many threads racing a cold cache mint **once** | under Puma every in-flight thread hits expiry together |
| **Re-mint on 401** | re-mints once and retries the call, then gives up | a job holding a token across a long unit of work outlives it |

Refresh-ahead-of-expiry alone is **not sufficient**, and this is the subtle one. A worker resolves its
token at the top of a long unit of work; the token expires mid-job; the next call takes a 401 that no
amount of expiry-checking recovers. So the client repairs a 401 by re-minting **once** and replaying
the request — for reads and writes alike, because re-authenticating is not re-submitting. A second
401 raises.

```ruby
# Nothing to write. The credential is a constant; the client re-mints under you.
class PostmortemJob
  include Sidekiq::Job

  def perform(correlation)
    client = Temper::Client.new(credentials: TEMPER_M2M)
    client.resources.create(
      title: 'Postmortem (enriched)', context_ref: '@acme/incidents',
      doc_type_name: 'note', content: enrich,
      act: Temper::Act.new(confidence: :probable, correlation: correlation))
  end
end
```

A `BearerToken` takes no part in any of this: it answers `can_refresh?` with `false`, so the client
never calls `refresh!` and the server's own 401 propagates as `Temper::Unauthorized`, message and
details intact. One request, one exception.

The client asks `can_refresh?` before it spends the repair. A strategy of your own that does not
define `can_refresh?` is still asked to `refresh!`, as before. A `BearerToken` subclass that
overrides `refresh!` inherits `can_refresh? == false`, so it must also override `can_refresh?` to
be asked.

## Attribution across the enqueue boundary

A Puma request writes as the signed-in user. The Sidekiq job it enqueues writes as the **machine
principal** — a different profile, with different reach. So a single logical operation that spans the
enqueue boundary lands in the ledger under **two different authors**:

| Where the write happens | Credential | Author |
|---|---|---|
| the Puma request | `BearerToken` (the user's token) | `dana@sdk` |
| the Sidekiq job it enqueued | `ClientCredentials` (the machine) | `acme-app@sdk` |

**That is honest, not a bug.** The machine really did make the second write; the user was not in the
room. Attributing it to the user would be a lie the ledger cannot later distinguish from the truth.

What stitches the two together is a caller-supplied **correlation id** — a bare UUID that outlives any
credential. Mint it in the request, serialize it into the job arguments, stamp it again in the worker.

```ruby
# In the Puma request: mint the correlation id and carry it across the boundary
correlation = SecureRandom.uuid
client.resources.create(
  title: 'Postmortem', context_ref: '@dana/incidents', doc_type_name: 'note',
  content: markdown,
  act: Temper::Act.new(confidence: :probable, correlation: correlation))
PostmortemJob.perform_async(correlation)
```

`Temper::Act` renames `correlation:` to the wire key `correlation_id` (and `invocation:` to
`invocation_id`) for you. The act's keys **flatten into the write body** — and onto the *query string*
for a delete, which takes its act context as query parameters rather than a body.

Correlation is **provenance, never authorization**. Nothing gates on it, and an act that supplies none
self-roots to its own event id — so you may always omit it. That is why `Act` accepts `correlation:`
with no `confidence:`, while it *refuses* `reasoning:`, `rationale:`, `persona:`, or `model:` without
one: those are **authorship**, the server's `AgentAuthorship.confidence` is non-optional, and the call
would earn a 400. The gem rejects it locally instead of paying the round trip.

The gem also stamps `X-Temper-Surface: sdk` on every request for you — once, on the client, not per
call. That is where the `@sdk` suffix on both author names comes from.

## Errors, and what retries

Every exception is a `Temper::Error` carrying `#status`, `#code`, `#message`, and `#details`.

```
Temper::Error
├─ Temper::TransientError          # let it escape → Sidekiq retries
│  ├─ RateLimited      (429, #retry_after)
│  ├─ ServerError      (5xx)
│  └─ ConnectionError  (timeout / refused)
└─ Temper::PermanentError          # rescue it → dead-letter
   ├─ Unauthorized     (401)
   ├─ Forbidden        (403)
   │  └─ SystemAccessRequired      (403 with code SYSTEM_ACCESS_REQUIRED)
   ├─ NotFound         (404)
   ├─ Conflict         (409)
   ├─ PreconditionFailed (412, #failed)
   └─ BadRequest       (400 / 422)
```

Any other status raises a bare `Temper::Error`, which is neither transient nor permanent.

The split is **load-bearing, not decorative**. Sidekiq retries a job whose exception escapes, so a 409
classified transient would spin forever and a 503 classified permanent would be silently dropped.

| Call | On a `TransientError` | On a `PermanentError` |
|---|---|---|
| **Idempotent read** (`show`, `list`, `search`, `whoami`, every `graph` operation) | retried, **3 attempts**, backoff 200ms then 400ms; from 0.6.7, a `RateLimited` is raised on the first attempt | raised on the first attempt |
| **Write** (`create`, `update`, `delete`, `assert_relationship`, `set_facet`) | **never auto-retried** — raised | raised |

The reads are `resources.show`, `resources.list`, `resources.edges`, `contexts.show`,
`contexts.list`, `search`, `whoami` and every `graph` operation. The writes are
`resources.create`, `resources.update`, `resources.delete`, `contexts.create` and every
`cognitive_maps` method: `create`, `author`, `assert_relationship` and `set_facet`. A call you
make yourself through `client.call` is a write unless you pass `idempotent: true`. In 0.6.6 a 429 on
a read is made up to three times, and `#retry_after` is the header read as a Ruby `Integer()`,
unclamped (`-3` stays `-3`), and `nil` for anything that is not an integer, an HTTP-date included.

> **Writes are never auto-retried, even on a 503.** The SDK classifies; it does not decide to
> re-submit. Retrying a write it cannot prove failed is how you get two postmortems. A 401 is the one
> exception, and it is not a re-submission — re-minting a token and replaying the call is repairing
> *authentication*, not retrying the operation.

> **From 0.6.7, a 429 is never re-sent, read or write.** Sent again inside the server's `Retry-After`, it meets the
> same refusal. `RateLimited#retry_after` is the wait that answer named, in whole seconds
> (delay-seconds as sent, or an HTTP-date in any of RFC 9110's three forms counted down from now, a
> part-second rounded up), or `nil` when it named none, as a 429 from in front of the API (an edge
> limit, a proxy) may, or named delay-seconds over 2**53 - 1. Send the request again no sooner than
> that. The value is the server's, or an intermediary's: if you sleep on it, hold it to a ceiling of
> your own. `#code` is `"TOO_MANY_REQUESTS"` when the refusal is temper's own per-principal budget.

Two classifications are not derivable from the HTTP status alone:

- **`SystemAccessRequired`** discriminates off `error.code == "SYSTEM_ACCESS_REQUIRED"`, not off the
  403. A plain 403 maps to `Forbidden`. It means the caller **authenticated but is not admitted** —
  the profile exists, and its standing is not `approved`. A new machine starts `denied`.
- **`ConnectionError`** is inferred from an `ApiError` with a **nil** status. The generated client
  rescues Faraday timeouts and connection failures and re-raises them code-less; without that branch
  every timeout would fall through to a bare `Temper::Error` and Sidekiq would dead-letter it.

A response that is not the server's `{"error":{code,message,details}}` envelope — an HTML 502 from a
proxy, say — degrades to a raw body on `#details` rather than raising inside the error path.

Two errors carry more than the envelope. `SystemAccessRequired#refusal` is the server's **typed**
reason (`Denied`, `Requested`, `Revoked`, ...), so a worker can tell "never granted" from "granted
and then revoked" without matching on a message; `#refusal_kind` names a reason newer than the gem.
`PreconditionFailed#failed` lists each expectation of a guarded write that did not hold, with the
value there now; nothing was written, so re-read and decide. The README shows both in a `rescue`.

## Going live

**Authentication is not admission.** This is the wall every new machine caller hits, and it hits
it in two stages.

A valid M2M token — one your issuer happily minted, correctly signed, correctly audienced — gets you a
clean **401** until someone registers your `client_id` with the instance:

```
machine client 'k3Fq9xZ' is not registered with this instance.
An administrator must run: temper admin machine provision --client-id k3Fq9xZ --label <label>
```

On an instance that mints its own machine credentials, the message names
`temper admin machine issue` instead. Temper keeps a registration allowlist and the gate is
**lookup-or-reject** — there is no first-call
auto-provisioning. The SDK classifies that 401 as a `PermanentError`, so a Sidekiq worker
dead-letters it rather than retrying forever against a wall.

Once registered, you clear authentication and meet the **second** wall: a **403**
(`SystemAccessRequired`) on every gated call, whatever reach the machine holds. Every mint path
creates the machine's profile `denied`, and it stays so until an administrator admits it with
`temper admin access approve <profile_id>`. Reach then decides what it can read and write.

### Register the client and grant its reach, then approve it

Both mint paths register in the same step that mints, and print the new profile's id. Reach is **plural and explicit** — repeat
`--team` and `--cogmap` — and is **never inferred** from `--owner-team`, which records who *owns* the
machine and is never consulted for authorization.

```bash
# Auth0-issued: you already created the M2M application; register its client id
temper admin machine provision \
  --client-id "$TEMPER_M2M_CLIENT_ID" --label "acme-worker" \
  --owner-team acme-eng \
  --team acme-eng:member \
  --cogmap acme-roadmap
```

```bash
# Temper-issued: temper mints the client id and secret; the SECRET PRINTS ONCE
temper admin machine issue \
  --label "acme-worker" \
  --owner-team acme-eng \
  --team acme-eng:member \
  --cogmap acme-roadmap
```

Each `--team <ref>[:role]` gives the machine **team membership** (role defaults to `member`) for read
reach. Each `--cogmap <ref>[:ro]` applies a **cogmap write grant** on that map (`:ro` for read-only).

Then admit it, with the profile id the command printed:

```bash
temper admin access approve <profile_id>
```

> **This is not necessarily an operator ticket.** Minting is authorized by `is_system_admin` **or**
> ownership of the team that will own the machine — so a **team owner can register their own team's
> machine** with no admin in the loop, bounded to reach they could already confer on a human. A
> *teamless* machine (no `--owner-team`) is admin-only, because the empty owning team fails closed.
> The full rule, and what a team owner may and may not confer, is
> [standing-up-a-machine-credential](../playbooks/standing-up-a-machine-credential.md).

### Assert it at boot, not on the first write

```ruby
# Fail loudly at boot rather than discovering the wall on the first job
client = Temper::Client.new(credentials: TEMPER_M2M)
client.whoami         # an unregistered client id raises Unauthorized here
client.contexts.list  # a gated read: an unapproved machine raises SystemAccessRequired here
```

`whoami` reads the profile, which is not gated, so it succeeds for a registered machine that is not
yet approved; it catches only an **unregistered** client, as `Unauthorized` naming the client id.
The gated read catches the second wall: `SystemAccessRequired`, whose `#refusal` says why (`Denied`
for a machine never approved, `Revoked` for one whose admission was withdrawn). Both come from the
server's error envelope — you get the diagnosis, not a bare 4xx.

## Rotation — two different operations

These are **not** the same thing and conflating them will cost you your authorship history.

| | `rotate-secret` | `rebind` |
|---|---|---|
| **What changes** | the **secret** — same `client_id` | a **new `client_id`**, same agent profile |
| **For** | a temper-issued (`tmpr_`) credential | rotating the external **IdP application** behind an Auth0 machine |
| **Who may run it** | admin, or owner of the machine's team | **system admin only** |
| **Downtime** | none — a **grace window** (default 24h) keeps the previous secret valid | none if you pass `--no-revoke-old` for an overlap |
| **What you redeploy with** | the new `TEMPER_M2M_CLIENT_SECRET` | a new `client_id` *and* secret |

```bash
# Roll a temper-issued secret; the old one stays valid for an hour while you redeploy
temper admin machine rotate-secret <machine-id> --grace 3600
```

The grace window is what makes this a non-event for a running fleet: mint the new secret, redeploy the
app with it in the environment, and the old secret expires under you with nothing dropped. At most two
secrets are ever live at once.

Rotating an **Auth0 secret** needs no Temper action at all — the `client_id` is unchanged, so
authorship history is continuous and Temper never saw the secret. Only rotating the Auth0
**application** (a genuinely new `client_id`) needs `rebind`, which transplants the existing agent
profile's identity — and its full accumulated reach — onto the new id. That inherited reach can exceed
a team owner's own authority, which is why `rebind` alone keeps the system-admin bar.

## Fork safety

The connection holds sockets. Clear the memo in every forked worker:

```ruby
# config/puma.rb
on_worker_boot { Temper.reset_connection! }

# config/initializers/sidekiq.rb
Sidekiq.configure_server { |_| Temper.reset_connection! }
```

Strictly speaking the sockets are already safe: `connection_pool` (>= 2.4, which
`net-http-persistent` pools through) drops pooled connections from a `Process._fork` hook, and the
gem's suite **measures** it — a forked child that skips the reset still causes a fresh TCP accept on a
keep-alive server. The hooks above clear *this gem's* memoized client rather than relying on a
transitive dependency's default. Keep them.

## Addressing, and what the SDK will not do

Resources are addressed by **ref**: a bare UUID, or the decorated `sluggify(title)-<uuid>` form.
Resolution is **trailing-UUID-only**, so a stale slug half is harmless and there is no by-slug lookup.

```ruby
# Identical — the slug half is parsed off and ignored
client.resources.show('incident-postmortem-0190c3a1-7b2e-7c44-9d10-5e6f7a8b9c0d')
client.resources.show('0190c3a1-7b2e-7c44-9d10-5e6f7a8b9c0d')
```

`Temper.parse_ref` is available directly and never touches the network. Unparseable input raises
before a request is made — no fuzzy matching, never a guess.

**Bulk cogmap reconcile is deliberately absent.** `PUT /api/cognitive-maps/{id}` takes a pre-embedded
desired-state manifest whose `chunks_packed` is a required, client-computed 768-dimension BGE
embedding carried verbatim, with no server-side fallback. Ruby has no embedder, so that path is
physically out of reach — it is a CLI operator's job, not a Rails request's. Incremental authoring
(`cognitive_maps.author`, `assert_relationship`, `set_facet`) is fully supported, and on every one of
those paths **the server chunks and embeds for you**.

## Pagination

`resources.list` passes its keyword filters straight to the generated operation, so `limit:` and
`offset:` page it (`contexts.list` is not paged; it answers every visible context). A resource list
answers with `total` (every row the
filters admit), `returned` and `truncated` (`true` while rows remain past this page):

```ruby
offset = 0
loop do
  page = client.resources.list(context_ref: '@acme/incidents', limit: 100, offset: offset)
  page.rows.each { |row| handle(row) }
  break unless page.truncated

  offset += page.returned
end
```

## Versions and the generated core

`Temper::VERSION` is the gem's own version; `Temper::CONTRACT_VERSION` is the `openapi.json`
version its core was generated against. They answer different questions and are not forced to
agree.

`lib/temper/generated/**` is emitted from the repository's `openapi.json`, itself emitted from the
API's router, by a pinned `openapi-generator`, and committed, so installing or testing the gem needs
neither Docker nor a JVM. It is never hand-edited, and CI fails when the committed core drifts from
the contract. The skin beside it (`Temper::Client`, the credentials, the error tree, `Act`, the
resource, context, cognitive-map and graph wrappers) is hand-written.

## See also

- [Client SDKs](./README.md) — every published client, with its registry name and install line.

- [Machine credentials](../playbooks/standing-up-a-machine-credential.md) — the operator's side: who may mint a credential, how reach is contained to the minter's own authority, revocation.
- [Working with Teams](../playbooks/run-a-team.md) — the roles and ownership that a machine's reach is expressed in.
- [Building a cognitive map](../playbooks/build-a-cognitive-map.md) — what you are authoring into, and why bulk reconcile is a CLI act.
- [Self-hosting](../playbooks/self-host-temper.md) — standing up the instance whose `/oauth/token` a temper-issued credential mints against.
