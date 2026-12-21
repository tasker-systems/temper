# temper-rb

A pure-Ruby SDK for the [Temper](https://temperkb.io) knowledge-base API.

There is no native extension: one source gem, no compiler on the install box, no
platform matrix. The client core is generated from the API's `openapi.json` and
committed, so building and testing this gem needs neither Docker nor a JVM.

> **The integration how-to lives in the repo:**
> [docs/sdks/temper-rb.md](https://github.com/tasker-systems/temper/blob/main/docs/sdks/temper-rb.md).
> It covers the two callers, both machine-credential mint paths, the token
> lifecycle, attribution across the enqueue boundary, the error taxonomy, and
> going live. This README is the quickstart.

## Install

```ruby
gem 'temper-rb'
```

Ruby >= 3.1.

## Configure

```ruby
Temper.configure do |c|
  c.base_url  = ENV.fetch('TEMPER_API_URL')
  c.device_id = ENV['TEMPER_DEVICE_ID']   # optional; sets X-Temper-Device-Id
end
```

The connection is **process-global**. The **token is per call**. Constructing a
`Temper::Client` does no I/O, so build one per request if you like.

## Puma — a token the caller already holds

```ruby
client = Temper::Client.new(
  credentials: Temper::Credentials::BearerToken.new(session_token))

client.resources.create(
  title: 'Postmortem', context_ref: '@dana/incidents',
  doc_type_name: 'note', content: markdown,
  act: Temper::Act.new(confidence: :probable, reasoning: 'summarised the incident'))
```

A `BearerToken` does no I/O and **cannot refresh**: `can_refresh?` is false, so a 401
is the server's, after one request. A user's token is not the app's to re-mint.

`Temper::Act` refuses to be built with `reasoning`, `rationale`, `persona`, or
`model` unless you also give `confidence` — the server would reject it with a
400, so the gem rejects it locally instead.

## Sidekiq — a machine principal

```ruby
CREDENTIALS = Temper::Credentials::ClientCredentials.new(
  token_url:     ENV.fetch('TEMPER_M2M_TOKEN_URL'),
  client_id:     ENV.fetch('TEMPER_M2M_CLIENT_ID'),
  client_secret: ENV.fetch('TEMPER_M2M_CLIENT_SECRET'),
  audience:      ENV['TEMPER_M2M_AUDIENCE'])   # Auth0 only — omit for temper-issued
```

It caches the token until 60 seconds before its absolute expiry, mints under a
mutex (Puma threads race a cold cache), and re-mints once on a 401 — because a job
that holds a token across a long unit of work can outlive it, and
refresh-ahead-of-expiry alone does not save you there.

### Two mint paths

The token request is form-encoded on both (RFC 6749 §4). Only the config differs.

| | Auth0-issued (`temper admin machine provision`) | Temper-issued (`temper admin machine issue`) |
|---|---|---|
| `client_id` | your Auth0 M2M app's client id | minted by temper, prefixed `tmpr_` |
| `client_secret` | from Auth0 | printed **once** at `issue` |
| `token_url` | your Auth0 tenant's `/oauth/token` | **your own instance's** `/oauth/token` |
| `audience` | **required** — must equal the API's `AUTH_AUDIENCE` | **omit it** |

Temper's own authorization server mints with its server-side `AS_AUDIENCE` and
ignores a request-supplied one, so the SDK leaves `audience` off the wire entirely
rather than sending an empty string.

## Behind an egress proxy

On a host whose egress proxy attaches the credential to requests bound for the API
host, there is no token in the process to hand over. Pass
`Temper::Credentials::Ambient` instead:

```ruby
client = Temper::Client.new(credentials: Temper::Credentials::Ambient.new)
client.whoami   # identity comes from the server
```

Every request then leaves with no `Authorization` header, even inside an enclosing
`Temper.with_token`, and one passed in `header_params` is stripped in any spelling. A 401 is the server's answer about what the proxy attached, so it
comes back as `Temper::Unauthorized` untouched, with no refresh and no retry, and
nothing reads or writes a credential store. This is the CLI's `TEMPER_AUTH=ambient`;
`Temper::Client` does not read that variable, so selecting `Ambient` is the caller's
choice — directly, or by asking `Temper::Credentials.from_env` (below).

`Ambient` is the only way to send no token. `Temper.with_token` refuses anything but a
non-empty String: nothing else is a token. A strategy whose `#token` returns anything but
a non-empty String raises `ArgumentError`, and a `ClientCredentials` mint that answers
without a usable `access_token` raises `Temper::Unauthorized`, both before any request
reaches the API. A generated API class called on `Temper.api_client` with no token bound
raises `ArgumentError` (`no token bound: use Temper::Client, or wrap the call in
Temper.with_token`) before it is sent, unless the request carries its own `Authorization`
header or is `health_check`, which needs no auth. This holds on `Temper.api_client` only:
a generated class built with no argument uses the generator's own `ApiClient.default`,
which the gem never configures.

## From the environment

For a headless host whose credential arrives in environment variables, ask the gem to
read them. It is opt-in: nothing else in the gem reads the environment, and `Client`
and the credential classes are unchanged.

```ruby
resolved = Temper::Credentials.from_env          # reads ENV; pass a Hash to read that instead
Temper.configure { |c| c.device_id = resolved.device_id }   # TEMPER_DEVICE_ID, or nil
client = Temper::Client.new(credentials: resolved.credentials)
```

| Set | Resolves to |
|---|---|
| `TEMPER_AUTH=ambient` | `Temper::Credentials::Ambient` |
| `TEMPER_M2M_CLIENT_ID`, `TEMPER_M2M_CLIENT_SECRET`, `TEMPER_M2M_TOKEN_URL`, optional `TEMPER_M2M_AUDIENCE` | `Temper::Credentials::ClientCredentials` |
| `TEMPER_TOKEN` | `Temper::Credentials::BearerToken` |

Checked in that order; an empty variable counts as unset, and an empty
`TEMPER_M2M_AUDIENCE` means no audience. It raises `ArgumentError`, never returning a
missing credential, when nothing is set, when `TEMPER_AUTH` is anything but `ambient`,
when two of these claim custody at once (`ambient` beside `TEMPER_TOKEN` or any
`TEMPER_M2M_*`, or the machine set beside `TEMPER_TOKEN`), and when the machine set is
partial, naming each missing variable. No message carries a token or secret. The result
is frozen.

## Correlation across the enqueue boundary

The Puma request writes as the signed-in user; the Sidekiq job it enqueues writes
as the **machine profile**. Two authors, honestly — the machine really did make the
second write. A correlation id stitches them together in the event ledger.

```ruby
correlation = SecureRandom.uuid
PostmortemJob.perform_async(correlation)
# ...and in the worker:
act = Temper::Act.new(confidence: :probable, correlation: correlation)
```

Correlation is provenance, never authorization. Nothing gates on it, and an act
that supplies none self-roots to its own event id — so you may always omit it.

## Errors

```
Temper::Error
├─ Temper::TransientError          # let it escape → Sidekiq retries
│  ├─ RateLimited      (429, #retry_after)
│  ├─ ServerError      (5xx)
│  └─ ConnectionError  (timeout / refused)
└─ Temper::PermanentError          # rescue it → dead-letter
   ├─ Unauthorized     (401)
   ├─ Forbidden        (403)
   │  └─ SystemAccessRequired
   ├─ NotFound         (404)
   ├─ Conflict         (409)
   ├─ PreconditionFailed (412, #failed)
   └─ BadRequest       (400 / 422)
```

Every exception carries `#status`, `#code`, `#message`, and `#details`.

`PreconditionFailed` is a guarded write (`expect`, `expect.body`, `If-Match`) that found the
resource other than it expected; nothing was written. `#failed` lists each expectation that did not
hold, with `tier`, `key`, `expected` and `current` (`nil`: absent now), and `#precondition` returns
the whole payload as a generated model. It is permanent: the same request is refused again, so
re-read and decide. A claim whose `current` equals the value you wrote is your own earlier attempt
having landed, not a loss:

```ruby
rescue Temper::PreconditionFailed => e
  held = e.failed.find { |f| f.key == 'claim_id' }&.current
  held == my_claim_id ? proceed! : move_on!
```

`SystemAccessRequired` adds `#refusal` — a **typed** reason the server refused,
which is what lets a worker tell "never granted" from "granted and then revoked"
without matching on the message string:

```ruby
rescue Temper::SystemAccessRequired => e
  case e.refusal
  when Temper::Generated::Denied    then request_access!  # never granted — ask
  when Temper::Generated::Requested then wait             # asked, pending review
  when Temper::Generated::Revoked   then alert_operator!  # had it, lost it
  else log.warn("refused: #{e.refusal_kind}")             # a reason newer than this gem
  end
```

Data-bearing refusals carry their payload: an `IllegalTransition` names the `act`
it refused and the standing it refused it `from`. `#refusal` is `nil` when the
reason is one this gem was not generated against — `#refusal_kind` still returns
the name the server used, so an unfamiliar refusal is logged rather than lost.

The split is load-bearing, not decorative: Sidekiq retries a job whose exception
escapes, so a 409 classified transient would spin forever and a 503 classified
permanent would be silently dropped.

Idempotent reads are made up to three times on a 5xx or a transport failure. **Writes are
never auto-retried.** The SDK classifies; it does not decide to re-submit.

`RateLimited` (429) is raised after one request and never re-sent by the SDK, read or write:
sent again inside the server's `Retry-After`, it meets the same refusal. `#retry_after` is the
wait that answer named, in whole seconds: delay-seconds as sent, or an HTTP-date (IMF-fixdate,
RFC 850 or asctime) counted down from now (a part-second rounds up, a date already past is `0`). It
is `nil` when the answer named no wait: no header, which a 429 from in front of the API (an edge
limit, a proxy) may send, a value that is neither form, or delay-seconds over 2**53 - 1. Send the
request again no sooner than `#retry_after` seconds from now. The value is the server's, or an
intermediary's: if you sleep on it, hold it to a ceiling of your own. `#code` is
`"TOO_MANY_REQUESTS"` when the refusal is temper's own per-principal budget.

## Composition bounds raise before the request `[2026-08-28]`

`/api/query`'s contract publishes ceilings on what one composition may declare, and the
generated models enforce them in their attribute writers — which `initialize` calls — so
these raise `ArgumentError` locally rather than returning a `BadRequest` with a typed
refusal. The writers are **not** gated on `client_side_validation`, so this cannot be
switched off.

| field | ceiling |
|---|---|
| `Composition#stages` | 64 |
| `Intention#query` | 4096 |
| `IdSet#ids` | 256 |
| `ResourceFilter#doc_type` / `#tags`, `EdgeFilter#labels` | 256 |

**This is a behaviour change for code that already builds large plans**: a 300-id `IdSet`
used to construct fine and reach the server. It now raises before any HTTP call.

**The gem counts characters; the server counts bytes.** A 4096-character CJK question is
8192 bytes — it constructs cleanly here and is refused server-side as `intention_too_long`.
The skew is one-directional (a UTF-8 string is never fewer bytes than characters), so the
gem can only under-enforce, never refuse something the server would have run.

The per-stage predicate and probe caps and the aggregate embed budget
(`intention_budget_exceeded`) are deliberately not enforced here — neither is a contract
fact — and arrive as refusals.

The narrowing-string caps (256 bytes for a label, tag, `doc_type`, key, `stage`, `status` or
`owner`; 4096 for `title_contains`) are published as `maxLength` on the scalar fields, which the
generated models check as characters. The server counts JSON-escaped bytes, so a string of
multi-byte or control characters can pass here and still be refused as
`filter_string_too_long`. The property-predicate value bounds (16384 bytes and 256 nested elements
per `contains` value, `compare` bound or facet value; 524288 bytes across one composition) have
no JSON Schema keyword, so they arrive only as `property_value_too_large` and
`property_value_budget_exceeded`. Nor does the composition's caller-text budget: 786432 bytes of
narrowing strings, facet and predicate values and questions, counted as the most expansive
per-character encoder would send them, refused as `text_budget_exceeded`.


## Going live

Authentication is not authorization. A valid M2M token does **not** get you in on
its own: temper keeps a registration allowlist, so your `client_id` must be
registered before your first call. An unregistered (or revoked) client
authenticates cleanly at its issuer and is then rejected with a terminal
`Unauthorized` — `client 'X' is not registered with this instance` — which the SDK
classifies as a `PermanentError` (a Sidekiq worker dead-letters it rather than
retrying). Registered, it is created `denied`, and every gated call is a
`SystemAccessRequired` 403, whatever reach it holds, until an administrator runs
`temper admin access approve <profile_id>`. Those are the two walls, in that order.

Registration and reach happen in one command, on whichever mint path you chose:

```bash
# Auth0-issued: register the M2M application you already created
temper admin machine provision \
  --client-id "$TEMPER_M2M_CLIENT_ID" --label "acme-worker" \
  --owner-team acme-eng --team acme-eng:member --cogmap <map-ref>

# Temper-issued: temper mints the client id and secret; the secret prints once
temper admin machine issue \
  --label "acme-worker" \
  --owner-team acme-eng --team acme-eng:member --cogmap <map-ref>

# Either way, admit it with the profile id the command printed
temper admin access approve <profile_id>
```

Each `--team` gives **team membership** for read reach; each `--cogmap` applies a
**cogmap write grant**. Both are repeatable — reach is plural and explicit, and is
never inferred from `--owner-team` (which records the machine's owner only).

This need not be an operator ticket: minting is authorized for a system admin **or
the owner of the team that will own the machine**, so a team owner can register
their own team's machine. A teamless machine is admin-only.

**Rotation.** `temper admin machine rotate-secret` rolls a temper-issued **secret**
(same `client_id`), keeping the previous one valid for a grace window while you
redeploy the app with the new secret. `temper admin machine rebind` is a different
operation: a **new `client_id`** bound to the same agent profile, for rotating the
Auth0 application behind a machine — and it is system-admin only. Rotating an Auth0
*secret* needs no temper action at all.

See
[docs/playbooks/standing-up-a-machine-credential.md](https://github.com/tasker-systems/temper/blob/main/docs/playbooks/standing-up-a-machine-credential.md)
for the operator's side.

Assert it worked at boot rather than discovering it on the first write:

```ruby
client = Temper::Client.new(credentials: CREDENTIALS)
client.whoami         # an unregistered client id raises Unauthorized
client.contexts.list  # a gated read: an unapproved machine raises SystemAccessRequired
```

`whoami` reads the profile, which is not gated, so it catches only an unregistered
client. The gated read catches an unapproved one, and `#refusal` says why (`Denied`,
`Revoked`, …).

## Forking

The connection holds sockets. Call `Temper.reset_connection!` in a forked worker:

```ruby
# config/puma.rb
on_worker_boot { Temper.reset_connection! }

# config/initializers/sidekiq.rb
Sidekiq.configure_server { |_| Temper.reset_connection! }
```

Strictly speaking the sockets are already safe: `connection_pool` (>= 2.4, which
`net-http-persistent` pools through) drops them from a `Process._fork` hook, and
this gem's test suite proves a forked child opens its own socket. The hooks above
clear *this gem's* memoized client rather than relying on a transitive
dependency's default. Keep them.

## Addressing

Resources are addressed by **ref**: a bare UUID, or the decorated
`sluggify(title)-<uuid>` form. Resolution is trailing-UUID-only, so a stale slug
half is harmless.

```ruby
client.resources.show('incident-postmortem-0190c3a1-7b2e-7c44-9d10-5e6f7a8b9c0d')
client.resources.show('0190c3a1-7b2e-7c44-9d10-5e6f7a8b9c0d')  # identical
```

`Temper.parse_ref` is available directly, and never touches the network.

## Cognitive maps

The SDK authors into a map incrementally — `cognitive_maps.author` (ingest with
`home_cogmap_id`), `assert_relationship`, and `set_facet` — all paths where the
server chunks and embeds for you.

**Bulk reconcile is not exposed.** `PUT /api/cognitive-maps/{id}` takes a
pre-embedded desired-state manifest: its `chunks_packed` is a required,
client-computed 768-dimension BGE embedding, carried verbatim with no server-side
fallback. Ruby has no embedder, so that path is physically out of reach. It is a
CLI operator's job, not a Rails request's. If you truly need it, reach
`Temper::Generated::CognitiveMapsApi#reconcile` inside `client.call { |api| ... }`, which
binds the client's credential, and pack the chunks yourself.

## Versioning

`Temper::VERSION` is the gem's own SemVer. `Temper::CONTRACT_VERSION` names the
`openapi.json` it was generated against. They answer different questions and are
not forced to agree.

## Development

```bash
bundle install
bundle exec rake          # rubocop + rspec
bundle exec rake generate # regenerate lib/temper/generated/** (needs Docker)
bundle exec rake drift    # fail if the committed core drifts from the contract
```

`rake generate` is the only writer of `lib/temper/generated/**`. Never hand-edit
that tree; the hand-written skin lives beside it, in `lib/temper/*.rb`.

## License

MIT.
