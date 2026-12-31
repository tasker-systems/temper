//! The admin ledger's read surface.
//!
//! Admin events are NULL-anchored (spec 2026-07-16 §4) — the cognition firewall. That firewall
//! is structural: every region producer, `steward_ingest_delta`, materialize attribution, and
//! `latest_event_id_for_context` scope by `producing_anchor_table`, so a both-NULL event is
//! invisible to all of them. It is equally invisible to every *reader*, which is why identity
//! lives in `kb_events."references"` (GIN-indexed, and consulted by no cognition reader).
//!
//! Two axes:
//!   - by subject → `references @> …` (idx_kb_events_references, jsonb_path_ops)
//!   - by actor   → `kb_profiles.id = …`, reached through `kb_events → kb_entities → kb_profiles`
//!
//! **The actor axis is a two-hop join, not a direct `emitter_entity_id` lookup** — this header
//! used to say the latter, which reads as though the actor id were the index condition on
//! `idx_kb_events_emitter`. It is not: a profile owns many entities
//! (`kb_entities_profile_id_name_key` is UNIQUE on `(profile_id, name)`), so the actor predicate
//! lands on `kb_profiles.id` one hop past the emitter. `idx_kb_events_emitter` still serves the
//! **join** (`Index Cond: emitter_entity_id = en.id`), which is why the distinction is easy to
//! miss. Whether the entity→profile step wants its own index is a real question, but it is a
//! question about production data volume, and the dev database is far too small to answer it —
//! every row estimate there is 1, so the plan shape proves nothing either way.
//!
//! This surface ships BEFORE any writer, deliberately (spec §5): the NULL anchor that firewalls
//! admin events from cognition also hides them from every reader, so the read path had to be
//! designed first or the writers would target a query shape nobody had proved.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use temper_core::types::ids::ProfileId;
use temper_substrate::payloads::{AnchorTable, EventRef, RefRel, RefTarget};
use uuid::Uuid;

use crate::auth::HumanPrincipal;
use crate::authz::{Principal, ACTOR_HISTORY_REFUSAL};
use crate::error::{ApiError, ApiResult};
use crate::services::{access_service, context_service, team_service};

#[derive(Debug, Clone, serde::Serialize)]
pub struct AdminLedgerEntry {
    pub event_id: Uuid,
    pub event_type: String,
    pub actor_profile_id: Uuid,
    pub actor_handle: String,
    pub occurred_at: DateTime<Utc>,
    pub payload: serde_json::Value,
    pub references: Vec<EventRef>,
    pub correlation_id: Option<Uuid>,
}

