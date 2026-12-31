#!/usr/bin/env bash
# audit-elevation-claims.sh — bind a surface's elevation claim to the gate it describes, and red
# CI when either end moves.
#
# WHY THIS EXISTS
# ---------------
# "Every prose claim about who may perform an act agrees with the predicate that act actually
# enforces" has been MEASURED three times (2026-08-01 read surface, 2026-08-05 write/elevation
# across 116 claims, 2026-08-23 re-verification) and ENFORCED zero times. Every prior artifact is a
# photograph. Two things the photographs establish, and this guard is shaped by both:
#
#   * M2 — a claim BORN wrong. `temper admin subscription` shipped 2026-08-19 calling itself
#     "operator-only" over a gate that admits an owner-or-maintainer: three days after the register
#     named that exact conflation, eighteen days after a 116-claim sweep of the same surface. No
#     sweep prevents the NEXT one.
#   * M1 — the gate moved underneath prose that was right when written. Archaeology over 3077
#     commits dated every over-claim against the commit that widened its gate: M1 dominates 6 of 8,
#     and dominates by consequence — both instances that shipped downstream are M1. The widening
#     commits label themselves ("two-sided bind/unbind gate", "democratize genesis", "relax
#     context-share RBAC", "team-owner registration authority"). Each touched the gate and left
#     every surface string describing it untouched.
#
# A guard that reads only strings cannot see M1 at all: when a gate widens, the string does not
# change, the baseline does not change, and CI stays green — which is precisely how six of eight got
# in. So a baseline of claims alone would ratchet the birth case and be blind to the dominant one.
#
# Hence TWO triggers over ONE baseline:
#
#   trigger 1  the CLAIM SURFACE changed — a new or moved elevation claim is not in the reviewed
#              baseline. Catches M2 at the commit that introduces it.
#   trigger 2  a GATE FINGERPRINT changed — an authority's arms or a gate fn's body moved. Reds
#              every claim BOUND to that gate, by name, so the widening commit is the one that
#              re-reads the prose. Catches M1 at the commit that causes it.
#
# WHY NOT THE TWO OPTIONS THE DESIGN TASK POSED
# ---------------------------------------------
# "Tests grow an assertion about the prose": the green e2e cases (`bind_cogmap_e2e.rs` case (c),
# `context_share_e2e.rs` case (c)) have been continuously proving over-claims false while they
# ship, so the behavior is already covered — what is missing is the LINK from prose to gate. A
# behavioral test is the wrong place to assert about a string it does not import, it reaches only
# acts that have an e2e test, and it is blind to the two classes that actually shipped: utoipa TAG
# descriptions and `//!` module rustdoc. It also needs `test-db`, so it does not run in cheap CI.
#
# "A lint reads gates and strings independently": a lint cannot evaluate a gate — that needs type
# and flow analysis — so it degenerates into a baseline, i.e. trigger 1 alone, i.e. blind to M1.
#
# The mechanism is neither: it is a BINDING (claim file -> gate) plus the two triggers above.
#
# WHAT IT DOES NOT DO
# -------------------
# It does not decide whether a claim is TRUE. It cannot; that is a reading, and a reviewer does it.
# What it guarantees is that the reading HAPPENS — at the commit that introduces a claim, and again
# at the commit that moves a gate a reviewed claim is bound to.
#
# Unbound claim files (gate column `-`) are claims nobody has yet bound to a gate. They still
# ratchet under trigger 1; they are simply outside trigger 2. The OK line PRINTS that count rather
# than letting silence read as coverage.
#
# USAGE
#   .github/scripts/audit-elevation-claims.sh            # verify (CI mode)
#   .github/scripts/audit-elevation-claims.sh --list     # print current claims + gate fingerprints
#   UPDATE_BASELINE=1 .github/scripts/audit-elevation-claims.sh   # emit a new baseline after review

set -euo pipefail
cd "${REPO_ROOT_OVERRIDE:-$(git rev-parse --show-toplevel)}"

# ── the claim surface ────────────────────────────────────────────────────────────────────────
#
# Elevation vocabulary. Deliberately broad: a false positive costs a reviewer one line in the
# baseline, a false negative costs what 2026-08-19 cost.
VOCAB='admin-gated|admin-only|admin only|operator-only|operator only|system-admin|system admin|instance admin|instance-admin|requires admin|require admin|superuser|elevated privilege'

# Only text a READER meets: rustdoc (`///`, `//!`) and utoipa/MCP `description = "…"` literals.
# Plain `//` implementation comments are excluded — they are notes to the next contributor, not a
# claim the system makes about itself. `crates/temper-services/src/authz/` is excluded as a claim
# surface ON PURPOSE: those files ARE the gate, so their prose is the thing claims are checked
# AGAINST. They enter this guard through the fingerprints below instead.
claim_files() {
  ls crates/temper-cli/src/cli.rs \
     crates/temper-cli/src/commands/*.rs \
     crates/temper-api/src/openapi.rs \
     crates/temper-api/src/handlers/*.rs \
     crates/temper-core/src/types/*.rs \
     crates/temper-mcp/src/service.rs \
     crates/temper-mcp/src/tools/*.rs \
     crates/temper-services/src/services/*.rs 2>/dev/null
}

current_claims() {
  # shellcheck disable=SC2046
  grep -nE "$VOCAB" $(claim_files) 2>/dev/null \
    | grep -E ':[0-9]+:[[:space:]]*(///|//!)|description = "' \
    | grep -vE ':[0-9]+:[[:space:]]*//[^/!]' \
    | awk -F: '{print $1}' \
    | sort | uniq -c \
    | awk '{printf "claim %s %s\n", $2, $1}' \
    | sort \
    || true
}

# ── the gates ────────────────────────────────────────────────────────────────────────────────
#
# A fingerprint is taken over CODE ONLY — every comment and blank line is stripped first. That is
# what makes trigger 2 mean "the gate moved" and not "someone improved a doc comment": rewriting
# the prose above a gate must NOT red the claims bound to it, or the guard trains people to
# re-baseline reflexively and stops being read.
fingerprint() {
  sed -E 's://!.*$::; s:///.*$::; s://.*$::' \
    | sed -E 's/[[:space:]]+$//' \
    | grep -v '^[[:space:]]*$' \
    | shasum -a 256 | cut -c1-12
}

