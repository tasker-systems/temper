> This is the **@temper mention agent** — an Eve agent that answers Slack app mentions.
> It is a workspace-isolated Eve project; run tooling from THIS directory, not the repo root
> (`cd packages/agent-workflows/mention && npm install`). A root `npm install` inherits the root's
> bun overrides and fails. It is deliberately NOT a member of the root `workspaces` array.

**Scope:** the inbound pipe, the account link, and a **read-only** turn under the mentioning
human's own identity. A linked user with a usable credential now gets a model turn whose tools
reach temper **as them** — never as a machine, and never as anyone else. Writes are out of scope
(see the allow-list below).

**Every mention costs two signed calls, and the second one decides.** First
`POST /internal/slack/link-state` asks *what to say to this person*; then, on the `linked` arm
only, `POST /internal/slack/mint` asks for that person's access token. The four outcomes:

| link-state | mint | Result |
| ---------- | ---- | ------ |
| `unlinked` | not called | ephemeral authorize-URL prompt, **drop** |
| `linked` | `token` | **dispatch** — `return { auth }` |
| `linked` | `refused` / `not_vaulted` | ephemeral "no working stored credential, retrying won't fix it, reconnect here: `<authorize_url>`", **drop** — includes an **expired** grant (below) |
| `linked` | `refused` / `standing` | ephemeral "an admin has to approve your access" — **never** re-link, **drop** |
| `linked` | `refused` / `not_linked` | ephemeral "mention me again for a fresh link" (the link vanished mid-mention), **drop** |

> **The mint's refusal is TYPED, and the remedy splits on it.** `MintOutcome` is two arms
> (`token` / `refused`), with the refusal carrying `reason` (`not_linked` / `not_vaulted` /
> `standing`) and, under `standing`, the `kind` of the `temper_principal::Refusal`. Three nested
> tags — `status`, `reason`, `kind` — distinct on purpose so they nest without collision.
>
> **Re-linking fixes `not_vaulted` and NOTHING else.** Every `standing` refusal is an admin
> decision; re-linking cannot move principal standing, so offering it there is a loop with no
> exit. The former flat `revoked` arm offered exactly that to everyone, which is the false remedy
> the linked-identity state machine (PR #522) exists to end. `standingReply`
> (`agent/lib/identity.ts`) is the one place the six admit-reachable kinds collapse onto three
> remedies: admin-decides (`denied` / `no_standing` / `revoked` / `deactivated`), wait
> (`requested`), and our-bug (`unrecognized_standing`, which also logs the raw value).
>
> **The refusal arrives as `SlackMintRefusal`, which carries the remedy where there is one.** The
> mint's `not_vaulted` arm holds `authorize_url`, a fresh single-use re-link URL that temper issues
> only after it has itself decided the grant is missing or dead. `not_linked` and `standing` carry
> no URL, so there is nothing to offer there. `SlackMintRefusal` (and the `Refusal` it embeds) is
> **generated** into `agent/generated/` by ts-rs and drift-gated (`check-ts-rs-drift.sh`); never
> hand-edit it. The `{ status }` envelope around it (`MintOutcome` in `agent/lib/mint.ts`) and the
> whole `LinkState` union are still hand-mirrored, so a `never` binding at each switch plus the
> runtime body checks are what notice a new Rust arm there.

**An expired grant is `not_vaulted`, not an error.** The vaulted refresh token has a lifetime at
the IdP (Auth0's inactivity/absolute expiry; the AS's `AS_REFRESH_TTL_SECONDS`), so a user who goes
long enough between mentions comes back to a dead grant. The server recognises the IdP's
`invalid_grant` refusal (`oauth_client::refresh_grant` → `RefreshOutcome::GrantRejected`) and
answers `refused` / `not_vaulted` — whose reply is the true one: retrying won't fix it, reconnect
here. The reply carries the re-link URL, so the user recovers from Slack alone, with no temper CLI.
A grant temper cannot open is `not_vaulted` only when the vault can tell a re-link is the remedy:
the grant was sealed under a key the operator **retired** (`SLACK_VAULT_RETIRED_KEY_FINGERPRINTS`),
or it fails under the very key that sealed it (a tampered row, logged at error). Sealed under any
other key is a **500**, so this agent shows its generic "try again" line. That is deliberate:
it is what a wrong `SLACK_VAULT_ENC_KEY` looks like, and restoring the key heals every grant, while
offering a re-link would overwrite them. Each vault row records its sealing key's fingerprint
(`key_fingerprint`), and the mint decides on that (`slack_grant_vault_service.rs`, `Unopenable`).
Do not "fix" the 500 in the agent by offering a re-link on it.
Before that it surfaced as a **401 from the mint**, which `requestMintedToken` throws on, which lands
in the channel's catch-all "try again in a moment" — a retry that could never succeed. The vault row
is **kept**, not deleted: Auth0 answers `invalid_grant` for a misconfigured client, so deleting would
make a config slip permanent and leave a possibly-live grant unrevocable. (The temper AS answers a
store failure during rotation with a 503 `temporarily_unavailable`, which takes the 5xx path below.)
Any *other* IdP refusal (`invalid_client`, `unauthorized_client`, a 5xx) is still a 401, as are a
signature/secret mismatch and `slack link disabled` — temper-api's log names which (the refusal's
`error` code is logged when it is a known RFC 6749 code).

