# Authenticate

**For individual users** — someone who has installed Temper and needs to authenticate against a
hosted or self-hosted instance. This is a prerequisite for every command the users door
offers.

## Outcome

By the end of this page you will have an authenticated CLI session with approved access to a
Temper instance, ready to run `temper warmup` and work with your knowledge base.

## Prerequisites

- **Temper installed** — see [Install Temper](./install-temper.md).
- **A deployment to authenticate against.** If someone else runs the instance, ask them for
  the instance URL. If you are standing it up yourself, see
  [Self-hosting Temper](./self-host-temper.md).

## The sequence

### 1. Initialize the CLI

If you followed [Install Temper](./install-temper.md), you may have already done this step.
If `temper auth status` works, skip to step 2.

```bash
temper init
```

This writes `~/.config/temper/config.toml`. Answer "hosted" if you are connecting to
temperkb.io, or provide your instance URL for a self-hosted deployment.

> **Do not use `--no-interactive` with no flags.** It writes `provider = "none"`, and
> `temper auth login` then fails with an internal error. The non-interactive hosted form
> needs all four flags (`--instance-url`, `--auth-domain`, `--auth-client-id`,
> `--auth-audience`), whose hosted values are published constants.

### 2. Sign in

```bash
temper auth login
```

This opens a browser for an OAuth Authorization Code + PKCE flow with a localhost listener.
Your token is cached at `~/.config/temper/auth.json` (0600 — a different file from
`config.toml`).

Check your status at any time:

```bash
temper auth status
```

It answers in two independent parts. `query` says whether the server could be reached at all;
`entitlement` — present only when it could — says what the answer was. That separation matters:
"we could not ask" and "we asked and you are denied" are opposite facts with opposite next steps.

```json
{
  "authenticated": true,
  "expires_at": "2026-08-27T11:20:24Z",
  "api_url": "https://<instance>",
  "identity": { "profile_id": "019d4add-…", "handle": "@your-handle" },
  "system_access": {
    "query": "reachable",
    "entitlement": { "standing": "denied", "system_access": false, "is_admin": false }
  }
}
```

`authenticated` is a local check of the cached token against its expiry; `identity` and
`entitlement` come from the server. `api_url` is the API the CLI sends requests to —
`TEMPER_API_URL` when set, else `[cloud] api_url` — and so the deployment your grant is presented
to; it is reported whether or not you are signed in. `standing` is the authoritative state, and
when there is something you can do about it the command prints the command to run on stderr.

### 3. Request access

**This step is required for every new user.** A brand-new signup is born *denied* —
deliberately. The community edition has no paywall; an admin approving access *is* the
access-control mechanism. Team invitations do not confer access; requesting access moves you
from `denied` to `requested`, which is still not `approved`.

```bash
temper auth request-access --message "Your message to the admin"
```

### 4. Wait for an admin to approve

Nothing before this point fails — your token is valid, your profile exists, your team
memberships are recorded. But every data call will return `403 SYSTEM_ACCESS_REQUIRED` until
an admin approves you. Poll with:

```bash
temper auth status
```

Once `standing` reads `approved`, you can proceed.

### If your access is revoked later

Revocation is a distinct state from never having been granted, and it has its own remedy:

```bash
temper auth request-review --message "Why you'd like it reconsidered"
```

`auth status` shows `standing: "revoked"` and points you at that command. Filing the request does
not restore access by itself — it asks an admin to look again.

### If the instance changes its sign-in server

The hosted configuration `temper init` writes reads the instance's sign-in server from the
instance itself, at every login and refresh: `discover = true` in `[[auth.providers]]`. A hosted
configuration written before that marker existed is recognised by its exact `api_url` and
`client_id`, and behaves the same. Any other configuration makes no such request and signs in
where its `config.toml` says.

When the instance changes sign-in server, in either direction, a credential from the previous one
is not refreshed and its refresh token is sent nowhere. The next command that would refresh warns:

```text
warning: token not refreshed: the sign-in server for this instance has changed — run `temper auth login` to sign in again
```

A command whose stored sign-in the instance refuses fails with the same sentence. Run
`temper auth login`. Nothing in `config.toml` needs editing.

Two kinds of credential are not a stored sign-in, and `temper auth login` refuses to run beside
them:

- `TEMPER_TOKEN`: unset it and run `temper auth login`, or replace it with a newly exported token.
- `TEMPER_M2M_*`: get a new machine credential from the instance's operator, and set the client id,
  secret, token URL and any audience that come with it.

A CLI release from before this reads only the endpoints written in `config.toml`, so it keeps
signing in at the previous sign-in server, whose credentials the instance refuses: every command
answers `not authenticated — run temper auth login`, and logging in again does not help. Install
the current release, then run `temper auth login`.

If the instance's description of its sign-in server cannot be read, `temper auth login` stops with
an error naming the URL it tried. A refresh is skipped with a warning naming the same URL, the
command goes on with the token it has, and the stored credential is untouched. Try again shortly.

### 5. Warm up

```bash
temper warmup --context @me/default
```

Note: `warmup` requires a context **ref** (`@me/default`, `@handle/slug`, or a UUID) and
rejects a bare name. This is different from `temper pull`, which takes a bare positional name
(`temper pull default`).

## Further reading

- **What the trust boundary is and why access is gated:**
  [The Trust Boundary](../concepts/trust-boundary.md).
- **What a context is and how to address one:**
  [Contexts and Refs](../concepts/contexts-and-refs.md).
- **Using Temper from the CLI:** [temperkb.io/using-temper](https://temperkb.io/using-temper).