/// Admin event types. The ledger read surface returns ONLY these — never cognition events that
/// happen to share the NULL-anchor bucket (`lens_created` is already in it). Discriminating by
/// anchor nullity would silently absorb system-config events; discriminate by type.
///
/// `admin_ledger_opened` has no `kb_event_types` row until the epoch marker migration ships. That
/// is harmless: `= ANY($1)` simply matches nothing and `ledger_epoch` returns `None`.
///
/// Pinned to `temper_substrate::payloads::ADMIN_EVENT_NAMES` by
/// `the_readable_catalogue_is_exactly_the_admin_vocabulary` below. That pin is what stops this
/// const and the registry drifting apart unnoticed — read its doc before adding a name here.
const ADMIN_EVENT_TYPES: &[&str] = &[
    "admin_ledger_opened",
    "grant_created",
    "grant_revoked",
    "slack_principal_disconnected",
    // A system admin retiring the Slack link's vaulted grants after their identity provider was
    // replaced. Admin-only by the fail-closed default, for the reason `slack_principal_disconnected`
    // is: the subject did not take the act, and the record of an admin acting on them is theirs to
    // read only through a decision nobody has made.
    "slack_vault_retire",
    // Principal-admission and governance transitions, written by `principal_standing_apply` /
    // `principal_governance_set` (`migrations/20260720000030`) and registered `admin` by
    // `20260720000020`. They were emitted from the day that migration shipped and were readable
    // through no door at all: the events existed, the fail-closed default hid them, and the absence
    // was nobody's decision. Their read gate is `readable_event_types`'s admin arm — see the
    // deliberate-absence note there for why neither gets a subject-axis arm below it.
    "principal_standing_changed",
    "principal_governance_changed",
    // The erasure act's admin pair (20260909000015, spec 2026-08-31): the completion event IS
    // the audit — who, under what request, against which pseudonym, with what remainder ("The
    // three readers", Operator row) — so it is readable here, through the admin arm above. No
    // subject-axis arm below, DELIBERATELY: the record names the subject only as the pseudonym
    // the act itself broke, and who acted on a person, right now, is the same in-flight-action
    // signal the disconnect decision below withholds; the subject learns of their erasure (or a
    // refused attempt) through the operator's response, not by polling a ledger door. Fail-closed
    // default keeps both types admin-only until a ruling says otherwise.
    "principal_erased",
    "principal_erasure_refused",
    // Resource erasure's admin vocabulary (spec 2026-09-28): the same posture as the principal
    // pair above — the record IS the operator's audit, admin-only, no subject-axis arm. A
    // resource has no subject to notify; the holders who still have standing learn through the
    // `410 resource_erased` read, not through this door.
    "resource_erased",
    "resource_erasure_refused",
    "block_history_scrubbed",
    // The field scrub's record (field-grain scrub spec S4): the same admin-only posture.
    "resource_scrubbed",
    // One estate edge's erasure record (erasure estate-homed edges): the same admin-only posture.
    "edge_erased",
    // Team membership changes (team-role rank spec C8, C12): a membership change confers or
    // removes team authority; managers of the team read it through the C12 arm in
    // `readable_event_types`, which calls the membership gate rather than restating it.
    "team_membership_changed",
    // A child team linked under, or detached from, a parent (team-authority fixes D3): the parent
    // is the subject, and its managers read it through the same arm as its membership changes.
    "team_parent_link_changed",
    // A context shared into, or unshared from, a team, and a cognitive map bound to, or unbound
    // from, one (#1522). Both sides are `subject` references: whoever administers the context or the
    // map reads it there, and the team's managers read it on the team.
    "context_share_changed",
    "cogmap_team_binding_changed",
    // A team created, deleted, restored, renamed or auto-join-changed (team DAG and lifecycle doors
    // D8): the team is the subject, and its managers read it through the same arm.
    "team_lifecycle_changed",
    // A SAML group mapping created or removed. The team is the subject, but no arm below reads it
    // for a team manager, so it is admin-only by the fail-closed default: the mapping is an
    // instance act about the IdP, not one of the team's own.
    "saml_group_mapping_changed",
    // The upstream OIDC sign-in connector set or removed. It names no subject, so only a system
    // admin reads it (the fail-closed default): it is an instance act about sign-in.
    "oidc_connector_changed",
    // A public_within row opened, closed, lapsed or cascade-deleted, its effect changed, or a
    // team's forbid changed. Each row record names BOTH the team and the anchor as `subject`
    // references, so a manager of either side reads it through the same arm. A forbid record names
    // its team; on the root (temper-system) only a system admin reads it.
    "team_public_within_changed",
    "public_within_effect_changed",
    "public_within_policy_changed",
    // The erasure record (erasure estate-membership spec D6): the declaration, its late arrivals,
    // the sealed scope, a reopening, the drain's batch summaries and each completion. Each IS the
    // operator's audit of an erasure, in the posture of the resource and principal records above:
    // admin-only by the fail-closed default, no subject-axis arm.
    "erasure_declared",
    // An item mapped after the declaration: names an erasure and an item, never a person to notify.
    "erasure_member_arrived",
    // The closing survey's seal: a count and a digest, read by the operator who proves completion.
    "erasure_scope_sealed",
    // A completion undone by a later arrival: the operator's signal that completion runs again.
    "erasure_reopened",
    // The drain's batch summary, refusals included: the operator's health record, admin-only.
    "erasure_batch_applied",
    // A completion and its redacted hashes: the operator's proof, admin-only.
    "erasure_completed",
];