**The mint is PRE-FLIGHTED in `onAppMention`, deliberately.** The connection's `getToken` mints
too, so a successful turn mints twice — that is cheap on purpose: the server hands back the
**cached** access token without touching the refresh token whenever it outlives a 5-minute skew
(`slack_grant_vault_service.rs`, `mint_access_token`), so the second mint is a row read, never a
second spend of the grant. What the pre-flight buys is the distinct replies. If the first
mint failure happened inside `getToken` it would be a **failed turn**, routed to the `turn.settled`
handler, which says one deliberately detail-free sentence — collapsing "you were never vaulted",
"an admin hasn't approved you" and "the network hiccuped" into a single generic error, when only
the last is worth retrying. Do not move the mint into `getToken` alone.

**The failure replies must stay distinct**, and `tests/identity.test.ts` +
`tests/slack-dispatch.test.ts` assert it. Unlinked and every mint refusal must be different
strings. Exactly two may carry a URL, each the one temper issued for it: unlinked (link-state's
`authorize_url`) and `not_vaulted` (the mint's). A URL in any other reply is invented.

**Only `not_vaulted` may offer re-linking**, and it offers the URL itself rather than a detour
through `temper slack disconnect`. A standing refusal offers the admin instead, and
`offers re-link ONLY where re-linking is the actual remedy` (`tests/identity.test.ts`) fails if
that leaks back. The one other reply that says "mention me again" is the `not_linked` race — and
there it is correct, because the user genuinely IS unlinked by then.

> **Handing an already-LINKED user a link URL is safe because the callback never rebinds.**
> Completing the re-link URL under the same login re-stamps the link and `store_grant` replaces the
> dead grant. Completing it under any other login is refused (`link_slack_principal`) before
> anything is vaulted, so a stolen re-link URL cannot move the principal. The e2e tests
> `a_dead_grant_mints_a_relink_url_that_restores_minting` and
> `a_stolen_relink_url_cannot_move_the_principal` pin both halves. A re-link overwrites the stored
> grant, which may still be live. In AS mode the confirmation revokes it first
> (`revoke_superseded_grant`, pinned by `an_as_mode_relink_revokes_the_superseded_refresh_token`).
> In ExternalIdp mode it is left alone, because Auth0 can revoke the replacement along with it.

**The URL leads to a question, not to a link.** After the sign-in, temper-api shows a page naming the
Slack account and the temper profile, and connects them only when the person presses Connect there
(`crates/temper-api/src/handlers/slack_link.rs`). temper-api holds no Slack credential, so the names on
that page come from here: `lookupNames` (`agent/lib/names.ts`) reads them with `users.info` and
`auth.test`, and both signed calls carry them as optional fields, with whether the user is from another workspace.
It is best effort, and kept per instance so that a user's later mentions wait for nothing. A missing scope,
an error or a slow answer leaves a name out, and the page shows the principal id either way. The two
sides deploy separately, in either order. Do not switch this to eve's `messageContext.users`: that
puts the names into the model's context.

**The endpoint answers "what do I say?", never "mint me a URL".** Asking for a URL unconditionally —
which is what the first cut did — re-prompted an already-linked user to link again on **every**
mention, forever, and minted a junk `kb_slack_link_intents` row each time. `agent/lib/link.ts`
returns a `LinkState` discriminated union mirroring the Rust `SlackLinkStateResponse`
(`#[serde(tag = "status")]`); `agent/channels/slack.ts` branches on `status`. Only the `unlinked`
arm costs a write. If you find yourself adding a nullable field to that union, you are rebuilding
the bug: the two arms carry disjoint data on purpose. The mint's `not_vaulted` refusal is the one
other place a URL (and an intent row) is minted, and only after the mint has decided the grant is
unusable. It is reached on that arm alone: a user whose grant works never gets one. The rare
`getToken` race (a grant that died between pre-flight and tool call) also mints one, and that URL
is discarded, never logged.

**Every non-dispatching arm delivers a channel-root ephemeral, and then drops.** The unlinked and
`not_vaulted` messages each carry a credential and must never reach a public channel; the other
broken-credential messages name the user's handle and their account state, which is nobody else's
business. The
dispatching arm sends no ephemeral of its own — the model's answer *is* the reply, delivered by
the `content.completed` override, which is ephemeral for the stronger reason that it was produced
under that human's full temper reach. In all of it: no task numbers, no dates, no internal plans
in user-facing copy.

> **Deliver via `ctx.slack.request("chat.postEphemeral", { channel, user, text })`, NOT
> `ctx.thread.postEphemeral`.** The thread helper inherits the mention's `thread_ts`, so the
> ephemeral lands in a thread the user isn't viewing — invisible, no badge, indistinguishable from a
> dropped mention (this cost a live debugging session). The raw request also returns `{ ok, error }`
> instead of throwing on `ok:false`, so a delivery failure surfaces (a public, credential-free error
> line) instead of being swallowed by eve's dispatcher. Do not "simplify" it back.

**The invariant is exactly ONE `thread.post`, not zero.** It lives at the end of
`deliverEphemeral` (`agent/lib/ephemeral.ts`) and fires only when `chat.postEphemeral` itself
returned `ok:false`. It carries `ephemeralFailureNotice(error)` — **Slack's own error code and
nothing else**: never the undelivered reply, never a URL, never anything derived from the caller's
reach. It is public on purpose, because silence was the one outcome worth refusing. Any *other*
`thread.post` in this agent is a bug. (This page previously claimed "zero", which was false; a
wrong invariant is a maintenance hazard, because the next person greps for it, finds the one real
call, and cannot tell a deliberate exception from a regression.)

**Public sinks are not only `thread.post` — the thread status (`thread.startTyping`) is one too.**
Since eve's v27 session events (adopted here at eve 0.91), eve's Slack defaults put model-derived
text in the status from five handlers: `content.delta` and `content.completed` (the running and
finished **reasoning**), `call.requested` (`state.pendingToolCallMessage` — the model's own mid-turn
narration — or the call's label), and `call.progress` / `call.settled` (the call's label, which is
built from its input). `agent/lib/events.ts` overrides each with the constant `WORKING_STATUS` or
nothing, and nothing writes `pendingToolCallMessage` — populating it would feed an un-overridden
public sink. The `thread.post` sinks are overridden too: the `reply` text part of
`content.completed` (the answer), a failed `turn.settled` / `session.ended` (whose defaults quote the
error), and a non-sign-in `interaction.opened` (eve's default posts approval/question cards). A
`content.completed` text part in any phase but `reply` is narration and delivers nothing, the same
fail-closed test eve's default applies.

The overrides are a Slack **renderer** (`ephemeralRenderer`, passed as `slackChannel({ renderers
})`): each handler replaces the default by never calling `next`. Two call it. A **sign-in**'s
`interaction.opened` does, because eve narrows its context to private delivery and its default
delivers the challenge ephemerally. `turn.settled` does, with the failure removed, because only
eve's default stops the timer that re-posts the thread status and closes the Slack agent session.
The renderer also no-ops `received` (no `Thinking...` status while `onAppMention` decides) and
returns no `taskCard` (eve would post a public task card), both to keep what 0.18 rendered.
`turn.started`, `turn.paused`, `model.started`, `model.settled`, `call.started`, `delivery.settled`,
`response.admitted`, `response.settled` and `interaction.settled` are left as eve's defaults, each
verified content-free (`model.started` only because no override writes `threadStatus` or task
results — see `events.ts`). `tests/events.test.ts` derives all of this from eve's real
`defaultEvents` and `defaultInteractionEvents` **at runtime**, so an eve upgrade that ADDS a default
handler fails the test instead of silently installing a new sink.

**DMs are explicitly refused.** `agent/channels/slack.ts` supplies `onDirectMessage: async () =>
null`. This is load-bearing: eve resolves `onDirectMessage ?? onMessage ?? defaultOnMessage`, and the
default **dispatches unconditionally** — no `decideIdentity`, no `principalType === "user"` gate,
no link-state, no mint pre-flight. Leaving the key absent inherits that. `message.im` is currently
commented out in `slack-app-manifest.yml`'s phase-2 block, but `im:history` is already a live
scope, so it is three uncommented lines away. **Enabling `message.im` requires wiring the identity
pipeline into that handler first.**

**Message edits are explicitly dropped.** `agent/channels/slack.ts` supplies `onMessageEdited:
async () => null`. Without it, eve hands an edit in a thread with a session to the hook a new
message of the same kind reaches — an edit that mentions the bot goes to `onAppMention`, which asks
link-state, pre-flights the mint, and dispatches or prompts again. `onMessageEdited` decides every
edit in place of `onAppMention`, `onMessage` and `onDirectMessage`, so this one key covers all of
them; a `ctx.edit` check inside `onAppMention` would cover only that hook. Edits need the
`message.*` subscriptions. The manifest's `event_subscriptions` block is wholly commented out, so
it does not show what the live app receives, and Vercel Connect's defaults include `message.*`.
`tests/slack-dispatch.test.ts` drives an edit through eve's real `defaultOnMessageEdited` fallback,
so it fails if the key is removed.

## The reply is Slack `mrkdwn`, and it cites with in-app links

The turn's answer is delivered verbatim as the `text` of `chat.postEphemeral`
(`lib/ephemeral.ts`), which Slack renders as **`mrkdwn`** — *not* standard Markdown. So the model
must emit `mrkdwn` directly: `*bold*` not `**bold**`, `<url|label>` not `[label](url)`, `• ` bullets,
no `#` headings. Those rules, plus the discipline to **cite every claim as a clickable link**, live in
the always-on `agent/instructions.md`. This is guidance for the *output*, orthogonal to the whole
inbound-identity pipe above.

**The site URL is injected at runtime, never committed.** A citation links a resource at
`{BASE}/vault/r/{ref}` — the web app's `(app)/vault/r/[ident]` route, which takes a bare UUID or the
decorated `slug-<uuid>` `ref` verbatim (its `parseRef` keeps only the trailing UUID). `{BASE}` is the
deployment's own site URL (temperkb.io for the community app, the customer's host when self-hosted),
so it **cannot** be baked into the committed prompt. `agent/instructions/citations.ts` is a
`defineDynamic` instructions resolver that binds `{BASE}` from `TEMPER_API_URL` before each model call
(pure shaping in `agent/lib/citation-link.ts`, unit-tested in `tests/citation-link.test.ts`).

> **`agent/instructions/` is a DISCOVERY directory too**, the third after `channels/` and
> `connections/`. A root `agent/instructions.md` and the directory **coexist** — the root text comes
> first, then the sorted directory entries — so the static rules that reference `{BASE}` are followed
> by the dynamic line that binds it. Dynamic, not build-time `instructions.ts`: eve captures an
> `instructions.ts` at `eve build` (where CI has no `TEMPER_API_URL`), whereas a `defineDynamic`
> resolver reads the deployed function's own env, matching this agent's "read every deployment
> variable at request time" rule. The env read is INSIDE the resolver function, so `eve build`
> discovery does not require `TEMPER_API_URL` present. An unset base degrades to a link-less "cite by
> title, never invent a URL" instruction rather than emitting a broken host.

## The `temper` connection (`agent/connections/temper.ts`)

Registered by **filesystem convention** — there is no manifest to edit. The filename gives the
connection its name and its tools become `temper__*`.

> **`agent/channels/` and `agent/connections/` are DISCOVERY directories, not folders.** Every
> module in them is loaded by `eve build` and required to export the matching shape. A helper
> module parked next to `channels/slack.ts` because that is where its callers live fails the build
> with *"Expected the channel export `default` from `channels/…` to match the public eve shape"*.
> Helpers go in `agent/lib/`. This cost a red CI run: `events.ts` (the ephemeral event overrides)
> was authored into `channels/` and had to move.
>
> **`npm test` and `npm run typecheck` are both blind to this** — discovery happens only at build.
> Run **`npm run build`** before pushing, and note it needs `TEMPER_MCP_URL` set to *something*
> (`connections/temper.ts` resolves it at module load, so a missing value fails the build rather
> than the first user turn — deliberate, and the same as the steward). CI supplies a reserved
> `.invalid` host for exactly this.

**`principalType: "user"`, and that is the whole point.** The steward is app-scoped and speaks as a
machine; this agent speaks as whoever mentioned it, under exactly their reach. eve keys the token
cache on `user:${issuer}:${id}` so concurrent users never share tokens — which is why
`getTemperToken` memoizes **nothing**. Do not copy the steward's `mintM2mToken`: it memoizes a
process-wide singleton, which under per-user tokens is a cross-user credential leak.

A user-scoped connection also **fails fast** (`reason: "principal_required"`, non-retryable) when a
session has no authenticated user principal. So the connection and the dispatch are one change, not
two: a connection with nothing dispatching to it is broken, not dormant.

**The tool allow-list is READ-ONLY and it is the enforcement point.** Nine names, the read half of
the steward's twenty-four, in `TEMPER_READ_TOOLS` (`agent/lib/mcp-auth.ts`). Writes are not merely
unimplemented — a read-only context member can currently create a resource in that context, so a
write tool here would exercise that bug under a real human's whole reach. Tools left out for
*uncertainty* rather than for being known writes are named in that constant's doc comment; the rule
is that "probably a read" is not a reason to grant. Two tests guard it: an exact-list assertion, and
a mutating-name-family scan that keeps biting even if someone "fixes" the first by pasting the new
value.

**`getToken` fails closed.** Every `refused` arm throws `ConnectionAuthorizationFailedError`
with `retryable: false` — **not** `ConnectionAuthorizationRequiredError`, which would tell eve to
run an authorization flow and open a sign-in (`interaction.opened`, kind `sign-in`), whose default
handler posts a framework-owned **public** status line (known constraint 1 below). There is
no interactive flow to run: re-linking and admin approval both happen out of band. In practice the
pre-flight means this path only fires for a grant that stopped being mintable *between* the
pre-flight and the tool call — it must still fail closed rather than call the MCP server with no
credential. The thrown `reason` carries the refusal (`standing:denied`, not a flat `revoked`), so
the distinction survives into the log even though the user-facing remedy is grouped.

## eve inbound identity contract (verified against eve@0.18.1; re-verified against eve@0.73.0 and eve@0.91.0)

Verified by reading the installed package, not the docs:
`node_modules/eve/dist/src/channels/slack/auth.js` (`buildSlackAuthContext`),
`slackChannel.d.ts`, and `defaults.d.ts`. Re-verify against the package on any eve upgrade.

`defaultSlackAuth(message, ctx)` returns `SessionAuthContext | null` — **null when the message has
no author**. The context's real shape:

```ts
{
  attributes: Readonly<Record<string, string | readonly string[]>>;
  authenticator: string;   // "slack-webhook" for this channel
  issuer?: string;
  principalId: string;
  principalType: string;
  subject?: string;
}
```

### principalId has FOUR shapes — treat it as OPAQUE

`teamId` is nullable and bots carry an extra segment, so the segment count varies from **2 to 4**:

| teamId | author | `principalId`             | `principalType` |
| ------ | ------ | ------------------------- | --------------- |
| yes    | human  | `slack:<team>:<user>`     | `user`          |
| yes    | bot    | `slack:<team>:bot:<user>` | `service`       |
| no     | human  | `slack:<user>`            | `user`          |
| no     | bot    | `slack:bot:<user>`        | `service`       |

**Never parse it into segments.** A `split(":")` + index parse is wrong for at least one shape: it
throws on the short one, or silently mis-keys a user by reading `<user>` out of the `<team>` slot.
Store it whole, compare it whole, log it whole. `agent/lib/identity.ts` is the only module that
touches identity, and it is pure so the forks are testable without Slack (`tests/identity.test.ts`).
The decomposed parts are already on `attributes` (`user_id`, `team_id`) for anyone who needs them —
which is why parsing is never necessary.

### Other verified facts

- **`issuer`** = `slack:<team>` when teamId is present, else the bare string `slack`.
- **Since eve 0.7x `<team>` is the INSTALLATION team when eve knows it** (`installationTeamId ||
  teamId` in `buildSlackAuthContext`), in both `principalId` and `issuer`; `attributes.team_id` is
  still the message's team. For a single-workspace install the two are the same id. Where they can
  differ (Enterprise Grid, Slack Connect channels) a principal minted before the upgrade and one
  minted after would not match.
- **Neither `<team>` nor `attributes.team_id` is the asking user's own workspace.** That is the raw
  event's `user_team`, or `team_id` from `users.info`. `agent/lib/names.ts` compares it with the
  installation's and sends temper the answer, or nothing when it cannot tell.
- **`subject` is NEVER set** by this channel. Do not read it.
- **DO NOT KEY ON EMAIL.** Attributes the Slack channel sets are exactly: `author_type`,
  `channel_id`, `thread_ts`, `user_id`, plus optional `user_name`, `full_name`, `team_id`, and —
  since eve 0.91 — `email`, set only when Slack's user lookup returns one (it needs the
  `users:read.email` scope, which `slack-app-manifest.yml` does not request; its `users:read` returns
  no email). It is a profile field
  the workspace controls, not a verified identity, so any temper account link keys off the opaque
  `principalId`. Nothing in this agent reads `email`; keep it that way.
