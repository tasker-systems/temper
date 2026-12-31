# Self-host Temper with a SAML IdP

**For operators** — anyone running a self-hosted Temper deployment whose identity provider
speaks **SAML 2.0**. This covers native SAML single sign-on: Temper fronts your SAML Identity
Provider (IdP) with a minimal OAuth 2.0 Authorization Server (AS) built into Temper. Your SAML
IdP authenticates the user; the Temper AS mints a short-lived EdDSA-signed Temper JWT that
`temper-api` trusts.

By the end you will have a Temper instance in Temper-AS mode — your SAML IdP authenticating
users, the built-in AS minting tokens both surfaces validate, CLI and (optionally) UI login
flowing through SAML, MCP clients connected, and IdP groups mapped to Temper teams and roles.

Use this when your organization's IdP speaks SAML 2.0 (e.g. Okta, Entra ID, PingFederate,
Shibboleth) and you want a native SP integration rather than an OIDC bridge. For the OIDC
bridge through Okta, see [Self-host with Okta](./self-host-with-okta.md).

> **Doing a full ground-up enterprise install?** This playbook is one phase. For the single
> end-to-end sequence (deploy → SAML → org → agents) see
> [enterprise install](./enterprise-install.md).

> **This playbook is the operator runbook.** For the *security model* it implements — how
> tokens are verified, the authorization boundary, and where it is enforced — see
> [The Trust Boundary](../concepts/trust-boundary.md). For the auth-identity contract this mode
> configures, see [Auth identity](../concepts/auth-identity.md).

## Prerequisites

- **A base Temper deployment.** This page assumes you have completed
  [Self-hosting Temper](./self-host-temper.md) through the non-auth steps. SAML replaces the
  Auth0/OIDC auth provisioning with the Temper AS; everything else (Neon, Vercel, routing,
  verification mechanics) is shared.
- **The auth-identity contract.** A Temper instance validates tokens from exactly one issuer
  against one audience set, shared by its HTTP and MCP doors. In SAML mode the Temper AS *is* that issuer, and the agreement rules
  differ from an external-IdP install. Read [Auth identity](../concepts/auth-identity.md) for
  the contract and the rules the server enforces at boot.

## How it works

```text
Browser ──(1)──▶ /oauth/authorize ──▶ /oauth/saml/login ──(2)──▶ SAML IdP
                                                                     │
   ┌───────────────(4) code ◀── /oauth/saml/acs ◀──(3) signed assertion
   ▼
/oauth/token ──(5) EdDSA JWT ──▶ temper-api  (validates via /oauth/jwks, JIT-provisions the profile)
```

1. The CLI/UI starts an OAuth authorization-code + PKCE flow at `/oauth/authorize`.
2. Temper redirects to your SAML IdP (SP-initiated).
3. The IdP posts a signed assertion back to the AS's ACS endpoint.
4. The AS validates the assertion, maps it to claims, and issues a one-time code.
5. The client exchanges the code at `/oauth/token` for an EdDSA-signed access token.
   `temper-api` validates it against the AS's published JWKS and just-in-time provisions the
   profile.

The AS is **SP-initiated only**, supports a **single active IdP** per instance, and maps a
**persistent NameID** (or a configured stable-id attribute) to the token `sub`. A validly
signed assertion implies `email_verified: true`.

## Quickstart with `temper admin saml` (recommended)

Rather than hand-assembling the keys, environment, and SQL documented in the sections below,
an operator working from a repo checkout can generate them with the **`temper admin saml`**
command group. It is an *emitter*: it prints the exact env bundle and SQL (or writes them with
`--env-out` / runs them with `--apply`), keeping the AS↔API shared values (`AS_AUDIENCE` ==
`AUTH_AUDIENCE`, `AUTH_ISSUER` == `AS_ISSUER`, the one `INTERNAL_RECONCILE_SECRET`,
`AUTH_PROVIDER_NAME` == `saml:<idp-key>`) consistent by construction. The sections that follow
remain the authoritative reference and the manual fallback.