/// The §5 table, evaluated for one subject. Returns the event types `caller` may read about
/// `subject` — empty means "nothing", which the caller turns into 404.
///
/// **This IS the gate.** There is no `gate(pool, caller)` prelude, and the difference is
/// structural rather than editorial: a gate that runs before the query cannot dispatch on event
/// type, because no event type is known until rows come back — and dispatching per event type is
/// the whole of §5. So it is inverted: compute what the caller may read, then ask only for that.
/// The subject is a *parameter*, so the answer is fixed before the query and becomes its
/// `t.name = ANY($1)` bind.
///
/// One gate call per act family, NOT one per row: per-row gating would be an N+1 (two queries per
/// row) AND would silently break LIMIT/OFFSET — filtering after the window means page 2 is not the
/// second 50 readable rows, it is whatever survived of the second 50 raw rows.
async fn readable_event_types(
    pool: &PgPool,
    authed: &HumanPrincipal,
    subject: RefTarget,
) -> ApiResult<Vec<&'static str>> {
    // Admin reads everything; one query, and the common admin path stops here — except the grant
    // history of personal space (task `01a191b4`), which an admin reads only as its owner would,
    // through the `can_administer_grant` arm below. Erasure's records stay readable: erasure is the
    // one act an admin performs on personal space.
    if crate::authz::Principal::Human(authed)
        .system_admin(pool)
        .await?
        .is_some()
    {
        if !access_service::subject_is_others_personal(pool, subject, authed.profile_id()).await? {
            return Ok(ADMIN_EVENT_TYPES.to_vec());
        }
        let mut readable: Vec<&'static str> = ADMIN_EVENT_TYPES
            .iter()
            .copied()
            .filter(|t| !matches!(*t, "grant_created" | "grant_revoked"))
            .collect();
        if access_service::can_administer_grant(pool, Principal::Human(authed), subject).await? {
            readable.push("grant_created");
            readable.push("grant_revoked");
        }
        return Ok(readable);
    }

    let mut readable = Vec::new();

    // grant_created / grant_revoked → mirrors access_service::can_administer_grant, by CALLING it.
    // (is_system_admin is already OR-ed inside it; we short-circuited above, so this is the
    // can_grant arm doing the work.)
    // `subject` is already a typed `RefTarget`; it used to be flattened to `(&str, Uuid)` here
    // purely because the gate took strings. It no longer does.
    if access_service::can_administer_grant(pool, Principal::Human(authed), subject).await? {
        readable.push("grant_created");
        readable.push("grant_revoked");
    }

    // team_membership_changed → mirrors the membership WRITE gate (team-role rank spec C12, R5),
    // by CALLING it: `MembershipAuthority::resolve` over this team, admitted when it manages the
    // team. That is a manager of THIS team and never of its parent (C13), and on the gating team and
    // temper-system nobody but a system admin (R11) — who returned above. Being able to leave a team yourself
    // (`SelfOnly`) does not make you a reader, and the member acted on gets no arm at all: a
    // record names them only as the `principal` reference, which `list_by_subject` never matches
    // (`rel` is pinned to `subject`). Their own self-acts (a leave, a self-lowering) reach them on
    // the actor axis, which is emitted by them. The same actor ≠ subject line as the disconnect and
    // standing decisions below.
    if subject.kind == AnchorTable::Teams {
        let mut conn = pool.acquire().await?;
        let resolved = crate::authz::team_membership::MembershipAuthority::resolve_precheck(
            &mut conn, authed, subject.id,
        )
        .await?;
        if resolved.manages() {
            readable.push("team_membership_changed");
            readable.push("team_parent_link_changed");
            readable.push("context_share_changed");
            readable.push("cogmap_team_binding_changed");
            readable.push("team_lifecycle_changed");
            readable.push("team_public_within_changed");
            readable.push("public_within_effect_changed");
            readable.push("public_within_policy_changed");
        }
    }

    // context_share_changed / cogmap_team_binding_changed on the OBJECT → the object side of the gate
    // that writes them (`TwoSidedAuthority`), by CALLING its probes: administering the context, or
    // `can_grant` on the map. The team side is the arm above.
    readable.extend(administered_reach_type(pool, authed, subject).await?);

    // admin_ledger_opened → the epoch marker. is_system_admin only; handled by the arm above.
    // Machine/connection acts → machine_authz::authorize(owner_team). NOT REACHED IN THIS TASK:
    //   no such event type exists until step 5 of the spec's §9, and ADMIN_EVENT_TYPES does not
    //   list one. When one is added, it gets an arm HERE, and the default below keeps it
    //   admin-only until someone does.
    //
    // slack_principal_disconnected → DELIBERATELY ADMIN-ONLY. Decided 2026-07-19; this is not an
    //   arm nobody got around to writing. An admin disconnect is plausibly one step in an
    //   offboarding playbook, and nothing guarantees the ordering puts temper last — so letting the
    //   subject read "an admin disconnected your Slack principal at 14:02" leaks the TIMING of an
    //   in-flight administrative action, most consequentially a termination, before it completes.
    //   The event body is unremarkable; the signal that an admin acted on you, right now, is not.
    //   Self-serve disconnect stays readable via `list_by_actor`, which is not a hole in the policy:
    //   on that arm actor == subject, so there is no third party whose action is being concealed,
    //   and no reason to hide a person's own act from them. The line the policy draws is
    //   actor != subject — NOT "disconnects are secret".
    //   Rationale, the three independent things that enforce it, and the conditions for revisiting:
    //   internal/decisions/2026-07-19-admin-disconnect-is-not-subject-readable.md. That doc exists
    //   precisely because the fail-closed default is doing policy work here, which makes
    //   "deliberately absent" and "not written yet" indistinguishable in the code. A future arm
    //   proposal for this type must revisit that doc FIRST.
    //
    // principal_standing_changed / principal_governance_changed → DELIBERATELY ADMIN-ONLY ON THIS
    //   AXIS, and the self-service half is served by `list_by_actor` rather than by an arm here.
    //   Not an omission — the arm the source draft proposed would be WRONG, for a mechanical
    //   reason. This gate returns TYPE NAMES; it cannot dispatch per row. An arm saying "the
    //   subject may read their own standing types" would hand the subject every standing event
    //   whose subject is them — including `revoke` and `deactivate` performed BY AN ADMIN — which
    //   is precisely the actor != subject line the disconnect decision above draws.
    //
    //   The actor axis already draws it, structurally rather than by policy:
    //   `principal_standing_apply` emits through `COALESCE(p_actor, p_profile)`'s entity
    //   (20260720000030), so a self-service `request`/`withdraw`/`request_review` — the three acts
    //   that carry `actor: Some(self)` and `ActorAuthority::SelfPrincipal`
    //   (`access_service::{create_join_request, withdraw_request, create_review_request}`) — is
    //   emitted by the SUBJECT and comes back from `list_by_actor(caller = actor = self)`, while an
    //   admin's act upon them is emitted by the ADMIN and does not. Same shape as `slack_principal_disconnected`, for the same reason.
    //
    //   THE NON-APPROVED PRINCIPAL IS EXCLUDED DELIBERATELY, decided 2026-08-24. `list_by_actor`
    //   gates on `has_system_access`, which since Task 7's repoint answers `standing = approved`, so
    //   a principal who is `requested`, `denied`, `revoked` or `deactivated` cannot read their own
    //   self-service acts — including, most pointedly, the `request_review` a revoked principal has
    //   just filed. These types do NOT earn an exception from that: the question was asked directly
    //   and answered no. §11.1b's rule holds unchanged — losing system access means you are not a
    //   reader, and a revoked principal is not owed the record of asking to stop being one.
    //
    //   So an arm here would not be an extension, it would be a REVERSAL: a revoked principal
    //   reading through this door exactly what `list_by_actor` refused them at the other. Recorded
    //   rather than left implicit because the fail-closed default makes "deliberately excluded" and
    //   "not written yet" look identical in code — the same reason the disconnect decision above
    //   has a doc of its own.
    //
    // Default: absent from this fn ⇒ admin-only ⇒ fail closed. The default arm is expressed as
    // ABSENCE from the returned set rather than as a match arm nobody wrote.
    Ok(readable)
}