- **Reject non-humans.** `principalType !== "user"` must not dispatch; bots surface as `"service"`.
  The gate is written `=== "user"` (not `!== "service"`) so a principalType eve adds later is
  refused by default rather than admitted by accident.
- **Route:** `POST /eve/v1/slack` (override via `slackChannel({ route })`). **HTTP only — Socket
  Mode is NOT supported.** The same route serves interactivity callbacks.
- **`onAppMention`** returns `{ auth }` to dispatch or `null` to drop. Thrown errors are caught and
  logged by eve and the mention is dropped — wrap best-effort side effects in try/catch.
- **`ctx`** is pre-dispatch: `{ thread, slack }`, and **`state` is ABSENT** (it only exists on the
  hydrated `SlackEventContext` handed to `events[...]` handlers). `ctx.thread` owns `post`,
  `postEphemeral`, `startTyping`, `refresh`, `recentMessages`, `mentionUser`; `ctx.slack` owns
  `channelId`, `threadTs`, `teamId`, `request`, `uploadFiles`.
- Supplying `onAppMention` **replaces** eve's default auth derivation. The `"Thinking..."` status
  is no longer part of it: since eve 0.7x it is the renderer chain's `received`, which
  `ephemeralRenderer` replaces with a no-op.

## Known constraints for later tasks

