# Offboard a Departure

**For operators** — someone with system-admin standing on a Temper deployment, handling a
person who has left.

By the end you will have ended a departing person's access to the deployment and the credentials
behind it, handed off the work they owned, and know the figure to quote when nobody acts at all.
Nothing here deletes content: a normal departure erases nothing, and every act in this
runbook is reversible by design (see [What this does not cover](#what-this-does-not-cover)).

## Prerequisites

- **System-admin standing** on the deployment — `temper admin access` and `temper admin ledger`
  are admin-gated. See [The Trust Boundary](../concepts/trust-boundary.md) for what that gate
  is and where it is enforced.
- **The departing person's profile UUID.** `temper team show <team>` prints the roster — each
  member's profile UUID, handle, role, and `source` — and is the only place to read a
  teammate's id. If you share no team with them, a team owner who does can read it for you.
- **The teams they belonged to.** `temper team show` on each, or ask their manager. Step 2 is
  per-team and there is no all-teams sweep.
- **Owner or maintainer on each of those teams** — step 2 is authorized by team role, not by
  system-admin standing. If you do not manage a team, its owner or a maintainer runs that step;
  see [Run a Team](./run-a-team.md).
- **For the staleness readout only:** `psql` and the database connection string. Steps 1 and 2
  need neither.

## Why deactivation is the acting control

If your deployment derives team membership from IdP groups, it is natural to reach for the IdP
first: remove the person from the mapped group there and expect their Temper reach to follow.

It does not follow on its own. Temper reconciles IdP-derived memberships **when the user logs
in** — that is the only trigger, and there is no background poll and no SCIM. So an IdP-side
group removal takes effect on the departing person's *next successful login*, which is a login
they have no reason to perform.

Where Temper is the authorization server, whether people sign in through a SAML IdP or an OpenID
Connect provider, blocking or deleting the person at the provider does not end their Temper sessions
either. The provider is asked about them only when they sign in, so a session they already hold
keeps refreshing without asking it, up to [the bound below](#the-bound-when-nobody-acts). What the
provider's block does stop is their next sign-in. To end the sessions, deactivate or revoke them in
Temper.

This is also why the staleness readout below is a **diagnostic and not a control**. A fresh
`last_reconciled_at` says a user's reach agreed with what the IdP asserted at their last
sign-in. It does not say their reach agrees with the IdP now, and it is not the thing that
ends a departure.

**`temper admin access deactivate` is.** It takes effect in the transaction you run it in and
waits for no login, which is why it is step 1.

## Deactivate for a departure, revoke for a dispute

Temper has two acts that end a person's admission, and both share the property above. Each also
demotes the person from system-admin if they held it. Where Temper is the authorization server
(`AS_ISSUER` is set, whether people sign in through SAML or an OpenID Connect connector), each also
ends their live refresh chains in the same transaction, so no held credential is carried forward and
no later sign-in mints a renewable session; step 1 says what that depends on. On a deployment whose
tokens an external provider such as Auth0 issues itself, that provider's refresh tokens are
untouched, and the standing change decides what every token it mints can reach. The two acts differ
in what that is:

| | `temper admin access deactivate` | `temper admin access revoke` |
| --- | --- | --- |
| **What they can still reach** | No authenticated route. The API refuses every authenticated request with `401`, the self-service routes included, and every MCP tool call that reaches the API fails with a terminal "account has been deactivated" error (`describe_schema` reads only vocabulary built into the server, so it still answers). | The self-service routes, such as their own profile, their invitations, and a review request contesting the revocation. Every route that reads or writes content refuses them. |
| **Legal from** | Every live standing: approved, denied, requested, or revoked. | Approved only. |
| **Why, on the record** | No free text. The ledger records who acted and the standing it moved from and to. | `--reason`, required, carried on the ledger for whoever reviews a contest. |
| **Reversed by** | `temper admin access reactivate`, which restores the standing they held before, but not system-admin. | `temper admin access approve`, which does not restore system-admin either. |

Neither reversal restores system-admin: re-grant it with `temper admin promote`. Ended refresh
chains stay ended, so the person signs in again.

**Deactivate for a departure.** Someone who has left has nothing to contest through Temper and no
reason to reach any route, so leave none open.

**Revoke for an access dispute**, where the person is still in the organization and may contest the
decision. A revoked person keeps exactly the door a contest needs: a review request reaches the
operators' queue (`temper admin reviews list`), and your reason is on the ledger
(`temper admin ledger --subject kb_profiles:<uuid>`) for whoever decides it. Reaching it takes a token, which is why a revoked
principal can still complete a sign-in. Exactly what that token can and cannot do is stated in the
SAML playbook's [Limitations](./self-host-with-saml.md#limitations).

## The sequence

### 1. Deactivate them

```bash
temper admin access deactivate <departing-uuid>
```

In one transaction this sets the principal's standing to deactivated and demotes them from
system-admin if they held it. Where Temper is the authorization server, the same transaction ends
their live refresh chains, so no held credential is carried forward and no later sign-in mints a
replacement; both need `INTERNAL_RESOLVE_URL`, as the note below says. On a deployment whose tokens
an external provider issues itself, that provider's refresh tokens are untouched, and every token it
mints meets the refusal that follows. From then on the API refuses every authenticated request they
make with `401`, even with a validly signed token, and every MCP tool call that reaches the API
fails with a terminal "account has been deactivated" error. Of the MCP tools, only
`describe_schema`, which reads only vocabulary built into the server, still answers.

**It takes no reason.** The ledger entry records who acted and the standing it moved from and to,
and nothing else. Keep the why (the departure date, who asked) in your own offboarding record.

**`deactivate` is legal from every live standing**: approved, denied, requested, or revoked. That
includes someone you revoked earlier, so it also finishes a departure that began as a dispute. It
refuses only a principal who is already deactivated.

**Decide a pending join request before you deactivate.** If the person has a join request open
(`temper admin requests list`), decide it first with `temper admin requests review <id>
--approve` or `--reject`. Deactivation leaves the request pending, and while the person is
deactivated it cannot be decided: Temper refuses the decision with a `409` that names the
deactivation, because only `temper admin access reactivate` lifts it. A request left open stays
parked until someone reactivates them.

**This is a standing act.** It moves the principal's *admission* to a deactivated state that
`temper admin access reactivate` restores from, back to whatever standing they held before. It is
the same act the SAML playbook's
[deactivating an account](./self-host-with-saml.md#deactivating-an-account-authn-control)
describes as the authn control: a deactivated account stops *authenticating* at all.

A deactivated person can still complete a sign-in at your IdP. Where Temper is the authorization
server, that sign-in gets a short-lived access token and no refresh token. Whoever issued the token,
every route refuses it. If you need the sign-in itself to stop, that is your IdP's control, not
Temper's.

> [!IMPORTANT]
> **`INTERNAL_RESOLVE_URL` must be set for this step to end refresh chains, and for a later
> sign-in to be refused a new one.**
> `temper admin saml provision` emits it only into a freshly generated bundle, so a SAML deployment
> upgraded from before it existed will not have it. Logins and refreshes keep returning `200`
> without it, and `/api/internal-calls/health` reports the `principal_resolve` channel, while people
> are signing in, as `sustained` (`config_missing`). After deactivating, read the API's
> `standing terminal ended no refresh chains` warning: a **non-zero** `ownerless_live_chains` means the
> variable is missing. Point it at your API origin's `/internal/principal/resolve`, and redeploy or
> restart the authorization server so it reads the change. It then resolves each ownerless chain's
> owner at its next refresh, and the person's chain is refused there; running `deactivate` again is
> refused, since they are already deactivated. See [the upgrade note in the SAML
> playbook](./self-host-with-saml.md#limitations).

**Confirm it landed** — the ledger is the record, and reads back by subject:

```bash
temper admin ledger --subject kb_profiles:<departing-uuid>
```

The deactivation appears as a `principal_standing_changed` entry carrying the prior state, the
resulting state, and who acted. A revoke's entry also carries the reason you gave.

### 2. Hand off what they owned

Ownership does not move on its own — a deactivated principal still owns every resource they
owned a minute earlier. Run this once **per team** they belonged to:

```bash
temper team reassign acme-eng --from <departing-uuid> --to <successor-uuid>
```

`--to` must be a current member of that team; `--from` need not be, so this works after step 1
and after they have been removed from the team. One transaction, and provenance is untouched.

**What it reaches, exactly.** Every resource the departing person owns that is homed in a
*live* context **shared to that team**. Three things are therefore out of scope and stay with
them:

- resources in their own contexts that were never shared to a team,
- resources in a context that has since been retired, and
- resources homed in a cognitive map rather than a context — map interiors are not personally
  owned, and both reassign paths refuse them.

There is no command that sweeps the first of those. A personal context is theirs, and moving it
is a decision rather than an offboarding step. That is the general rule and not a gap in this
sequence: ownership is held directly, so withdrawing a share never moves it. See
[Ownership is not a grant from a team](../concepts/authoring-authorization.md#ownership-is-not-a-grant-from-a-team).

Finally, the membership row itself. Which command applies — or whether one does — depends on
how the membership was created, and `temper team show` prints a `source` for each member.

**`native`** — added directly, by `temper team add-member` or an invitation:

```bash
temper team remove-member acme-eng <departing-uuid>
```

Run it **after** the reassign. On success it reports what the departing member still owns in
this team's contexts, computed by the same query the reassign moves, so the two cannot
disagree — which turns the removal into a check: nothing reported means the reassign reached
everything it could. If the departing member is the team's only `owner`, the removal is refused
until another owner exists; promote a successor first.

#### Machines whose key they hold leave with them

When a person's row on a team is removed by `remove-member`, by their own leave, or by SAML
reconcile, every machine on that team whose key they hold, or can still mint, is removed in the same
transaction. Your key leaves with you. Over the machine's live (unrevoked) credentials, that means
any of these:

- they minted its current secret: they registered it and nobody has rotated it since, or they
  rotated it last;
- they registered it, and a rotation away from them is still inside its grace window;
- they own the team that owns it, other than the team they are leaving, so they could rotate it
  later.

Nothing else keeps such a machine on the team. That includes another owner of its owning team
still being on the team, and the team owning the machine itself, if the departing person minted
its key.

This also means a workload running on such a machine **stops reaching that team the moment they
leave it**. Check before you run the removal:

```bash
temper admin machine list --include-revoked --format json > machines.json
jq '.[] | select(.revoked_at == null) | select(.registered_by_profile_id == "<departing-uuid>" or .secret_rotated_by_profile_id == "<departing-uuid>") | {id, label, profile_id, team_id, last_seen_at}' machines.json
```

`team_id` there is the machine's **owning** team, not the teams it sits on. Machines owned by a team
the person owns count too: list those owning teams' machines the same way. A recent `last_seen_at`
means the machine is in use. To keep one the team depends on:

- **Take its key first.** Have an owner of its owning team who is staying rotate it, with
  `temper admin machine rotate-secret <id>`, before the person is removed, and redeploy the new
  secret. The key is then theirs, and the machine stays. This does not help when the departing
  person owns its owning team and stays an owner there. Remove them from that team too, or move
  the workload.
- **Or replace it.** A staying owner registers a new machine owned by the team, with its reach:
  `temper admin machine issue --label "<label>" --owner-team <team> --team <team>`.
- **Tell its users first.** Removal is immediate, and nothing warns the machine.

Each machine removed this way is recorded as its own `team_membership_changed` entry, with `via`
`machine_reach`, the same actor as the person's removal (none for SAML reconcile), and the **same
`correlation_id`**. Read the departure and everything it deprovisioned as one act:

```bash
temper admin ledger --subject kb_teams:<team-uuid>
```

> [!NOTE]
> Deactivating the person (step 1) does not pass through this removal, and no standing change
> removes a team row, auto-join rows included. Their machines are principals of their own, and keep
> their teams and credentials until the removals above run, or until you revoke each machine
> (`temper admin machine revoke <id>`).

**`idp`** — created by SAML reconcile from a mapped group. `remove-member` refuses it, by
design: those rows belong to reconcile. Remove the person from the mapped group at your IdP,
which reconcile applies if they ever sign in again. The row grants nothing meanwhile — step 1
ended their admission, and admission is read on every request regardless of what team rows
exist. Note the consequence for the paragraph above: an IdP-mapped team yields no residual
report, so the reassign is the last step you can run there.

## Afterwards, on a SAML deployment: the staleness readout

The staleness readout answers a question the deactivation does not — how stale the login-triggered
path has become for **everyone else**. It cannot confirm this departure, and does not need to;
step 1 did that.

The query, its NULL-versus-sentinel semantics, and what `last_signal_was_missing` means live in
one place:
[Seeing when each user's reach was last reconciled](./self-host-with-saml.md#seeing-when-each-users-reach-was-last-reconciled).

The departing person's own row will show a `last_reconciled_at` from before they left, and will
keep showing it. That is the expected reading and not a residue to clean up: the column records
when a reconcile last ran, and no reconcile has run for someone who is not logging in.

## The bound when nobody acts

Steps 1 and 2 are the answer for a departure someone knows about. If an IdP-side removal happens
and no administrator runs them, the figure to give a review board is
**`AS_REFRESH_CHAIN_MAX_SECONDS` + `AS_ACCESS_TTL_SECONDS`** — 90 days plus 15 minutes on the
defaults. Why it is the refresh chain and not the access TTL, and the cost of lowering it, are
in the SAML playbook's [Limitations](./self-host-with-saml.md#limitations).

## What this does not cover

- **Automated de-provisioning.** SCIM is not available. There is no background poll of the IdP,
  and no catch-up pass over users who are not signing in.
- **Stopping the sign-in itself.** That is your IdP's control. Step 1's
  [deactivation](./self-host-with-saml.md#deactivating-an-account-authn-control) stops an account
  authenticating against the API and MCP, which is a different question from whether the IdP
  still signs them in. Reconcile never deactivates a profile, so removing someone from a mapped
  group at the IdP does not do step 1 for you.
- **Deleting anything.** Every act here is reversible and preserves history:
  `temper admin access reactivate` restores a deactivated principal's prior standing, and
  `temper admin access approve` readmits a revoked one. A normal departure erases nothing,
  by design. The organization owns the workspace the way it owns its mail or chat tenancy:
  a "personal" context is personal to the worker *inside the organization's estate* — the
  way a work mailbox is yours as a worker, not your property — and content in every
  context survives the departure.
- **Erasure.** The one destructive act, and it is a compliance arm rather than an
  offboarding step: it runs when the organization determines erasure is necessary or
  warranted — a data-protection request it must honor, a regulator's order — never as part
  of this sequence, and never at a departing person's request (the door is operator-only,
  and a subject's own attempt is recorded as a refusal). What it wipes, what it keeps, and
  what it only reports is in
  [Erasure and the terms of use](../concepts/erasure-and-terms-of-use.md).

## Further reading

- **Teams, roles, and the ownership handoff from the team owner's side:**
  [Run a Team](./run-a-team.md).
- **The inverse of this playbook — turning a fresh deployment into one with people in it:**
  [Bootstrap an Org](./bootstrap-an-org.md).
- **Where admission is enforced:**
  [The Trust Boundary](../concepts/trust-boundary.md).
- **Every flag of every command used here:** [`temper admin`](../reference/cli/admin.md).