/// The event type that records `subject` as the object of a share or a binding, if the caller
/// administers it by the same probe `TwoSidedAuthority` asks of its object side. `None` otherwise,
/// and for any other kind of subject.
async fn administered_reach_type(
    pool: &PgPool,
    authed: &HumanPrincipal,
    subject: RefTarget,
) -> ApiResult<Option<&'static str>> {
    let caller = authed.profile_id();
    let (administers, event_type) = match subject.kind {
        AnchorTable::Contexts => (
            context_service::caller_administers_context(pool, caller, subject.id).await?,
            "context_share_changed",
        ),
        AnchorTable::Cogmaps => (
            access_service::profile_can_grant(pool, caller, "kb_cogmaps", subject.id).await?,
            "cogmap_team_binding_changed",
        ),
        _ => return Ok(None),
    };
    Ok(administers.then_some(event_type))
}

/// Whether a subject read leaves out the share and binding records that touch someone else's
/// personal space, and for whom. The system-admin arm stops there, as it does on the share list
/// (`ContextShareReadAuthority`) and in `team show`'s shared contexts. A caller who reads through
/// an ordinary arm (they manage the team, or administer the object) reads every row, admin or not.
/// Nobody manages the root or gating team in that sense: only the system-admin arm reads those
/// (`MembershipAuthority`).
async fn hide_personal_reach(
    pool: &PgPool,
    authed: &HumanPrincipal,
    subject: RefTarget,
) -> ApiResult<Option<Uuid>> {
    let ordinary = match subject.kind {
        AnchorTable::Teams => {
            let role = team_service::role_on_team(pool, subject.id, authed.profile_id()).await?;
            role.is_some_and(team_service::can_manage)
                && !access_service::is_root_or_gating_team(pool, subject.id).await?
        }
        _ => administered_reach_type(pool, authed, subject)
            .await?
            .is_some(),
    };
    Ok((!ordinary).then(|| authed.profile_id().uuid()))
}

/// "Who was granted what on this subject, and when?"
pub async fn list_by_subject(
    pool: &PgPool,
    authed: &HumanPrincipal,
    subject: RefTarget,
    limit: i64,
    offset: i64,
) -> ApiResult<Vec<AdminLedgerEntry>> {
    let types = readable_event_types(pool, authed, subject).await?;
    if types.is_empty() {
        // Reads deny with 404, not 403 — the deny-split invariant. A 403 would confirm the
        // ledger has something to hide about this subject.
        return Err(ApiError::NotFound(
            "ledger entries not found or not readable".to_string(),
        ));
    }

    // The `rel` is pinned to `subject` deliberately. `[{"target": …}]` alone would also match a
    // `principal` or `touches` reference to the same id — "every act performed FOR this team"
    // silently answering a query that says "performed ON it". jsonb_path_ops containment indexes
    // the fuller object just as well (verified: Bitmap Index Scan under enable_seqscan=off).
    let probe = serde_json::to_value([EventRef::subject(subject)])
        .map_err(|e| ApiError::Internal(format!("subject probe: {e}")))?;
    let hide = HidePersonal {
        grants: None,
        reach: hide_personal_reach(pool, authed, subject).await?,
    };
    fetch(pool, &types, Some(probe), None, limit, offset, hide).await
}