# A gate is not always one file. `MachineRegistrationAuthority`'s arms live in
# `services/machine_authz.rs` and `GrantAuthority`'s in `access_service.rs`, while their resolvers
# live in `authz/` — so a fingerprint over the authz module alone would cover the resolver and MISS
# a new admitting arm, which is the widening shape this guard exists to catch. Each gate therefore
# names its PARTS:
#
#   file:<path>              the whole module, comments stripped
#   block:enum:<N>:<path>    just enum N { … }, brace-counted
#   block:fn:<N>:<path>      just fn N(…) { … }, brace-counted
#   block:const:<N>:<path>   just const N: T = …; — up to the first `;` (no braces to count)
#
# Blocks rather than whole files for the split parts, so unrelated edits to a large service module
# do not red claims bound to the gate that happens to live in it.
#
# The `fn` gates are named here because each was READ, not because it matched a pattern:
# `reconcile_regime` (`DbBackend::authorize_reconcile`, its authorship arm
# `check_cogmap_authorable_in_tx`, and the structural `cogmap_write_requires_admin`) decides who may
# reconcile a cognitive map — the authorship arm's own predicate, `cogmap_authorable_by_profile`, is
# SQL and is not fingerprinted here — and `require_manage_on_team` is the bar three `admin`
# subcommands were said to exceed.
read -r -d '' GATES <<'EOF' || true
audit_gate|file:crates/temper-services/src/authz/audit_gate.rs
connection|file:crates/temper-services/src/authz/connection.rs
context_admin|file:crates/temper-services/src/authz/context_admin.rs
context_share_read|file:crates/temper-services/src/authz/context_share_read.rs;file:crates/temper-services/src/authz/context_admin.rs
grant|file:crates/temper-services/src/authz/grant.rs;block:enum:GrantAuthority:crates/temper-services/src/services/access_service.rs
machine|file:crates/temper-services/src/authz/machine.rs;block:enum:MachineRegistrationAuthority:crates/temper-services/src/services/machine_authz.rs;block:const:MAX_MACHINE_TEAM_ROLE:crates/temper-services/src/services/machine_authz.rs;block:fn:authorize_registration:crates/temper-services/src/services/machine_authz.rs;block:fn:contain_target_team:crates/temper-services/src/services/machine_authz.rs;block:fn:contain_reach:crates/temper-services/src/services/machine_authz.rs
read_gates|file:crates/temper-services/src/authz/read_gates.rs
ledger_subject|block:fn:readable_event_types:crates/temper-services/src/services/admin_ledger_service.rs;block:fn:administered_reach_type:crates/temper-services/src/services/admin_ledger_service.rs;block:fn:hide_personal_reach:crates/temper-services/src/services/admin_ledger_service.rs
subscription|file:crates/temper-services/src/authz/subscription.rs
two_sided|file:crates/temper-services/src/authz/two_sided.rs
reconcile_regime|block:fn:authorize_reconcile:crates/temper-services/src/backend/db_backend.rs;block:fn:check_cogmap_authorable_in_tx:crates/temper-services/src/backend/db_backend.rs;block:fn:cogmap_write_requires_admin:crates/temper-services/src/services/access_service.rs
is_system_admin|block:fn:is_system_admin:crates/temper-services/src/services/access_service.rs
require_manage_on_team|block:fn:require_manage_on_team:crates/temper-services/src/services/team_service.rs
can_manage|block:fn:can_manage:crates/temper-services/src/services/team_service.rs
team_membership|file:crates/temper-services/src/authz/team_membership.rs;block:fn:is_gating_team_on:crates/temper-services/src/services/access_service.rs;block:fn:role_on_team_on:crates/temper-services/src/services/team_service.rs;block:fn:require_system_admin_on:crates/temper-services/src/auth/mod.rs;block:fn:require_system_admin_locked:crates/temper-services/src/auth/mod.rs;block:fn:is_system_admin_locked:crates/temper-services/src/auth/mod.rs;block:fn:is_system_admin_locked_raw:crates/temper-services/src/auth/mod.rs;block:fn:authorize_member_act:crates/temper-services/src/services/team_service.rs;block:fn:rank:crates/temper-core/src/types/team.rs;block:fn:exceeds_machine_ceiling:crates/temper-services/src/services/machine_authz.rs;block:const:MAX_MACHINE_TEAM_ROLE:crates/temper-services/src/services/machine_authz.rs
EOF

# Extract one `fn`/`enum` block by brace counting from its declaration. Anchored on the declaring
# keyword so an identically-named call site or a `use` cannot start the capture.
extract_block() {
  local kind="$1" name="$2" file="$3"
  awk -v kind="$kind" -v nm="$name" '
    BEGIN { anchor = "(^|[^a-zA-Z0-9_])" kind "[[:space:]]+" nm "[[:space:]]*[({<:]" }
    !inside && $0 ~ anchor { inside = 1 }
    inside {
      print
      n = gsub(/\{/, "{"); m = gsub(/\}/, "}")
      depth += n - m
      if (seen_open || n > 0) { seen_open = 1; if (depth <= 0) exit }
      # A brace-less item (a `const`) ends at its `;`. Never reached by a `fn`/`enum`, whose
      # declaration lines open a brace before any line ends in `;`.
      if (!seen_open && $0 ~ /;[[:space:]]*$/) exit
    }
  ' "$file"
}

# Every part of one gate, concatenated in declared order, then hashed once. A gate has ONE
# fingerprint however many files it spans.
gate_material() {
  local parts="$1" part
  while IFS= read -r part; do
    [[ -z "$part" ]] && continue
    case "$part" in
      file:*)  cat "${part#file:}" ;;
      block:*) local rest="${part#block:}"
               extract_block "${rest%%:*}" "$(cut -d: -f2 <<< "$rest")" "$(cut -d: -f3- <<< "$rest")" ;;
    esac
  done <<< "$(tr ';' '\n' <<< "$parts")"
}

current_gates() {
  local spec name parts
  while IFS= read -r spec; do
    [[ -z "$spec" ]] && continue
    name="${spec%%|*}"; parts="${spec#*|}"
    printf 'gate %s %s\n' "$name" "$(gate_material "$parts" | fingerprint)"
  done <<< "$GATES"
}