1. **Provision keys + env + the IdP row** — before anyone can log in:

   ```bash
   temper admin saml provision \
     --instance-url https://<instance> --idp-key <acme-okta> \
     --idp-cert-file idp.pem --idp-sso-url https://idp.example.com/sso --idp-entity-id http://idp \
     --client temper-cli=https://<instance>/api/auth/cli-callback \
     --client temper-ui=https://<app-url>/auth/callback
   ```

   Omit flags for interactive prompts, or add `--no-interactive` for a scripted run. It
   generates the Ed25519 signing key (`AS_SIGNING_KEY_PKCS8`), `AS_SIGNING_KID`, and a strong
   `INTERNAL_RECONCILE_SECRET`, then emits the full env bundle and the `kb_saml_idp` INSERT to
   stdout. `--env-out .env.saml` writes the env (mode 0600 — it holds the private key); `--apply`
   runs the SQL against `$DATABASE_URL`. Paste the env into **both** Vercel functions and deploy.

   The bundle carries no MCP settings: `MCP_AUDIENCE`, `MCP_CLIENT_ID`, and the MCP client's
   `AS_CLIENTS` entry are added by hand — see
   [Connect MCP clients](#connect-mcp-clients-claude-desktop--claude-code). Pass the MCP client
   as one more `--client <mcp-client-id>=<callback>` (repeatable) to have it in the emitted
   `AS_CLIENTS` from the start.

2. **Map IdP groups to teams** — after the teams exist (see the org-bootstrap playbook):

   ```bash
   temper admin saml map-group --idp-key <acme-okta> engineering +engineering --role member
   temper admin saml map-group --idp-key <acme-okta> --from-seen   # groups the IdP has actually asserted
   ```

   Creates the mapping through the admin API, as a system admin's act recorded on the admin
   ledger (`saml_group_mapping_changed`). Onto `temper-system` or the gating team a mapping is
   `watcher` only, and the IdP reconcile confers no more there whatever a mapping says: give a
   higher role on either team directly (`temper team add-member`, as a system admin), so a spoofed
   assertion cannot carry it. Elsewhere the ceiling is `maintainer`: an `owner` role, or an owner,
   maintainer or member role onto a team with the gating team or an auto-join team beneath it, is
   refused unless you add `--confirm-elevated`. A watcher mapping never needs it. `--from-seen` reads `kb_saml_seen_groups` so you can add mappings
   reactively. `temper admin saml unmap-group --idp-key <acme-okta> engineering +engineering`
   removes a mapping (also recorded). Memberships it already conferred stay until each member's
   next login, when the IdP reconcile removes those no remaining mapping confers.

3. **Verify**:

   ```bash
   temper admin saml verify --instance-url https://<instance> --db
   ```

   Confirms AS metadata/JWKS are reachable, that you resolve as a **system admin** (a missing
   `gating_team_slug` otherwise fails silently with 403s), and — with `--db` — that exactly one
   active `kb_saml_idp` row exists.

> **Ordering.** SAML setup *brackets* the [org-bootstrap playbook](./bootstrap-an-org.md): run
> `provision` + deploy + apply the IdP row **before** the first admin can log in, then run the
> org-bootstrap (which creates the teams), then run `map-group` **after** those teams exist. See
> that playbook's interleave note.

## Register Temper as an SP with your IdP

In your IdP, create a new SAML application ("SP") with:

| Setting | Value |
| --- | --- |
| ACS (Assertion Consumer Service) URL | `https://<instance>/oauth/saml/acs` |
| SP Entity ID / Audience | a stable URI you choose, e.g. `https://<instance>/saml/metadata` |
| NameID format | **persistent** (recommended) — becomes the token `sub` |
| Sign assertions | **yes** (both the `<Response>` and the `<Assertion>` must be signed) |

Add two attribute statements to the assertion:

- an **email** attribute (e.g. `email`) — becomes the token `email`.
- a **stable identifier** attribute (e.g. `uid`) — the fallback for `sub` when the NameID is
  not persistent.

Temper publishes its SP metadata at `https://<instance>/oauth/saml/metadata` for import into
IdPs that accept SP metadata XML.

## Configure the active IdP (`kb_saml_idp`)

The IdP configuration lives in the database, not env. Insert exactly **one** active row (flip
`is_active` to rotate to a replacement). To roll the IdP's *signing certificate* without an
authentication outage, see [Rotate the IdP's signing certificate](#rotate-the-idps-signing-certificate)
below — that is a different operation and it does not involve `is_active`:

```sql
INSERT INTO kb_saml_idp (
  idp_key, is_active, idp_cert, idp_sso_url, idp_entity_id,
  sp_entity_id, acs_url, nameid_format, email_attr, stable_id_attr
) VALUES (
  'acme-okta',                                    -- idp_key: your label for this IdP
  true,
  -- idp_cert: the IdP's signing cert. Dollar-quoted so the line breaks are real -- a plain SQL
  -- literal does not interpret \n, and a certificate in that shape is not usable.
  $cert$-----BEGIN CERTIFICATE-----
MIIC...
-----END CERTIFICATE-----$cert$,
  'https://idp.acme.com/app/xxx/sso/saml',        -- idp_sso_url: the IdP SSO (redirect) endpoint
  'http://www.okta.com/xxx',                       -- idp_entity_id: the IdP's entity id
  'https://<instance>/saml/metadata',              -- sp_entity_id: MUST match the Audience you set above
  'https://<instance>/oauth/saml/acs',             -- acs_url
  'urn:oasis:names:tc:SAML:2.0:nameid-format:persistent',
  'email',                                          -- email_attr: the assertion attribute for email
  'uid'                                             -- stable_id_attr: fallback sub source
);
```

**Point `email_attr` at an attribute your directory admins control.** Temper treats the email a
signed assertion carries as verified, and refreshes the stored address from it at every sign-in.
That verified address decides who may redeem a team invitation and which existing profile a new
sign-in joins. If people can edit the attribute themselves in your IdP (some directories allow
self-service edits to secondary profile fields), they can claim an address that is not theirs.
Temper also treats addresses differing only in ASCII letter case as one address; if your mail
host gives `Bob@corp` and `bob@corp` to different people, they will be treated as the same person.
Only ASCII letters are folded: `José@corp` and `josé@corp` stay two different addresses, so an
invitation must use the exact spelling of any non-ASCII letters in the invitee's address.

## Rotate the IdP's signing certificate

Your IdP will re-key on its own schedule, and the SAML ACS is the only human authentication door on
an AS-mode instance. `kb_saml_idp` therefore holds **two** certificate slots: `idp_cert` and
`idp_cert_secondary`. An assertion signed by **either** is accepted, and that overlap is what lets
the IdP cut over whenever it likes instead of at a moment you have to coordinate.

`idp_cert_secondary` is `NULL` outside a rotation. Requires migration `20260827000010`; on an
instance that has not run it the column does not exist and step 1 fails saying so.

> [!IMPORTANT]
> **Paste the PEM with real line breaks.** A plain SQL literal does not interpret `\n` — under the
> default `standard_conforming_strings` you get the two characters, not a newline, and a
> certificate in that shape is not usable. Use a dollar-quoted literal, as the examples below do,
> or paste the PEM across real lines. A slot that does not hold a usable certificate is refused by
> a constraint on write, so you will hear about it here rather than at step 3.

**1. Add the incoming certificate.**

```sql
UPDATE kb_saml_idp
   SET idp_cert_secondary = $cert$-----BEGIN CERTIFICATE-----
MIIC...
-----END CERTIFICATE-----$cert$
 WHERE idp_key = 'acme-okta';
```

**2. Check that what landed is the certificate you meant**, by fingerprint. This is the step that
catches a wrong or truncated paste, and it matters because nothing later will: logins are still
being signed by the *outgoing* key, so a login test at this point passes no matter what is in the
second slot. Compare against the fingerprint your IdP publishes.

```bash
psql "$DATABASE_URL" -tAc \
  "SELECT idp_cert_secondary FROM kb_saml_idp WHERE idp_key = 'acme-okta'" \
  | openssl x509 -noout -fingerprint -sha256
```

Sign in once as well, to confirm step 1 broke nothing. To undo: `SET idp_cert_secondary = NULL`.

**3. Let the IdP cut over.** Do this at the IdP, on its schedule. Logins keep working throughout,
signed by whichever key the IdP happens to be using, and they keep working if it cuts back.

**4. Drop the outgoing certificate.**

```sql
UPDATE kb_saml_idp
   SET idp_cert = idp_cert_secondary,
       idp_cert_secondary = NULL
 WHERE idp_key = 'acme-okta'
   AND idp_cert_secondary IS NOT NULL;
```

The `AND` matters: without it, running this a second time would try to move a `NULL` into
`idp_cert`. Steps 1–3 are each reversible on their own. **Step 4 is not** — it discards the
outgoing certificate, and putting it back means having kept a copy outside the database. Keep one
until you are sure.

Step 4 stops the retired certificate being accepted at that write, with no cache to wait out —
`loadActiveIdp` reads the row on every request. **That bounds new logins only.** Sessions already
issued continue: an access token for up to `AS_ACCESS_TTL_SECONDS`, and a refresh chain for up to
`AS_REFRESH_CHAIN_MAX_SECONDS` from its last full login. If you are rotating because a signing key
was *compromised*, step 4 is not the control you need — revoke or deactivate the affected principals, which ends
their chains in the same transaction (see [Deactivating an account](#deactivating-an-account-authn-control)).

> [!NOTE]
> Two slots widen the accepted signers by **exactly one named certificate**, and only for this IdP.
> A certificate belonging to some other IdP, or to none, is refused during an overlap window exactly
> as it is outside one, and the instance still has a single active IdP throughout.
>
> `temper admin saml verify --db` checks that there is exactly one active IdP row. It does **not**
> inspect either certificate, so it stays green through every step above, including a rotation you
> have half-finished. It is not a check on the rotation.

## Map IdP groups to Temper teams and roles

Temper reconciles team membership from SAML-asserted groups **on each login**. This is
eventual, not immediate: a user removed from a group keeps access until their session expires
and they next log in.

**Reconcile only ever manages `source='idp'` memberships. Native memberships (added in-app or
by any approval door — join-request review, direct grant, promotion, reactivation — and by
`temper admin access reconcile-auto-join`) are never touched — if a user is already a native
member of a team, the IdP reconcile skips that (team, user) pair for them entirely.** Group
provisioning is purely authorization; it never creates, deletes, or deactivates the profile
itself. Note the inverse direction on a team that is *also* an auto-join team: approval (and
reconcile) writes a *native* row there, and from then on the IdP's role assertion for that
(team, user) pair is skipped — a group-mapped role change will not apply until the native row
is removed.

1. Tell the SP which assertion attribute carries the group list:

   ```sql
   UPDATE kb_saml_idp SET groups_attr = 'groups' WHERE idp_key = 'acme-okta';
   ```
   Leave `groups_attr` NULL to keep authentication-only behavior (no membership changes).

2. Map groups to `(team, role)` with the admin door. Teams must already exist. Two groups mapping
   to the same team collapse to the strongest role (`owner > maintainer > member > watcher`):

   ```bash
   temper admin saml map-group --idp-key acme-okta engineering +engineering --role member
   temper admin saml map-group --idp-key acme-okta eng-leads   +engineering --role maintainer
   ```
   Each mapping is a system admin's act, recorded on the admin ledger. The ceiling is
   `maintainer`: an `owner` role, or an authoring role onto a team with a pool (the gating team or
   an auto-join team) beneath it, is refused unless you add `--confirm-elevated` (for example
   `--role owner --confirm-elevated`). Onto `temper-system` or the gating team only `--role watcher`
   is accepted. Re-running
   an identical mapping changes nothing. `temper admin saml unmap-group` removes one.

   **A group that covers every user is a pool, and only you know it is one.** Temper treats
   temper-system, the gating team and auto-join teams as instance-wide: placing one beneath a
   team, or opening a team's contexts to an anchor above one, is a system admin's act. A mapping
   of an "all employees" (or "everyone") group fills a team just as completely, but Temper cannot
   see that from the mapping, so none of those acts asks for an admin. Once that team exists, any
   manager who can attach it can hand a parent's material to the whole instance. So do not map
   such a group onto an ordinary team. When everyone should read a team's material, give it an
   auto-join team (`temper admin team auto-join`): Temper knows that one is a pool, so placing it
   stays an admin's act. Check the `--from-seen` list for groups that cover everyone before you
   map them.

   Owning the gating team does not make anyone a system admin: that is the governance grant
   (`temper admin promote`). The **first** admin still requires the SQL bootstrap step; SAML does
   not bootstrap the system.

Unmapped asserted groups are ignored for provisioning, but they ARE recorded in
`kb_saml_seen_groups` (with first/last-seen) so you can discover what the IdP actually sends and
add mappings reactively — the mapping table never needs to be pre-populated:

```sql
-- What groups has the IdP actually asserted? (add mappings for the ones you care about)
SELECT group_value, first_seen, last_seen FROM kb_saml_seen_groups
 WHERE idp_key = 'acme-okta' ORDER BY last_seen DESC;
```

**Removal semantics.** Removing a group from the assertion revokes the corresponding `idp`
membership on the next login. The distinction matters: if the assertion **omits the groups
attribute entirely** (e.g. a transient IdP misconfiguration), reconcile is **skipped** and no
memberships are revoked; only an assertion that carries the attribute with **no values** ("in no
mapped groups now") revokes all of the user's `idp` memberships.

### Seeing when each user's reach was last reconciled

Because reconcile runs on login, how current a user's `idp` memberships are depends on
when they last signed in — and, if the assertion omitted the groups attribute you
configured, on whether there was anything to reconcile against. Both are recorded per user
in `kb_saml_principal_reconcile`, and `vw_saml_reconcile_staleness` reads them together with
the reach each user actually holds.

This applies only once `groups_attr` is set. With it left NULL the IdP is authentication-only,
no team membership is derived from it, and no reconcile is attempted or recorded — so these
tables stay empty, which is the correct reading rather than a gap:

```sql
-- Who holds idp-derived reach, and when was it last brought into agreement?
-- last_reconciled_at NULL  => no reconcile recorded for this user yet
-- last_signal_was_missing  => their most recent login carried no groups attribute even though
--                             one is configured, so nothing was compared on that login
SELECT handle, idp_memberships, last_reconciled_at, last_skipped_at, last_signal_was_missing
  FROM vw_saml_reconcile_staleness
 ORDER BY last_reconciled_at ASC NULLS FIRST;
```

Users whose reach predates the record show `last_reconciled_at` as NULL: the column is not
backfilled, because there is nothing on disk to backfill it from and a synthesized timestamp
would report agreement that was never performed. They take a real value on their next login.

## Sign in through an OpenID Connect upstream

The authorization server can sign people in through an OpenID Connect provider instead of a SAML
IdP. While an OIDC connector is active, `/oauth/authorize` hands the browser to that provider;
with none active, sign-in goes through the SAML IdP as described above. The rest of the flow is
the same: the AS issues the one-time code and mints the token.

```text
Browser ──▶ /oauth/authorize ──▶ /oauth/oidc/login ──(PKCE + nonce)──▶ OpenID Connect provider
                                                                            │
   ┌────────── code ◀── /oauth/oidc/callback ◀──── upstream code ───────────┘
   ▼
/oauth/token ──▶ EdDSA JWT ──▶ temper-api
```

1. Register a confidential web application with the provider. Its redirect URI is
   `https://<instance>/oauth/oidc/callback`, and it needs the `openid email profile` scopes. Add
   `https://<instance>/oauth/oidc/logout-callback`, exactly, as a post-logout redirect address
   (Auth0: *Allowed Logout URLs*), so that signing out ends the provider's session too; see
   [Signing out](#signing-out). This takes effect only when the provider's discovery document
   names an `end_session_endpoint`. On Auth0 that is the tenant setting *RP-Initiated Logout End
   Session Endpoint Discovery* (Settings → Advanced), on by default for tenants created since
   November 2023.
2. Set `AS_OIDC_CLIENT_SECRET` to the application's client secret, on the same project or
   processes as the other `AS_*` variables. Scope it to production: a preview deployment needs no
   upstream secret. The secret is never stored in the database.
3. Set `AUTH_PROVIDER_NAME` where the authorization server runs as well as on `temper-api`, to
   the same value, with no surrounding whitespace. The AS compares the connector's provider tag
   with it before serving a sign-in, and serves none while the value is padded.
4. Set the connector through the operator door. `--issuer` is the provider's issuer exactly as its
   `id_token`s carry `iss`, trailing slash included. `--provider-tag` must equal
   `AUTH_PROVIDER_NAME`, the name subjects resolve under:

   ```sh
   temper admin oidc set upstream \
     --issuer https://<provider-domain>/ \
     --client-id <client-id> \
     --provider-tag <AUTH_PROVIDER_NAME> \
     --verified-email-prefix 'google-oauth2|' \
     --active
   ```

   `--verified-email-prefix` (repeatable) names the `sub` prefixes whose upstream
   `email_verified` is believed; see below. Without `--active` the connector is written inactive.
   `temper admin oidc list` shows it, and `temper admin oidc remove upstream` removes it. Each
   change is recorded on the admin ledger as `oidc_connector_changed`.

### Move an instance to this authorization server

`temper admin oidc render-env` prints the non-secret settings for an instance whose own
authorization server replaces an external provider that then becomes the upstream, and lists the
secrets by name. It changes nothing and needs no sign-in. `--base-url` is the instance's public
address. `--api-origin` is the API's own origin, and is required: the authorization server calls
the API's `/internal/principal/resolve` there. When the UI answers at the public address, give the
UI's `API_BASE_URL`, because the UI does not forward `/internal`. The command refuses an API
origin on the UI's host.

Register the upstream application first, as in step 1 above. Then do the steps in this order:

1. While the instance still runs on its present provider, deploy a release that serves
   `temper admin oidc`, with its migrations applied and its settings unchanged. `AUTH_PROVIDER_NAME`
   must already hold the value the connector's provider tag names.
2. Signed in through the present provider, run the `temper admin oidc set … --active` command the
   renderer prints. An instance without `AS_ISSUER` does not read the connector, so its sign-in does
   not change yet. An instance that already runs this authorization server with SAML does read it,
   and its sign-in moves to the new provider at once: set `AS_OIDC_CLIENT_SECRET` and redeploy
   first.
3. Issue the steward's and auditor's machine credentials with `temper admin machine issue`, if you
   run them. They stay dormant until the instance runs its own authorization server, and each needs
   `temper admin access approve <profile_id>` before it is admitted. See
   [Standing up a machine credential](./standing-up-a-machine-credential.md). Before replacing the
   steward project's present secrets, make sure you can get them again for a rollback.
4. Set the rendered settings and the secrets in every project, then promote the API, the UI and the
   steward together. Until the UI and the steward are promoted, they present the previous provider's
   tokens, which the API refuses.
5. Sign in again with `temper auth login`. In every CLI configuration, `client_id` must be the
   rendered CLI client id, `audience` the rendered `AS_AUDIENCE`, and `callback_url`
   `https://<instance>/api/auth/cli-callback`. With `discover = true` the CLI finds the new
   endpoints itself; without it, set `authorize_url` and `token_url` to this instance's too. See
   [Authenticate](./authenticate.md#if-the-instance-changes-its-sign-in-server).

The connector has to come first. Once the API is promoted, sign-in fails until an active connector
exists, and the token you hold from the previous provider is refused, so the command that would add
it can no longer be run.

To go back, make the changes under each project's *On rollback* heading in the renderer's output
as well as restoring the previous settings: unset `AUTH_RETIRED_ISSUERS`, put back the previous
provider's `MCP_CLIENT_ID` and `SLACK_LINK_CLIENT_ID`, put back or unset the UI's `OIDC_*` values, and
put back the steward's machine settings. Undo any change step 5 made to `config.toml`.

Then run `temper auth login` through the previous provider before any admin command, because the API
refuses this authorization server's tokens from then on.

### What the upstream sign-in checks

A login started by the shared MCP client id (`MCP_CLIENT_ID`) on a redirect that is not an `http`
loopback address, which is a remote MCP connector, requires a fresh sign-in. It sends the provider
`prompt=login` and `max_age=0`, which ask it to have the person sign in rather than use a provider
session already open in that browser, and the AS then checks the answer: the `id_token` must carry
an `auth_time` no earlier than the moment the AS sent the browser to the provider. One that is
earlier, or absent, is refused. The provider therefore has to return `auth_time` when `max_age` is
requested, as OpenID Connect requires. Every other login, the MCP client on a loopback redirect
included, is sent neither parameter and may use the provider's open session. Keep `MCP_CLIENT_ID`
distinct from every other client's id: only that id requires a fresh sign-in.

While `MCP_CLIENT_ID` is unset, or is not a key in `AS_CLIENTS`, the AS cannot tell a remote
connector from any other client, so every login whose redirect is not an `http` loopback address
requires a fresh sign-in. You then see people prompted at the provider every time they sign in to the
website, and in the CLI, the desktop app and the Slack link too, whose callbacks are `https`
addresses. Each server instance logs one error that names `MCP_CLIENT_ID`, at its first login. If the
provider does not return `auth_time`, those sign-ins are refused with `access_denied`.

To end this, set `MCP_CLIENT_ID` to the id your remote connectors sign in with, which must be a key in
`AS_CLIENTS` and no other client's id. Only that id is then held to a fresh sign-in. In the same
change, move every remote connector's callback in `AS_CLIENTS` to that id's entry and remove it from
any other. A connector still using another id is then refused at `/oauth/authorize` until it is
connected again under the new one. Setting `MCP_CLIENT_ID` also turns on client registration at
`/oauth/register` and `/oauth/clients`, which hand that id to MCP clients. The MCP server does not
start with an id that `AS_CLIENTS` does not register. See
[Connect MCP clients](#connect-mcp-clients-claude-desktop--claude-code).

`auth_time` is the provider's statement about its own sign-in. When the provider hands the person
on to another one (a social or enterprise connection in Auth0, for example), it can state the time
of that exchange even if the other provider did not ask the person for anything. Auth0
[documents this](https://auth0.com/docs/authenticate/login/max-age-reauthentication) and cannot
force the other provider to prompt.

A sign-in finishes only in the browser that started it. `/oauth/oidc/login` sets a cookie for that
one sign-in (`__Host-temper_oidc_…`, `Secure`, `HttpOnly`, `SameSite=Lax`, ten minutes) and
`/oauth/oidc/callback` answers `400`, with a page saying so, to a browser that does not send it
back. The sign-in stays open in the browser that did start it. Sign-ins in several tabs do not
disturb each other. The web UI's proxy carries this cookie both ways. If you put a proxy of your own
in front of the instance, let it pass `Set-Cookie` from the first route and `Cookie` to the second.
`AS_ISSUER` must be `https`, since browsers discard a `Secure` cookie set over `http`. The one
exception is an `http` loopback address, for local development, where the cookie is neither `Secure`
nor `__Host-`.

The AS discovers the provider's endpoints and keys from `<issuer>/.well-known/openid-configuration`,
and refuses a discovery document that names another issuer. It accepts an `id_token` only with an
asymmetric signature by a key from that JWKS, `iss` equal to the connector's issuer, `aud`
containing the client id (and `azp` equal to it when `aud` names several audiences or `azp` is
present), an unexpired `exp`, an `iat` no older than a pending flow (ten minutes), and the nonce it
sent. Each time check, `auth_time`'s included, allows sixty seconds of clock skew. The `id_token`'s `sub`
becomes the token `sub` unchanged, so a person who already signs in through this provider resolves
to the same profile. Because subjects resolve under `AUTH_PROVIDER_NAME`, the provider must issue
them from the namespace that name already holds: a provider whose subjects could equal another
system's under the same name would sign one person in as another. An email is required.

The email counts as verified only when the `id_token` carries `email_verified: true` (an absent
claim, or any other value, is false) **and** its `sub` starts with one of the connector's
verified-email prefixes. Each prefix names a subject family the provider controls, delimiter
included (`google-oauth2|`, not `google`), so that no one can choose a `sub` that matches it. List
only the families whose upstream proves the address it reports. For an Auth0 tenant that is
`google-oauth2|`, and never `auth0|`: a tenant can set a database-connection user's
`email_verified` without the user proving the address, by an import or through the Management
API. An upstream whose subjects carry no provider-controlled family has no safe prefix: list none,
and its emails never count as verified. The difference matters on a sign-in whose subject has no
profile link yet. A verified email joins it to the profile that already holds that verified
address. An unverified one never does, and the sign-in gets a new profile. A subject that is
already linked resolves to its profile either way. A stored link is marked verified only by a
verified sign-in, and invitation redemption reads that mark: a member whose sign-ins never count as
verified cannot redeem an email invitation. Removing a prefix takes effect at each person's next
sign-in. A link already marked verified stays marked: removing a prefix does not revoke it.

Only a sign-in speaks for an address. The token a refresh returns carries the `email` the person
signed in with and no `email_verified`, so it never changes a stored address, never marks one
verified or unverified, and never joins a subject to a profile by address. This holds for SAML
sign-ins too, and for sessions that began before an upgrade to a release that does this. The access
token of a sign-in with a verified address speaks for that address until it expires, so a long
access-token lifetime (`AS_ACCESS_TTL_SECONDS`, `AS_CLIENT_LIFETIMES`) is also how long an earlier
address can still be written back after a sign-in elsewhere with a newer one.

A sign-in that fails issues no code. The app that started it is told at its registered redirect
address, with an OAuth error, so a CLI or an MCP client does not wait for its own timeout:

| What happened | `error` |
|---|---|
| The provider refused the person, the person cancelled there, or its `id_token` was not accepted | `access_denied` |
| The provider timed out or failed, or refused this server's own registration | `temporarily_unavailable` |
| `AS_OIDC_CLIENT_SECRET` is unset, or `AUTH_PROVIDER_NAME` is unset, has surrounding whitespace or differs from the connector's provider tag | `temporarily_unavailable` |

When the app cannot be told (the sign-in is unknown or has expired, the browser is not the one that
started it, or `AS_CLIENTS` does not register the address for that client), the person gets a short
page instead: `400`, or `503` for the causes in the last two rows. If `AS_CLIENTS` registers exactly
one address ending in `/auth/callback`, other than the shared MCP client's, the page links to that
website's sign-in. The provider's own error text is never shown. The reason is in the server's log.

A deployment whose database holds an active connector but whose environment holds no upstream
secret, such as a preview on a copy of production's database, reports sign-in as unavailable rather
than falling back to SAML.

## Environment variables

### Authorization Server (temper-cloud / the API deployment)

Whitespace around a value, such as a pasted trailing newline, is ignored, and a value that is only
whitespace counts as unset. `temper-api` reads the variables it shares with the authorization server
the same way, except `AUTH_PROVIDER_NAME`: it takes that one exactly as written, because account links
are stored under it. Set it with no surrounding whitespace: the authorization server serves no
[OpenID Connect sign-in](#sign-in-through-an-openid-connect-upstream) while it has any, and its log
names the setting.

On an instance that has been running with a padded name, existing account links are stored under the
padded form, and stop matching once the padding is removed. The next request each person makes is then
treated as a new subject's. With the token of a sign-in whose email is verified, it joins a profile
that already holds that address as verified, if there is one. Otherwise (a refreshed token, an
unverified email, or no such profile) it gets a new profile, and later sign-ins stay on that one. A
new profile has no access until an administrator approves it, and an administrator who lands on one
has lost admin access. So make sure one administrator keeps theirs, in this order:

1. Before the change, have them run `temper profile auth-links` and check that their address is listed
   with `email_verified` true. Check too that their next sign-in will count as verified for that same
   address. A SAML sign-in does. Through an OpenID Connect upstream, the provider must send
   `email_verified: true`, and their `auth_provider_user_id` must start with one of the connector's
   verified-email prefixes (`temper admin oidc list`). If it will not, choose another administrator, or
   leave the padding in place for now.
2. Have them sign out of every client they use: the CLI, the website, the desktop app and any MCP
   connector. A client left signed in can send a refreshed token first.
3. Remove the padding and redeploy.
4. Have them sign in again and check that they still have admin access before anyone else is asked to.

Generate an Ed25519 signing key:

```bash
openssl genpkey -algorithm ed25519 -out as_signing_key.pem
# AS_SIGNING_KEY_PKCS8 is the full PKCS#8 PEM contents of this file.
```

| Variable | Value | Notes |
| --- | --- | --- |
| `AS_ISSUER` | `https://<instance>` | The AS issuer URL. **Setting this flips the instance into AS mode** (it serves AS metadata/JWKS instead of Auth0). |
| `AS_AUDIENCE` | `https://<instance>/api` | Audience claim minted into tokens for API flows (must equal the `temper-api` `AUTH_AUDIENCE`). |
| `AS_SIGNING_KEY_PKCS8` | *(PEM contents)* | Ed25519 private signing key (PKCS#8 PEM). Keep secret. |
| `AS_SIGNING_KID` | e.g. `as-2026-07` | Key id published in the JWKS. |
| `AS_CLIENTS` | *(JSON, see below)* | **Required** allowlist of `client_id → [redirect_uris]`. Without it every `/oauth/authorize` is rejected (fail-closed). |
| `AS_ACCESS_TTL_SECONDS` | `900` (default) | Access-token lifetime. |
| `AS_REFRESH_TTL_SECONDS` | `2592000` (default, 30d) | Refresh-token lifetime. Slides on every rotation. |
| `AS_REFRESH_CHAIN_MAX_SECONDS` | `7776000` (default, 90d) | **Absolute** lifetime of a refresh chain, from the last full SAML login. Rotation never moves it, so this — not the two TTLs above — is the bound on how long IdP-removed reach can persist. See [Limitations](#limitations). |
| `AS_CLIENT_LIFETIMES` | *(JSON, optional)* | Per-client overrides of the three lifetimes above, keyed by an `AS_CLIENTS` client id: `{"<client_id>": {"access_ttl_seconds": n, "refresh_ttl_seconds": n, "refresh_chain_max_seconds": n}}`. Any field may be left out and takes the global value; unset means every client uses the global values. `refresh_ttl_seconds` is the idle lifetime (each rotation resets it) and `refresh_chain_max_seconds` the absolute one. Each value is a whole number of seconds from 1 to 315360000. **The whole value is refused** — `/oauth/authorize`, and the authorization-code and refresh grants at `/oauth/token`, answer 503 and log which client and field is at fault — if it is not that shape, names an unknown field, or names a client `AS_CLIENTS` does not register. While it is set, it is checked against `AS_CLIENTS`, so a malformed `AS_CLIENTS` refuses refreshes as well as logins. Machine credentials always use `AS_ACCESS_TTL_SECONDS`. |
| `AS_POST_LOGOUT_REDIRECTS` | *(JSON, optional)* | Addresses each client may be sent back to after sign-out: `{"<client_id>": ["https://<app-url>"]}`, keys being `AS_CLIENTS` client ids. Matched exactly; each address must be `https` (or `http` on a loopback host) with no fragment. Kept apart from `AS_CLIENTS` so a sign-out landing page never becomes an address an authorization code can be sent to. Unset, or a value refused as a whole for any of those reasons (logged as an error naming the variable), means sign-out ends on the AS's own signed-out page instead of redirecting. See [Signing out](#signing-out). |
| `AS_SAML_ASSERTION_MAX_SECONDS` | `3600` (default, 1h) | **The widest assertion validity window your IdP issues** — read it off the IdP, not off Temper. It is the floor below which a consumed assertion is never forgotten, so the retention sweep cannot delete a replay row that could still be replayed. Too large costs a little storage; too small re-opens replay. A value that is present but not a usable number of seconds **fails the sweep rather than substituting the default** — rows stay on disk until you fix it; unset or blank uses the default. **Read by `temper-api`, not by the AS** — if you run the two as separate processes, set it on `temper-api`. See [What is kept, and for how long](#what-is-kept-and-for-how-long). |
| `AS_REFRESH_REPLAY_GRACE_SECONDS` | `10` (default) | How soon after a rotation a client may present the spent refresh token again and be treated as a retry rather than a thief. Later than this and the whole chain is ended. `0` ends the chain on any replay; the widest value honoured is `3600`. See [Watch for replayed refresh tokens](#watch-for-replayed-refresh-tokens). |
| `AS_DCR_CONNECT_ENABLED` | unset (default: closed) | Whether `/oauth/clients` registers **Connect-class** clients: confidential `client_credentials` clients that receive a `conn_` client id and a secret. Unset, the registration is refused with `400 invalid_client_metadata` and nothing is stored, and a `conn_` client that already exists cannot mint at `/oauth/token` (`401 invalid_client`). `true` or `1` turns both on; `false`, `0` or any other value keeps them off, and an unrecognized value is logged as an error. MCP clients' registration does not read it. |
| `AS_OIDC_CLIENT_SECRET` | *(the upstream client secret)* | Only with an [OpenID Connect upstream](#sign-in-through-an-openid-connect-upstream). The client secret of the application registered with the provider. Keep secret; never stored in the database. |

`AS_CLIENTS` registers the exact redirect URIs each client may use (exact string match — this
is the control that prevents authorization-code exfiltration):

```json
{
  "temper-cli": ["https://<instance>/api/auth/cli-callback"],
  "temper-ui":  ["https://<app-url>/auth/callback"],
  "temper-desktop": ["https://<instance>/api/auth/cli-callback"]
}
```

`temper-desktop` is the desktop app's own public client — the registration a deployment
publishes to the app through `desktop_client_id` in the `[auth]` provider entry (see the
[config reference](../reference/config/README.md)). Its redirect is the same relay the CLI
uses; the app's sign-in opens the system browser and receives the code on a local loopback
port carried through that relay.

### `temper-api`

Point `temper-api` at the AS as its single issuer:

| Variable | Value |
| --- | --- |
| `JWKS_URL` | `https://<instance>/oauth/jwks` |
| `AUTH_ISSUER` | the same value as `AS_ISSUER` |
| `AUTH_AUDIENCE` | the same value as `AS_AUDIENCE` |
| `MCP_AUDIENCE` | `https://<instance>/mcp` — the MCP resource indicator. Set it on the **same** project/processes as everything above; see [Connect MCP clients](#connect-mcp-clients-claude-desktop--claude-code) |
| `AUTH_PROVIDER_NAME` | `saml:<idp-key>` (e.g. `saml:acme-okta`) — namespaces the JIT auth link. Max 32 chars. |

### MCP relay credential (optional, recommended)

The MCP function forwards every tool act to this API over HTTPS, carrying the caller's own
bearer plus a service credential header the API checks before attributing the act to the MCP
surface (`@mcp`). Set `TEMPER_MCP_SERVICE_SECRET` to the **same** value on the API and the MCP
function deployments.

| Variable | Where | Purpose |
| --- | --- | --- |
| `TEMPER_MCP_SERVICE_SECRET` | API + MCP function (shared) | Shared secret gating MCP attribution: only requests carrying it may claim the relay's attribution carrier. Unset on the API ⇒ the carrier is never trusted — relaying still works, but every relayed act attributes to the direct (`@web`) surface. Must differ from every other shared secret the API configures (the API refuses to boot on overlap), and must be at least 16 characters (the API refuses to boot on a weak one). Generate with `openssl rand -base64 32`. |

**Pin the relay's target.** The MCP function relays to whatever `TEMPER_API_BASE_URL` names; that
variable should be pinned to this deployment's own API URL in the function's environment (and ideally
unset everywhere else). The relay sends the caller's bearer *plus* the service credential to that
origin on every tool act, and while the pool refuses redirects, the origin it was pointed at is
trusted by construction — treat the variable as a credential-adjacent value, not a tuning knob.

**What the MCP function's environment holds.** The function never reads `DATABASE_URL`. It
reads its own configuration: the auth identity, `CORS_ORIGINS`, the blob variables (it reads the
blob token itself, to serve the blob tools), `TEMPER_API_BASE_URL`, `TEMPER_MCP_SERVICE_SECRET`,
`TEMPER_EDGE_PROXY_SECRET`, the discovery variables, and the telemetry variables. The complete
lists are `McpServerConfig::from_lookup` and `DiscoveryConfig::from_env` in
`crates/temper-mcp-server`. Vercel scopes environment variables to a project and an environment,
not to a function, so the API's other shared secrets (`INTERNAL_RECONCILE_SECRET`, `SLACK_*`, the
sweep salt) are also in its process environment, and a compromise of the MCP function would
yield them. If your platform scopes variables per function, give the MCP function only what those
two readers name.

### Group provisioning

These gate the internal reconcile call the AS makes to `temper-api` before minting a token. Set
`INTERNAL_RECONCILE_SECRET` to the **same** value on both the AS and the `temper-api` deployment
(they share a Vercel project env). If unset, the reconcile endpoint is disabled and no group
provisioning occurs (authentication still works).

> Why a shared secret rather than an origin/IP allow-list, and the endpoint's bounded blast
> radius, are explained in [The SAML reconcile channel](../concepts/saml-reconcile-channel.md).

| Variable | Where | Purpose |
| --- | --- | --- |
| `INTERNAL_RECONCILE_SECRET` | AS + API (shared) | Shared secret gating the internal reconcile call. Same value on both. Unset ⇒ reconcile disabled, no group provisioning. |
| `INTERNAL_RECONCILE_URL` | AS | Full URL of the `temper-api` `/internal/saml/reconcile` endpoint the AS calls before minting (e.g. `https://<your-api-origin>/internal/saml/reconcile`). Use the API's own origin: the UI does not forward `/internal`, so with the UI at the public address, that address answers `404`. |
| `INTERNAL_RESOLVE_URL` | AS | Full URL of the `temper-api` `/internal/principal/resolve` endpoint (e.g. `https://<your-api-origin>/internal/principal/resolve`), on the API's own origin as above. Gated by the same `INTERNAL_RECONCILE_SECRET`. The AS calls it to learn which profile a login belongs to, so an administrator's revoke or deactivation can end that principal's refresh chains. Unset ⇒ chains are minted without an owner and are bounded by `AS_REFRESH_CHAIN_MAX_SECONDS` alone, and the health check reports the `principal_resolve` channel as `sustained` (`config_missing`) until it is set. Its path must end with `/internal/principal/resolve` (a prefix a proxy strips is fine): any other path is refused before the call and reported the same way. `INTERNAL_RECONCILE_URL` has the same rule for `/internal/saml/reconcile`. Neither call follows a redirect, so each URL must be the address that answers, `https` included; one that redirects is reported as `endpoint_error` with its status, such as `HTTP 308`. |

### Slack account link (optional)

These are needed only if you run the **@temper mention agent**. Leave all three unset and the
link endpoint is disabled — everything else works unchanged.

The flow makes temper an OAuth **client** of your own AS: it authorizes as
`SLACK_LINK_CLIENT_ID` and is redirected back to `<PUBLIC_BASE_URL>/api/auth/slack/callback`.
That redirect URI must therefore appear in that client's `AS_CLIENTS` entry — `AS_CLIENTS` is
an exact-match allowlist and unset is fail-closed, so an unregistered URI is refused by the AS
before temper sees the request.

| Variable | Where | Purpose |
| --- | --- | --- |
| `SLACK_LINK_CLIENT_ID` | API | The `client_id` the link flow authorizes as. Must be present in `AS_CLIENTS`, with `<PUBLIC_BASE_URL>/api/auth/slack/callback` among its redirect URIs. |
| `SLACK_LINK_SECRET` | API + mention agent (shared) | Shared secret gating the agent's `/internal/slack/link-state` call. Same value on both. Unset ⇒ link endpoint disabled. |
| `PUBLIC_BASE_URL` | API | This instance's public origin (e.g. `https://<instance>`). The callback `redirect_uri` is derived from it, and the page where a person confirms the link is accepted only from this origin, so it must be the one browsers use. |
| `SLACK_VAULT_RETIRE_REVOKE_URLS` | API | Optional. Comma-separated revocation endpoints `temper admin slack retire-vault` may send stored refresh tokens to, matched exactly. Unset, or with any malformed entry, that command is refused. See [Slack mentions](./slack-mentions.md). |

## Configure the CLI

Run the guided setup and pick the **Temper AS (native SAML)** provider:

```bash
temper init
```

Or non-interactively:

```bash
temper init --no-interactive --instance-url https://<instance> --idp temper-as
```

This writes an `[[auth.providers]]` block with `provider = "temper-as"`,
`client_id = "temper-cli"`, `authorize_url = https://<instance>/oauth/authorize`,
`token_url = https://<instance>/oauth/token`, and
`callback_url = https://<instance>/api/auth/cli-callback`. The existing PKCE + loopback login
flow is issuer-agnostic — no other CLI change is needed. `temper auth login` then authenticates
through SAML.

## Configure the UI (optional)

The SvelteKit UI logs in against the AS as a **public PKCE client** (no client secret). Set:

```bash
OIDC_ISSUER=https://<instance>
OIDC_CLIENT_ID=temper-ui
OIDC_DISCOVERY_URL=https://<instance>/.well-known/oauth-authorization-server
OIDC_AUDIENCE=https://<instance>/api
OIDC_PUBLIC_CLIENT=true
# No OIDC_CLIENT_SECRET — the Temper AS uses public PKCE clients.
```

`OIDC_DISCOVERY_URL` points the UI at the AS's RFC 8414 metadata (the AS does not serve
`/.well-known/openid-configuration`). Ensure `temper-ui`'s `<app-url>/auth/callback` is listed
in `AS_CLIENTS`. `OIDC_PUBLIC_CLIENT=true` is required for this secret-less path — without it,
the UI fails fast at startup rather than silently running with no client secret.

> **Single-origin ACS and CSRF (SAML only).** In the single-origin topology, `temper-ui`
> reverse-proxies `/oauth` to the API, so the SAML ACS is reached at `<app-url>/oauth/saml/acs`.
> The SAML **HTTP-POST binding** delivers the assertion as a browser-submitted form `POST` *from
> the IdP's origin* — a legitimately cross-origin POST that SvelteKit's built-in origin CSRF
> check would otherwise reject with `403 Cross-site POST form submissions are forbidden` before
> the proxy could forward it. `temper-ui` handles this: the built-in check is disabled and the
> equivalent origin guard is re-implemented in `hooks.server.ts` (scoped to the UI's own
> routes), after the proxied surface — including the ACS — has already been short-circuited
> upstream. The ACS POST is authenticated by the SAML layer itself (signature, audience,
> destination/recipient, replay guard), not by an `Origin` match. **No operator action is
> required** — this is built in. The **OIDC path does not hit this** at all: its callback
> completes as a `GET` redirect, which CSRF does not touch.

### Signing out

The AS advertises `end_session_endpoint` (`/oauth/logout`). The UI's **Sign out** button posts to
the UI, which ends the session's refresh chain at the AS server to server, clears its cookie, and
sends the browser through `/oauth/logout` back to the UI. To land users back on the UI rather than
on the AS's signed-out page, register the UI's address:

```bash
AS_POST_LOGOUT_REDIRECTS='{"temper-ui":["https://<app-url>"]}'
```

The UI sends its `APP_URL` as the address, and the AS matches it exactly, so the entry must be the
UI's `APP_URL` character for character (a trailing `/` on one and not the other does not match).
Until the entry is set, sign-out still ends the session and lands on the AS's signed-out page.

What sign-out ends, and what it does not:

- **Temper's session ends.** The UI cookie is cleared and the refresh chain is ended, so the
  refresh token the UI held is refused from then on. The AS keeps no session of its own between
  logins, so the next sign-in goes through `/oauth/authorize` and the IdP again.
- **A SAML IdP's session does not end.** Sign-out does not attempt SAML single logout. If the
  user's IdP session is still live, the next sign-in may complete at the IdP without a prompt.
- **An OpenID Connect provider's session ends, once the person confirms it.** While an OIDC
  connector is active and the provider's discovery document names an `end_session_endpoint`,
  `/oauth/logout` sends the browser there before landing it, and the provider sends it back to
  `/oauth/oidc/logout-callback`. That address must be registered with the provider exactly (step 1
  of [Sign in through an OpenID Connect upstream](#sign-in-through-an-openid-connect-upstream)). The
  AS keeps no `id_token` to send as `id_token_hint`, so the provider asks the person to confirm
  signing out: on Auth0, one confirmation page. Confirming ends the provider's session, and the next
  sign-in prompts there. Declining leaves the provider's session open; temper's session has already
  ended either way. A provider that refuses an end-session request without `id_token_hint` shows its
  own error page instead, again with temper's session already ended. Where the person lands
  afterwards is still decided only by `AS_POST_LOGOUT_REDIRECTS`, checked again on the way back; an
  address it does not register lands on the signed-out page. If the provider names no end-session
  address, or reading the connector and its discovery fails or takes longer than three seconds,
  sign-out ends temper's session only and lands directly.
- **Access tokens already issued stay valid until they expire** (`AS_ACCESS_TTL_SECONDS`, 15
  minutes by default). Sign-out ends the chain that would renew them; it does not recall them.
  A refresh already in flight when the chain ends (another open tab, say) can still return one
  access token, which nothing can renew. The UI does not use it: the browser remembers which
  sign-in it signed out of.

## Connect MCP clients (Claude Desktop / Claude Code)

The remote MCP server (`/mcp`) is served from the same deployment and authenticates against
the Temper AS via OAuth. MCP clients find the AS through the MCP server's RFC 9728
protected-resource metadata, read the AS's RFC 8414 metadata, and **register themselves
dynamically (DCR)** — current Claude Code/Desktop ignore a client-side `client_id` and fall back
to DCR regardless. On a SAML instance the AS metadata's `registration_endpoint` is
`https://<instance>/oauth/clients`. For a public MCP client it mints nothing and stores nothing:
it answers with the one pre-registered MCP `client_id` and echoes back **only** the requested
redirect URIs that client is already allowed. The allowlist is never widened by a registration,
so the `/oauth/authorize` open-redirect protection is unweakened. To enable it:

1. **Set the MCP resource indicator.**

   ```text
   MCP_AUDIENCE=https://<instance>/mcp
   ```

   - `AS_ISSUER` stays the authorization-server issuer (`https://<instance>`) — an issuer is not
     a resource.
   - `AS_AUDIENCE` and `AUTH_AUDIENCE` stay the API/default audience (`https://<instance>/api`).
   - `MCP_AUDIENCE` names the MCP resource. It is independent of `AS_AUDIENCE` — they need not
     be equal, and on this shape they are not. It must be a URI.
   - **Every participating function or process receives the same value**: whatever serves
     `/oauth/*` (the authorization server, which serves the resource), whatever serves `/mcp`
     (which advertises it) and whatever serves `/api` (which accepts it — the MCP server relays
     every tool call to the API with the caller's own token). With project-level env that is one
     variable; with per-function env (see [MCP relay credential](#mcp-relay-credential-optional-recommended))
     declare it on all three. Redeploy afterwards — a function's environment is bound to its
     deployment.
   - Omitting it keeps the single-audience fallback: the MCP server advertises the API audience
     as its resource. Strict MCP clients require the advertised resource to equal the MCP server
     URL or its origin, so with `AUTH_AUDIENCE=https://<instance>/api` they refuse to sign in.

   Both doors accept a token for either audience — see
   [The Trust Boundary](../concepts/trust-boundary.md). The split is for resource discovery, not
   a privilege boundary between HTTP and MCP.

2. **Set `MCP_CLIENT_ID`** to a client id of your choosing, `<mcp-client-id>` (conventionally
   `temper-mcp`), wherever `/oauth/*` is served. It must also be a key in `AS_CLIENTS`. Without
   it, registration answers `503 temporarily_unavailable`.

3. **Register each remote client's callback under that client in `AS_CLIENTS`.** Start from the
   value the deployment currently has — read it where you set it (on Vercel, the project's
   environment variables page, or `vercel env pull`). Do not regenerate it with
   `temper admin saml provision`: that also mints a new signing key and reconcile secret. Add one
   key, or append to it if it exists, and **preserve every entry already there**. For an instance
   configured as in this playbook the result looks like:

   ```json
   {
     "temper-cli":     ["https://<instance>/api/auth/cli-callback"],
     "temper-ui":      ["https://<app-url>/auth/callback"],
     "temper-desktop": ["https://<instance>/api/auth/cli-callback"],
     "<mcp-client-id>": [
       "<existing-callbacks>",
       "<remote-client-callback>"
     ]
   }
   ```

   plus any other client your instance already lists (for example the Slack-link client).

   - **Edit, never replace.** `AS_CLIENTS` is the whole allowlist for every client on the
     instance. Pasting an example over it silently removes whichever callbacks the example lacks,
     and those sign-ins fail.
   - **Remote (HTTPS) callbacks match exactly** — scheme, host, path, trailing slash. Take the
     value from the remote client's own public documentation; for the Claude Desktop / web
     connector those are `https://claude.ai/api/mcp/auth_callback` and
     `https://claude.com/api/mcp/auth_callback`.
   - **Loopback callbacks are matched by path**, port and loopback host ignored (RFC 8252 §7.3),
     because native clients such as Claude Code listen on an ephemeral port. A port-less entry
     with the client's callback path — `http://127.0.0.1/callback` for Claude Code — matches
     `http://127.0.0.1:<random>/callback` and its `localhost` / `[::1]` spellings. Loopback
     matching never applies to an HTTPS callback. A loopback entry with the wrong *path* is the
     loopback equivalent of an inexact HTTPS callback.
   - A callback that is not registered is not an error at registration time — it is **filtered
     out** of the registration response, and the client then fails at sign-in. The check below
     catches that first.

4. **Audience/issuer alignment is enforced at boot** — you do not have to remember it. The AS
   mints `iss = AS_ISSUER` and, by default, `aud = AS_AUDIENCE`; both doors validate the one
   issuer and the instance's accepted-audience set. If these disagree, the process **refuses to
   start** and names the offending variable:

   | AS mints | The instance validates | Enforced requirement |
   | --- | --- | --- |
   | `AS_ISSUER` | `AUTH_ISSUER` | `AS_ISSUER == AUTH_ISSUER`, byte for byte |
   | `AS_AUDIENCE` | `AUTH_AUDIENCE` | `AS_AUDIENCE == AUTH_AUDIENCE` |
   | `MCP_AUDIENCE`, for a flow that requests it | `MCP_AUDIENCE` | must be a URI; no equality rule |
   | (its JWKS) | `JWKS_URL` | `JWKS_URL == $AS_ISSUER/oauth/jwks` |

   An authorization request may name its resource; the AS accepts only a member of its served
   set (`AS_AUDIENCE`, plus `MCP_AUDIENCE` when set), mints it into the token, and keeps it
   across every refresh of that session.

### Check discovery and registration

Four deployment-neutral checks, run before anyone tries to sign in. Each uses only public,
unauthenticated endpoints.

```bash
# 1. The protected-resource metadata advertises the MCP resource.
curl -sS https://<instance>/.well-known/oauth-protected-resource | jq .

# 2. An unauthenticated MCP call points at that document.
curl -sS -D - -o /dev/null -X POST https://<instance>/mcp

# 3. Registration echoes the callback you registered.
curl -sS -X POST https://<instance>/oauth/clients \
  -H 'content-type: application/json' \
  --data '{"client_name":"verification","redirect_uris":["<remote-client-callback>"],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none"}' \
  | jq .

# 4. The authorization server serves the MCP resource for that client and callback.
curl -sS -o /dev/null -w '%{http_code}\n' -G https://<instance>/oauth/authorize \
  --data-urlencode response_type=code \
  --data-urlencode client_id=<mcp-client-id> \
  --data-urlencode redirect_uri=<remote-client-callback> \
  --data-urlencode code_challenge=verificationverificationverificationverific \
  --data-urlencode code_challenge_method=S256 \
  --data-urlencode state=verification \
  --data-urlencode resource=https://<instance>/mcp
```

Expect:

1. `"resource": "https://<instance>/mcp"` — not `https://<instance>/api`. The API audience here
   means `MCP_AUDIENCE` is unset or has not reached the MCP function. `authorization_servers` is
   `["<AS_ISSUER>"]`, exactly as you set it, trailing slash or not, and the `issuer` of
   `https://<instance>/.well-known/oauth-authorization-server` is the same string. A strict MCP
   client compares the two byte for byte.
2. `401` with a `WWW-Authenticate: Bearer … resource_metadata="https://<instance>/.well-known/oauth-protected-resource"`
   header.
3. `"client_id": "<mcp-client-id>"` and `"redirect_uris": ["<remote-client-callback>"]` — the
   requested URI, echoed as sent (a loopback callback comes back with its port). An empty
   `redirect_uris` means that callback is not allowed under `<mcp-client-id>` in `AS_CLIENTS`:
   not an exact match for an HTTPS callback, or no loopback entry with that path. This call
   creates nothing; it is safe to repeat.
4. `302` — a redirect to the instance's `/oauth/saml/login`, the hand-off to your IdP. A `400` means the authorization server
   refuses the request: `requested resource is not served by this authorization server` when
   `MCP_AUDIENCE` has not reached the functions serving `/oauth/*`, `unregistered client_id or
   redirect_uri` when check 3's callback is wrong there. This call records a short-lived pending
   sign-in that expires unused.

These establish discovery, registration, and that the authorization server will mint the MCP
resource. They do not prove the API accepts it: a complete check signs in from the client —
through your SAML IdP — and runs one read-only tool call, which is relayed to the API.

Then add the server to Claude Code and authenticate:

```bash
claude mcp add --transport http temper https://<instance>/mcp
# then /mcp → authenticate
```

## Verify

1. `temper auth login` → a browser opens to your IdP; after SAML login the CLI receives a
   token.
2. `temper auth status` (or any authenticated command) succeeds.
3. A `kb_profiles` row and a `kb_profile_auth_links` row (with
   `auth_provider = saml:<idp-key>`) are created for the user on first login.

## Deactivating an account (authn control)

Team membership is **authorization**; it does not control whether an account can log in. To
stop an account from authenticating at all — regardless of what the IdP asserts — deactivate
the principal's system access:

```bash
temper admin access deactivate <profile-uuid>
```

A deactivated principal is rejected by the API auth middleware (`401`) even with a valid
token. This never deletes the profile or its history, and it is independent of SAML group
provisioning (`temper admin access reactivate <profile-uuid>` restores the prior standing).
Reconcile/deprovisioning of a team never deactivates a principal.

> Deactivation is enforced by the shared authorization seam, so **both** surfaces — `temper-api`
> and `temper-mcp` — refuse a deactivated principal, in different shapes. The API answers `401`.
> MCP still completes `initialize`, because its endpoint checks only that the token is valid, and
> then answers every tool call that reaches the API with its own terminal "account has been
> deactivated" error when the API refuses it. `describe_schema` answers from vocabulary built into
> the server, so it still answers. See [The Trust Boundary](../concepts/trust-boundary.md).

## Running it as the applier

The `saml-setup.sh` script automates the `temper admin saml` sequence above from a declarative
profile (`saml-profile.yaml`) — it loops `provision` / `map-group` / `verify`. Run from a repo
checkout:

- **Dry-run** — prints the commands without executing:
  `saml-setup.sh --profile saml-profile.yaml --dry-run`
- **Emit only (default)** — env bundle + `kb_saml_idp` SQL, safe to run anytime, no DB writes:
  `saml-setup.sh --profile saml-profile.yaml`
- **Apply** — writes the `kb_saml_idp` row, applies group mappings, verifies against the live
  DB (needs `DATABASE_URL` + `psql`; run post-migrate, and after the org-bootstrap teams exist):
  `DATABASE_URL=postgresql://… saml-setup.sh --profile saml-profile.yaml --apply-db`

It needs `yq` to read the profile and `temper` on PATH. Emit-by-default and idempotency are
inherited from the underlying `temper admin saml` commands, not reimplemented by the script. It
is the SAML sibling of `system-bootstrap.sh` (kept separate so that script stays usable for
Auth0/Okta-OIDC installs) — see [enterprise install](./enterprise-install.md) for how the two
appliers interleave across the full install timeline.

## Limitations

- **Reconcile-on-login only.** Profile attributes refresh when the user logs in; there is
  no live deprovisioning.

  **The bound to state is `AS_REFRESH_CHAIN_MAX_SECONDS`, not `AS_ACCESS_TTL_SECONDS`.** A session
  survives across access-token expiries by refreshing, so the access TTL describes how often a
  token is reminted, not how long a session lives. What bounds the session is the **chain's**
  lifetime: every refresh token belongs to a chain whose deadline is stamped at the last full SAML
  login and inherited unchanged by every rotation. Once it passes, the only way forward is a fresh
  login — which reconciles against the IdP, and brings the user's team reach back into agreement
  with what the IdP confers today.

  So the figure to give a review board for IdP-side removals is
  **`AS_REFRESH_CHAIN_MAX_SECONDS` + `AS_ACCESS_TTL_SECONDS`** — 90 days plus 15 minutes on the
  defaults. Lower `AS_REFRESH_CHAIN_MAX_SECONDS` to shorten it, at the cost of how often your users
  re-authenticate.

- **An administrator's revoke or deactivation is immediate, and does not wait for any of the
  above.** Revoking or deactivating a principal ends their live refresh chains in the same
  transaction as the standing change, and no later sign-in mints them a new one. This is the path to use when you need a
  departure to take effect now; the chain lifetime is the backstop for the case nobody acted on.
  For a departure, deactivate rather than revoke:
  [Offboard a Departure](./offboard-a-departure.md#deactivate-for-a-departure-revoke-for-a-dispute)
  says why.

  **What a revoked principal can still do, stated exactly**, because "immediate" is easy to
  over-read. They can complete a SAML sign-in and receive an **access token** — deliberately, since
  reaching `/api/access/review-request` to contest the revocation requires one. That token is
  refused on every data route, and it is **not** renewable: no refresh chain is minted for them, so
  it expires within `AS_ACCESS_TTL_SECONDS` and is not carried forward. A **deactivated**
  principal's sign-in completes the same way, but its token is refused on every route, the
  review request included. If you need the sign-in itself to stop, disable the account at your
  IdP — that is the control temper does not own.

  A principal who has *not yet been approved* (or whose request was declined) keeps refreshing
  normally — also deliberately. Nothing has been taken away from them, and they hold a token in
  order to reach the join-request endpoints and ask for access; removing it would make asking
  harder, not safer.

> [!IMPORTANT]
> **Upgrading an existing SAML deployment?** `INTERNAL_RESOLVE_URL` is new, and nothing sets it for
> you — `temper admin saml provision` emits it only into a freshly generated bundle. Without it the
> AS cannot record which principal a refresh chain belongs to, so **an administrator's revoke or
> deactivation ends no chains** and the only remaining bound is `AS_REFRESH_CHAIN_MAX_SECONDS`. Logins and refreshes
> keep returning `200` throughout, so there is no failure to notice at the client.
>
> **The first signal** is the health check: every login, and every refresh of a chain with no
> owner, records the failed resolve, and `/api/internal-calls/health` reports the
> `principal_resolve` channel as `sustained` with cause `config_missing` and the variable named.
>
> **A second signal** is the API's `standing terminal ended no refresh chains` warning when
> you revoke or deactivate someone — but read its `ownerless_live_chains` field, not merely its presence. That
> warning is also the normal outcome for a machine principal and for anyone who simply was not
> signed in; a **non-zero** `ownerless_live_chains` is the part that means the authorization server
> is not recording owners at all. Add the variable, pointing at your API origin's
> `/internal/principal/resolve`, before relying on either.
- **Single active IdP** per instance, **SP-initiated** flows only.
- **Single issuer** per instance: an instance is either an AS/SAML instance (`AS_ISSUER` set)
  or an Auth0/OIDC instance, not both.
- Role/team mapping from SAML attributes is available once groups are configured (see
  [Map IdP groups to Temper teams and roles](#map-idp-groups-to-temper-teams-and-roles)).

## Watch for replayed refresh tokens

Refresh tokens are single-use: exchanging one revokes it and issues a successor. If a **spent**
token is presented again, one of two things happened — a client retried an exchange whose response
it never received (or raced two refreshes at once), or **someone else has a copy of the chain**.
RFC 6819 §5.2.2.3 treats the second as the more likely reading once enough time has passed, and
temper acts on it: the whole chain is ended, so the copy and the original both stop working and the
user signs in again.

**`AS_REFRESH_REPLAY_GRACE_SECONDS` is where you set the line between the two readings.** Inside
the window the replay is refused but the chain survives; outside it, the chain is ended.

Ten seconds is the default, and the width is worth understanding before you change it. The server
only ever sees the party that *lost* a rotation race, and cannot tell whether the one that won was
your user or someone holding a copy — so inside the window it lets the winner keep the session and
records the presentation as benign. Every second of width is a second in which a fresh theft gets
that treatment. What the window buys is the client that had two refreshes in flight at once, which
is one exchange still resolving and takes well under a second. A client that merely lost a response
and retried holds no live token either way, so a narrow window costs it nothing but a row in the
table below.

Raise it if you run clients on unreliable networks and would rather read past those rows — **up to
one hour, which is the widest value honoured**; anything larger, negative or non-numeric is read as
a units slip, logged, and replaced by the ten-second default. Set it to `0` for the strictest
reading, where any replay ends the chain.

Either way **the event is recorded**, so you can answer "has any chain been replayed?" without
having retained logs:

```sql
SELECT * FROM vw_oauth_refresh_replays;
```

A row means a spent refresh token came back. **Rows are not by themselves alarming** — a client
that loses a response and retries produces one, so a healthy instance accumulates some. Read
`hostile_count` first; it is the count of presentations that fell outside the grace window.

An empty result means nothing was *recorded*. That is not quite the same as nothing having
happened: if the server could not write the record it says so in its logs (`could not record or act
on a refused rotation`), which is the one case where this table and the logs have to be read
together.

| Column | Read it as |
| --- | --- |
| `profile_handle` | Who held the chain. `NULL` if the AS could not record an owner — see the `INTERNAL_RESOLVE_URL` note above; the replay is still real. |
| `first_replay_age` | How long after the rotation the token reappeared — the age the server judged it on, not a later reading. **Seconds is *consistent with* a client retry, not proof of one**: a credential stolen and used immediately also reappears in seconds. **Hours or days is consistent with theft, and also with a client that lost a response and retried much later** — a CLI whose refresh timed out on its side presents the old token on its next run. Read it with `tokens_revoked`. When the database committed a rotation but its reply never reached the AS, the client was told `temporarily_unavailable`, no successor exists, and the row shows `tokens_revoked = 0` (a lost success response shows `1`, since the successor the client never received was live); the AS also logs `the token store did not answer the refresh rotation` shortly after `rotated_at`. That line carries no token or chain identifier, so it can only be matched by time, and its absence proves nothing. |
| `replay_count` / `hostile_count` | How many times it was presented, and how many of those fell outside the grace window. `hostile_count = 0` on a chain you did not expect to be racing is still worth a look. |
| `chain_ended` / `chain_ended_at` | Whether the chain was ended in response, and when. |
| `tokens_revoked` | How many live tokens the ending actually revoked. `0` alongside `chain_ended` means the chain held nothing live at that moment — it is still ended, and no successor can be minted into it. |

A replay ends **that chain only** — not the principal's other sessions, and not their ability to
sign in again. If you conclude a credential really was stolen, revoke the principal:

```bash
temper admin access revoke <profile-id> --reason "refresh chain replayed"
```

That ends **every** chain they hold and stops the next sign-in from minting a new one — see
[Limitations](#limitations) for exactly what a revoked principal can still do.

> [!NOTE]
> **What this view covers:** chains issued by this instance from this version onward. Earlier
> chains are bounded by `AS_REFRESH_CHAIN_MAX_SECONDS` and are gone within that window, so an empty
> result means "nothing recorded", which becomes "nothing happened" once your longest chain has
> turned over.

## What is kept, and for how long

Three tables back the authorization server, and a row lands in one of them on **every** login. A
daily sweep (`/api/as/reap`, gated by the same `EMBED_DISPATCH_SECRET` bearer as the other internal
crons — no separate secret to set) deletes rows once they are past a floor. It deletes **at most
50,000 rows per table per night**, so a backlog accumulated before you upgraded drains over as many
nights as that arithmetic gives you rather than in one statement — check `count(*)` on the three
tables if you want to know how long.

| Table | A row per | Deleted once |
| --- | --- | --- |
| `kb_saml_replay` | consumed SAML assertion | `AS_SAML_ASSERTION_MAX_SECONDS` has passed since the row's stamped `expires_at` — so never sooner than that long after the assertion was consumed |
| `kb_oauth_flow` | authorization-code flow (including abandoned ones) | 1 day past `expires_at` |
| `kb_oauth_refresh_tokens` | issued refresh token | 30 days past **both** its own expiry **and** its chain's `chain_expires_at` |

> [!IMPORTANT]
> **Apply migrations before the first sweep runs.** The sweep's indexes and its evidence constraint
> ship as a migration and it is built to run with them in place; run it first and it will simply
> make less progress per night.

**Two of these floors are security properties, not housekeeping.**

A `kb_saml_replay` row is what stops a captured assertion being presented twice. Temper does not
read your IdP's `NotOnOrAfter`, so the row's own `expires_at` is an assumption about it rather than a
statement of it — which is why the sweep subtracts `AS_SAML_ASSERTION_MAX_SECONDS` instead of
trusting that stamp. **If your IdP issues assertions valid for longer than an hour, raise this
variable before the first sweep runs.** Leaving it too low deletes assertion ids that are still
replayable; leaving it too high costs you an assertion id and a timestamp per login.

A spent refresh token is kept until its whole chain is dead because that is what makes a **stolen**
one detectable: a rotated token presented again is recognised however long ago it expired, and the
chain is ended in response. Reaping on the token's own expiry would quietly turn that into an
ordinary "invalid grant".

**Detection does end when the row does.** A replay of a token whose chain died more than 30 days ago
is answered with a plain `invalid_grant`, logs nothing and records nothing. Before this sweep
existed nothing was ever deleted, so that reach was unbounded; 30 days past a dead chain is the
bound it now has.

Evidence already recorded in `kb_oauth_refresh_replays` is a different matter: **the sweep never
deletes it, at any age.** It filters those rows out, and underneath that the foreign key is
`ON DELETE RESTRICT`, so the database refuses the delete even if some future caller forgets the
filter. Nothing you can see through
[`vw_oauth_refresh_replays`](#watch-for-replayed-refresh-tokens) is aged out from under you.

Deleting the **profile** a replay belongs to does remove that row, because it cascades from
`kb_profiles` — retention and erasure are different acts, and only the first is what this sweep
does.

Every run logs what it deleted per table, including a run that deleted nothing. Server logs are
JSON, so the record looks like this (fields elided):

```json
{"level":"INFO","fields":{"message":"AS retention sweep complete","saml_replay":1204,
 "oauth_flow":880,"refresh_tokens":0,"more_pending":false,"assertion_window_seconds":3600.0}}
```

`more_pending` is `true` when a table stopped because it hit the 50,000-row cap rather than because
it ran out — the next night's run continues from there. `assertion_window_seconds` echoes the floor
the run actually used, which is the quickest way to confirm a change to
`AS_SAML_ASSERTION_MAX_SECONDS` reached the process.

## Further reading

- **The auth-identity contract this mode configures:**
  [Auth identity](../concepts/auth-identity.md).
- **The security model this playbook implements:**
  [The Trust Boundary](../concepts/trust-boundary.md).
- **The internal reconcile channel between the AS and the API:**
  [The SAML reconcile channel](../concepts/saml-reconcile-channel.md).
- **The base deployment this page builds on:**
  [Self-hosting Temper](./self-host-temper.md).
- **The full enterprise install sequence:**
  [enterprise install](./enterprise-install.md).
- **What the architecture fixes vs. what a deployment chooses:**
  [temperkb.io/operating/deployment](https://temperkb.io/operating/deployment).