/// "What did this admin do?"
///
/// The actor axis is **self-gating** (spec §11.1b, decided 2026-07-16): you may always read the
/// record of acts you performed. Losing a capability, a role, or ownership of a subject does not
/// take your own history from you — only losing system access does, because then you are not a
/// reader at all.
///
/// Deliberately NOT subject-gated. The defect that motivated this whole spec is
/// `kb_access_grants` destroying `granted_by_profile_id` on upsert; a ledger that restores
/// authorship and then hides it from its author would be a poor trade. Probed live: §5's
/// `can_grant` arm carries ZERO of prod's 5 real grants, so a subject-gate here would today mean
/// "admins only" — and ownership is mutable (`rehome`/`reassign` ship), so the demoted actor is
/// reachable by ordinary usage, not just by demotion.
pub async fn list_by_actor(
    pool: &PgPool,
    authed: &HumanPrincipal,
    actor: ProfileId,
    limit: i64,
    offset: i64,
) -> ApiResult<Vec<AdminLedgerEntry>> {
    let caller = ProfileId::from(authed.profile().id);
    // THE ONLY GATE — not defense in depth. Both surfaces authenticate and hand `caller`
    // straight here: `handlers::admin_ledger::list` has no prelude, and `tools::admin_ledger`
    // receives the caller's gate-resolved profile and no more. Neither gates upstream. Do not
    // relax this on the theory that a layer above repeats it — nothing does.
    //
    // How much this check actually excludes is an OPERATIONAL setting, not a property of this
    // code — do not reason about it from a value read at some past moment. Treat the real gate on
    // the actor axis as the caller-is-the-actor test below, and on the subject axis as
    // `readable_event_types`; both hold regardless of how the instance is configured. That is
    // intended: reading your own authorship is not an admin act.
    if !access_service::has_system_access(pool, caller).await? {
        return Err(ApiError::NotFound(ACTOR_HISTORY_REFUSAL.to_string()));
    }

    // Reading someone else's history is an audit, and audits are admin-only. The `has_system_access`
    // check above is deliberately NOT folded into this one: that is a standing question, and this is
    // an authority question about the actor axis. Keeping them separate is the point.
    crate::authz::authorize::<crate::authz::ActorHistoryAuthority>(
        pool,
        Principal::Human(authed),
        actor,
    )
    .await?;

    // No per-subject gate: that is the decision. The full catalogue is correct here precisely
    // because the axis is the caller's own authorship (or an admin's audit).
    fetch(
        pool,
        ADMIN_EVENT_TYPES,
        None,
        Some(actor.uuid()),
        limit,
        offset,
        HidePersonal::from_auditor((actor != caller).then(|| caller.uuid())),
    )
    .await
}

/// The epoch: admin history begins here. NOT a backfill marker — everything before this is
/// genuinely unrecorded (spec §8), and the surface must say so rather than imply absence.
pub async fn ledger_epoch(pool: &PgPool) -> ApiResult<Option<DateTime<Utc>>> {
    Ok(sqlx::query_scalar!(
        "SELECT e.occurred_at FROM kb_events e
           JOIN kb_event_types t ON t.id = e.event_type_id
          WHERE t.name = 'admin_ledger_opened'
          ORDER BY e.occurred_at ASC LIMIT 1"
    )
    .fetch_optional(pool)
    .await?)
}

/// The caller for whom rows on someone else's personal space are left out, per act family. `None`
/// leaves nothing out.
struct HidePersonal {
    /// `grant_created` / `grant_revoked`.
    grants: Option<Uuid>,
    /// `context_share_changed` / `cogmap_team_binding_changed`.
    reach: Option<Uuid>,
}

impl HidePersonal {
    /// The auditing caller, when reading another actor's acts; `None` for the caller's own history.
    fn from_auditor(auditor: Option<Uuid>) -> Self {
        Self {
            grants: auditor,
            reach: auditor,
        }
    }
}