# ── the reviewed baseline ────────────────────────────────────────────────────────────────────
#
# `claim <path> <count> <gate[,gate…]>` — the gate column is the BINDING, and it is the whole point
# of the guard. `-` means "nobody has bound this file's claims to a gate yet": it still ratchets
# under trigger 1, and it is counted out loud on the OK line so the gap cannot read as coverage.
#
# The bindings below were read against the gate on 2026-08-23, for the files the elevation review
# actually opened. Everything else is honestly `-`. The temper-core types rows (2026-10-01) bind the
# prose those types publish as OpenAPI schema descriptions.
#
# `gate <name> <fingerprint>` — code-only hash; see `fingerprint`.
#
# REVIEWED 2026-11-18 (R24, content batch) — claim count only, no gate and no surface claim
# changed: `context_service.rs` 22 -> 16. The 6 claim lines that left are test-fn doc comments, now
# in `context_service/tests.rs` (counted there, word for word), outside the `services/*.rs` glob.
#
# REVIEWED 2026-11-18 (R24, teams and identity batch) — claim counts only, no gate and no surface
# claim changed: `invitation_service.rs` 7 -> 3, `team_service.rs` 53 -> 43. The 4 and 10 claim
# lines that left are test-fn doc comments, now in `invitation_service/tests.rs` and
# `team_service/lifecycle_tests.rs` (counted there, word for word), outside the `services/*.rs` glob.
#
# REVIEWED 2026-11-18 (R24, erasure and reaping batch) — claim count only, no gate and no surface
# claim changed: `resource_erasure_service.rs` 3 -> 2. The difference is one test-fn doc comment
# that moved, unedited, with the inline test module to `resource_erasure_service/tests.rs`.
#
# REVIEWED 2026-11-18 (R24, slack and delivery batch) — claim counts only, no gate and no surface
# claim changed: `slack_disconnect_service.rs` 3 -> 2, `subscription_service.rs` 11 -> 5. The
# difference is test-fn doc comments that moved, unedited, with each file's inline test module to
# `<module>/tests.rs`, outside `claim_files`' `services/*.rs` glob (as in the batch below).
#
# REVIEWED 2026-11-18 (R24, machine and connection batch) — claim counts only, no gate and no
# surface claim changed: `connection_service.rs` 14 -> 8, `machine_authz.rs` 11 -> 8,
# `machine_client_service.rs` 9 -> 6, `machine_registration_service.rs` 10 -> 5. The difference is
# doc comments on test fns in each file's inline `#[cfg(all(test, feature = "test-db"))]` module,
# which moved unedited to `<module>/tests.rs`. `claim_files` globs `services/*.rs`, so test prose
# now falls outside it, which is right: a test's doc comment is not a surface claim. The
# production claims and their bindings are unchanged.
#
# REVIEWED 2026-11-18 (R24, authz batch) — `audit_gate` d25214a0b269 -> 1fbda4416657, `context_admin`
# b07eeb1d5289 -> 50b450d98cd5, `machine` 1547fc936497 -> 7069748d6812. No gate code changed: each
# gate file lost only its inline `#[cfg(all(test, feature = "test-db"))]` test module, which moved
# unedited to a sibling file, and gained the one `mod …;` line that declares it. The fingerprint is
# a whole-file hash, so it moved; every bound claim reads against the same gate code as before.
#
# REVIEWED 2026-10-03 (resource erasure 2e) — handlers/block_history_scrub.rs bound to
# `is_system_admin`: both doors mint `&SystemAdmin` through `require_erasure_operator`
# (`require_system_admin`) before any lookup, a declined caller gets 404 and no ledger record —
# the resource erasure doors' gate and posture. No over-claim.
#
# REVIEWED 2026-10-01 (resource erasure 2c, Step 3) — `grant` f1de797e6695 -> 38fca1c55861. The gate
# NARROWED: `GrantAuthority::resolve`'s system-admin arm now refuses a dead `kb_resources` subject
# (tombstone or erased husk), and the owner's derived grant arm floors on liveness (20261002000010).
# Re-read against the claims bound to `grant` (admin_ledger.rs, openapi.rs): a system admin's ledger
# read short-circuits on is_system_admin before can_administer_grant, so "a system admin reads all
# of them" holds; "a caller who may administer grants on the subject reads its grant acts" holds,
# the population now excluding a dead resource's owner. No over-claim.
# REVIEWED 2026-10-02 (resource erasure 2c, review wave) — `reconcile_regime` 0ee7e4e11553 ->
# f9833fb81725. The gate did not move; its definition WIDENED to fingerprint the authorship arm
# (`check_cogmap_authorable_in_tx`), so that arm cannot widen unseen. Claim files about bind/unbind
# rebound to `two_sided`, and genesis's reserved-id claims to `is_system_admin`. Re-read the one
# claim still bound to `reconcile_regime` (handlers/cognitive_maps.rs, reconcile's 403): holds.
# REVIEWED 2026-10-10 (machines reach only content and workflow) — `context_admin`, `grant`,
# `ledger_subject`, `machine`, `read_gates`, `reconcile_regime`, `subscription`, `two_sided` all
# re-fingerprinted by one change: each admin arm now decides by MINTING `SystemAdmin` from the
# classified caller (`Principal::system_admin` / `require_system_admin(&HumanPrincipal)`) instead
# of reading `is_system_admin` for a bare id, and `machine`'s registration/containment helpers take
# `&HumanPrincipal`. Every gate NARROWED: a person's admission is unchanged, and a machine — never
# an admin under the #1089 triggers — is now kept off every admin arm by the type. Re-read the
# claims bound to these gates (access, admin_directory, admin_ledger, cognitive_maps, embed,
# erasure, field_scrub, machine_clients, openapi, resource_erasure): each states what a system
# admin may do, which still holds for a person. No over-claim.
# REVIEWED 2026-10-10 (machines reach only content and workflow, review fixes) — `context_admin`,
# `grant`, `machine`, `read_gates`, `subscription`, `two_sided` re-fingerprinted by a rename only:
# each `resolve` names its parameter `principal` and drops `let principal = caller;`. No decision
# moved; the claims bound to them are unchanged in truth.
# REVIEWED 2026-10-10 (machines reach only content and workflow, naming) — `connection` and
# `machine` re-fingerprinted by renaming `MachineAuthority` to `MachineRegistrationAuthority` (it is
# the caller's authority OVER a machine registration; the old name read as authority held BY a
# machine). Rename and rustfmt only; no decision moved.
# REVIEWED 2026-10-14 (team-role rank, PR B; temper-artifacts specs/2026-10-08-team-role-rank-design.md,
# plans/2026-10-14-team-role-rank.md B7) — new gate `team_membership` (authz/team_membership.rs: the
# membership authority, the rank rule and the sealed change). `ledger_subject` 0b4a1f659c60 ->
# c6758faabe32: `readable_event_types` gained the C12 arm, which CALLS the membership gate and admits a
# manager of THAT team only (on the gating team nobody but an admin, who short-circuits above it) —
# the read set widened to exactly the writers of the record. `machine` 967fea32d269 -> 0d3b787aad17:
# `contain_reach`'s team loop now asks `MembershipAuthority` (plan P15), which NARROWS it by the
# gating arm (R11); `contain_target_team` is unchanged. `require_manage_on_team` and `can_manage` did
# not move (doc-only edits). Re-read every claim the change touched against the gate: teams.rs's 403
# descriptions (a non-admin manager grants up to their own role; only a system admin acts on another
# owner or on the gating roster), team_service.rs's act docs (same rule, plus the C9 repair arm and the
# test docs naming the gating-owner refusal), types/team.rs (`MembershipVia`'s admin act and approval
# arms), cli.rs `set-role` ("only a system admin changes an owner other than yourself"),
# admin_ledger.rs (managers of a team read its membership changes; on the gating team only a system
# admin), access_service.rs (`GrantAuthority::SystemAdmin`'s stale "Gating-team owner" corrected to
# the governance grant), machine_authz.rs (a test doc). Each holds. The claims bound to `machine` in
# connections.rs, machine_clients.rs, admin_machine.rs and the machine services were re-read too: "a
# team owner can confer only reach they could grant themselves" is what the P15 bar now enforces on
# the gating team, and `contain_target_team` (connection reach grants) did not move. cli.rs is bound
# to `team_membership` for its new `set-role` claim; its other 17 claims were unbound before and are
# not re-read by this binding. No over-claim.
# REVIEWED 2026-10-14 (team-role rank, PR B review round) — `team_membership` 9e08a21baa23 ->
# d2d04ed228c7 now also fingerprints what its decision reads outside the module:
# `is_gating_team_on` (the R11 arm), `role_on_team_on`, `require_system_admin_on` (a production
# `SystemAdmin` mint), `authorize_member_act` (the pre-check → lock → re-resolve order),
# `TeamRole::rank` (conferral, reach and the self rule, C1/C2/C3a) and `exceeds_machine_ceiling` with
# `MAX_MACHINE_TEAM_ROLE` (the target-kind check, C5), so an edit to any of them reds the claims bound
# to the gate. The module moved too: the resolved authority carries the team and caller it was
# resolved for and refuses (500) a target locked on another team — a refusal no production path
# reaches — and an admin's own add or raise is recorded as `member_act`; no admitted act changes.
# `machine` 0d3b787aad17 -> 1dcae7eff1d9: `contain_reach` takes one connection for its team loop
# instead of one per team; the same decision per team. New claims re-read: teams.rs's 404
# descriptions (a missing team is told only to a system admin — `locked` runs after the pre-check,
# which refuses everyone else), cli.rs `set-role`'s summary ("a team owner or maintainer, or a system
# admin"), the same summary on commands/team.rs's `set_role`, and team_service.rs's test doc for an
# admin adding and raising themselves (P14 a). Each holds.
# REVIEWED 2026-10-15 (team-role rank, PR C; temper-artifacts plans/2026-10-14-team-role-rank.md C2)
# — `team_membership` d2d04ed228c7 -> eb1d91e766fa: the module gained `authorize_invitation` (the
# C16 invitation gate, which reuses checks 1–2 via `admits_caller` against an inert stand-in target
# and check 6's conferral comparison) and `from_claimed_invitation` (the P12 accept constructor,
# proof-carried, no rank decision). No member-act decision moved. New claims re-read against the
# gate: handlers/invitations.rs's create 403 (does not manage the team, or the offer outranks the
# inviter; the gating team admits a system admin only), cli.rs's `invite` / `invitations` /
# `uninvite` summaries plus the `invite --role` doc ("up to the inviter's own rank"),
# commands/team.rs's five doc comments (same wording), types/invitation.rs's
# `CreateInvitationRequest` doc, and invitation_service.rs's module and `create_invitation` docs.
# Each states what the authority enforces; no over-claim.
# REVIEWED 2026-10-15 (team-role rank, PR C fix round) — `team_membership` eb1d91e766fa ->
# 83575cc25479: `authorize_invitation`'s conferral refusal moved from the 403 `ABOVE_YOUR_OWN_ROLE`
# to a 400 `OFFER_ABOVE_YOUR_OWN_ROLE` ("an invitation can offer a role up to your own on this
# team; only a system admin can offer more"), keeping the documented 400 the route always had (the
# plan's pin: a maintainer inviting at `owner` is refused in the class it was refused in). The
# claim's wording was re-read against the gate: it states the conferral cap the gate enforces, and
# names the admin exemption it carries. handlers/invitations.rs now carries two claims: the 400
# description (the cap, same wording as the constant) and the 403 (does not manage the team, or
# the gating rule). Each holds.
# REVIEWED 2026-10-15 (team-role rank, PR C fix round, fmt only) — `team_membership`
# 83575cc25479 -> 23d8140fce5d: `cargo fmt` rewrapped the new `BadRequest(OFFER_ABOVE_YOUR_OWN_ROLE)`
# return in `authorize_invitation`. Formatting only; no decision moved.
# REVIEWED 2026-10-15 (team-role rank, PR C, task C3) — `team_membership` 23d8140fce5d ->
# af37c6b9fcbd: the module gained `from_system_admin` (the approval flow's watcher row: admin
# proof, no rank decision, idempotency via the writer's noop) and `from_reach` (the machine
# reach: `AuthorizedReach` as proof, ceiling enforced at mint, add/change per the locked read),
# and `MembershipTarget` grew an `is_machine()` getter for the approval flow's machine skip. No
# member-act decision moved; the unit decision table is unchanged. The claims bound to the gate
# were re-read: the approval and reach docs state what these constructors enforce. The `machine`
# gate did not move — `machine_authz`'s D4b comment now names the routed writer (`from_reach`)
# and the test `BARRED_ROLES` doc points at check 4, and neither is fingerprinted prose.
# REVIEWED 2026-10-15 (team-role rank, PR C, task C4) — `team_membership` af37c6b9fcbd ->
# 3b225ef14142: the module gained `idp` and `idp_removal` (the SAML reconcile constructors: the
# IdP wins over the last-owner guard, the system is the actor, an `idp` source is the only row
# they will write, and a native current is refused). No member-act decision moved. New claim
# re-read against its gate: `saml_provisioning_service.rs`'s `ReconcileCounts` doc ("a system
# admin repairs the team") states the C9 repair arm the record serves; it binds to
# `team_membership`, the gate whose writer produced the record it describes.
# REVIEWED 2026-10-15 (team-role rank, PR C, task C4, fmt only) — `team_membership`
# 3b225ef14142 -> f6e2e9db8946: `cargo fmt` rewrapped the new `idp` constructor bodies. The
# ordering lesson this repeat teaches: format BEFORE computing a baseline, never after.
# REVIEWED 2026-10-16 (team-role rank, PR C, tasks C4 fix and C5) — `team_membership`
# f6e2e9db8946 -> 76f865b5e456: `MembershipTarget` grew a `current()` getter (role and source as
# read under the locks). SAML reconcile reads it to skip a native row a derived writer inserted
# after its unlocked re-read (C7: native wins — previously the `idp` constructor's internal error
# failed the whole reconcile), and to count `left_ownerless` only for a write that lowered an
# owner. No decision moved; the getter exposes what `locked` already read. Claim moved:
# `types/invitation.rs` 1 -> 2 — `TeamInvitation`'s constraints list said "`role` cannot be
# `Owner` — ownership is only transferred, never invited" (C11, missed by C2); it now states the
# cap and that "on the gating team only a system admin invites", which is
# `authorize_invitation` over `MembershipAuthority::resolve`'s arm order, the `team_membership`
# gate it binds to.
# REVIEWED 2026-10-16 (team-role rank, PR C review round, RG-1/RG-2) — `team_membership`
# 76f865b5e456 -> c0b58f39d934: `from_reach` is now bound to its proof — the `(team, role)` must be
# one of the `AuthorizedReach`'s own specs, the role at or below the machine ceiling, and an idp
# row is refused — and returns a result; `from_claimed_invitation` takes the invitee from the
# claim (`ClaimedInvitation::invitee`) rather than beside it. Both only narrow what a constructor
# admits; no member-act decision moved. Claims moved, each re-read against `authorize_invitation` /
# `manages()` over `MembershipAuthority::resolve`:
#   handlers/invitations.rs 2 -> 3 — the create route's new 404 ("told only to a caller who
#     manages it, or a system admin"): the existence check runs after `authorize_invitation`. The
#     403 description no longer claims an over-rank offer is a 403 (it is the 400).
#   types/invitation.rs 2 -> 3 — "A manager of the team (or a system admin) may revoke": the
#     `manages()` gate.
#   services/invitation_service.rs 2 -> 3 — the same existence-check comment as the 404.
#   temper-mcp service.rs 3 -> 4, still unbound as a file (its other claims describe other
#     tools) — `invitation_manage`'s "(on the instance's gating team, only a system admin)" and
#     "only a system admin can change or remove another owner": the gating arm of `resolve` and
#     the rank rule's check 7, both the `team_membership` gate, reached through the HTTP route.
# REVIEWED 2026-10-16 (task 01a14591, invitations redeem only while the inviter could issue them)
# — `team_membership` c0b58f39d934 -> afbb42768b4e: the module gained `invitation_ceiling` (read off
# `admits_caller` with an `Add` at the top rank, the function `authorize_invitation` gates on, so
# the two cannot disagree), `inviter_ceiling` (the inviter's authority as they now stand: no
# approved standing offers nothing, then `resolve`'s own arms via the shared `non_admin`, without
# minting a `SystemAdmin`), `lock_team` (split out of `locked`), and a revocation step in
# `membership_write` after a change or removal. Each only narrows what redeems; no member-act
# decision moved, and `authorize_invitation` is unchanged. Claims moved:
#   services/invitation_service.rs 3 -> 5 — two test docs: "removable afterwards only by a system
#     admin (R6)" (check 7 of the rank rule) and "a system admin's invitation rests on their
#     governance" (`inviter_ceiling`'s admin arm reads `is_system_admin`, i.e. governance). Each
#     holds.
# REVIEWED 2026-10-16 (tasks 01a14592-3f83 and 01a14592-708c, PR #1156) — `machine`
# 1dcae7eff1d9 -> 5b84b025e3e9 and `team_membership` afbb42768b4e -> 560e379006e7: machine reach
# re-checks its registrar under the team lock. `AuthorizedReach` carries the `HumanPrincipal` it
# was authorized for (`authorize_registration` takes it for the reach's lifetime), and
# `from_reach` takes that principal's `ResolvedMembership`, resolved on the transaction after
# `locked`, refusing 403 unless it `manages()` the team — the same bar `contain_reach` applies on
# the pool, the admin arm included. `membership_write` became a wrapper over
# `try_membership_write`, which returns the writer's refusals typed for SAML reconcile; the
# refusals every other writer answers with are unchanged. Each only narrows; no arm widened and
# no member-act decision moved. Claims bound to both gates were re-read: `machine_authz`'s "Full,
# unchecked reach (Phase A D5)" for a system admin still holds, since `resolve`'s admin arm
# `manages()` every team. Claim moved: `machine_registration_service.rs` 7 -> 8 — a test doc, "A
# system admin — on a team where they hold no row, so only the admin arm admits them": the
# `SystemAdmin` arm of `MembershipAuthority::resolve`, the `team_membership` gate. It holds.
# REVIEWED 2026-10-17 (PR #1156 review round) — `team_membership` 560e379006e7 -> fa44bdaf7329:
# the `idp` constructor's doc names `reconcile_pass` as where its token is now minted, and
# `ALREADY_A_MEMBER` / `MEMBERSHIP_CHANGED` lose `pub(crate)` now that SAML reconcile matches on
# `NotWritten` rather than on their text. No arm, check or refusal moved; no claim moved.
# REVIEWED 2026-10-31 (team DAG review G14, G12) — `two_sided`, `team_membership` and `machine` move:
# `temper-system` joins the gating team in `TwoSidedAuthority`'s exclusion and in
# `MembershipAuthority`'s self-only arm (`access_service::is_root_or_gating_team`), and
# `contain_target_team` refuses the root to a non-admin. Each only narrows. Claims bound to the three
# gates were re-read; those naming only the gating team for roster and invitation acts now name
# temper-system too (`handlers/teams.rs`, `handlers/invitations.rs`, `types/invitation.rs`,
# `cogmap_service.rs`), and the rest hold. `access_service.rs` 9 -> 8: `is_gating_team`'s doc
# went with the function. `team_service.rs` 25 -> 27: two test docs (the root roster is admin-only;
# create_team re-reads the parent role under its lock), each matching the gate it names.
# REVIEWED 2026-10-31 (same PR, review round): `invitation_service.rs` 6 -> 7 — `create_invitation`'s
# doc now says only a system admin invites on the gating team and temper-system; the `team_membership`
# gate, which holds. Other claims bound to the moved gates now name temper-system where they named
# only the gating team (`admin_ledger.rs`, `admin_ledger_service.rs`, `team_service.rs`,
# `machine_authz.rs`, the MCP `invitation_manage` description).
# REVIEWED 2026-10-31 (task 01a191b4, PR #1275) — `machine` -> 0e2f8550f690 and `team_membership`
# 82e3e63f4881 -> 94d7d78cbcb4: a system admin manages every machine principal, one on a person's
# personal team included, so `MachineClientControlAuthority` admits the admin before delegating
# (get, revoke, rotate); `MachineRegistrationAuthority`'s personal-team stop still bounds
# registration and connections. What guards the personal team is the new sealed constructor
# `AuthorizedMembershipChange::severed_by_credential`: a credential minted (rotate, rebind) by
# anyone but the person whose personal team admits the machine removes it from that team in the
# minting transaction, recorded as `machine_reach` with the minter as actor; its token is minted
# only by `machine_client_service::sever_personal_reach`. It only removes a membership; no arm of
# the rank rule moved. Claims bound to both gates were re-read: the machine-client handler texts
# now say a system admin reaches every machine and that a non-owner's credential severs the
# personal team, which this code does.
# REVIEWED 2026-10-31 (PR #1275 merging #1276) — `context_admin`, `grant`, `ledger_subject`,
# `machine`, `subscription`, `team_membership`, `two_sided`: each fingerprint is now both PRs' change
# to the gate, each reviewed above; the merge moved no arm of either. No claim count moved.
# REVIEWED 2026-10-31 (map authorship reads the admin-only regime) — `reconcile_regime`
# 76ead78c03ac -> 5339d74ce2eb: `authorize_reconcile`'s doc now says the regime covers maps bound to
# temper-system as well as the gating team. Its arms are unchanged; the regime they read widened to
# the root in `cogmap_write_requires_admin` (20261113000010), which only narrows who reconciles. The
# one claim bound to the gate, `handlers/cognitive_maps.rs`'s module doc, now names temper-system too.
# `access_service.rs` 8 -> 9: `cogmap_write_requires_admin`'s doc says a regime map is authored by a
# system admin only, which `cogmap_authorable_by_profile` now enforces. `subscription_service.rs`
# 6 -> 9: the subscriber-authorship leg's docs say system admins are held to the same authorship bar;
# `refuse_unless_subscriber_authorable` has no admin arm, and a test asserts the refusal.
# REVIEWED 2026-10-31 (same PR, after merging #1275) — `machine` b24fecc74f83 -> 175b6fd6e623: only
# the test `a_subscription_into_someone_elses_personal_context_is_not_the_admins` moved. Its fixture
# can no longer declare that subscription through `subscription_service::create`, because the
# subscriber must now be authored, so it asserts that refusal and seeds the row directly to test
# who controls it. No arm of `MachineClientControlAuthority` or the registration gate moved.
# REVIEWED 2026-11-01 (task 01a1933d, PR #1285, merged with main after #1277) — `context_admin`
# 36e336482872 -> b07eeb1d5289, `grant` 8fca715c38c3 -> bccea040b6cf, `two_sided` d72f4d72d122 ->
# 92995b75cab8: each gains one refusing arm, `AdminStoppedAtPersonalSpace`. It carries a
# `PersonalSpaceStop` (kind and person) that `authorize` renders as a 403 naming that person's
# handle. Grant, two-sided and context-admin acts now stop a system admin at someone else's
# personal map (`cogmap_personal_owner`) as well as at the personal contexts, resources and teams
# #1275 named. `grant` also gains the sealed `RevokeWarrant::Severance`. No arm widens who may act.
# `machine` 175b6fd6e623 -> d13497025e12: the admin arm of registration now runs
# `authorize_capability_grant` on each cogmap reach grant, so it stops at a personal map.
# `sever_personal_reach` also withdraws the machine's direct grants on personal space other than
# the minter's own, and skips both withdrawals when the minter is the machine's own registering
# person (Pete's ruling). Both arms narrow. The fingerprint also holds #1277's test-only change.
# Claim counts: `handlers/cognitive_maps.rs` 4 -> 6, `handlers/contexts.rs` (new) 6,
# `handlers/resources.rs` (new) 2, `cogmap_service.rs` 2 -> 4, `context_service.rs` 18 -> 19.
# Each is a doc or utoipa description that a system admin is refused on someone else's personal
# space with the 403 naming the person, which the arms above enforce, as the tests in
# `private_cogmaps_personal_space_test.rs` and `personal_space_admin_test.rs` assert.
# `access_service.rs` 9 -> 10 is the sum of #1277's +1 (reviewed above) and this PR's +1, the
# `GrantAuthority` variant's doc, which `can_administer_grant` enforces. `reconcile_regime` is
# #1277's fingerprint unchanged; this PR does not touch it.
# REVIEWED 2026-11-01 (task 01a19370, v0.6.3 review S3, PR #1282, merged with main after #1285) —
# `machine` d13497025e12 -> 87a979ac2050, which composes #1285's registration change (reviewed above)
# with this one: `contain_reach` now holds each DELEGATED cogmap reach grant to
# `access_service::callers_machine_grant_bar`, the rule the grant door applies to a grant to a machine
# the caller registered. The grant is admitted only on a grant right held in the caller's own name and
# refused when that right reaches them through a team. The gate NARROWED for a non-admin. #1285's admin
# arm asks `authorize_capability_grant` separately and never reaches the bar, so a system admin acting
# as one is unchanged. Claims bound to `machine` were re-read; the `issue` handler description now
# says a team owner's cogmap grant needs the right in their own name. `access_service.rs` 10 -> 11:
# `callers_machine_grant_bar`'s doc says a system admin acting as one is never asked, which holds,
# because both callers reach it only on `GrantAuthority::Delegated`.
# REVIEWED 2026-11-01 (task 01a19826, the S3 residual routes; Pete's rulings, decision 01a19843) —
# `machine` 87a979ac2050 -> eb4042c5c963 and `connection` 586029b73345 -> 66c36643c716:
# `contain_target_team` now refuses any personal team to a non-admin, the caller's own included,
# except for a connection that personal team itself owns, a hold that cannot be lost (route 2 closed;
# `ConnectionAuthority` passes the connection's owning team so the gate can ask). Before, the personal-team branch asked only
# `require_manage_on_team`, which an owner passes on their own. The gate NARROWED for a team owner. A
# system admin onto their own personal team is unchanged, and so is the refusal onto someone else's for
# every caller. `machine_authz.rs` 8 -> 9: the doc's new sentence says a system admin may still bind
# to their own personal team, which the `SystemAdmin` arm of that branch enforces. `team_membership`
# 8a31f3610fe8 -> 9e329c322371: `try_membership_write` now also removes from the team, when a person
# leaves it, every machine whose key they hold or can still mint (`machines_leaving_with`; route 4,
# the key-holder rule Pete adopted after the second security review found that "another controller
# is still on the team" and "the team owns it" exemptions left the departing person a working key).
# Judged over live client rows only. Each removal goes through the same SQL
# writer (`write_one`, still its only Rust call site) as a recorded `machine_reach` removal correlated
# with the person's own. This narrows only. It writes only removals, never an add or a raise, and is
# reached only after the person's own removal was authorized and written. A refusal on the cascade
# fails the whole removal (Internal) rather than being dropped. The connection `grant_reach` and
# team `remove_member` handler descriptions say so. Routes 3 and 5 change `access_service`
# (`recipient_bar` bars a machine the caller controls: registered, rotated, per the new
# `secret_rotated_by_profile_id` column of migration 20261115000010, or owner of its owning team;
# `callers_machine_grant_bar` counts a row on the caller's own live personal team as in person). No
# claim fingerprint there moved.
# REVIEWED 2026-11-01 (task 01a19967, surface-map lead 5: a join-request decision moves standing only
# by a legal transition) — new claim file `standing_service.rs` 2, unbound (`-`). Neither line is a
# claim about who may act: one names the log reason "system admin promotion" that `promote_admin`
# records, the other says a join request is closed by "a promotion to system admin". The gate for
# both acts is unchanged — the `&SystemAdmin` proof on `review_request`, `admin_approve` and
# `promote_admin`. What changed is what an authorized admin's act may write: the standing half of a
# join decision and of a promotion is now judged by the transition table on the person's locked
# standing (`standing_service::judge_and_apply_conn`), and refused with a 409 when illegal. That
# narrows the acts' effect, never who may take them. `access_service.rs` stays 11; no fingerprint
# moved.
# REVIEWED 2026-11-06 (team DAG and lifecycle doors, temper-artifacts
# specs/2026-11-06-team-dag-and-lifecycle-doors-design.md) — `ledger_subject` 89ab4129fe64 ->
# current: `readable_event_types`' team arm, which admits a manager of the subject team (C12),
# now also pushes `team_lifecycle_changed` beside the membership and parent-link families. Who
# reads moved nowhere; only what they read grew. The two claims in `handlers/admin_ledger.rs` were
# re-read: the subject-axis description now names the lifecycle acts; the module doc names no
# family. The five in `openapi.rs` name the ledger generically ("the act families the caller may
# read") and still hold. Claim counts: `handlers/teams.rs` 10 -> 20, the five new doors' route docs
# (attach and reparent: a manager of both sides, root/gating parent or auto-join child a system
# admin's; restore: the owner or a system admin; rename-slug: as update; auto-join: a system admin),
# each matching its `team_service` gate and pinned in `team_dag_doors_test`. `team_service.rs`
# 27 -> 38, the same doors' service docs plus the widened detach (a manager of either side, R1).
# `temper-core/src/types/team.rs` 4 -> 5: `SetAutoJoinRequest` says "system admin only", which
# the handler's `require_system_admin` enforces.
# REVIEWED 2026-11-07 (public within: the schema, the policy and the read arm) — two gates moved,
# both re-read in this commit.
# `ledger_subject` 065f24b99bbb -> current: `readable_event_types`' team arm (a manager of the
# subject team) now also pushes the three public-within families. Who reads moved nowhere; only what
# they read grew, and every row record names both its team and its anchor as `subject`, so a manager
# of either side reads it. The subject-axis description in `handlers/admin_ledger.rs` now names
# those records; its module doc names no family. The five claims in `openapi.rs` name the ledger
# generically and still hold. `audit_gate` 021f87ca4bed -> current: `AuditAuthority::resolve`'s
# finding probe moved to `readback::is_resource_visible_by_membership` (a verdict acts on the
# finding, so public reach to it does not admit an audit); the cited
# source stays on `is_resource_visible`. No claim is bound to the file's prose about who may audit
# beyond "can read the finding and the cited source", which now reads "by membership" for the
# finding in the gate's own doc. Pinned in `public_within_test.rs` (`reading_authorizes_no_act_on_t`,
# `the_audit_queue_matches_the_gate`).
# REVIEWED 2026-11-06 (same doors, Phase 7: team management on MCP for people, ruling R7
# reversed) — `temper-mcp/src/service.rs` 4 -> 6 and new `tools/teams.rs` 4, unbound (`-`). The
# `team_manage` and `team_read` descriptions and the module doc restate the API's gates (a manager
# of both sides attaches; root/gating parents, auto-join children and `set_auto_join` are a system
# admin's; children show to managers) and say that the API decides and a machine is refused at the
# route. The tool checks none of it: every action relays on the caller's bearer, and
# `mcp_team_manage_e2e` drives a machine token through each write to the API's refusal sentence.
# REVIEWED 2026-11-06 (same doors, Phase 8: the CLI) — `temper-cli/src/cli.rs` 23 -> 27 and
# `commands/team.rs` 7 -> 10, unbound (`-`): the help and doc text of `team attach` (a manager of
# both; root/gating parent or auto-join child a system admin's), `team reparent`, `team restore`
# (owner or system admin), `team rename-slug` (owner/maintainer; root/gating a system admin),
# `admin team auto-join`, and `team detach` widened to a manager of either side. Each restates the
# `team_service` gate it reaches; the CLI decides nothing.
# REVIEWED 2026-11-06 (same doors, review fixes) — `handlers/teams.rs` 20 -> 21 and
# `team_service.rs` 38 -> 39: the attach, detach, reparent and restore texts now say that the root
# or gating team as the CHILD, and an auto-join team on restore, are a system admin's; the gates
# (`attach_precheck`/`attach_authority`, `detach_authority`, `restore_authority`) now enforce
# exactly that, pinned in `team_dag_doors_test`'s review-fix tests.
# REVIEWED 2026-11-09 (admin demotion serializes with the re-check) — `team_membership`
# 9e329c322371 -> 645a3a8d9323: the gate WIDENED to fingerprint `require_system_admin_locked` and
# `is_system_admin_locked`, the locked admin read that `MembershipAuthority::resolve` and
# `inviter_ceiling` now use on a write's transaction. It takes the caller's (or inviter's)
# kb_principal_governance row FOR KEY SHARE before it asks `is_system_admin`. A pool pre-check
# (`MembershipAuthority::resolve_precheck`, `require_system_admin_on`) stays a plain read. The
# predicate, the refusal and who is admitted are unchanged; a demotion now waits for, or is seen
# by, a write that re-checked. Every bound claim still describes the gate (who may: a system admin,
# decided under the write's locks).
# REVIEWED 2026-11-09 (same change) — `ledger_subject` ca2677683e96 -> b13d3929eb94 and `machine`
# eb4042c5c963 -> 6d1058f9fa9a: the admin ledger's team-subject arm and the registrar's pool
# pre-check (`machine_authz`) call `MembershipAuthority::resolve_precheck`, the same arms as
# `resolve` with the admin arm read plainly. A ledger read decides nothing a demotion could race,
# and the registrar's write re-checks with `resolve` under each team lock (`from_reach`). The arms,
# their order and who is admitted are unchanged, so every bound claim still describes its gate.
# REVIEWED 2026-11-09 (restore and attach refusal texts) — `temper-cli/src/cli.rs` 32 -> 33: the
# `team restore` help now says restore is a system admin's act alone when the team keeps a link to
# temper-system or the gating team, or when it or a team below it is an auto-join or the gating
# team. Read against `team_service::restore_authority`, which refuses a non-admin in exactly those
# cases (a personal team's root link excepted); the claim describes the gate.
# REVIEWED 2026-11-10 (erasure doors re-check the operator) — `team_membership` 645a3a8d9323 ->
# 981f2c3a943d: `auth::is_system_admin_locked`'s two reads moved, unchanged, into
# `is_system_admin_locked_raw`, which returns the database error as is so the erasure acts' retry
# loops can classify a deadlock on the re-check. The wrapper maps that error as before, and the raw
# function is now fingerprinted with the gate. No arm, order or answer changed.
# REVIEWED 2026-11-28 (a revoked admin is not an admin, 20261205000010) — no fingerprint moved, and
# that is the point of recording it: the `is_system_admin` gate fingerprints the Rust passthrough,
# while the change is the SQL body it calls, which now requires live standing (`has_system_access`)
# beside the governance row. The gate NARROWED: a principal holding governance with standing not
# approved is no longer admitted. Every claim bound to `is_system_admin` and `team_membership`'s
# admin arm says "a system admin" may act, and the narrowing only removes principals nobody would
# call one, so each still describes its gate. Doc comments that said the predicate reads governance
# "and nothing else" were corrected in the same change (auth/mod.rs, access_service.rs,
# machine_authz.rs, authz/subscription.rs, authz/two_sided.rs, types/admin.rs, cli.rs).
# REVIEWED 2026-12-16 (a context's team shares are listed, #1522) — new gate `context_share_read`
# over `authz/context_share_read.rs` and `authz/context_admin.rs`, whose arms it delegates to: it
# calls `ContextAdminAuthority::resolve`, admits only its `Administers` arm and its `SystemAdmin` arm
# when `context_service::context_exists` holds, and renders every denial as `CONTEXT_REFUSAL`. It
# holds no machine arm: its one caller, `context_service::list_shares`, takes a `HumanPrincipal`, and
# the route is `AuthUser`, so a machine is refused at the route as on share and unshare. Seven new
# claims, each read against it. Four say owner, owning-team manager, or a system admin outside
# someone else's personal context, with a missing id refused: the `list_shares` handler doc and
# utoipa 404 (`handlers/contexts.rs` 6 -> 7), `context_service::list_shares`'s doc (16 -> 17), the
# `context shares` help (`cli.rs` 36 -> 37), and the `context_read` view `shares` description
# (`service.rs` 6 -> 7). The fifth, `context_exists`'s doc (`context_service.rs` 17 -> 18), says
# only that a system admin's arm admits by authority alone, so a gate that admits it asks whether
# the context row exists before acting on the id. The same `service.rs` change adds
# `shared_contexts` to the `team_read` view `detail` description, a line already counted. The last
# two are `types/team.rs` 16 -> 18, `TeamDetail.shared_contexts`' audience: "manages this team or is
# a system admin (on the root or the gating team, a system admin only)" is `team_detail`'s `manages`
# (`is_system_admin`, then `can_manage` by direct role off the root and gating team), the predicate
# `children` uses; its row rule shows a system admin only rows they read
# (`context_readable_by_profile`) plus rows `context_personal_owner` says are nobody's personal
# space. No existing gate moved.
# REVIEWED 2026-12-16 (the share list's personal-space stop) — `context_share_read` dba659718a9f ->
# b4c7e3789b00: the gate gains `AdminStoppedAtPersonalSpace`, carrying `ContextAdminAuthority`'s
# stop, so `authorize` renders the personal-space 403 (`super::personal_space::refusal`) where it
# rendered `CONTEXT_REFUSAL`; every other denial is unchanged. Each claim bound to it was re-read
# against the new gate. Five new claims, each saying the list is answered to the context's
# administrators and to system admins, names every share including teams the caller cannot read
# and deleted teams, and gives a system admin stopped at someone else's personal context the
# personal-space 403: the `list_shares` handler doc and its utoipa 403 (`handlers/contexts.rs`
# 7 -> 9), `context_service::list_shares`' doc (18 -> 19), the `context shares` help (`cli.rs`
# 37 -> 38), and `ContextTeamShare`'s doc (`types/context.rs` 0 -> 1, bound to
# `context_share_read`). The `context_read` view `shares` description is one line already counted.
# Two more say the same stop in `tools/contexts.rs` (2 -> 4, now bound to `context_share_read` as
# well): `list_context_shares`' doc and the `ContextReadView::Shares` doc, which reaches the tool's
# input schema in `tools_list.json`.
# REVIEWED 2026-12-22 (the Slack vault retire door) — no fingerprint moved. Four new claims, each
# bound to `is_system_admin`: `handlers/slack_vault_retire.rs` (4: the module doc, the refusal
# mapper's doc, the route description and its 404), `services/slack_vault_retire_service.rs` (1:
# the module doc) and `commands/admin_slack.rs` (1 -> 2: the `retire_vault_remote` doc). Each says
# a system admin may act and any other caller gets 404. Read against the door: it mints
# `&SystemAdmin` through `require_system_admin` before reading the request into the service, maps
# that refusal and a mid-run `Forbidden` to 404, and the service asks `is_system_admin` again before
# each revocation and under `is_system_admin_locked` at each ledger write. `admin_slack.rs`'s
# existing claim (`disconnect_remote`, over `require_system_admin` in `handlers/slack_disconnect.rs`)
# holds too, so the file is now bound. No over-claim.
# REVIEWED 2026-12-30 (share and binding records, #1522) — `ledger_subject` b13d3929eb94 -> current,
# and its fingerprint now also covers `administered_reach_type` and `hide_personal_reach`.
# `readable_event_types` admits two families more. Whoever administers a context or may administer
# grants on a map (`administered_reach_type`) reads `context_share_changed` or
# `cogmap_team_binding_changed` on that object, and the team arm pushes both for the subject team's
# managers; before, a caller with no grant authority there got a 404. `hide_personal_reach` NARROWS the
# system-admin arm: it leaves out the records that touch someone else's personal context, map or team,
# unless the admin also reads as a manager or administrator of the subject. Managing the root or gating
# team is not that. `handlers/admin_ledger.rs`'s subject-axis description states both, and that the rule
# follows who holds the object now; its module doc names no family. The five claims in `openapi.rs` name
# the ledger generically and still hold. Two claims are new to the baseline, both in
# `hide_personal_reach`'s doc and both read against this gate: the system-admin arm stops at someone
# else's personal space, and only that arm reads the root or gating team, which is
# `MembershipAuthority`'s rule. No over-claim.
read -r -d '' BASELINE <<'EOF' || true
claim crates/temper-api/src/handlers/access.rs 44 is_system_admin
claim crates/temper-api/src/handlers/admin_directory.rs 4 is_system_admin
claim crates/temper-api/src/handlers/admin_ledger.rs 2 is_system_admin,read_gates,grant,ledger_subject,team_membership
claim crates/temper-api/src/handlers/block_history_scrub.rs 5 is_system_admin
claim crates/temper-api/src/handlers/cognitive_maps.rs 6 reconcile_regime,two_sided
claim crates/temper-api/src/handlers/connections.rs 13 connection,machine,require_manage_on_team,can_manage
claim crates/temper-api/src/handlers/contexts.rs 9 context_admin,context_share_read,two_sided
claim crates/temper-api/src/handlers/embed.rs 2 is_system_admin
claim crates/temper-api/src/handlers/erasure.rs 12 is_system_admin
claim crates/temper-api/src/handlers/field_scrub.rs 8 is_system_admin
claim crates/temper-api/src/handlers/invitations.rs 3 team_membership
claim crates/temper-api/src/handlers/machine_clients.rs 11 is_system_admin,machine,require_manage_on_team,can_manage
claim crates/temper-api/src/handlers/reblock.rs 2 is_system_admin
claim crates/temper-api/src/handlers/resource_erasure.rs 5 is_system_admin
claim crates/temper-api/src/handlers/resources.rs 2 grant
claim crates/temper-api/src/handlers/oidc_connectors.rs 7 is_system_admin
claim crates/temper-api/src/handlers/saml_mappings.rs 5 is_system_admin
claim crates/temper-api/src/handlers/slack_disconnect.rs 1 -
claim crates/temper-api/src/handlers/slack_vault_retire.rs 4 is_system_admin
claim crates/temper-api/src/handlers/subscriptions.rs 7 subscription
claim crates/temper-api/src/handlers/teams.rs 32 team_membership,is_system_admin
claim crates/temper-api/src/openapi.rs 5 is_system_admin,machine,connection,subscription,read_gates,grant,ledger_subject
claim crates/temper-cli/src/cli.rs 39 context_share_read,team_membership
claim crates/temper-cli/src/commands/admin.rs 4 -
claim crates/temper-cli/src/commands/admin_connection.rs 2 connection
claim crates/temper-cli/src/commands/admin_erasure.rs 1 -
claim crates/temper-cli/src/commands/admin_machine.rs 2 machine
claim crates/temper-cli/src/commands/admin_oidc.rs 1 is_system_admin
claim crates/temper-cli/src/commands/admin_saml.rs 1 -
claim crates/temper-cli/src/commands/admin_slack.rs 2 is_system_admin
claim crates/temper-cli/src/commands/admin_subscription.rs 2 subscription
claim crates/temper-cli/src/commands/cogmap.rs 3 two_sided,is_system_admin
claim crates/temper-cli/src/commands/context_cmd.rs 2 context_admin
claim crates/temper-cli/src/commands/team.rs 10 team_membership
claim crates/temper-cli/src/commands/warmup.rs 1 is_system_admin
claim crates/temper-core/src/types/access_gate.rs 1 -
claim crates/temper-core/src/types/admin.rs 5 is_system_admin,read_gates
claim crates/temper-core/src/types/connection.rs 2 machine,connection
claim crates/temper-core/src/types/context.rs 1 context_share_read
claim crates/temper-core/src/types/erasure.rs 3 is_system_admin
claim crates/temper-core/src/types/invitation.rs 3 team_membership
claim crates/temper-core/src/types/machine.rs 1 machine
claim crates/temper-core/src/types/saml_mapping.rs 2 is_system_admin
claim crates/temper-core/src/types/subscription.rs 1 subscription
claim crates/temper-core/src/types/team.rs 18 team_membership,is_system_admin
claim crates/temper-mcp/src/service.rs 7 -
claim crates/temper-mcp/src/tools/cognitive_maps.rs 1 is_system_admin
claim crates/temper-mcp/src/tools/contexts.rs 4 context_admin,context_share_read,two_sided
claim crates/temper-mcp/src/tools/reblock.rs 3 -
claim crates/temper-mcp/src/tools/teams.rs 7 -
claim crates/temper-services/src/services/access_service.rs 11 is_system_admin
claim crates/temper-services/src/services/admin_directory_service.rs 1 is_system_admin
claim crates/temper-services/src/services/admin_ledger_service.rs 2 ledger_subject
claim crates/temper-services/src/services/cogmap_service.rs 4 two_sided
claim crates/temper-services/src/services/connection_service.rs 8 connection
claim crates/temper-services/src/services/context_service.rs 19 context_admin,context_share_read
claim crates/temper-services/src/services/embed_service.rs 1 -
claim crates/temper-services/src/services/erasure_retention_service.rs 1 is_system_admin
claim crates/temper-services/src/services/erasure_service.rs 1 is_system_admin
claim crates/temper-services/src/services/invitation_service.rs 3 team_membership
claim crates/temper-services/src/services/machine_authz.rs 8 machine,team_membership
claim crates/temper-services/src/services/machine_client_service.rs 6 machine
claim crates/temper-services/src/services/machine_registration_service.rs 5 machine
claim crates/temper-services/src/services/resource_erasure_service.rs 2 is_system_admin
claim crates/temper-services/src/services/oidc_connector_service.rs 1 is_system_admin
claim crates/temper-services/src/services/saml_mapping_service.rs 1 -
claim crates/temper-services/src/services/saml_provisioning_service.rs 1 team_membership
claim crates/temper-services/src/services/slack_disconnect_service.rs 2 -
claim crates/temper-services/src/services/slack_vault_retire_service.rs 1 is_system_admin
claim crates/temper-services/src/services/standing_service.rs 2 -
claim crates/temper-services/src/services/subscription_service.rs 5 subscription
claim crates/temper-services/src/services/subscription_test_support.rs 1 subscription
claim crates/temper-services/src/services/team_service.rs 43 require_manage_on_team,can_manage,team_membership,is_system_admin
gate audit_gate 1fbda4416657
gate connection 66c36643c716
gate context_admin 50b450d98cd5
gate context_share_read b4c7e3789b00
gate grant bccea040b6cf
gate machine 7069748d6812
gate read_gates 6a6ce4847fbc
gate ledger_subject b9c39e4f6d72
gate subscription f45d76e9be69
gate two_sided 92995b75cab8
gate reconcile_regime 5339d74ce2eb
gate is_system_admin 1f8215393b50
gate require_manage_on_team 9dc74ce6502d
gate can_manage b48bac6a803e
gate team_membership 9c1c70011167
EOF

