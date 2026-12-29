# Deploying temper

Releasing and deploying are **decoupled**. [Releasing](RELEASING.md) is a single,
target-agnostic act that produces versioned artifacts (CLI binaries + a GitHub
Release). **Deploying** is per-target: each running site is an independent Vercel
project that consumes this repo on its own schedule, with its own database and
configuration. The repo's CI does **not** deploy any site.

Design rationale:
`temper-artifacts:specs/2026-06-25-multi-target-deployment-model-design.md`.

## The deployment unit: an independent Vercel project

Temper's cloud runtime is the repo-root [`vercel.json`](vercel.json), which ships three
Rust serverless functions — `/api/axum` (the public Axum API), `/api/mcp` (the MCP server),
and `/api/internal` (the infrastructure-invoked embed crons + server-to-server internal
routes) — built remotely by Vercel's Rust runtime. `/api/internal` is a **separate function
purely so it can carry a different `maxDuration`** (see [Function timeouts](#function-timeouts-per-function-not-per-route)
below): Vercel's timeout is per-function, and the embed crons run ONNX work that legitimately
exceeds the public API's 60s ceiling.

A **deployment target** is one Vercel project pointed at this repo. Each target owns,
on the Vercel side, everything that distinguishes it:

- its **Vercel org/project**,
- its **`DATABASE_URL`** (its own Neon database),
- its **Auth0 tenant** and the rest of its environment,
- its **deploy trigger and cadence**.

A release knows none of this. Two (and more) targets coexist without the repo
encoding any single one's identity:

| Target | Vercel project | Database | Deploy trigger |
|---|---|---|---|
| **temperkb.io** | the canonical cloud project | its Neon (`temper-cloud`) | Vercel git auto-deploy from `main` |
| **enterprise self-hosted** | the operator's own project | the operator's Neon | the operator's own Vercel git integration / schedule |

Adding a target is a Vercel-side operation: create a project, point it at the repo (or
a fork / a pinned `v*` tag), set its env + `DATABASE_URL`, choose its production
branch or promotion model. No repo change is required.

## The invariant that keeps auto-deploy safe

> **Additive-only on `main`.** Changes that merge to `main` carry only
> backward-compatible (additive) schema migrations. New code runs against the old
> schema and old code against the new, so any target auto-deploying `main` stays
> safe regardless of the exact moment its migration is applied.

This is what lets temperkb.io (and any target) auto-deploy `main` without a CI
migration gate: the steady state is additive, and additive is backward-compatible by
construction.

A **shape-breaking** schema change (a rename, a destructive collapse, a
search-path flip, **or a change to a SQL function's return type or signature**) is
**not** an ordinary merge. It is operator-run against each target's database via an
operator-gated cutover procedure, coordinated with that target's deploy. It is never
a silent `main` auto-deploy.

### Every migration declares which of the two it is

There are exactly **two** classes, and they are the tokens the tooling speaks:

| token | meaning |
|---|---|
| `additive` | Safe for a binary that **does not carry this migration** — a lagging binary meeting the new schema. |
| `shape-breaking` | Anything else. Operator-gated cutover; never a silent `main` auto-deploy. |

`additive` is a *definition*, not a vibe. The one question is: **does a binary that
predates this migration keep working against the schema after it is applied?** If you
cannot say yes, the migration is `shape-breaking`. Dropping something is shape-breaking — there is no
separate `destructive` class, because every rule downstream only ever asks whether a
class is additive.

Every migration states its class **in the migration**, by calling `declare_migration`
with its own version:

```sql
SELECT declare_migration(
    20260731000010,
    'additive',
    'One new enum, one new table, one new function. Nothing pre-existing is altered.'
);
```

Four things about that call are load-bearing:

- **The version argument must equal the filename's timestamp.** CI checks it, so a
  copy-pasted declaration naming the wrong migration is caught mechanically.
- **The reason is required and must be non-empty.** A class token alone records a
  verdict without its argument, and the 2026-07-30 misclassification was wrong in its
  reasoning, not in its vocabulary.
- **Saying nothing is not saying additive.** A migration with no declaration fails
  CI. Silence is not a classification, and an absent statement is as loud as a wrong
  one.
- **A version belongs to one migration and is declared once.** Two branches cut from the
  same main can each take the next timestamp and each be green alone; once both land,
  CI fails the tree that has two files of one version. Renumber the later one past the
  latest version on main, in its file name and its `declare_migration` call.

It lives in the database (`kb_migration_ledger`, read through the `migration_current`
view) rather than only in a file header, because the declaration has to be readable by
a binary that does **not carry that migration** — `MIGRATOR` embeds only the migrations
its own binary has. Writing it from inside the migration means it propagates to every
target automatically, with no second spelling to drift.

The ledger is **append-only**, and it carries a second axis beside the claim: what
happened to the apply. `cargo make db-migrate` runs the `temper-migrate` binary, which
brackets each apply with `pending` before and `success`/`failed` after — from outside
the migration's own transaction, because sqlx wraps the body and its bookkeeping
together and a failure rolls back anything that transaction wrote. A migration that
crashes mid-apply leaves an unresolved `pending`, and the next run refuses to proceed.

Because it is append-only, a classification that turns out wrong is corrected by
**appending** `reclassify_migration(...)` from a later migration — the current view
follows the revision while the original claim survives beside it.

CI checks the declaration two ways: that one exists at all, and that what it claims
survives contact with the `.sqlx` caches — the only artifact in the repo that records
the *binary's* side of the contract. **When either check goes red, or a write path
fails in production, go to
[internal/development/schema-binary-pairing-playbook.md](internal/development/schema-binary-pairing-playbook.md)** —
it is organised by what you are looking at, and it also states what these checks
cannot see.

### A function's return type is a wire contract with the binary

A function signature change reads like an ordinary edit: every caller in the repo is
updated in the same commit, and the shape-breaking examples beside this one — a rename,
a destructive collapse, a search-path flip — are all table-shaped, so it matches none
of them. It is not additive. The binary decodes that function's result **by type**, so
**the running binary is a caller you did not update**, and the invariant's second
clause — *old code against the new schema* — is what breaks.

**The tell is a `DROP FUNCTION`, not the absence of one.** Postgres refuses to change a
function's return type via `CREATE OR REPLACE` (`ERROR: cannot change return type of
existing function`), so a return-type change **must** be written as `DROP FUNCTION` +
`CREATE FUNCTION`. All 18 return-type changes in this repo's migrations are written that
way; none is a `CREATE OR REPLACE`. Grep the migration for `DROP FUNCTION`, then grep the
callers of what it drops.

Worked example, 2026-07-30 (`20260730000010`, PR #576): `facet_set` and
`property_set` went from `RETURNS uuid` to `RETURNS uuid[]` so one assert could
report every row it wrote. The migration was applied ahead of its binary, and every
write through those two wrappers began failing in production:

```
error occurred while decoding column 0: mismatched types;
Rust type `core::option::Option<uuid::Uuid>` (as SQL type `UUID`)
is not compatible with SQL type `UUID[]`
```

That is `resource create` (every frontmatter property is a `PropertyAssert` through
`facet_set`), `resource update` with any meta change, and every facet write. Reads
were unaffected throughout, which is what made it look narrower than it was.

**Two things to carry from it.** First, the blast radius of a shared SQL function is
its *callers*, not its name — `facet_set` sounds facet-shaped and is the key-agnostic
assert behind every resource create. Grep the callers before classifying the change.
Second, there is no schema state that satisfies both binaries at once, so the
mitigation is not a cleverer migration: it is either deploying the paired binary
(forward) or reverting the signature *and* the code (back). Pick before applying
anything, because the two directions conflict.

> **A merge is not a deploy.** The same incident surfaced a second gap: two PRs
> merged minutes apart and only the first produced a production deployment, so
> `main` and the running binary diverged with every check green. Green CI asserts
> that the commit *builds*, never that it *shipped*. When a change requires a
> coupled deploy, confirm the running commit rather than inferring it from the merge.

## Applying schema changes per target

**The deploy applies its own additive schema; everything else is operator-run.** Which of
the two a migration is, is not a judgment call at deploy time — it is the class the
migration declared about itself, read straight out of the SQL the deploying binary carries.

- **Additive migration** — applied by the build, before any function is built, by the
  binary that contains it. Nothing to do. `scripts/vercel-build.sh` runs
  `temper-migrate --additive-only` against the target's own database, and the
  ledger records `pending` → `success` with `recorded_by = 'runner'`.
- **Shape-breaking migration** — an operator-gated cutover, exactly as before: durable
  backup, cutover, verify, then the coincident redeploy. (The executed WS6 schema collapse
  that established this pattern is in git history.)

  **The build will refuse to deploy until you have taken it.** The pending set is applied
  only while every member of it is additive; the run halts at the first shape-breaking
  migration and exits non-zero, naming it. That is deliberate — a deploy that skipped past
  it would ship a binary expecting schema it does not have, which is the 2026-07-30 outage
  inverted. Apply the cutover, then redeploy: the next run finds it already applied and
  continues past it. Until then, unrelated deploys are blocked too.

The order every target still owns is **back up → migrate → verify → deploy**; what changed
is that the middle step is automatic for the additive class and only for it.

### Cutover command — what to actually run

The build applies additive migrations with `temper-migrate --additive-only`
(`scripts/vercel-build.sh`). A shape-breaking cutover is the same binary **without
`--additive-only`** — the obvious move is to copy what the build runs, and that flag is
precisely what halts. With it, the runner applies every additive migration, stops at the
first shape-breaking one, exits non-zero, and writes **no ledger row** — so afterwards the
database looks untouched at that version and the halt reads like the gate failing to notice
an applied migration.

```bash
DATABASE_URL='<unpooled neondb_owner URI>' \
  ./scripts/migrate-cutover.sh
```

Three traps. The first two bit one session, on a preview; the third bit production:

- **Connect as `neondb_owner`, unpooled.** `kb_migration_ledger` is owned by
  `neondb_owner` and grants to nothing else, so any other role fails with
  `permission denied for table kb_migration_ledger` — which names the table, not the
  cause. Neon's console role dropdown offers `authenticator` adjacent to it. Unpooled
  because the sqlx migrator takes an advisory lock, which is session state, and Neon's
  pooled endpoint is PgBouncer in transaction mode (see `scripts/vercel-build.sh` § "WHY
  THE UNPOOLED URL" for the same constraint on the build path).
- **Resetting a preview branch after a manual apply throws the apply away.** Resetting the
  Neon branch and then migrating is the documented recovery for a checksum divergence, and
  the ordering is unforgiving: a reset **after** the manual apply discards it, and the next
  build halts again with no sign of what happened — the symptom is indistinguishable from
  the migration never having run. Always reset **before** the manual apply, never after.
- **What runs is the files on disk, not a commit.** The migrator reads `migrations/` off
  the working tree and sqlx records the SHA-384 of each file it applies into
  `_sqlx_migrations.checksum`, permanently. So a local edit — **or a local commit you
  never pushed** — becomes production's history, and every deploy afterwards halts at
  exit 4 against a checksum matching no commit reachable from `main`. Resetting the Neon
  branch does not clear it: previews branch from production and inherit the divergence.
  `[observed — 2026-08-24, 12e6df95]` exactly this shipped — the tree was clean, the
  commit was simply never pushed, and the file had to be rewritten to match what the
  database had already run. `scripts/migrate-cutover.sh` refuses all three halves of that:
  `DATABASE_URL` must be set (unset, the migrator falls back to the local dev database and
  reports success), every `migrations/*.sql` on disk must be byte-identical to HEAD's blob,
  **and** HEAD must be contained by some remote branch after a pruning fetch.

  **What it does not check**, and the script says so to your face before applying: whether
  anyone *reviewed* those bytes — reachability is not authenticity; what a prebuilt binary
  embeds, if you overrode `MIGRATE_CMD`; and the database, which it never reads. The
  hashes it prints are a claim about disk. Afterwards, run
  `SELECT version, encode(checksum, 'hex') FROM _sqlx_migrations ORDER BY version;` and
  compare — that is the only step that turns the claim into a fact about production.

> **Four non-zero exits, four different next moves. Read the code before the message.**
>
> | Exit | What happened | What to do |
> |---|---|---|
> | **3** | A **refusal**. A shape-breaking migration is waiting for an operator | Take it as a cutover (below). Not a failure |
> | **4** | A **disagreement about history** — the database has applied a migration this build's `migrations/` no longer matches | Nothing was applied and nothing failed. Usually two branches claimed one version, or a shipped migration was edited. See the playbook § 4d |
> | **5** | An **unsafe replay posture** — the database carries a `kb_replay_target` row, or a database or role default for `temper.replaying` (any value, `off` included), or the runner's own session carries `temper.replaying = on`. The guards that stand down for a replay walk do so only when the setting is on and the marker row exists: the marker is one half, and a default or a session setting is where the other would come from. A deployed database carries neither the marker nor a default | Nothing failed: every migration the run applied stays applied, so the ledger has nothing to show. The runner prints each reason. For the marker or a default, find what set it before removing it, since no deployed path writes either; for the session, unset `temper.replaying` in the runner's environment (for example `PGOPTIONS`). Then deploy again. Exit 5 wins over a halt (3) in the same run: clear the posture first, then take the cutover. See the playbook § 4e |
> | anything else | A migration **genuinely broke** while applying, or gave up waiting for a lock | Read the trail below. A lock timeout is a retry (see below the table). Don't reach for the cutover runbook |
>
> ```sql
> SELECT * FROM migration_current WHERE state IS DISTINCT FROM 'success' ORDER BY version;
> ```
>
> **That query answers for the last row only.** On an exit 4 it returns nothing — sqlx
> refuses before touching the schema, so there is no apply to have an outcome. An empty
> result there is the expected reading, not a missing record. `[observed — 2026-07-31,
> dpl_H2kyr2yz1dhVfRvJBBvYhBaZXWnF]` this exact confusion shipped: the build reported a
> checksum mismatch as *"an apply that FAILED"* and sent the reader here.
>
> A NULL `state` there is "no runner ever observed this", not "it did not happen" — every
> migration applied by hand before this mechanism existed reads that way, permanently.

**A lock timeout is a retry, not a broken migration.** From `20261201000010_erasure_records_schema`
on, a migration that takes locks a serving deployment's writes also need sets
`SET LOCAL lock_timeout`, `500ms` unless its header says why it waits longer, so it gives up rather
than stall those writes behind its wait.
Earlier migrations wait for their locks with no bound. When the bound fires, the runner exits
non-zero with Postgres's `canceling statement due to lock timeout`. That migration rolls back
whole, every migration the run applied before it stays applied, and the previous deployment keeps
serving on the schema it has. Nothing needs repairing: deploy again, at lower traffic if it fires
twice. On Vercel that means a redeploy of the same commit, because a failed build is not retried
until something deploys again.

### Upgrading from v0.6.5: what its migrations cost a serving target

A target on v0.6.5 applies every migration since it in one runner pass while its previous
deployment serves. Most apply in moments.

A target older than v0.6.5 also applies whichever of these earlier migrations it has not yet
applied. Each runs inside its own transaction, not concurrently, and waits for its locks with no
bound:

- `20261009100000_resource_erasure_cut2_ledger_exception` (released in v0.6.1),
  `20261117000000_context_change_feed_doors` and `20261117000040_context_change_feed_one_exit`
  (both released in v0.6.5) build indexes on `kb_events`, so event appends wait through each
  build.
- `20261116000010_kb_events_record_order` (released in v0.6.5) adds columns to `kb_events`, so
  it holds `ACCESS EXCLUSIVE` on the table through a `CHECK` validated over every row and two
  index builds. Reads of the ledger wait as well as appends.

Of the migrations since v0.6.5, these are the ones an operator plans for:

- **Some migrations stall writes, and some ledger reads, for their whole apply.** A lock, once
  granted, is held to the migration's commit, and `lock_timeout` bounds only the wait for it, never
  the work after. `20261201000010_erasure_records_schema` holds `ACCESS EXCLUSIVE` on
  `kb_event_types` from its first statement, so every event append, and every read that resolves an
  event type, waits through its DDL; it also holds a lock on `kb_profiles` that conflicts with every
  profile write, so those wait too. `20261202000020_edge_erasure_authority` builds an index on
  `kb_events`, and `20261202000030_person_erasure_folds_estate_homed_edges` and
  `20261229000030_kb_properties_list_keys_index` one each on `kb_properties`; each build runs inside
  its migration, not concurrently, and holds `SHARE` on its table for a full scan, so appends or
  property writes queue behind it. The larger the table, the longer: on a development machine the
  last of them took a quarter of a second over 850 MB of `kb_properties` already in memory, and a
  server that must read the table from storage takes as long as that read does. Apply such an
  upgrade at low traffic.
- **Some migrations write data.** `20261201000030_erasure_record_projectors` records every
  resource erasure the ledger already holds, and for each erased resource that still owes a
  completion pass it appends an `erasure_declared` event under the system actor. It aborts the
  migration, naming the cause, on a resource that carries `erased_at` and has no
  `resource_erased` record, a `resource_erased` payload of neither the first-record nor the
  completion shape, a canonical system actor that is not seeded, or a raise inside its
  completion derivation (`resource_erasure_completion_fields`), such as a remote-source numbering
  that does not match its sentinels; the cause needs investigating before the deploy can go on.
  A resource erasure that commits while this migration runs can be left with no record. This
  query finds one:

  ```sql
  SELECT r.id FROM kb_resources r
   WHERE r.erased_at IS NOT NULL
     AND NOT EXISTS (SELECT 1 FROM kb_erasure_members m
                      WHERE m.member_table = 'kb_resources' AND m.member_id = r.id
                        AND m.status = 'erased');
  ```

  `SELECT _erasure_legacy_backfill();` records it. The function is idempotent, so running it again
  at any time appends nothing it already appended.
- **A budget variable needs a mode.** Any per-principal budget set without `RATE_LIMIT_MODE`,
  `RATE_LIMIT_BLOB_WRITE_*` included, refuses to boot, so set the mode in the same change as the
  budget. See [Per-principal budgets](#per-principal-budgets-rate-limits).

### Cutover: evidential standing → the three-axis citation model (Set 5)

`migrations/20260724000120_standing_citation_components.sql` is **shape-breaking**. It drops
three `kb_resource_standing` columns (`indep_breadth`, `adversarial_survival`,
`challenge_count`) and four functions (`resource_independence_breadth`,
`refresh_independence_pairs`, `resource_adversarial_survival`, `resource_bases`), and it
changes the return type of `resource_standing_shape` and the argument list of
`standing_band`. So it breaks the additive-only invariant above and **must not ride an
auto-deploy of `main`**. Cut each target over individually.

`migrations/20260724000130_audit_drift_sweep.sql` rides the same cutover and is **also
shape-breaking**, for a different reason: besides the auditor's sweep it DROP+CREATEs
`workflow_job_claim` to add principal scoping. The new parameter is appended last with a
`DEFAULT`, so the deployed 5-argument positional call keeps resolving through the
migrate→deploy window (the mechanics `20260710000010` established) — but the DROP is still a
moment where a concurrently-running steward or embed tick can fail. Take it inside the same
maintenance window as the cutover above, not separately. Its `ALTER TABLE kb_workflow_jobs ADD
COLUMN claimed_by_profile_id` is additive and needs no backfill: an in-flight job claimed
before the migration has a NULL claimant and simply cannot be completed through
`workflow_job_complete_claimed` — it expires to the reaper and is re-dispatched, which is the
designed recovery path.

**The coupling that makes this safe is a single fact: the migration and the binary must
land together.** A binary one deploy behind still `SELECT`s `indep_breadth` from
`resource_standing_shape` and will error the moment the migration applies. Conversely the
new binary reads columns that do not exist until it does.

```
back up (durable Neon snapshot)  →  sqlx migrate run  →  deploy the binary  →  verify
```

Verify with a real read, not a migration exit code:

```bash
curl -s -H "Authorization: Bearer <token>" \
  https://<target>/api/resources/<known-finding-id>/evidence | jq
# expect: citation_magnitude, audit_coverage, citation_quality, contradiction_balance,
#         freshness, r_parent, band  — and NO indep_breadth / adversarial_survival /
#         challenge_count.
```

**No backfill is needed, and that is a property of the thing being dropped, not an
omission.** The retired model was provably inert: `resource_independence_breadth` reads
`kb_independence_pairs`, which is built only from `'independent-of'` edges, and nothing in
the repo writes that label outside a Set-3 test; `resource_adversarial_survival` likewise
depends on `'challenged'` / `'survived-challenge'` labels with no writer. Both returned
constants for every finding. Dropping them removes no information — there is nothing to
migrate forward, and the new axes start from the citation trail, which is live data.

**Verify that against the target, do not assume it.** "Provably inert" is a claim about
*this repo's code*, and `kb_edges.label` is free text — `temper edge assert` accepts an
arbitrary label, so a customer or a script could have written `'independent-of'` and
populated the pairs table on their instance. The migration `DROP TABLE`s it and the rows go
with it. One line, before the migration, against the target's own DB:

```sql
SELECT count(*) FROM kb_independence_pairs;   -- must be 0
```

A non-zero count means that instance holds independence data this cutover would discard.
Stop and decide what to do with it (export it first); do not proceed on the strength of the
paragraph above.

Rollback is the ordinary one below (restore the snapshot, redeploy the prior binary). There
is no forward-fix for a half-applied cutover, which is why the backup step is not optional.

Some migrations also have an **operator-run content step** after the schema lands.
Delivering or updating the L0 kernel cogmap's content (landmarks + telos charter)
is one such step — it is admin-gated and fail-closed, with its own
grant → reconcile → re-lock procedure. See
[docs/guides/l0-content-delivery.md](docs/guides/l0-content-delivery.md).

## Per-target Vercel setup (reference)

To stand up a new target (or document an existing one):

1. **Create the Vercel project** and connect it to the repo (or fork / `v*` tag).
2. **Set environment** on the project: `DATABASE_URL` (its Neon), Auth0 vars, and any
   other secrets the functions read. (The repo's `vercel.json` is target-agnostic.)
   **Environment is bound to a deployment, so set variables before the deploy that
   needs them — adding one afterwards takes effect only on the next redeploy.** On a
   target that auto-deploys `main`, that means setting them ahead of the merge. A
   target fronted by an external IdP needs `MCP_PROXY_SECRET` (≥ 32 chars) for MCP
   CLI sign-in; see
   [Self-hosting Temper](docs/playbooks/self-host-temper.md#environment-variable-contract).
   If a deploy lands without a variable it needed, `vercel rollback` re-points the
   alias with no rebuild.
   To move embedding off the request path, also set the async-embed vars — see
   [Async embedding](#async-embedding-off-request-embed-drain-issue-299) below.
3. **Choose the production trigger** — git auto-deploy from a production branch
   (temperkb.io uses `main`), or manual promotion if the operator wants deploys gated.
4. **Provision the schema** on its Neon DB from `migrations/` before first traffic.
5. **Disable scale-to-zero** on its production Neon endpoint. See
   [The production database does not suspend](#the-production-database-does-not-suspend).
6. **Verify** a live read/write through the deployed `/api/axum` against its DB.

### The production database does not suspend

temperkb.io's production Neon endpoint has scale-to-zero disabled, so its compute never
suspends. The Rust functions depend on that:

- **A suspended compute makes the next connection wait for it to start.** Each Rust function
  that reads the database (`api/axum.rs`, `api/internal.rs`) opens its pool at boot with an
  8 s `acquire_timeout` and `.expect`s the result. A resume longer than 8 s panics the
  instance, and the request that booted it fails. A shorter resume still adds its whole wait to
  that request. An instance already running pays the same wait on its next request when the
  compute suspends under it, and past 8 s that request fails with a pool timeout. This
  deployment has not measured how long its endpoint takes to resume: 8 s is the ceiling the
  code tolerates, not a resume time.
- **The every-minute crons are not what keeps it up.** They do query the database, but whether
  a cron runs depends on `vercel.json` and on its secret being set (an unset secret makes the
  door fail closed before it reaches the database). Neither is a database setting. The
  endpoint's setting is the posture.
- **A self-hosted target should disable scale-to-zero on its production endpoint too.**
  Enabling it saves the compute time the endpoint would spend idle. In exchange, the first
  request after an idle period waits for the compute to resume and fails if that takes longer
  than 8 s, and whether the database is up depends on traffic. Preview and development
  branches can keep scale-to-zero: a failed first request there costs a retry, not a user.

## Async embedding (off-request embed drain, issue #299)

By default, a resource created over **MCP** (`create_resource`) or **HTTP-raw ingest**
(a `content` body with no precomputed chunks) is embedded **synchronously inside the
request**. For large bodies that is slow and can brush the function timeout. The async
path moves embedding **off the request**: the create returns as soon as chunk text is
persisted (immediately full-text searchable), and the vector is backfilled by a queued
job drained on a schedule. The create return shape is identical either way — no polling.

This path is **opt-in per target** and inert until you enable it, so a target with no
drain configured keeps embedding inline and never strands chunks unembedded.

To enable it on a target:

1. **Set two env vars** on the Vercel project:
   - `TEMPER_ASYNC_EMBED=1` — flips server-computed embeds to defer. Leave unset (or
     `0`) to keep inline embedding. (Caller-supplied vectors from the CLI/API are always
     persisted inline regardless — there is nothing to defer.)
   - `EMBED_DISPATCH_SECRET=<secret>` — the bearer secret gating the internal drain
     endpoint `GET /api/embed/dispatch`. **Set this to the same value as the project's
     Vercel `CRON_SECRET`**, which Vercel sends as `Authorization: Bearer <CRON_SECRET>`
     on cron invocations. If unset, the endpoint is disabled (fail-closed) and deferred
     resources stay FTS-only until it is configured.
2. **The cron is already declared** in the repo's `vercel.json` (`/api/embed/dispatch`,
   every minute) — target-agnostic, so no per-target cron setup is needed. On Vercel it
   activates on the next production deploy of a project that has cron enabled (Pro plan;
   Hobby only allows daily crons — raise the schedule there).
   On Vercel, this door and every other cron door answer only on the deployment's own
   generated URL (`VERCEL_URL`, which Vercel Cron calls and which sits behind Vercel
   Authentication). The public domain answers them `404`. A manual or external trigger
   targets the deployment URL instead: `vercel curl /api/embed/dispatch --deployment <url>`
   with the bearer, or the dashboard's cron run button. An external scheduler would need a
   Protection Bypass for Automation token and the current deployment URL, which changes on
   every deploy, so on Vercel the drain runs from Vercel Cron.
3. **Schema**: the drain reuses the existing `kb_workflow_jobs` queue (migration
   `20260707000001_workflow_jobs_resource_scope.sql`). Apply `migrations/` as usual
   before enabling — no separate step.

**Ordering matters**: set `EMBED_DISPATCH_SECRET` (+ confirm the cron runs) *before*
setting `TEMPER_ASYNC_EMBED=1`. If deferral is on but nothing drains, new large-content
resources are full-text-searchable but not vector-searchable until the drain catches up.

**Observability**: each drain pass returns `{ claimed, completed, failed, chunks_embedded }`.
A failed embed is retried by the queue's reaper and marked `dead` after max attempts;
`dead` jobs are the re-drive signal (a `reindex`/sweep follow-up). Operator guidance on
bulk vs interactive ingest lives in [internal/upload-lifecycle.md](internal/upload-lifecycle.md#choosing-an-ingest-surface-cli-vs-mcp);
the full design is `temper-artifacts:specs/2026-07-07-async-embedding-off-request-path-design.md`.

## Server-side query-embed cold starts (issue #427)

A **search** whose caller can't precompute an embedding — MCP tools, the web UI, `temper
search --text-only` — is embedded **server-side inside the request**. On a **cold** Rust
function instance that pays a one-time ONNX model load (ORT init + writing the bundled
runtime to `/tmp` + reading the quantized model + first inference). Run inline that can
exceed the query-embed budget (`TEMPER_QUERY_EMBED_BUDGET_MS`, default 8s), at which point
the vector arm is silently dropped and the search degrades to FTS + graph with a
`"vector ranking was unavailable"` diagnostic. On a low-traffic deploy that scales to zero
between searches, *every* search can pay this — the symptom is "search never uses vectors."

Two committed, target-agnostic mitigations in `vercel.json`, so every target inherits them:

- **Function memory → CPU.** All three Rust functions set `memory: 3009` (Vercel scales CPU
  with memory), so the cold model load + first inference fit inside the budget instead of
  timing out. This is the **durable** fix for the search path and it covers **every** Rust
  function (each lambda is separate). On `api/axum.rs`/`api/mcp.rs`, `maxDuration: 60` is
  headroom above the 8s search budget so a cold request completes rather than being killed.
- **Keep-warm cron.** `GET /api/embed/warm` (every 2 min) loads and exercises the embedder so
  a serving instance's model cache is hot. Same `EMBED_DISPATCH_SECRET` bearer gate as
  `/api/embed/dispatch` (fail-closed when unset), so it activates once that secret is set (see
  [Async embedding](#async-embedding-off-request-embed-drain-issue-299) above — the same secret
  gates both). Unlike the other cron doors, `vercel.json` gives it no route of its own, so it
  falls to the `/(.*)` catch-all and lands on **`api/axum`**, the function that serves search.
  Vercel keeps warm instances per function, so that is the only function whose warmth a search
  request can use. MCP search reaches the same function: the MCP function relays every tool to
  the API and embeds nothing itself. The embed drain on `api/internal` needs no warm-up, because
  its dispatch cron fires every minute. The warmth is best-effort (Vercel does not promise the
  cron and a search land on the same instance); the memory lever above is what bounds a cold
  embed. Tune the cadence, or the budget via `TEMPER_QUERY_EMBED_BUDGET_MS`, per target.

> **Raising `TEMPER_QUERY_EMBED_BUDGET_MS` alone buys nothing on `/api/query`.**
> `[added — 2026-08-28]` A composition's embed phase is bounded twice: by that time budget, and by
> `TEMPER_QUERY_INTENTION_BUDGET_BYTES` (default 40,960) — the total bytes of intention text one
> composition may ask the server to embed, refused in the capability pass as
> `intention_budget_exceeded`. The byte ceiling is what keeps the published per-field caps
> answerable: `MAX_STAGES × MAX_INTENTION_QUERY_BYTES` is 64 × 4,096, and a composition of that
> shape measures ~24s of embedding — far outside the time budget. **The two move together.** A
> target that raises the time budget without raising the byte budget still refuses the same
> compositions, and one that raises the byte budget without the time budget turns a fast refusal
> into a slow timeout.

### Embed-drain throughput knobs (per deploy)

The async-embed drain scales by three env/cron knobs, tuned per deploy — none need a rebuild:

- `TEMPER_ONNX_INTRA_THREADS=2` — use the `api/internal` function's ~1.7 vCPU (3009 MB) for ONNX
  inference. Default is 1 (single core). Set to 2 on a bulk-ingest deploy for ~1.4–1.5× per
  invocation (measured 1.42× on the throttled bed at 128 ms/chunk).
  Applies process-wide, so the public function's in-request query-embed benefits too.
- `TEMPER_EMBED_DISPATCH_DEADLINE_SECONDS` — per-invocation lifetime (default 55s = one cron cadence,
  giving concurrency == number of shard crons). Raise toward 250 for the Option-B stacking model.
- Shard cron count (`vercel.json`) — the number of concurrent drainers. See the throughput-scaling
  spec for sizing N against a target chunks/min.

**Safety floor: the embed function's `maxDuration` must stay ≥ 72 s.** A claim's ~64-chunk
`embed_texts` is uninterruptible (~8 s at the measured 128 ms/chunk, threads=2), so a claim starting
just under the 55 s deadline can run to ~63 s. 72 s leaves an ~8–9 s buffer. `api/internal` is 300 s
today (far above), so this is a guardrail against anyone lowering it for the embed cron — surface it
in the "operating temper" guidelines too.

Set the env var with:

    vercel env add TEMPER_ONNX_INTRA_THREADS production   # enter: 2

#### Shard fan-out (`vercel.json` crons)

The drain fans out across N concurrent instances by registering N cron lines for the dispatch
endpoint, each distinguished by a `?shard=k` query param. The param carries **no logic** — concurrent
drainers partition the queue via the claim's `FOR UPDATE SKIP LOCKED`; the param only makes N distinct
cron entries and is echoed into the trace. The committed default is **4** shards — cheap for a
low-traffic deploy (empty claims return in milliseconds) and effective for bulk ingest.

Size N from the bench-measured per-chunk cost: `N ≈ target_chunks_per_min / (55s worth of chunks per
shard)`. At the measured 128 ms/chunk (threads=2) one shard drains ~430 chunks/min, so N=4 ≈ ~1,720
chunks/min (~103k/hr). Vercel allows 100 crons/project, so headroom is large — but raise N only when
the measured rate trails; more shards is more Vercel compute spend.

`vercel.json` is **shared across every deploy of the repo** (temperkb.io and each enterprise project),
so a deploy needing a different N edits it on its own deploy branch rather than bumping the committed
default for everyone.

> **Confirm the shard crons fire on first deploy.** The `?shard=k` query-string form of a cron `path`
> is not documented by Vercel (their docs show only plain paths and path *segments*). It is expected to
> work — the query string does not affect route matching, and the handler ignores the value — but
> **verify on first deploy** via the dispatch logs / cron observability that all four fire. **Fallback
> if they do not:** switch each cron `path` to a segment form (`/api/embed/dispatch/0` … `/3`). Note a
> Vercel `dest` only *selects the function* — it does not rewrite the path the Axum router matches on —
> and the internal router registers the handler at the **exact** path `/api/embed/dispatch`
> (`crates/temper-api/src/routes/embed_internal.rs`), so `/api/embed/dispatch/0` would 404 unmatched. Two ways to make
> the segment form work: **(a) config-only** — a Vercel rewrite back to the canonical query form,
> `{ "src": "/api/embed/dispatch/(\\d+)", "dest": "/api/embed/dispatch?shard=$1" }` (the existing
> `{ "src": "/api/embed/dispatch", "dest": "/api/internal" }` then matches the rewritten path); **or
> (b) one-line code change** — register the segment route on the internal router alongside the exact one:
> `.route("/api/embed/dispatch/{shard}", get(embed::dispatch))`. The handler ignores the shard either
> way; the segment form just needs a route that matches it.

### Function timeouts: per-function, not per-route

Vercel's `maxDuration` is set **per function** (the `functions` map, keyed by source file),
never per route — a `routes` entry cannot carry its own timeout. So an endpoint gets a
different timeout only by being served from a different function. That is why the embed crons
live on `api/internal.rs` (`maxDuration: 300`) while the public API stays on `api/axum.rs`
(`maxDuration: 60`): raising the public ceiling to survive a long cron would let **any** public
request hang for that window. The `routes` block diverts every cron door except `/api/embed/warm`,
and `/internal/*`, to `/api/internal` before the `/(.*) → /api/axum` catch-all. The warm cron stays
on the catch-all because its job is to warm `api/axum`; one warm pass is a single short embed,
well inside that function's 60s. The heavy ONNX surface is confined to the drain crons by design — `search` self-bounds at the 8s query-embed budget
and degrades to FTS+graph, and `ingest` defers embedding to the drain (#299) — so no other
endpoint needs a raised timeout.

## Sensitivity sweep (personal data that lands in the corpus by accident)

`/api/sensitivity/sweep` is called every five minutes from `vercel.json`, behind the same
`EMBED_DISPATCH_SECRET` bearer as the other internal crons. **It does nothing until you opt the
deployment in**, and then it runs only the detectors you enable. Once on, each call claims and
scans the enabled surfaces in turn for up to about four minutes, and stops early once a whole
rotation finds nothing new. It stores where a finding is and what kind it is, never the matched
value.

1. **Opt in with `SENSITIVITY_SWEEP_ENABLED=true`** on the Vercel project. Unset, the call answers
   `enabled: false` and does not sweep: no claim, no run, no error event. It still runs erasure's
   30-day digest expiry, which writes only on a deployment that has swept: it deletes memo rows
   older than 30 days, 50,000 per call, the place observations of erased resources, and the
   digests of findings on erased places 30 days after they close. Any value other than
   `true`/`1`/`false`/`0` leaves it off and logs an error at boot.
2. **Enable the detectors you want**, in SQL with database access. Temper's detectors ship off, a
   detector you add is off unless you say otherwise, and no migration turns one on. (One you added
   before this release keeps its state: temper's migrations never change your rows.) List them with
   `SELECT id, version, severity, category, provided_by, enabled FROM sensitivity.detectors`.
   - One detector, at the version you reviewed: `SELECT sensitivity.enable_detector('jwt', 1)`.
     A version that is no longer current refuses, so you never enable a pattern you did not read.
     A version bump (a temper migration's, or your own) turns that detector off, and you enable
     the new version by name once you have read it.
   - Everything at least as serious as a severity (1 to 4), optionally only temper's or only your
     own: `SELECT * FROM sensitivity.enable_detectors(3, 'temper')`. The matching
     `disable_detectors(2)` turns off everything at severity 2 or below;
     `disable_detector('payment_card')` turns off one.
   - Disabling keeps a detector's findings and cursors, so enabling it again resumes where it
     stopped.
   - `provided_by` says whose a detector is: `temper` for the ones temper's migrations seed and
     may version, `organization` for one you add. A detector you `INSERT` is `organization` and
     off unless you say otherwise, and temper's migrations never change it.
   - **Try a detector before enabling it** with a dry run, which reads and counts but writes
     nothing: `SELECT * FROM sensitivity.dry_run('jwt', 1, 'latest')` reads the newest 5,000 rows
     of each surface the sweep scans, within a 20-second budget. The bound can instead be `'context'`, `'cogmap'`, `'profile'` or `'team'`
     with that one's id, meaning the resources homed there (or owned by that profile, or homed in
     contexts that team owns). Each surface reports counts and its `hotspots`, the places with the
     most matches, as ids (a row, or a path in a JSON row). The budget is checked between rows, and
     a bounded run over the event ledger works out each row's resource as it goes, so set
     `SET statement_timeout = '60s'` in your session first to cap the whole call. To try a pattern
     of your own, `INSERT` it as a detector inside a
     transaction, dry-run it, and `ROLLBACK`.
3. **Set `SENSITIVITY_SWEEP_SALT`** on the Vercel project. Generate it with
   `openssl rand -base64 32`; the API refuses to boot on a value under 32 characters or one
   equal to any other shared secret. Every hash and fingerprint the sweep stores is keyed by
   it, so **keep it stable**: changing it re-keys everything, and existing findings stop
   matching their content. Unset on a deployment that has opted in, the sweep cannot scan: every
   tick records `salt_missing` and the door logs an error on every call.
4. **Keep the database from logging bind parameters.** The salt reaches Postgres as a bind
   parameter. With `log_parameter_max_length` left at its default (unlimited), any
   `log_min_duration_statement` that catches a tick, or `log_statement = all`, writes the
   salt to the server log. The door checks these settings on every call and logs an error
   while the salt could be written.
   - **On Postgres you administer**, set `log_parameter_max_length = 0` (it needs a superuser).
   - **On Neon** the owner role is not a superuser: it can neither set that nor turn on the
     duration or statement logging that would write the salt. Checked on production
     2026-10-04: `log_min_duration_statement = -1`, `log_statement = none`, sampling off. The
     exposure exists only if Neon enables that logging, and the door reports it if they do.
5. **Watch the spans.** Each call emits one `sensitivity_sweep_call` span, with
   `fingerprints_expired` (erasure's 30-day digest expiry runs on every call, opted in or not), and
   `ended` = `disabled` (not opted in), `idle`, `budget`, `slot_free`, `slot_leased`, `slot_blocked` or `lease_lapsed`,
   and one `sensitivity_sweep` span per tick with its counts. A failed tick, a failed job
   blocking the queue, a lapsed lease, an unset salt and a salt the database may log each
   raise an ERROR event.

## Per-principal budgets (rate limits)

Every budget is **off until you set it**: no budget value ships in the code, and with none of the
variables below set the instance counts nothing and refuses nothing. Each budget is keyed on the
verified caller (a person or a machine), so one principal's traffic never spends another's, and its
state lives in Postgres, so it holds across every instance of a horizontally scaled deployment.

### The mode

`RATE_LIMIT_MODE` is `observe` or `enforce`, and it is required as soon as any per-principal
budget is set: a budget with no mode refuses to boot.

- **`observe`** counts every call exactly as `enforce` would, refuses nothing, and adds a
  `rate_limit.would_refuse` event to the request's span for each call `enforce` would have
  refused. The event carries `door`, `max`, `window_secs`, `burst` and `profile_id`. Run a
  new budget in `observe` first, and read those events before you switch.
- **`enforce`** refuses a call past its budget with `429 TOO_MANY_REQUESTS` and a `Retry-After`
  header naming when the next call would be admitted, and adds a `rate_limit.refused` event.

If a door's counter statement fails (the database errors), `observe` admits the call and adds a
`rate_limit.counter_error` event naming the door and the error, while `enforce` answers with the
error and never admits a call it could not count.

The mode applies to every budget below, including the two older doors. A deployment that sets
only those two doors and no mode keeps the behavior it had before the mode existed: they enforce,
and the boot event says the mode was unset.

### The doors

Each per-principal door takes `RATE_LIMIT_<DOOR>_MAX` and `RATE_LIMIT_<DOOR>_WINDOW_SECS` (both or
neither: a half-set pair refuses to boot), and an optional `RATE_LIMIT_<DOOR>_BURST`. A door then
admits `MAX` calls per `WINDOW_SECS` sustained, and up to `BURST` calls at once from idle (GCRA).
`BURST` unset is `MAX`; a `BURST` large enough that `BURST × WINDOW_SECS / MAX` passes 1,000 years
refuses to boot. `MAX=0` shuts the door.

| `<DOOR>` | Routes |
|---|---|
| `SEARCH` | `POST /api/search` |
| `QUERY` | `POST /api/query` |
| `INGEST` | `POST /api/ingest`, `PUT /api/ingest/{id}` |
| `GRAPH` | every `/api/graph/*` route and `POST /api/cogmaps/{id}/graph/slice`, as one budget |
| `LIST` | `GET /api/resources` |
| `RESOURCE_WRITE` | `PUT /api/resources/{id}/meta`, `PATCH /api/resources/{id}`, as one budget |
| `BLOB_WRITE` | `POST /api/blobs`, `POST /api/blobs/uploads`, `POST /api/blobs/uploads/{id}/segments`, `POST /api/blobs/uploads/{id}/finalize`, `DELETE /api/blobs/{id}`, as one budget |

A call is counted before the door does any work, so a call the door itself then refuses (a `412`
on a conditional write, say) spends the budget like one that lands. The change feed, single-resource
reads, create, delete and the segmented ingest doors carry no budget.

Two older doors take a `MAX`/`WINDOW_SECS` pair and no burst: `RATE_LIMIT_RECONCILE_*` (the
internal reconcile pair, one fixed window per route) and `RATE_LIMIT_CREATE_REQUEST_*` (`POST
/api/access/requests`, per principal, counted from its own requests).

### Reading back what an instance holds

At boot the instance emits one `rate_limit_config` span carrying a `rate_limit.configured` event:
the mode (`off` when nothing is set), `mode_unset`, and `<door>.max`, `<door>.window_secs` and
`<door>.burst` for each door that is set. It carries numbers only. Read it in your trace backend to
confirm what a deployment parsed; listing the environment's variable names does not show their
values.

## Rollback

Each target rolls back independently via Vercel's immutable deployments:

```bash
vercel rollback                          # previous production deployment
vercel rollback <deployment-url-or-id>   # a specific one
```

`rollback` re-points the production alias with no rebuild. If the bad deploy also
applied a schema change, roll that target's schema back per the runbook before/with
the alias rollback.