async fn fetch(
    pool: &PgPool,
    // The gate's output, not the whole catalogue: `readable_event_types` decided this.
    types: &[&str],
    subject_probe: Option<serde_json::Value>,
    actor: Option<Uuid>,
    limit: i64,
    offset: i64,
    hide_personal: HidePersonal,
) -> ApiResult<Vec<AdminLedgerEntry>> {
    // Compile-time-checked. The `$2::jsonb IS NULL OR …` / `$3::uuid IS NULL OR …` shape is a
    // NULL-passthrough parameter, not dynamic SQL: the statement text is a single static literal
    // and both axes are binds, so nothing is interpolated and the macro handles it. The `AS` aliases
    // are required because `e.id`/`p.id` and the rest would otherwise collide as field names.
    //
    // The personal-space tests run after the sort, so a page asks them of the rows it reads and not of
    // every row that matches. `OFFSET 0` is what keeps Postgres from moving them back inside.
    // The rows a page reads include every hidden row before the page is full, so an actor whose records
    // are all hidden still costs a check per record.
    let rows = sqlx::query!(
        r#"SELECT s.event_id, s.event_type, s.actor_profile_id, s.actor_handle, s.occurred_at,
                  s.payload, s.refs, s.correlation_id
             FROM (
               SELECT e.id            AS event_id,
                      t.name          AS event_type,
                      p.id            AS actor_profile_id,
                      p.handle        AS actor_handle,
                      e.occurred_at   AS occurred_at,
                      e.payload       AS payload,
                      e."references"  AS refs,
                      e.correlation_id AS correlation_id
                 FROM kb_events e
                 JOIN kb_event_types t ON t.id = e.event_type_id
                 JOIN kb_entities   en ON en.id = e.emitter_entity_id
                 JOIN kb_profiles    p ON p.id = en.profile_id
                WHERE t.name = ANY($1)
                  AND ($2::jsonb IS NULL OR e."references" @> $2::jsonb)
                  AND ($3::uuid  IS NULL OR p.id = $3::uuid)
                ORDER BY e.occurred_at DESC, e.id DESC
               OFFSET 0
             ) s
              -- An audit of someone else's acts does not reach personal space (task `01a191b4`):
              -- a grant whose subject is a personal context, a resource homed in one, or a
              -- personal cognitive map (task `01a1933d`) is its owner's business. Whose space an
              -- object is follows who holds it now, not who held it when the act happened.
            WHERE NOT ($6::uuid IS NOT NULL AND s.event_type IN ('grant_created', 'grant_revoked')
                   AND EXISTS (
                    SELECT 1 FROM jsonb_array_elements(s.refs) r
                     WHERE r->>'rel' = 'subject'
                       AND ((r->'target'->>'kind' = 'kb_resources'
                             AND resource_personal_owner((r->'target'->>'id')::uuid) <> $6)
                         OR (r->'target'->>'kind' = 'kb_contexts'
                             AND context_personal_owner((r->'target'->>'id')::uuid) <> $6)
                         OR (r->'target'->>'kind' = 'kb_cogmaps'
                             AND cogmap_personal_owner((r->'target'->>'id')::uuid) <> $6))))
              -- The same line for a share or a binding, whose subjects are the object and the team:
              -- someone else's personal context or map, or their personal team.
              AND NOT ($7::uuid IS NOT NULL
                   AND s.event_type IN ('context_share_changed', 'cogmap_team_binding_changed')
                   AND EXISTS (
                    SELECT 1 FROM jsonb_array_elements(s.refs) r
                     WHERE r->>'rel' = 'subject'
                       AND ((r->'target'->>'kind' = 'kb_contexts'
                             AND context_personal_owner((r->'target'->>'id')::uuid) <> $7)
                         OR (r->'target'->>'kind' = 'kb_cogmaps'
                             AND cogmap_personal_owner((r->'target'->>'id')::uuid) <> $7)
                         OR (r->'target'->>'kind' = 'kb_teams'
                             AND EXISTS (SELECT 1 FROM kb_teams pt
                                          WHERE pt.id = (r->'target'->>'id')::uuid
                                            AND profile_is_person(pt.personal_of)
                                            AND pt.personal_of <> $7)))))
            ORDER BY s.occurred_at DESC, s.event_id DESC
            LIMIT $4 OFFSET $5"#,
        // The authorized set, NOT ADMIN_EVENT_TYPES. Binding the catalogue here would make the gate
        // decorative — it would compute a type set and then query for every type anyway.
        types as &[&str],
        subject_probe,
        actor,
        limit,
        offset,
        hide_personal.grants,
        hide_personal.reach,
    )
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|r| {
            let event_id = r.event_id;
            Ok(AdminLedgerEntry {
                event_id,
                event_type: r.event_type,
                actor_profile_id: r.actor_profile_id,
                actor_handle: r.actor_handle,
                occurred_at: r.occurred_at,
                payload: r.payload,
                references: serde_json::from_value(r.refs).map_err(|e| {
                    ApiError::Internal(format!("malformed references on {event_id}: {e}"))
                })?,
                correlation_id: r.correlation_id,
            })
        })
        .collect()
}