CURRENT="$(current_claims; current_gates)"

if [[ "${1:-}" == "--list" ]]; then
  echo "$CURRENT"
  exit 0
fi

if [[ "${UPDATE_BASELINE:-}" == "1" ]]; then
  # Carry each reviewed binding forward by path, so re-baselining after a gate widening does not
  # silently blank the gate column — the binding is the expensive part and must survive the cheap
  # operation.
  while IFS= read -r line; do
    case "$line" in
      claim\ *)
        path="$(awk '{print $2}' <<< "$line")"
        bind="$(awk -v p="$path" '$1=="claim" && $2==p {print $4}' <<< "$BASELINE")"
        printf 'claim %s %s %s\n' "$path" "$(awk '{print $3}' <<< "$line")" "${bind:--}"
        ;;
      *) printf '%s\n' "$line" ;;
    esac
  done <<< "$CURRENT"
  echo "^^^ copy into BASELINE. For every CHANGED line, read the claim against the gate it names before accepting." >&2
  exit 0
fi

NORM_BASELINE="$(printf '%s\n' "$BASELINE" | sort)"
NORM_CURRENT="$(printf '%s\n' "$CURRENT" | sort)"

# The gate column is a REVIEWER's binding, not an observation, so nothing in the repo reproduces it
# and it must not enter the diff. Project it away for the comparison and keep `$NORM_BASELINE`
# intact — trigger 2's message is built entirely out of that column.
CMP_BASELINE="$(awk '$1=="claim" {print $1, $2, $3; next} {print}' <<< "$NORM_BASELINE")"
DIFF_FILE="$(mktemp)"; trap 'rm -f "$DIFF_FILE"' EXIT

