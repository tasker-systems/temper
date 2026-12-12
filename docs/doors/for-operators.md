# Running Temper

For someone standing up a deployment and keeping it healthy — your own instance, your own
identity provider, your own data.

What the architecture fixes versus what your deployment chooses is set out at
[temperkb.io/operating](https://temperkb.io/operating). These pages are the runbooks.

## Standing it up

1. **[Self-hosting Temper](../playbooks/self-host-temper.md)** — the operator runbook: the
   Vercel project, the database, the environment.
2. **[Bootstrapping an org](../playbooks/bootstrap-an-org.md)** — turning a fresh deployment
   into one with people in it.

For a larger installation, **[Enterprise install](../playbooks/enterprise-install.md)** covers
the same ground with the decisions an enterprise has to make called out. It is an annotated
variant of the self-hosting runbook, not a separate path.

## Identity

Pick the one that matches your IdP:

- **[Okta](../playbooks/self-host-with-okta.md)**
- **[A SAML IdP](../playbooks/self-host-with-saml.md)** — the generic SAML path.

The trust boundary these configure — how a credential becomes a session, and where that is
enforced — is described in [The Trust Boundary](../concepts/trust-boundary.md). The
auth-identity contract — whose tokens this instance trusts and which it accepts — is in
[Auth identity](../concepts/auth-identity.md).

## When someone leaves

- **[Offboarding a departure](../playbooks/offboard-a-departure.md)** — ending a departing
  person's admission, handing off the work they owned, and the bound to quote when nobody
  acts. Includes why deactivation, and not an IdP-side group removal, is the acting control, and
  when to revoke instead.
- **[Erasure and the terms of use](../concepts/erasure-and-terms-of-use.md)** — the destructive
  compliance act that sits outside the departure runbook: what an erasure wipes (including
  guests' content in the subject's own contexts), what stays in shared contexts, and what the
  record only reports.

## When something must not exist

- **[Erasure acts](../concepts/erasure-acts.md)** — the two purposes erasure serves (person
  erasure and remediation), which act serves which, and what erase, scrub, husk, tombstone and
  redact mean in an act's record.
- **[Resource erasure](../concepts/resource-erasure.md)** — erasing a whole resource, its
  relationships and its history, and what the act still leaves.
- **[Block erasure and history scrub](../concepts/block-erasure-and-history-scrub.md)** — removing
  one block's leak while the resource survives.
- **[Field scrub](../concepts/field-scrub.md)** — removing a leak from a title, an origin URI or a
  property.

## Keeping the corpus under the blocking policy

- **[Reblocking a corpus](../playbooks/reblock-a-corpus.md)** — bringing existing resources under
  the current blocking policy in bounded, verified batches: the survey → act → re-survey loop,
  reading the receipt, and validating each batch against the ledger.

## Connecting the rest of your world

- **[Slack mentions](../playbooks/slack-mentions.md)** — end-to-end setup.
- **[Slack identity and revocation](../concepts/slack-identity-and-revocation.md)** — what the
  integration actually does: identity, credentials, and what is retained.
- **[GitHub connection](../playbooks/github-connection.md)** — provisioning a read-only GitHub
  App and wiring it to Temper in both directions: the brokered token agents read GitHub with,
  and the webhook path GitHub's events arrive on.

## Agents that run on your deployment

- **[Deploying a steward agent](../playbooks/deploy-a-steward-agent.md)** — fork-first
  deployment to your own Vercel project.
- **[Delivering L0 kernel content](../playbooks/deliver-l0-content.md)** — fork-first delivery
  of the L0 kernel cogmap.
- **[Bootstrapping a team's self-cognition map](../playbooks/bootstrap-team-self-cognition.md)**
  — standing up the team map the steward agents author into.

## Seeing what it is doing

- **[Sending traces to an OTLP backend](../playbooks/send-traces-to-an-otlp-backend.md)** —
  getting traces and metrics out.
- **[Telemetry](../concepts/telemetry.md)** — what Temper emits, the OTLP export model, and
  what the architecture fixes vs. what the deployment configures.
- **[Query cost and the bounds that shape it](../concepts/query-cost-and-bounds.md)** — the four
  bound layers, why a bound on waiting is not a bound on work, and how to measure before choosing
  an execution budget.
- **[Compose queries that stay fast](../playbooks/compose-queries-that-stay-fast.md)** — the
  operator knobs in order of leverage, and the four numbers worth checking.
- **[Rate-limit an instance at the edge](../playbooks/rate-limit-at-the-edge.md)** — measuring
  your own traffic, database cost and capacity, and turning them into firewall rules that start
  in log mode.

## Verifying releases

- **[Release verification](../concepts/release-verification.md)** — how to verify a Temper
  binary: manifest, signature, and attestation.

## Every setting

[The configuration reference](../reference/config/README.md) documents every field of
`config.toml` — type, default, and what it does — rendered from the config type itself.