1. **A sign-in challenge must be private.** A renderer's `interaction.opened` handler for a
   `sign-in` gets `SlackAuthorizationEventContext` — only `postEphemeral`, `postDirectMessage`, and `state`. There
   is deliberately **no public `post`** and no raw `slack.request` escape hatch, because the
   sign-in challenge is a credential: anyone who completes it binds their identity to the session's
   connection. An override can change the words, not the audience. So T2's account-link challenge
   has to be ephemeral or DM. (`postDirectMessage` needs the `im:write` scope — already in the
   manifest.) eve's *default* handler additionally posts a public link-free status and edits it on
   `interaction.settled`; that public post is framework-owned. (A handler that skips `next` would
   suppress it, at the cost of delivering the challenge itself and losing the edit-in-place.)
2. **ONE DEPLOYMENT SERVES ONE SLACK WORKSPACE.** This is a hard ceiling, not a convention, and it
   is the single most important fact on this page. Verified end-to-end in eve@0.18.1 +
   `@vercel/connect@0.2.2`:

   - `SlackBotToken = string | (() => Promise<string> | string)` — the function form takes **no
     arguments**. Terminal call is `await e()` (`eve/dist/src/compiled/@chat-adapter/slack/api.js`).
     There is no seam through which a team id could arrive.
   - Slack bot tokens are **app-scoped**: one token per workspace install, shared by every user in
     it. `connectSlackCredentials` pins `subject: { type: "app" }` and says so.
   - `connectSlackCredentials(connector, params)` closes over `params` at **module load**:
     `botToken: () => getToken(connector, { ...params, subject: { type: "app" } }, options)`.
     `getToken` POSTs `https://api.vercel.com/v1/connect/token/<connector>` with exactly those
     construction-time params; the ambient auth is the deployment's Vercel OIDC token, which
     identifies the **deployment**, never the Slack workspace.
   - Its cache key is `JSON.stringify({connector, ...params})` — **request-invariant**. Every request
     in a deployment shares one entry. That alone proves single-install intent.
   - `@vercel/connect` contains **zero** `AsyncLocalStorage` / ambient request context.
   - eve **does** parse `team_id` off the inbound webhook and hands it to `buildSlackBinding`, but it
     is used only for `slack.teamId` and session `state` — **never routed toward the token**.

   **So `installationId` is not a tenancy knob.** It means *"if your connector holds several
   installs, name which one THIS DEPLOYMENT uses."* The docstring's "invoked once per inbound
   webhook … multi-workspace tenancy handled server-side" conflates **rotation** (a fresh token for a
   *fixed* install — which is real) with **tenancy** (which is not reachable this way).

   **The capability exists one layer down and is unwired.** eve vendors a `SlackAdapter`
   (`dist/src/compiled/@chat-adapter/slack/index.js`) with genuine multi-workspace machinery —
   `installationProvider` (docstring: *"for multi-workspace apps using external token management
   (e.g. Vercel Connect)"*), `withBotToken`, `setInstallation`, `tokenClientCache`, and an
   `AsyncLocalStorage`. **`slackChannel` never imports it** — it takes only the stateless primitives
   from `.../slack/api.js`, whose options are `{ apiUrl?, fetch?, token }` with no context. Different
   module; no shared state.

   Consequence for the two deployment stories:

   | | Slack app | Credentials | Works today? |
   | --- | --- | --- | --- |
   | **Self-hosted** | one per customer workspace, request_url = their host | their own signing secret + bot token | **Yes.** One app : one workspace : one temper. Raw env is the *correct* choice here, not a compromise. |
   | **temperkb.io community** (one public @temper any workspace installs) | one app, request_url = temperkb.io | per-workspace token minted at OAuth install | **No.** Structurally impossible via `SLACK_BOT_TOKEN` *or* `connectSlackCredentials`. |

   Known options for the community case, none free: (a) one deployment per workspace — works
   unchanged, does not scale to a public app; (b) hand-roll the thunk — supply the ambient context
   eve doesn't, parsing `team_id` off the inbound body into your own ALS and calling `getToken` with
   a per-request `installationId`. `getToken` is exported and per-install cache keys fall out for
   free, **but ALS does not survive an await boundary crossed by the workflow runtime**, and
   `slackChannel.js` dispatches under `waitUntil(...)` — unverified and worth its own spike before
   committing; (c) upstream: have `slackChannel` route through `SlackAdapter`'s
   `installationProvider`, which is already built for exactly this.

3. **Credentials: Connect is the eventual path.** T1 uses the raw env fallback
   (`SLACK_BOT_TOKEN` + `SLACK_SIGNING_SECRET`) so the app is reproducible from the committed
   `slack-app-manifest.yml` and needs no feature-flagged Vercel CLI. eve's documented default is
   Vercel Connect — `connectSlackCredentials("slack/<uid>")` from `@vercel/connect/eve`, returning
   `{ botToken, webhookVerifier }`, which moves token rotation, multi-workspace tenancy, and
   webhook verification out of our code. Switching means adding the `@vercel/connect` dep, passing
   `credentials:`, and provisioning the trigger destination at `/eve/v1/slack`
   (`vercel connect attach <uid> --triggers --trigger-path /eve/v1/slack`, behind
   `FF_CONNECT_ENABLED=1`). See `node_modules/eve/docs/channels/slack.mdx`.

   > **This path is now BLOCKED, and the blocker is identity, not effort.** **Do not add
   > `@vercel/connect` as a dependency of this agent.** The `temper` connection passes
   > `principal.id` straight to the mint route with no translation, and that is only correct on one
   > of two branches in `resolveConnectionPrincipal`
   > (`eve/dist/src/runtime/connections/principal.js`):
   >
   > ```js
   > return i.vercelConnect!==void 0 && isVercelDevelopmentUser(o)
   >   ? {attributes:o.attributes, id:o.subject??o.principalId, type:`user`}
   >   : {attributes:o.attributes, id:o.principalId, issuer:o.issuer??o.authenticator, type:`user`}
   > ```
   >
   > On the **non-Connect** branch `principal.id` IS the `SessionAuthContext.principalId` — the
   > same `slack:<team>:<user>` string that link-state and the grant vault are keyed on. The
   > `vercelConnect` marker, which `connect()` stamps onto the auth definition, activates the
   > **first** branch and its `o.subject ?? o.principalId`. Adding the dep to get Connect-managed
   > *Slack* credentials would therefore change which string authenticates as the human — silently,
   > and in the direction of minting under an identity the vault does not hold. If Connect becomes
   > necessary, the mint seam has to be re-grounded against that branch **first**. The full
   > argument lives at the top of `agent/lib/mcp-auth.ts`.

## Environment

| Var                    | Purpose                                                     |
| ---------------------- | ----------------------------------------------------------- |
| `SLACK_BOT_TOKEN`      | Outbound Slack Web API calls. eve's fallback when `credentials.botToken` is omitted. |
| `SLACK_SIGNING_SECRET` | HMAC-verifies inbound webhooks. eve's fallback when neither `signingSecret` nor `webhookVerifier` is supplied. |
| `TEMPER_API_URL`       | Base URL of the temper API this agent asks for each mentioning user's link state and access token, e.g. `https://temperkb.io`. Must be `https` unless it is loopback: `requireEndpointEnv` refuses plaintext http to any other host, naming the variable. |
| `SLACK_LINK_SECRET`    | Shared HMAC secret gating `POST /internal/slack/link-state`. **Must equal temper-api's `SLACK_LINK_SECRET`** — a mismatch is a 401 on every mention, not a warning. |
| `SLACK_MINT_SECRET`    | Shared HMAC secret gating `POST /internal/slack/mint`. **Must equal temper-api's**, and **must DIFFER from `SLACK_LINK_SECRET`** — link-state answers a question, mint hands back a human's entire reach, so sharing one value makes the cheap capability yield the expensive one. `tests/mint.test.ts` asserts the agent never signs a mint with the link key. |

> **The link/mint distinctness is now ENFORCED, not just documented.** `assertSlackSecretsDistinct`
> (`agent/lib/link.ts`) runs on **both** signed calls — `requestLinkState` and `requestMintedToken`
> — and throws before any request is made. Both, because `getToken` (`agent/lib/mcp-auth.ts`) reaches
> the mint without going through link-state, so the mint cannot inherit the earlier check.
>
> It is asserted here **because this agent is a separate Vercel deployment with its own
> environment**. temper-api refuses to *boot* on the same collision, over all five of its shared
> secrets (`check_secret_distinctness`, `crates/temper-services/src/config.rs`) — but it can only
> see its own env, never this one. The two failures present very differently: an agent-only
> collision cannot authenticate both calls and shows up as a 401 on every mention, whereas **both
> sides set to the same colliding value works perfectly and silently has no privilege split at
> all**. That silent case is what these checks exist for.
>
> The check is at call time, not module load — matching "read at request time" above, and for the
> reason `lib/mcp-auth.ts` exists: a module-load throw makes a plain `import` fail in a test
> process. A colliding deployment is therefore caught on its first mention, not at deploy, which is
> acceptable only because a correctly-paired temper-api will not have booted.
| `TEMPER_MCP_URL`       | temper-mcp endpoint the connection's tools call, e.g. `https://temperkb.io/mcp`. Same `https`-off-loopback rule as `TEMPER_API_URL`; a plaintext value fails the module load. |

The first five are read at request time (`agent/lib/link.ts`'s `requireEnv`), so an unset one
throws on the first mention rather than at deploy. `TEMPER_MCP_URL` is the exception: it is read at
**module load** by `agent/connections/temper.ts` (matching the steward's `url: requireEnv(...)`),
so an unset value fails the whole function at import, not per-mention. That is also why
`getTemperToken` and the allow-list live in `agent/lib/mcp-auth.ts` — a plain `import` of the
connection file in a test process would otherwise throw.

**Model:** a plain string on `defineAgent` (`agent/agent.ts`). eve resolves the model at **build**
time, so a change takes a **redeploy**, not a restart. (The steward's env-driven `model-config.ts`
is deliberately not copied — this agent has no need for a fallback policy yet.)

**Tests:** `npm test` (vitest, `tests/`). They run in CI via `.github/workflows/test-agents-ts.yml`,
which has a hardcoded per-agent job — a new agent gets no CI until a job is added.

**Setup:** see [README.md](./README.md).

@AGENTS.md