/// Project a page onto the shared wire type in `temper_core::types::admin`.
///
/// **Both surfaces call this one function.** temper-api and temper-mcp each expose this read, and
/// a conversion written twice is a wire contract that can answer two different shapes to the same
/// question — the exact drift class the admin-event-sink arc exists to close. It lives here rather
/// than in either surface because this crate is the one both already depend on.
///
/// The service type and the wire type are structurally identical but deliberately distinct:
/// temper-client must deserialize the wire type and cannot depend on temper-substrate (which
/// pulls `temper-ingest(embed)`, and would link ort/ONNX into the HTTP client). See the note in
/// `temper_core::types::admin`; `admin_ledger_wire_parity_test` pins the two together.
///
/// `references` round-trips through JSON rather than being matched variant-by-variant — the
/// vocabulary is a bounded set the parity test already pins, so a hand-written match here would be
/// a third copy free to drift from both. The one match here, `reaches_the_wire`, decides only
/// which rels are published at all; the spelling of those that are stays the round-trip's.
pub fn to_wire_page(
    entries: Vec<AdminLedgerEntry>,
    epoch: Option<DateTime<Utc>>,
) -> ApiResult<temper_core::types::admin::AdminLedgerResponse> {
    let entries = entries
        .into_iter()
        .map(|e| {
            let published: Vec<&EventRef> = e
                .references
                .iter()
                .filter(|r| reaches_the_wire(r.rel))
                .collect();
            let references = serde_json::to_value(published)
                .and_then(serde_json::from_value)
                .map_err(|err| ApiError::Internal(format!("ledger refs: {err}")))?;

            Ok(temper_core::types::admin::AdminLedgerEntry {
                event_id: e.event_id,
                event_type: e.event_type,
                actor_profile_id: e.actor_profile_id,
                actor_handle: e.actor_handle,
                occurred_at: e.occurred_at,
                payload: e.payload,
                references,
                correlation_id: e.correlation_id,
            })
        })
        .collect::<ApiResult<Vec<_>>>()?;

    Ok(temper_core::types::admin::AdminLedgerResponse { entries, epoch })
}

/// Whether references with this `rel` are published on the admin-ledger wire.
///
/// `erasure` is withheld. The person-erasure writers store one per resource erasure the act ran
/// (20261021100000 onward), but no released server has emitted it and the 0.6 pin's
/// `LedgerRefRel` does not name it, so publishing it would hand a pinned client a member its
/// exhaustive parse rejects — the output-side enum growth the pin gate exists to refuse. Nothing
/// is lost by withholding it: `principal_erased`'s payload names every resource erasure's event in
/// `resource_erasures[].event`. The `rel` joins `LedgerRefRel` on the retirement train, and this
/// arm goes with it.
///
/// No `_ =>` arm: a new `RefRel` must be a compile error here — a decision about publishing,
/// never a default.
fn reaches_the_wire(rel: RefRel) -> bool {
    match rel {
        RefRel::Supersedes
        | RefRel::DerivedFrom
        | RefRel::Touches
        | RefRel::Subject
        | RefRel::Principal
        | RefRel::Request => true,
        RefRel::Erasure => false,
    }
}

/// Parse a table name into `AnchorTable` via the enum's own serde renames, which already spell the
/// table names exactly. Never a hand-written match: that would be a second copy of a bounded set,
/// free to drift from the enum the moment a variant is added.
///
/// Private: surfaces take the whole `<kind>:<uuid>` spelling via [`parse_subject_spec`], so the
/// kind half never crosses a boundary on its own.
fn parse_anchor_table(kind: &str) -> ApiResult<temper_substrate::payloads::AnchorTable> {
    serde_json::from_value(serde_json::Value::String(kind.to_string()))
        .map_err(|_| ApiError::BadRequest(format!("unknown subject kind '{kind}'")))
}