if diff <(printf '%s\n' "$CMP_BASELINE") <(printf '%s\n' "$NORM_CURRENT") > "$DIFF_FILE" 2>&1; then
  bound="$(awk '$1=="claim" && $4!="-" {n+=$3} END {print n+0}' <<< "$NORM_BASELINE")"
  unbound="$(awk '$1=="claim" && $4=="-" {n+=$3} END {print n+0}' <<< "$NORM_BASELINE")"
  gates="$(awk '$1=="gate"' <<< "$NORM_BASELINE" | wc -l | tr -d ' ')"
  echo "audit-elevation-claims: OK — $((bound + unbound)) elevation claims, $bound bound to one of $gates gates, $unbound not yet bound."
  exit 0
fi

# Which trigger fired? A changed `gate` line is M1 and deserves the louder message, because it is
# the one that names prose nobody has looked at.
CHANGED_GATES="$(grep -E '^[<>] gate ' "$DIFF_FILE" | awk '{print $3}' | sort -u || true)"

echo "audit-elevation-claims: FAIL" >&2
echo >&2

if [[ -n "$CHANGED_GATES" ]]; then
  cat >&2 <<'MSG'
TRIGGER 2 — a GATE MOVED. This is mechanism M1, which dominates 6 of 8 measured over-claims:
the prose was right when it was written and the gate changed underneath it. Every claim bound to
a changed gate below is now unverified prose. Re-read each one against the new gate IN THIS
COMMIT — that is the whole reason this fires here rather than in the next audit.

MSG
  for g in $CHANGED_GATES; do
    echo "  gate: $g" >&2
    awk -v g="$g" '$1=="claim" && $4 ~ ("(^|,)" g "(,|$)") {printf "        %s (%s claims)\n", $2, $3}' \
      <<< "$NORM_BASELINE" >&2
  done
  echo >&2
fi

if grep -qE '^[<>] claim ' "$DIFF_FILE"; then
  cat >&2 <<'MSG'
TRIGGER 1 — the CLAIM SURFACE changed. A new or moved elevation claim is not in the reviewed
baseline. Read it against the gate the act actually enforces before accepting it: `temper admin
subscription` shipped in exactly this shape on 2026-08-19, calling itself "operator-only" over an
owner-or-maintainer gate, three days after the register named that conflation.

MSG
fi

echo "diff (baseline -> current):" >&2
cat "$DIFF_FILE" >&2
echo >&2
echo "If reviewed and correct: UPDATE_BASELINE=1 .github/scripts/audit-elevation-claims.sh" >&2
exit 1