/// Parse the `<kind>:<uuid>` subject spelling that the CLI and MCP both accept.
///
/// Split from the RIGHT: the uuid half is fixed-shape, so a stray colon belongs to the kind half,
/// not the id. Lives here rather than in a surface because both surfaces take this spelling, and a
/// parser written twice is two grammars.
pub fn parse_subject_spec(spec: &str) -> ApiResult<RefTarget> {
    let (kind, id) = spec.rsplit_once(':').ok_or_else(|| {
        ApiError::BadRequest(format!(
            "subject must be '<kind>:<uuid>' (e.g. kb_resources:0199...), got '{spec}'"
        ))
    })?;

    let id = uuid::Uuid::parse_str(id)
        .map_err(|e| ApiError::BadRequest(format!("invalid subject id '{id}' in '{spec}': {e}")))?;

    Ok(RefTarget {
        kind: parse_anchor_table(kind)?,
        id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The read surface's catalogue and the admin vocabulary name the same set.
    ///
    /// **This is the pin that closes a divergence that was invisible from either side.** Before it,
    /// three catalogues claimed to describe the admin vocabulary: this module's `ADMIN_EVENT_TYPES`
    /// (four), `temper_substrate::payloads::ADMIN_EVENT_NAMES` (six, and what `bootseed` stamps),
    /// and a `ADMIN_EVENT_TYPES_FOR_TEST` in `tests/admin_ledger_test.rs` whose doc comment claimed
    /// to mirror THIS const while actually copying the vocabulary. The database and the test agreed
    /// on six; the read surface honoured four; and nothing compared them. That is the failure
    /// `temper_core::types::query::act` already names by this const's own name — "a const beside a
    /// registry, with a test holding its own second copy".
    ///
    /// **It does not make a new type readable.** Registering a type as `admin` fails THIS test
    /// rather than joining the readable set: the reader still has to come here and decide, which is
    /// what fail-closed means. The point is that the decision can no longer be *skipped silently* —
    /// it can only be taken or be a red test.
    ///
    /// No database: both sides are consts, and a pin that needs `test-db` is a pin most local runs
    /// never execute.
    #[test]
    fn the_readable_catalogue_is_exactly_the_admin_vocabulary() {
        let mut readable = ADMIN_EVENT_TYPES.to_vec();
        let mut vocabulary = temper_substrate::payloads::ADMIN_EVENT_NAMES.to_vec();
        readable.sort_unstable();
        vocabulary.sort_unstable();

        assert_eq!(
            readable, vocabulary,
            "the ledger's readable catalogue and the admin vocabulary have diverged. A type in the \
             vocabulary but not here is registered `admin` and unreadable in fact — nobody decided \
             that, it just happened. A type here but not in the vocabulary is one this surface \
             believes it serves and the registry has never heard of. Take the decision: add it to \
             ADMIN_EVENT_TYPES with a read-gate arm in `readable_event_types`, or take it out of \
             ADMIN_EVENT_NAMES."
        );
    }

    /// FAILS IF `reaches_the_wire` and the core mirror disagree about any rel: a published rel the
    /// mirror cannot decode fails every page carrying it (and a pinned client's parse), and a rel
    /// the mirror can decode but the wire withholds is contract the server never emits. This is
    /// the one place both halves are in scope, so it is what makes the retirement-train change —
    /// `erasure` joining `LedgerRefRel` — take both decisions together: adding the member alone
    /// turns this red until `reaches_the_wire` publishes it.
    ///
    /// `ALL` is hand-maintained (no `strum` in this workspace); `reaches_the_wire`'s exhaustive
    /// match is what forces a decision for a new rel, and this list must be extended with it.
    #[test]
    fn a_rel_reaches_the_wire_exactly_when_the_core_mirror_decodes_it() {
        use temper_substrate::payloads::AnchorTable;

        const ALL: [RefRel; 7] = [
            RefRel::Supersedes,
            RefRel::DerivedFrom,
            RefRel::Touches,
            RefRel::Subject,
            RefRel::Principal,
            RefRel::Request,
            RefRel::Erasure,
        ];
        for rel in ALL {
            let written = serde_json::to_value(EventRef {
                rel,
                target: RefTarget {
                    kind: AnchorTable::Events,
                    id: Uuid::now_v7(),
                },
            })
            .expect("encode");
            let decodes =
                serde_json::from_value::<temper_core::types::admin::LedgerRef>(written).is_ok();
            assert_eq!(
                reaches_the_wire(rel),
                decodes,
                "{rel:?}: reaches_the_wire says {} but the core mirror {} decode it",
                reaches_the_wire(rel),
                if decodes { "does" } else { "does not" }
            );
        }
    }

    /// FAILS IF an `erasure` reference reaches the wire, or if withholding it takes any other
    /// reference with it. The wire mirror cannot decode `erasure`, so publishing it would either
    /// fail the page here or break a pinned client's parse downstream.
    #[test]
    fn the_wire_page_withholds_erasure_references_and_keeps_the_rest() {
        use temper_substrate::payloads::AnchorTable;

        let subject = RefTarget {
            kind: AnchorTable::Profiles,
            id: Uuid::now_v7(),
        };
        let erasure = EventRef {
            rel: RefRel::Erasure,
            target: RefTarget {
                kind: AnchorTable::Events,
                id: Uuid::now_v7(),
            },
        };
        let entry = AdminLedgerEntry {
            event_id: Uuid::now_v7(),
            event_type: "principal_erased".to_string(),
            actor_profile_id: Uuid::now_v7(),
            actor_handle: "operator".to_string(),
            occurred_at: Utc::now(),
            payload: serde_json::json!({}),
            references: vec![EventRef::subject(subject), erasure],
            correlation_id: None,
        };

        let page = to_wire_page(vec![entry], None).expect("the page projects");
        let refs = serde_json::to_value(&page.entries[0].references).expect("encode");

        assert_eq!(
            refs,
            serde_json::json!([{ "rel": "subject", "target": { "kind": "kb_profiles", "id": subject.id } }]),
            "only the subject reference is published"
        );
    }
}
